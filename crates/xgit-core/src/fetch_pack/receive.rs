//! Taking in the pack a server sends: sideband demultiplexing, the decision between
//! `index-pack` and `unpack-objects`, and the lock file it reports.
//!
//! Ported from `get_pack` and `sideband_demux` in upstream `fetch-pack.c` and the `side-band`
//! receiver of `pkt-line.c`.

use std::cell::RefCell;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::config::Config;
use crate::environment::Environment;
use crate::error::errno_text;
use crate::fsck_object;
use crate::index_pack::{self, Checks, Display, Options, Purpose, Settings as IndexSettings, Source, Thin};
use crate::packidx::IndexOptions;
use crate::loose;
use crate::odb::Odb;
use crate::oid::HashKind;
use crate::pack::unpack::{self, UnpackOptions};
use crate::packidx::Version;
use crate::refs::Refs;
use crate::repository::Repository;
use crate::shallow::Grafts;
use crate::tempfile;
use crate::{Error, Result};

use super::Args;

pub struct Intake<'a> {
    pub environment: &'a Environment,
    pub config: &'a Config,
    pub repository: &'a Repository,
    pub directory: &'a Path,
    pub args: &'a Args,
    pub odb: &'a Odb,
    pub err: &'a mut dyn Write,
}

struct Sideband<'a, R: Read> {
    input: &'a mut R,
    buffer: Vec<u8>,
    position: usize,
    done: bool,
    failure: Rc<RefCell<Option<Error>>>,
    progress: Vec<u8>,
}

impl<'a, R: Read> Sideband<'a, R> {
    fn new(input: &'a mut R) -> Self {
        Self {
            input,
            buffer: Vec::new(),
            position: 0,
            done: false,
            failure: Rc::new(RefCell::new(None)),
            progress: Vec::new(),
        }
    }

    fn fail(&mut self, error: Error) -> io::Error {
        *self.failure.borrow_mut() = Some(error);
        self.done = true;
        io::Error::other("sideband failure")
    }
}

impl<R: Read> Read for Sideband<'_, R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            if self.position < self.buffer.len() {
                let count = (self.buffer.len() - self.position).min(out.len());
                out[..count].copy_from_slice(&self.buffer[self.position..self.position + count]);
                self.position += count;
                return Ok(count);
            }
            if self.done {
                return Ok(0);
            }
            match crate::pktline::read(self.input) {
                Ok(crate::pktline::Packet::Data(data)) => {
                    if data.is_empty() {
                        continue;
                    }
                    let band = data[0];
                    let payload = &data[1..];
                    match band {
                        1 => {
                            self.buffer = payload.to_vec();
                            self.position = 0;
                        }
                        2 => self.progress.extend_from_slice(payload),
                        3 => {
                            let mut text = b"remote error: ".to_vec();
                            text.extend_from_slice(payload);
                            return Err(self.fail(Error::fatal(text)));
                        }
                        other => {
                            return Err(self.fail(Error::fatal(format!("invalid sideband channel {other}"))));
                        }
                    }
                }
                Ok(crate::pktline::Packet::Flush) => {
                    self.done = true;
                }
                Ok(_) => {
                    return Err(self.fail(Error::fatal("unexpected packet in sideband stream")));
                }
                Err(error) => {
                    return Err(self.fail(Error::Fatal(error.message())));
                }
            }
        }
    }
}

fn config_int(config: &Config, key: &str) -> Result<Option<i64>> {
    config.integer(key)
}

fn unpack_limit(config: &Config) -> Result<i64> {
    let fetch = config_int(config, "fetch.unpacklimit")?.unwrap_or(-1);
    let transfer = config_int(config, "transfer.unpacklimit")?.unwrap_or(-1);
    if fetch >= 0 {
        Ok(fetch)
    } else if transfer >= 0 {
        Ok(transfer)
    } else {
        Ok(100)
    }
}

fn fsck_objects(config: &Config) -> Result<bool> {
    if let Some(value) = config.flag("fetch.fsckobjects")? {
        return Ok(value);
    }
    if let Some(value) = config.flag("transfer.fsckobjects")? {
        return Ok(value);
    }
    Ok(false)
}

fn index_version(config: &Config) -> Result<Version> {
    let mut version = Version::Two;
    for entry in config.get_all("pack.indexversion") {
        let number = entry.integer()?;
        version = match number {
            0 | 1 => Version::One,
            2 => Version::Two,
            other => return Err(Error::fatal(format!("bad pack.indexVersion={other}"))),
        };
    }
    Ok(version)
}

