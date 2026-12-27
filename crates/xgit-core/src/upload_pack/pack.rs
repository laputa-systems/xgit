//! Choosing and writing the pack stream of an upload-pack request. Ported from the pack
//! generation path of upstream `upload-pack.c` and `builtin/pack-objects.c`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io::{self, Read as _, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::PathBuf;
use std::thread;

use crate::environment::Environment;
use crate::error::message;
use crate::list_objects::{self, FilterOptions, TraversalSink};
use crate::object::ObjectKind;
use crate::odb::{Notices, ReadError};
use crate::oid::Oid;
use crate::revwalk::{RevCommit, Revision, UNINTERESTING};
use crate::run_command::{ChildProcess, Stream};
use crate::tempfile;
use crate::{Error, Result};

use super::{Service, UploadData};

struct TempShallow {
    path: PathBuf,
}

impl Drop for TempShallow {
    fn drop(&mut self) {
        let path = self.path.clone();
        let _ = crate::interrupt::finish_temporary(&path, || std::fs::remove_file(&path));
    }
}

fn create_shallow_file(environment: &Environment, oids: &BTreeSet<Oid>) -> Result<TempShallow> {
    let tmpdir: Vec<u8> = match environment.get("TMPDIR") {
        Some(value) => value.as_bytes().to_vec(),
        None => std::env::temp_dir().to_string_lossy().as_bytes().to_vec(),
    };
    let mut name = tmpdir;
    name.push(b'/');
    name.extend_from_slice(b"git-shallow-");
    let (bytes, mut file) = tempfile::create(&name).map_err(|error| {
        Error::fatal(format!("could not create temporary file: {}", crate::error::errno_text(&error)))
    })?;
    let path = PathBuf::from(OsString::from_vec(bytes));
    let _ = crate::interrupt::create_temporary(&path, || Ok(()));
    for oid in oids {
        let line = format!("{oid}\n");
        file.write_all(line.as_bytes()).map_err(|error| {
            Error::fatal(format!(
                "failed to write to '{}': {}",
                path.display(),
                crate::error::errno_text(&error)
            ))
        })?;
    }
    drop(file);
    Ok(TempShallow { path })
}

struct Collector {
    entries: Vec<Oid>,
    seen: HashSet<Oid>,
}

impl Collector {
    fn push(&mut self, oid: Oid) {
        if self.seen.insert(oid) {
            self.entries.push(oid);
        }
    }
}

impl TraversalSink for Collector {
    fn show_commit(&mut self, commit: &RevCommit) -> Result<()> {
        self.push(commit.oid);
        Ok(())
    }

    fn show_object(&mut self, oid: Oid, _kind: ObjectKind, _path: &[u8]) -> Result<()> {
        self.push(oid);
        Ok(())
    }

    fn show_edge(&mut self, _oid: Oid) -> Result<()> {
        Ok(())
    }

    fn trace_skip_tree(&mut self, _path: &[u8]) -> Result<()> {
        Ok(())
    }
}

