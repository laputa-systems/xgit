//! `git bundle`: moving objects and refs by archive. Ported from upstream `bundle.c` and
//! `builtin/bundle.c`.
//!
//! A bundle is a v2 or v3 header, a list of prerequisites and references, and a pack. Creating
//! one walks the requested revisions for boundary commits and hands the wants and haves to this
//! implementation's `pack-objects`. Unbundling verifies the prerequisites and hands the pack to
//! this implementation's `index-pack --fix-thin --stdin`.

mod create;

pub use create::create_bundle;

use std::ffi::OsString;
use std::fs::File;
use std::io::{Read as _, Write};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::io::AsFd as _;
use std::path::Path;
use std::rc::Rc;

use crate::environment::Environment;
use crate::error::message;
use crate::fetch::connectivity;
use crate::list_filter::{self, FilterOptions};
use crate::odb::{Notices, Odb};
use crate::oid::{HashKind, Oid};
use crate::refs::Refs;
use crate::repository::Repository;
use crate::run_command::{ChildProcess, Stream};
use crate::{Error, Result, ctype};

/// Standard output of a command.
pub type Output<'a> = &'a mut dyn FnMut(&[u8]) -> Result<()>;

/// What `git bundle verify` prints.
pub const VERIFY_BUNDLE_VERBOSE: u8 = 1 << 0;
/// Suppresses the details of missing prerequisites.
pub const VERIFY_BUNDLE_QUIET: u8 = 1 << 1;
/// Checks object content with `index-pack --fsck-objects`.
pub const VERIFY_BUNDLE_FSCK: u8 = 1 << 2;

const V2_SIGNATURE: &[u8] = b"# v2 git bundle\n";
const V3_SIGNATURE: &[u8] = b"# v3 git bundle\n";

/// The header of a bundle file.
#[derive(Clone, Debug)]
pub struct Header {
    pub version: u8,
    pub hash: HashKind,
    pub prerequisites: Vec<Oid>,
    pub references: Vec<(Oid, Vec<u8>)>,
    pub filter: Option<FilterOptions>,
    /// The filter specification as the bundle records it.
    pub filter_spec: Option<Vec<u8>>,
}

impl Header {
    fn new(version: u8) -> Self {
        Self {
            version,
            hash: HashKind::Sha1,
            prerequisites: Vec::new(),
            references: Vec::new(),
            filter: None,
            filter_spec: None,
        }
    }
}

/// Options for [`unbundle`], as upstream `struct unbundle_opts`.
#[derive(Clone, Debug, Default)]
pub struct UnbundleOptions {
    pub flags: u8,
    /// Appended to `--fsck-objects`, with the leading `=` upstream requires.
    pub fsck_msg_types: Option<Vec<u8>>,
}

fn failed(text: impl Into<Vec<u8>>) -> Error {
    Error::Failed { message: text.into(), status: 1 }
}

fn read_line(file: &mut File, line: &mut Vec<u8>) -> bool {
    line.clear();
    let mut byte = [0u8; 1];
    loop {
        match file.read(&mut byte) {
            Ok(0) | Err(_) => return !line.is_empty(),
            Ok(_) => {
                line.push(byte[0]);
                if byte[0] == b'\n' {
                    return true;
                }
            }
        }
    }
}

fn parse_capability(header: &mut Header, capability: &[u8]) -> Result<()> {
    if let Some(arg) = capability.strip_prefix(b"object-format=") {
        let Some(hash) = HashKind::from_name(arg) else {
            return Err(failed(message([&"unrecognized bundle hash algorithm: " as _, &arg as _])));
        };
        header.hash = hash;
        return Ok(());
    }
    if let Some(arg) = capability.strip_prefix(b"filter=") {
        let mut filter = None;
        list_filter::parse_filter(&mut filter, arg)?;
        header.filter = filter;
        header.filter_spec = Some(arg.to_vec());
        return Ok(());
    }
    Err(failed(message([&"unknown capability '" as _, &capability as _, &"'" as _])))
}

