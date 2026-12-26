//! Choosing and writing the pack stream of an upload-pack request. Ported from the pack
//! generation path of upstream `upload-pack.c` and `builtin/pack-objects.c`.

use std::collections::{BTreeSet, HashSet};
use std::ffi::{OsStr, OsString};
use std::io::{self, Read as _, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::PathBuf;
use std::thread;

use crate::environment::Environment;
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

fn build_pack(service: &Service, data: &UploadData) -> Result<Vec<u8>> {
    let entries = select_objects(service, data)?;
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
    Ok(pack)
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

fn hook_arguments(hook: &[u8], data: &UploadData) -> Vec<OsString> {
    let mut arguments = vec![OsString::from_vec(hook.to_vec()), OsString::from("git")];
    if data.shallow_nr > 0 && !data.registered_shallows.is_empty() {
        arguments.push(OsString::from("--shallow-file"));
        arguments.push(OsString::new());
    }
    for argument in ["pack-objects", "--revs", "--stdout"] {
        arguments.push(OsString::from(argument));
    }
    if data.use_thin_pack {
        arguments.push(OsString::from("--thin"));
    }
    if data.shallow_nr > 0 {
        arguments.push(OsString::from("--shallow"));
    }
    if data.use_ofs_delta {
        arguments.push(OsString::from("--delta-base-offset"));
    }
    if data.use_include_tag {
        arguments.push(OsString::from("--include-tag"));
    }
    arguments.push(OsString::from(if data.no_progress { "--quiet" } else { "--progress" }));
    if let Some(filter) = &data.filter {
        let mut argument = b"--filter=".to_vec();
        argument.extend_from_slice(&expanded_filter_spec(filter));
        arguments.push(OsString::from_vec(argument));
    }
    arguments
}

fn hook_revision_input(data: &UploadData) -> Vec<u8> {
    let mut input = Vec::new();
    if data.shallow_nr > 0 {
        for oid in &data.registered_shallows {
            input.extend_from_slice(format!("--shallow {oid}\n").as_bytes());
        }
    }
    for oid in &data.want_obj {
        input.extend_from_slice(format!("{oid}\n").as_bytes());
    }
    input.extend_from_slice(b"--not\n");
    for oid in &data.have_obj {
        input.extend_from_slice(format!("{oid}\n").as_bytes());
    }
    for oid in &data.extra_edge {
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

fn create_hook_pack(service: &Service, data: &UploadData, out: &mut dyn std::io::Write) -> Result<()> {
    let use_sideband = data.use_sideband;
    let Some(hook) = service.policy.pack_objects_hook.as_deref() else {
        return Err(Error::fatal("uploadpack.packObjectsHook is not configured"));
    };
    let arguments = hook_arguments(hook, data);
    let mut process = ChildProcess::new(&service.environment, arguments);
    process.shell = true;
    process.directory = Some(&service.repository.git_dir);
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
    let input = hook_revision_input(data);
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
        super::sideband(out, 1, &pack, use_sideband)?;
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

pub(crate) fn create_pack_file(service: &Service, data: &UploadData, out: &mut dyn std::io::Write) -> Result<()> {
    if service.policy.pack_objects_hook.is_some() {
        return create_hook_pack(service, data, out);
    }
    let use_sideband = data.use_sideband;
    let pack = match build_pack(service, data) {
        Ok(pack) => pack,
        Err(error @ (Error::Fatal(_) | Error::Failed { .. })) => {
            return report_pack_failure(out, use_sideband, &error);
        }
        Err(error) => return Err(error),
    };
    if use_sideband != 0 {
        super::sideband(out, 1, &pack, use_sideband)?;
        super::flush(out)?;
    } else {
        out.write_all(&pack).map_err(|error| {
            if error.kind() == std::io::ErrorKind::BrokenPipe {
                Error::ClosedOutput
            } else {
                Error::fatal(format!("write failure: {}", crate::error::errno_text(&error)))
            }
        })?;
    }
    Ok(())
}