fn select_objects(service: &Service, data: &UploadData) -> Result<Vec<Oid>> {
    let shallow = data.shallow_nr > 0;
    let temp = if shallow {
        Some(create_shallow_file(&service.environment, &data.registered_shallows)?)
    } else {
        None
    };
    let mut environment = service.environment.clone();
    match &temp {
        Some(temp) => environment.set("GIT_SHALLOW_FILE", temp.path.as_os_str()),
        None => {
            if data.registered_shallows.is_empty() {
                environment.set("GIT_SHALLOW_FILE", OsStr::new(""));
            }
        }
    }
    let mut revision = Revision::new(
        &service.odb,
        &service.repository,
        &environment,
        &service.directory,
        &service.refs,
        &service.repository.config,
    );
    {
        let options = revision.options_mut();
        options.tree_objects = true;
        options.blob_objects = true;
        options.tag_objects = true;
        options.edge_hint = data.use_thin_pack;
        options.edge_hint_aggressive = data.use_thin_pack && shallow;
        options.filter = data.filter.clone();
        options.filter_given = data.filter.is_some();
    }
    for oid in &data.want_obj {
        let hex = oid.to_string();
        if !revision.add_revision_arg(hex.as_bytes(), 0)? {
            return Err(Error::fatal(format!("bad revision '{hex}'")));
        }
    }
    let mut haves = data.have_obj.clone();
    haves.extend(data.extra_edge.iter().copied());
    for oid in &haves {
        let hex = oid.to_string();
        let _ = revision.add_revision_arg(hex.as_bytes(), UNINTERESTING)?;
    }
    revision.prepare().map_err(|_| Error::fatal("revision walk setup failed"))?;
    let mut collector = Collector { entries: Vec::new(), seen: HashSet::new() };
    list_objects::mark_edges_uninteresting(&mut revision, &mut collector)?;
    list_objects::traverse_commit_list_filtered(&mut revision, &mut collector, false)?;
    let mut entries = collector.entries;
    if data.use_include_tag && !entries.is_empty() {
        add_ref_tags(service, &mut entries, &mut collector.seen)?;
    }
    entries.sort_by(|a, b| a.as_raw().cmp(b.as_raw()));
    entries.dedup();
    Ok(entries)
}

fn add_tag_chain(service: &Service, entries: &mut Vec<Oid>, seen: &mut HashSet<Oid>, oid: &Oid) -> Result<()> {
    if seen.contains(oid) {
        return Ok(());
    }
    let mut current = *oid;
    loop {
        if seen.contains(&current) {
            return Ok(());
        }
        let object = match service.odb.read(&current).map_err(Error::from)? {
            Some(object) if object.kind == ObjectKind::Tag => object,
            _ => {
                return Err(Error::fatal(format!(
                    "unable to pack objects reachable from tag {oid}"
                )));
            }
        };
        let tag = match crate::odb::Tag::parse(&current, &object.data)? {
            Some(tag) => tag,
            None => {
                return Err(Error::fatal(format!(
                    "unable to pack objects reachable from tag {oid}"
                )));
            }
        };
        seen.insert(current);
        entries.push(current);
        if seen.contains(&tag.target) || tag.kind != ObjectKind::Tag {
            return Ok(());
        }
        current = tag.target;
    }
}

fn add_ref_tags(service: &Service, entries: &mut Vec<Oid>, seen: &mut HashSet<Oid>) -> Result<()> {
    for reference in service.refs_list()? {
        if !reference.name.starts_with(b"refs/tags/") {
            continue;
        }
        let Some((peeled, _)) = service.odb.peel_tags(&reference.oid).map_err(Error::from)? else {
            continue;
        };
        if peeled == reference.oid || !seen.contains(&peeled) {
            continue;
        }
        add_tag_chain(service, entries, seen, &reference.oid)?;
    }
    Ok(())
}

fn deflate(data: &[u8]) -> Result<Vec<u8>> {
    let mut writer = crate::zlib::Writer::new(Vec::new(), -1);
    writer
        .write_all(data)
        .map_err(|error| Error::fatal(format!("deflate failed: {error}")))?;
    writer.finish().map_err(|error| Error::fatal(format!("deflate failed: {error}")))
}

struct BuiltPack {
    pack: Vec<u8>,
    exclusion_lines: Vec<Vec<u8>>,
}