/// Reads a bundle header from `file`, leaving it at the first byte of the pack.
/// `report_path` names the file in a malformed signature or header message.
///
/// # Errors
///
/// Fails with status 1, as upstream `error()`, when the header is not a v2 or v3 bundle header.
pub fn read_header_fd(file: &mut File, report_path: Option<&[u8]>) -> Result<Header> {
    let mut line = Vec::new();
    let signature = read_line(file, &mut line);
    let version = match signature.then_some(line.as_slice()) {
        Some(V2_SIGNATURE) => 2u8,
        Some(V3_SIGNATURE) => 3u8,
        _ => {
            if let Some(path) = report_path {
                return Err(failed(message([
                    &"'" as _,
                    &path as _,
                    &"' does not look like a v2 or v3 bundle file" as _,
                ])));
            }
            return Err(failed(b"not a v2 or v3 bundle file".to_vec()));
        }
    };
    let mut header = Header::new(version);
    let mut line = Vec::new();
    while read_line(file, &mut line) && !line.is_empty() && line[0] != b'\n' {
        let mut trimmed = ctype::trim_end(&line).to_vec();
        if header.version == 3 && trimmed.first() == Some(&b'@') {
            let capability = trimmed[1..].to_vec();
            parse_capability(&mut header, &capability)?;
            continue;
        }
        let is_prereq = trimmed.first() == Some(&b'-');
        if is_prereq {
            trimmed.remove(0);
        }
        let hex_len = header.hash.hex_len();
        let oid = trimmed
            .get(..hex_len)
            .and_then(|hex| Oid::from_hex(header.hash, hex));
        let after = trimmed.get(hex_len..).unwrap_or_default();
        let valid = oid.is_some()
            && !(!after.is_empty() && !ctype::is_space(after[0]))
            && (is_prereq || !after.is_empty());
        let Some(oid) = oid.filter(|_| valid) else {
            let mut text = b"unrecognized header: ".to_vec();
            if is_prereq {
                text.push(b'-');
            }
            text.extend_from_slice(&trimmed);
            text.extend_from_slice(format!(" ({})", trimmed.len()).as_bytes());
            return Err(failed(text));
        };
        if is_prereq {
            header.prerequisites.push(oid);
        } else {
            header.references.push((oid, trimmed[hex_len + 1..].to_vec()));
        }
    }
    Ok(header)
}

/// Opens `path` and reads its bundle header, leaving the file at the pack.
///
/// # Errors
///
/// Fails with status 1 when the file cannot be opened or its header is invalid.
pub fn read_bundle_header(path: &Path) -> Result<(Header, File)> {
    let mut file = File::open(path).map_err(|_| {
        failed(message([&"could not open '" as _, &path as _, &"'" as _]))
    })?;
    let header = read_header_fd(&mut file, Some(path.as_os_str().as_bytes()))?;
    Ok((header, file))
}

/// Whether `path` looks like a bundle. Reports why not unless `quiet`.
pub fn is_bundle(path: &Path, quiet: bool) -> bool {
    let Ok(mut file) = File::open(path) else { return false };
    if quiet {
        return read_header_fd(&mut file, None).is_ok();
    }
    let report = Some(path.as_os_str().as_bytes().to_vec());
    match read_header_fd(&mut file, report.as_deref()) {
        Ok(_) => true,
        Err(error) => {
            let (prefix, text): (&[u8], &[u8]) = match &error {
                Error::Failed { message, .. } => (b"error: ", message),
                Error::Fatal(text) => (b"fatal: ", text),
                _ => return false,
            };
            let mut stderr = std::io::stderr().lock();
            let _ = stderr.write_all(prefix);
            let _ = stderr.write_all(text);
            let _ = stderr.write_all(b"\n");
            false
        }
    }
}

