//! Choosing and writing the pack stream of an upload-pack request. Ported from the pack
//! generation path of upstream `upload-pack.c` and `builtin/pack-objects.c`.

use std::collections::{BTreeSet, HashSet};
use std::ffi::{OsStr, OsString};
use std::io::Write as _;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::PathBuf;

use crate::environment::Environment;
use crate::list_objects::{self, TraversalSink};
use crate::object::ObjectKind;
use crate::odb::ReadError;
use crate::oid::Oid;
use crate::revwalk::{RevCommit, Revision, UNINTERESTING};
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

pub(crate) fn create_pack_file(service: &Service, data: &UploadData, out: &mut dyn std::io::Write) -> Result<()> {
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