fn configured_exclusions(service: &Service, uri_protocols: &[Vec<u8>]) -> Result<HashMap<Oid, Vec<u8>>> {
    let hash = service.hash;
    let hex_len = hash.hex_len();
    let mut seen: HashSet<Oid> = HashSet::new();
    let mut active: HashMap<Oid, Vec<u8>> = HashMap::new();
    for raw in &service.policy.blob_packfile_uris {
        let Some(value) = raw else {
            return Err(Error::failed(message([
                &"missing value for 'uploadpack.blobpackfileuri'" as _,
            ])));
        };
        let valid = value.get(hex_len) == Some(&b' ')
            && value.get(2 * hex_len + 1) == Some(&b' ')
            && Oid::from_hex(hash, &value[..hex_len]).is_some()
            && Oid::from_hex(hash, &value[hex_len + 1..2 * hex_len + 1]).is_some();
        if !valid {
            return Err(Error::fatal(crate::error::message([
                &"value of uploadpack.blobpackfileuri must be of the form '<object-hash> <pack-hash> <uri>' (got '" as _,
                value as _,
                &"')" as _,
            ])));
        }
        let oid = Oid::from_hex(hash, &value[..hex_len]).ok_or_else(|| Error::fatal("invalid object id"))?;
        if !seen.insert(oid) {
            return Err(Error::fatal(crate::error::message([
                &"object already configured in another uploadpack.blobpackfileuri (got '" as _,
                value as _,
                &"')" as _,
            ])));
        }
        let uri = &value[2 * hex_len + 2..];
        if uri_protocols.iter().any(|protocol| {
            uri.strip_prefix(protocol.as_slice()).is_some_and(|rest| rest.first() == Some(&b':'))
        }) {
            let mut line = value[hex_len + 1..2 * hex_len + 1].to_vec();
            line.push(b' ');
            line.extend_from_slice(uri);
            active.insert(oid, line);
        }
    }
    Ok(active)
}

fn build_pack(service: &Service, data: &UploadData) -> Result<BuiltPack> {
    let mut entries = select_objects(service, data)?;
    let exclusions = if data.uri_protocols.is_empty() {
        HashMap::new()
    } else {
        configured_exclusions(service, &data.uri_protocols)?
    };
    let mut exclusion_lines = Vec::new();
    if !exclusions.is_empty() {
        entries.retain(|oid| match exclusions.get(oid) {
            Some(line) => {
                exclusion_lines.push(line.clone());
                false
            }
            None => true,
        });
    }
    let mut pack = Vec::new();
    pack.extend_from_slice(b"PACK");
    pack.extend_from_slice(&2u32.to_be_bytes());
    let count = u32::try_from(entries.len()).map_err(|_| Error::fatal("too many objects in pack"))?;
    pack.extend_from_slice(&count.to_be_bytes());
    for oid in &entries {
        let object = match service.odb.read(oid) {
            Ok(Some(object)) => object,
            Ok(None) => return Err(Error::fatal(format!("unable to read {oid}").into_bytes())),
            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => return Err(error),
        };
        let header = crate::pack::object_header(object.kind, object.data.len() as u64);
        let compressed = deflate(&object.data)?;
        pack.extend_from_slice(&header);
        pack.extend_from_slice(&compressed);
    }
    let mut hasher = service.hash.hasher();
    hasher.update(&pack);
    let checksum = hasher
        .finish()
        .map_err(|_| Error::fatal("SHA-1 appears to be part of a collision attack"))?;
    pack.extend_from_slice(checksum.as_raw());
    Ok(BuiltPack { pack, exclusion_lines })
}

fn report_pack_failure(
    out: &mut dyn std::io::Write,
    use_sideband: usize,
    error: &Error,
) -> Result<()> {
    let text = match error {
        Error::Fatal(text) => text.clone(),
        Error::Failed { message, .. } => message.clone(),
        Error::Unsupported(what) => {
            let mut text = b"xgit: unsupported: ".to_vec();
            text.extend_from_slice(what);
            text
        }
        Error::ClosedOutput => return Err(Error::ClosedOutput),
        Error::Usage { .. } | Error::Status(_) => b"pack generation failed".to_vec(),
    };
    let mut line = b"fatal: ".to_vec();
    line.extend_from_slice(&text);
    line.push(b'\n');
    if use_sideband != 0 {
        super::sideband(out, 2, &line, use_sideband)?;
    } else {
        let mut stderr = std::io::stderr().lock();
        let _ = stderr.write_all(&line);
    }
    {
        let mut stderr = std::io::stderr().lock();
        let _ = stderr.write_all(b"error: git upload-pack: git-pack-objects died with error.\n");
    }
    let abort = b"aborting due to possible repository corruption on the remote side.";
    if use_sideband != 0 {
        super::sideband(out, 3, abort, use_sideband)?;
        let _ = out.flush();
    } else {
        let mut stderr = std::io::stderr().lock();
        let _ = stderr.write_all(abort);
    }
    Err(Error::fatal("git upload-pack: aborting due to possible repository corruption on the remote side."))
}