/// Prints the references of a bundle, limited to `names` when it is not empty.
pub fn list_bundle_refs(header: &Header, names: &[Vec<u8>], out: Output<'_>) -> Result<()> {
    let mut bytes = Vec::new();
    for (oid, name) in &header.references {
        if !names.is_empty() && !names.iter().any(|wanted| wanted == name) {
            continue;
        }
        bytes.extend_from_slice(oid.to_string().as_bytes());
        bytes.push(b' ');
        bytes.extend_from_slice(name);
        bytes.push(b'\n');
    }
    out(&bytes)
}

/// Opens the file meant by `-`, a duplicate of standard input positioned at its start.
///
/// # Errors
///
/// Fails when standard input cannot be reached.
pub fn stdin_file() -> Result<File> {
    let input = std::io::stdin()
        .as_fd()
        .try_clone_to_owned()
        .map_err(|error| Error::fatal(format!("read error on input: {}", crate::error::errno_text(&error))))?;
    Ok(File::from(input))
}

fn error_line(stderr: &mut dyn Write, text: &[u8]) {
    let _ = stderr.write_all(b"error: ");
    let _ = stderr.write_all(text);
    let _ = stderr.write_all(b"\n");
}

/// Checks that the bundle's prerequisites exist and are connected, and reports them when
/// `flags` asks for it. Returns 1 for a failure whose messages have been printed.
///
/// # Errors
///
/// Fails when the repository cannot be read, as upstream's `verify_bundle`.
pub fn verify_bundle(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    header: &Header,
    flags: u8,
    out: Output<'_>,
    stderr: &mut dyn Write,
) -> Result<u8> {
    let refs = Refs::open(repository)?;
    let odb = Odb::open(repository, environment, directory, &refs)?;
    let quiet = flags & VERIFY_BUNDLE_QUIET != 0;
    let mut missing = 0u32;
    for oid in &header.prerequisites {
        let exists = match odb.exists(oid) {
            Ok(exists) => exists,
            Err(error) => return Err(error.into()),
        };
        if exists {
            continue;
        }
        missing += 1;
        if quiet {
            continue;
        }
        if missing == 1 {
            error_line(stderr, b"Repository lacks these prerequisite commits:");
        }
        let mut line = oid.to_string().into_bytes();
        line.extend_from_slice(b" ");
        error_line(stderr, &line);
    }
    if missing > 0 {
        return Ok(1);
    }
    let connected = connectivity::check_connected(
        &odb,
        repository,
        environment,
        directory,
        &header.prerequisites,
        &connectivity::Options { quiet: true, ..connectivity::Options::default() },
    )?;
    if !connected {
        error_line(
            stderr,
            b"some prerequisite commits exist in the object store, but are not connected to the repository's history",
        );
        return Ok(1);
    }
    if flags & VERIFY_BUNDLE_VERBOSE != 0 {
        let mut bytes = Vec::new();
        let count = header.references.len();
        if count == 1 {
            bytes.extend_from_slice(b"The bundle contains this ref:\n");
        } else {
            bytes.extend_from_slice(format!("The bundle contains these {count} refs:\n").as_bytes());
        }
        for (oid, name) in &header.references {
            bytes.extend_from_slice(oid.to_string().as_bytes());
            bytes.push(b' ');
            bytes.extend_from_slice(name);
            bytes.push(b'\n');
        }
        let prerequisites = header.prerequisites.len();
        if prerequisites == 0 {
            bytes.extend_from_slice(b"The bundle records a complete history.\n");
        } else {
            if prerequisites == 1 {
                bytes.extend_from_slice(b"The bundle requires this ref:\n");
            } else {
                bytes.extend_from_slice(format!("The bundle requires these {prerequisites} refs:\n").as_bytes());
            }
            for oid in &header.prerequisites {
                bytes.extend_from_slice(oid.to_string().as_bytes());
                bytes.extend_from_slice(b" \n");
            }
        }
        bytes.extend_from_slice(format!("The bundle uses this hash algorithm: {}\n", header.hash.name()).as_bytes());
        if let Some(spec) = &header.filter_spec {
            bytes.extend_from_slice(b"The bundle uses this filter: ");
            bytes.extend_from_slice(spec);
            bytes.push(b'\n');
        }
        out(&bytes)?;
    }
    Ok(0)
}