fn alloc_limit(environment: &Environment) -> Result<Option<u64>> {
    let Some(text) = environment.get("GIT_ALLOC_LIMIT") else { return Ok(None) };
    let value = crate::config::parse_integer(text.as_encoded_bytes())
        .filter(|value| *value >= 0)
        .ok_or_else(|| Error::fatal("failed to parse GIT_ALLOC_LIMIT"))?;
    Ok((value != 0).then_some(value as u64))
}

fn copy_to_file(source: &mut dyn Read, file: &mut File) -> Result<()> {
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let count = source
            .read(&mut buffer)
            .map_err(|error| Error::fatal(format!("read error: {}", errno_text(&error))))?;
        if count == 0 {
            return Ok(());
        }
        file.write_all(&buffer[..count])
            .map_err(|error| Error::fatal(format!("unable to write temporary pack: {}", errno_text(&error))))?;
    }
}

fn read_header(stream: &mut dyn Read) -> Result<Vec<u8>> {
    let mut header = [0u8; 12];
    stream
        .read_exact(&mut header)
        .map_err(|_| Error::fatal("protocol error: bad pack header"))?;
    if !header.starts_with(b"PACK") {
        return Err(Error::fatal("protocol error: bad pack header"));
    }
    Ok(header.to_vec())
}

/// Upstream `fetch_pack_fsck_config`: reads `fetch.fsck.*`, warning about and ignoring an
/// unknown message id instead of refusing the configuration.
fn fetch_fsck_options(config: &Config, environment: &Environment, hash: HashKind) -> Result<fsck_object::Options> {
    let mut options = fsck_object::Options::new(hash, true);
    let mut list: Vec<u8> = Vec::new();
    let mut separate = false;
    for entry in config.entries() {
        let lower = entry.key.to_ascii_lowercase();
        let Some(rest) = lower.strip_prefix(b"fetch.fsck.") else { continue };
        if rest == b"skiplist" {
            if let Some(path) = entry.path(environment)? {
                if separate {
                    list.push(b',');
                }
                separate = true;
                list.extend_from_slice(b"skiplist=");
                list.extend_from_slice(path.as_os_str().as_bytes());
            }
            continue;
        }
        let value = entry.string()?;
        if fsck_object::MsgId::from_config_name(rest).is_none() {
            let mut line = b"warning: Skipping unknown msg id '".to_vec();
            line.extend_from_slice(rest);
            line.extend_from_slice(b"'\n");
            let _ = io::stderr().lock().write_all(&line);
            continue;
        }
        if separate {
            list.push(b',');
        }
        separate = true;
        list.extend_from_slice(rest);
        list.push(b'=');
        list.extend_from_slice(value);
    }
    if !list.is_empty() {
        options.set_msg_types(&list)?;
    }
    Ok(options)
}

fn parse_lockfile(output: &[u8], objects_display: &[u8]) -> Result<Option<Vec<u8>>> {
    let Some(newline) = output.iter().position(|&byte| byte == b'\n') else {
        return Err(Error::fatal("fetch-pack: invalid index-pack output"));
    };
    let line = &output[..newline];
    let (is_keep, name) = if let Some(rest) = line.strip_prefix(b"keep\t") {
        (true, rest)
    } else if let Some(rest) = line.strip_prefix(b"pack\t") {
        (false, rest)
    } else {
        return Err(Error::fatal("fetch-pack: invalid index-pack output"));
    };
    if name.is_empty() || !name.iter().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(Error::fatal("fetch-pack: invalid index-pack output"));
    }
    if !is_keep {
        return Ok(None);
    }
    let mut path = objects_display.to_vec();
    path.extend_from_slice(b"/pack/pack-");
    path.extend_from_slice(name);
    path.extend_from_slice(b".keep");
    Ok(Some(path))
}