fn expanded_filter_spec(filter: &FilterOptions) -> Vec<u8> {
    match filter {
        FilterOptions::BlobNone => b"blob:none".to_vec(),
        FilterOptions::BlobLimit(limit) => format!("blob:limit={limit}").into_bytes(),
        FilterOptions::TreeDepth(depth) => format!("tree:{depth}").into_bytes(),
        FilterOptions::SparseOid(oid) => [b"sparse:oid=".as_slice(), oid.as_slice()].concat(),
        FilterOptions::ObjectType(kind) => [b"object:type=".as_slice(), kind.name().as_bytes()].concat(),
        FilterOptions::Combine(parts) => {
            let mut spec = b"combine:".to_vec();
            for (index, part) in parts.iter().enumerate() {
                if index > 0 {
                    spec.push(b'+');
                }
                spec.extend_from_slice(&crate::list_filter::url_encode(&expanded_filter_spec(part)));
            }
            spec
        }
    }
}

pub(crate) struct HookSpec<'a> {
    pub environment: &'a Environment,
    pub git_dir: &'a std::path::Path,
    pub hook: &'a [u8],
    pub shallow: bool,
    pub shallow_boundary: &'a BTreeSet<Oid>,
    pub thin: bool,
    pub ofs_delta: bool,
    pub include_tag: bool,
    pub no_progress: bool,
    pub filter_spec: Option<&'a [u8]>,
    pub uri_protocols: &'a [Vec<u8>],
    pub wants: &'a [Oid],
    pub haves: &'a [Oid],
    pub extra_edges: &'a [Oid],
}

fn hook_arguments(spec: &HookSpec<'_>) -> Vec<OsString> {
    let mut arguments = vec![OsString::from_vec(spec.hook.to_vec()), OsString::from("git")];
    if spec.shallow && !spec.shallow_boundary.is_empty() {
        arguments.push(OsString::from("--shallow-file"));
        arguments.push(OsString::new());
    }
    for argument in ["pack-objects", "--revs", "--stdout"] {
        arguments.push(OsString::from(argument));
    }
    if spec.thin {
        arguments.push(OsString::from("--thin"));
    }
    if spec.shallow {
        arguments.push(OsString::from("--shallow"));
    }
    if spec.ofs_delta {
        arguments.push(OsString::from("--delta-base-offset"));
    }
    if spec.include_tag {
        arguments.push(OsString::from("--include-tag"));
    }
    for protocol in spec.uri_protocols {
        let mut argument = b"--uri-protocol=".to_vec();
        argument.extend_from_slice(protocol);
        arguments.push(OsString::from_vec(argument));
    }
    arguments.push(OsString::from(if spec.no_progress { "--quiet" } else { "--progress" }));
    if let Some(filter) = spec.filter_spec {
        let mut argument = b"--filter=".to_vec();
        argument.extend_from_slice(filter);
        arguments.push(OsString::from_vec(argument));
    }
    arguments
}

fn hook_revision_input(spec: &HookSpec<'_>) -> Vec<u8> {
    let mut input = Vec::new();
    if spec.shallow {
        for oid in spec.shallow_boundary {
            input.extend_from_slice(format!("--shallow {oid}\n").as_bytes());
        }
    }
    for oid in spec.wants {
        input.extend_from_slice(format!("{oid}\n").as_bytes());
    }
    input.extend_from_slice(b"--not\n");
    for oid in spec.haves {
        input.extend_from_slice(format!("{oid}\n").as_bytes());
    }
    for oid in spec.extra_edges {
        input.extend_from_slice(format!("{oid}\n").as_bytes());
    }
    input.push(b'\n');
    input
}