/// Takes a bundle named by a transport URL into the object database, as the bundle transport
/// does when fetching. Returns 1 when verification failed after printing its messages.
///
/// # Errors
///
/// Fails when the bundle cannot be read or `index-pack` could not be run or failed.
pub fn fetch_from_bundle(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    path: &Path,
    progress: bool,
    out: Output<'_>,
    stderr: &mut dyn Write,
) -> Result<u8> {
    let (header, input) = read_bundle_header(path)?;
    let fsck = crate::fetch_pack::fetch_fsck_objects(&repository.config)?;
    let msg_types = crate::fetch_pack::fetch_fsck_msg_types(&repository.config, environment)?;
    let mut options = UnbundleOptions { flags: 0, fsck_msg_types: None };
    if fsck {
        options.flags |= VERIFY_BUNDLE_FSCK;
        if !msg_types.is_empty() {
            let mut types = b"=".to_vec();
            types.extend_from_slice(&msg_types);
            options.fsck_msg_types = Some(types);
        }
    }
    let extra: Vec<Vec<u8>> = if progress { vec![b"-v".to_vec()] } else { Vec::new() };
    unbundle(repository, environment, directory, &header, input, &extra, &options, out, stderr)
}

/// Takes the pack of a bundle into the object database after checking its prerequisites.
/// Returns 1 when verification failed after printing its messages.
///
/// # Errors
///
/// Fails when `index-pack` could not be run or exited with an error.
pub fn unbundle(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    header: &Header,
    input: File,
    extra_index_pack_args: &[Vec<u8>],
    options: &UnbundleOptions,
    out: Output<'_>,
    stderr: &mut dyn Write,
) -> Result<u8> {
    let status = verify_bundle(repository, environment, directory, header, options.flags, out, stderr)?;
    if status != 0 {
        return Ok(status);
    }
    let exe = crate::run_command::git_executable()
        .map_err(|error| Error::fatal(format!("cannot locate xgit: {error}")))?;
    let mut arguments: Vec<OsString> = vec![
        exe.into_os_string(),
        OsString::from("index-pack"),
        OsString::from("--fix-thin"),
        OsString::from("--stdin"),
    ];
    if header.filter.is_some() {
        arguments.push(OsString::from("--promisor=from-bundle"));
    }
    if options.flags & VERIFY_BUNDLE_FSCK != 0 {
        let mut argument = b"--fsck-objects".to_vec();
        if let Some(types) = &options.fsck_msg_types {
            argument.extend_from_slice(types);
        }
        arguments.push(OsString::from_vec(argument));
    }
    for extra in extra_index_pack_args {
        arguments.push(OsString::from_vec(extra.clone()));
    }
    let mut child_environment = environment.clone();
    child_environment.set("GIT_DIR", repository.git_dir.as_os_str());
    let mut process = ChildProcess::new(&child_environment, arguments);
    process.directory = Some(directory);
    process.stdin_file = Some(Rc::new(input));
    process.stdout = Stream::Null;
    process.stderr = Stream::Inherit;
    process.class = Some("index-pack");
    let notices = Notices::default();
    let running = match process.start(&notices) {
        Ok(running) => running,
        Err(_) => {
            let _ = notices.write_to(stderr);
            return Err(failed("index-pack died"));
        }
    };
    let status = running.finish();
    let _ = notices.write_to(stderr);
    if status != 0 {
        return Err(failed("index-pack died"));
    }
    Ok(0)
}