/// Upstream `demultiplex_sideband` display of band 2: every line carries the
/// `remote: ` prefix, and non-tty output pads each nonempty line.
fn remote_progress(raw: &[u8]) -> Vec<u8> {
    let tty = std::io::IsTerminal::is_terminal(&std::io::stderr());
    let dumb_term = std::env::var_os("TERM").is_some_and(|term| term == "dumb");
    let (prefix, suffix): (&[u8], &[u8]) = if tty && !dumb_term {
        (b"\x1b[Kremote: ", b"")
    } else {
        (b"remote: ", b"        ")
    };
    let mut out = Vec::with_capacity(raw.len() + 32);
    let mut pending = Vec::new();
    for &byte in raw {
        if byte == b'\n' || byte == b'\r' {
            out.extend_from_slice(prefix);
            if !pending.is_empty() {
                out.extend_from_slice(&pending);
                out.extend_from_slice(suffix);
            }
            out.push(byte);
            pending.clear();
        } else {
            pending.push(byte);
        }
    }
    if !pending.is_empty() {
        out.extend_from_slice(prefix);
        out.extend_from_slice(&pending);
    }
    out
}

pub fn receive_pack<R: Read + Write>(
    intake: &mut Intake<'_>,
    reader: &mut crate::pktline::Reader<R>,
    use_sideband: usize,
    shallow_path: Option<&Path>,
    lockfiles: &mut Vec<Vec<u8>>,
) -> Result<bool> {
    let hash = intake.repository.format.hash;
    let mut pack_environment = intake.environment.clone();
    if let Some(path) = shallow_path {
        pack_environment.set("GIT_SHALLOW_FILE", path.as_os_str());
    }
    let limit = unpack_limit(intake.config)?;
    let do_keep = intake.args.keep_pack;
    if use_sideband > 0 {
        let mut stream = Sideband::new(reader.input_mut());
        let failure = stream.failure.clone();
        let result = receive_stream(
            intake,
            &mut stream,
            &pack_environment,
            do_keep,
            limit,
            shallow_path,
            lockfiles,
            hash,
        );
        if result.is_ok() {
            let mut drain = vec![0u8; 4096];
            while matches!(stream.read(&mut drain), Ok(count) if count > 0) {}
        }
        let output = std::mem::take(&mut stream.progress);
        if !output.is_empty() {
            let text = remote_progress(&output);
            let _ = intake.err.write_all(&text);
        }
        if let Some(error) = failure.borrow_mut().take() {
            return Err(error);
        }
        return result;
    }
    receive_stream(intake, reader.input_mut(), &pack_environment, do_keep, limit, shallow_path, lockfiles, hash)
}

fn receive_stream(
    intake: &mut Intake<'_>,
    stream: &mut dyn Read,
    pack_environment: &Environment,
    keep_pack: bool,
    limit: i64,
    shallow_path: Option<&Path>,
    lockfiles: &mut Vec<Vec<u8>>,
    hash: HashKind,
) -> Result<bool> {
    let args = intake.args;
    let mut do_keep = keep_pack;
    let mut header = Vec::new();
    let mut pass_header = false;
    if !args.keep_pack && limit != 0 {
        header = read_header(stream)?;
        pass_header = true;
        let entries = u32::from_be_bytes([header[8], header[9], header[10], header[11]]);
        do_keep = i64::from(entries) >= limit;
    }
    let fsck = fsck_objects(intake.config)?;
    if do_keep || fsck || args.from_promisor {
        return index_pack_receive(
            intake,
            stream,
            pack_environment,
            do_keep,
            &header,
            pass_header,
            lockfiles,
            hash,
            fsck,
        );
    }
    unpack_receive(intake, stream, pack_environment, &header, pass_header, shallow_path, hash)
}