fn send_hook_progress(out: &mut dyn std::io::Write, use_sideband: usize, progress: &[u8]) -> Result<()> {
    if progress.is_empty() {
        return Ok(());
    }
    if use_sideband != 0 {
        super::sideband(out, 2, progress, use_sideband)
    } else {
        let mut stderr = io::stderr().lock();
        let _ = stderr.write_all(progress);
        Ok(())
    }
}

pub(crate) fn create_hook_pack_spec(spec: &HookSpec<'_>, use_sideband: usize, out: &mut dyn std::io::Write) -> Result<()> {
    let arguments = hook_arguments(spec);
    let mut process = ChildProcess::new(spec.environment, arguments);
    process.shell = true;
    process.directory = Some(spec.git_dir);
    process.stdin = Stream::Pipe;
    process.stdout = Stream::Pipe;
    process.stderr = Stream::Pipe;
    process.clean_on_exit = true;
    process.class = Some("pack-objects");
    let notices = Notices::default();
    let mut running = process.start(&notices).map_err(|_| {
        let _ = notices.write_to(&mut io::stderr().lock());
        Error::fatal("git upload-pack: unable to generate pack")
    })?;
    let input = hook_revision_input(spec);
    let mut stdin = running.stdin.take();
    let mut stdout = running.stdout.take();
    let mut stderr = running.stderr.take();
    let feed = move || -> io::Result<()> {
        let Some(stdin) = stdin.as_mut() else { return Ok(()) };
        match stdin.write_all(&input) {
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
            result => result,
        }
    };
    let read_progress = move || -> io::Result<Vec<u8>> {
        let mut progress = Vec::new();
        if let Some(stderr) = stderr.as_mut() {
            stderr.read_to_end(&mut progress)?;
        }
        Ok(progress)
    };
    let (feed, progress, pack) = thread::scope(|scope| {
        let writer = thread::Builder::new().spawn_scoped(scope, feed);
        let progress = thread::Builder::new().spawn_scoped(scope, read_progress);
        let mut pack = Vec::new();
        let read = match stdout.as_mut() {
            Some(stdout) => stdout.read_to_end(&mut pack).map(|_| ()),
            None => Ok(()),
        };
        let feed = match writer {
            Ok(handle) => handle.join().unwrap_or_else(|_| Err(io::Error::other("the child writer thread failed"))),
            Err(_) => Err(io::Error::other("the child writer thread failed")),
        };
        let progress = match progress {
            Ok(handle) => handle.join().unwrap_or_else(|_| Err(io::Error::other("the child reader thread failed"))),
            Err(_) => Err(io::Error::other("the child reader thread failed")),
        };
        (feed, progress, read.map(|()| pack))
    });
    let status = running.finish();
    let progress = progress.map_err(|error| Error::fatal(format!("read error: {}", crate::error::errno_text(&error))))?;
    if status != 0 || pack.is_err() || feed.is_err() {
        send_hook_progress(out, use_sideband, &progress)?;
        let _ = notices.write_to(&mut io::stderr().lock());
        let _ = io::stderr().lock().write_all(b"error: git upload-pack: git-pack-objects died with error.\n");
        let abort = b"aborting due to possible repository corruption on the remote side.";
        if use_sideband != 0 {
            super::sideband(out, 3, abort, use_sideband)?;
            super::flush_output(out)?;
        } else {
            let _ = io::stderr().lock().write_all(abort);
        }
        return Err(Error::fatal("git upload-pack: aborting due to possible repository corruption on the remote side."));
    }
    let pack = pack.map_err(|error| Error::fatal(format!("read error: {}", crate::error::errno_text(&error))))?;
    feed.map_err(|error| Error::fatal(format!("write error: {}", crate::error::errno_text(&error))))?;
    send_hook_progress(out, use_sideband, &progress)?;
    if use_sideband != 0 {
        let start = if spec.uri_protocols.is_empty() {
            0
        } else {
            pack.windows(4).position(|window| window == b"PACK").unwrap_or(pack.len())
        };
        if !spec.uri_protocols.is_empty() {
            let prefix = &pack[..start];
            let lines: Vec<&[u8]> = prefix.split(|&byte| byte == b'\n').filter(|line| !line.is_empty()).collect();
            if !lines.is_empty() {
                super::sideband(out, 1, b"packfile-uris\n", use_sideband)?;
                for line in lines {
                    let mut with_newline = line.to_vec();
                    with_newline.push(b'\n');
                    super::sideband(out, 1, &with_newline, use_sideband)?;
                }
                super::delim(out)?;
            }
            super::sideband(out, 1, b"packfile\n", use_sideband)?;
        }
        super::sideband(out, 1, &pack[start..], use_sideband)?;
        super::flush(out)?;
    } else {
        out.write_all(&pack).map_err(|error| {
            if error.kind() == io::ErrorKind::BrokenPipe {
                Error::ClosedOutput
            } else {
                Error::fatal(format!("write failure: {}", crate::error::errno_text(&error)))
            }
        })?;
    }
    Ok(())
}

fn create_hook_pack(service: &Service, data: &UploadData, out: &mut dyn std::io::Write) -> Result<()> {
    let Some(hook) = service.policy.pack_objects_hook.as_deref() else {
        return Err(Error::fatal("uploadpack.packObjectsHook is not configured"));
    };
    let filter_spec = data.filter.as_ref().map(expanded_filter_spec);
    let spec = HookSpec {
        environment: &service.environment,
        git_dir: &service.repository.git_dir,
        hook,
        shallow: data.shallow_nr > 0,
        shallow_boundary: &data.registered_shallows,
        thin: data.use_thin_pack,
        ofs_delta: data.use_ofs_delta,
        include_tag: data.use_include_tag,
        no_progress: data.no_progress,
        filter_spec: filter_spec.as_deref(),
        uri_protocols: &data.uri_protocols,
        wants: &data.want_obj,
        haves: &data.have_obj,
        extra_edges: &data.extra_edge,
    };
    create_hook_pack_spec(&spec, data.use_sideband, out)
}

pub(crate) fn create_pack_file(service: &Service, data: &UploadData, out: &mut dyn std::io::Write) -> Result<()> {
    if service.policy.pack_objects_hook.is_some() {
        return create_hook_pack(service, data, out);
    }
    let use_sideband = data.use_sideband;
    let built = match build_pack(service, data) {
        Ok(pack) => pack,
        Err(error @ (Error::Fatal(_) | Error::Failed { .. })) => {
            return report_pack_failure(out, use_sideband, &error);
        }
        Err(error) => return Err(error),
    };
    if use_sideband != 0 {
        if !data.uri_protocols.is_empty() {
            if !built.exclusion_lines.is_empty() {
                super::sideband(out, 1, b"packfile-uris\n", use_sideband)?;
                for line in &built.exclusion_lines {
                    let mut with_newline = line.clone();
                    with_newline.push(b'\n');
                    super::sideband(out, 1, &with_newline, use_sideband)?;
                }
                super::delim(out)?;
            }
            super::sideband(out, 1, b"packfile\n", use_sideband)?;
        }
        super::sideband(out, 1, &built.pack, use_sideband)?;
        super::flush(out)?;
    } else {
        out.write_all(&built.pack).map_err(|error| {
            if error.kind() == std::io::ErrorKind::BrokenPipe {
                Error::ClosedOutput
            } else {
                Error::fatal(format!("write failure: {}", crate::error::errno_text(&error)))
            }
        })?;
    }
    Ok(())
}