fn index_pack_receive(
    intake: &mut Intake<'_>,
    stream: &mut dyn Read,
    pack_environment: &Environment,
    do_keep: bool,
    header: &[u8],
    pass_header: bool,
    lockfiles: &mut Vec<Vec<u8>>,
    hash: HashKind,
    fsck: bool,
) -> Result<bool> {
    let args = intake.args;
    let prefix = [intake.repository.common_dir.join(".fetch-pack-tmp-").as_os_str().as_bytes(), b""].concat();
    let (temp_name, mut temp_file) = tempfile::create(&prefix)
        .map_err(|error| Error::fatal(format!("unable to create temporary file: {}", errno_text(&error))))?;
    let temp_path = PathBuf::from(std::ffi::OsStr::from_bytes(&temp_name));
    let check_self = args.check_self_contained_and_connected;
    let capture = args.pack_lockfiles || fsck;
    let outcome = (|| -> Result<bool> {
        let (options, settings) = (|| -> Result<_> {
            copy_to_file(stream, &mut temp_file)?;
            drop(temp_file);
            let input_file = File::open(&temp_path)
                .map_err(|error| Error::io("cannot open", &temp_path, &error))?;
            let mut connectivity = args.check_self_contained_and_connected;
            let self_contained = args.check_self_contained_and_connected;
            let mut content = None;
            if fsck {
                if args.from_promisor {
                    content = Some(fetch_fsck_options(intake.config, pack_environment, hash)?);
                } else {
                    connectivity = true;
                    content = Some(fetch_fsck_options(intake.config, pack_environment, hash)?);
                }
            }
            let keep = if do_keep && (args.lock_pack || unpack_limit(intake.config)? != 0) {
                Some(format!("fetch-pack {} on {}", std::process::id(), String::from_utf8_lossy(&crate::system::hostname())).into_bytes())
            } else {
                None
            };
            let format = IndexOptions { version: index_version(intake.config)?, ..IndexOptions::default() };
            let reverse_index = if pack_environment.flag("GIT_TEST_NO_WRITE_REV_INDEX", false)? {
                false
            } else {
                intake.config.flag("pack.writereverseindex")?.unwrap_or(true)
            };
            let settings = IndexSettings::from_config(intake.config)?;
            let options = Options {
                source: Source::Stream {
                    input: input_file,
                    name: None,
                    thin: if args.use_thin_pack { Thin::Complete } else { Thin::Refuse },
                },
                index: None,
                purpose: Purpose::Write,
                hash,
                format,
                reverse_index,
                checks: Checks { connectivity, self_contained, content },
                keep,
                promisor: args.from_promisor.then(Vec::new),
                start: if pass_header { header.to_vec() } else { Vec::new() },
                max_input_size: None,
                display: Display {
                    verbose: !args.quiet && !args.no_progress,
                    ..Display { verbose: false, title: None, resolving: false, report_end_of_input: false }
                },
            };
            Ok((Box::new(options), settings))
        })()?;
        let mut captured: Vec<u8> = Vec::new();
        let mut out = |bytes: &[u8]| -> Result<()> {
            if capture {
                captured.extend_from_slice(bytes);
            }
            Ok(())
        };
        let status = index_pack::run(
            &options,
            &settings,
            Some(intake.repository),
            pack_environment,
            intake.directory,
            &mut out,
            &mut *intake.err,
        )?;
        (|| -> Result<bool> {
            if status != 0 && !(check_self && status == 1) {
                return Err(Error::fatal("index-pack failed"));
            }
            let self_contained = check_self && status == 0;
            if do_keep && capture {
                let (objects_path, _) = intake.odb.directory();
                if let Some(path) = parse_lockfile(&captured, objects_path.as_os_str().as_bytes())?
                    && args.pack_lockfiles
                {
                    lockfiles.push(path);
                }
            }
            intake.odb.look_for_new_packs().map_err(Error::from)?;
            Ok(self_contained)
        })()
    })();
    let _ = fs::remove_file(&temp_path);
    outcome
}

fn unpack_receive(
    intake: &mut Intake<'_>,
    stream: &mut dyn Read,
    pack_environment: &Environment,
    header: &[u8],
    pass_header: bool,
    shallow_path: Option<&Path>,
    hash: HashKind,
) -> Result<bool> {
    let args = intake.args;
    let refs = Refs::open(intake.repository)?;
    let odb = Odb::open(intake.repository, pack_environment, intake.directory, &refs)?.without_replacements();
    let writer = loose::Writer::open(&odb, &intake.repository.config, pack_environment)?;
    let options = UnpackOptions {
        grafts: Grafts::new(intake.repository, pack_environment, intake.directory),
        hash,
        dry_run: false,
        recover: false,
        strict: false,
        fsck: fsck_object::Options::new(hash, false),
        max_input_size: None,
        start: if pass_header { header.to_vec() } else { Vec::new() },
        big_file_threshold: intake.repository.config.big_file_threshold()?,
        alloc_limit: alloc_limit(pack_environment)?,
        quiet: args.quiet || args.no_progress,
        progress_title: "Unpacking objects",
    };
    let _ = shallow_path;
    writer.begin_transaction()?;
    let mut out = |_: &[u8]| -> Result<()> { Ok(()) };
    let result = unpack::run(
        &options,
        &odb,
        &writer,
        stream,
        pack_environment,
        &mut out,
        &mut *intake.err,
    );
    let status = match result {
        Ok(status) => status,
        Err(error) => {
            writer.abort_transaction();
            return Err(error);
        }
    };
    if status != 0 {
        writer.abort_transaction();
        return Err(Error::fatal("unpack-objects failed"));
    }
    writer.commit_transaction()?;
    Ok(false)
}
