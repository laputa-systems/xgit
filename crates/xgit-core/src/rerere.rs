//! Reuse recorded resolution of conflicted merges, ported from upstream `rerere.c`.

mod cache;
mod conflict;
mod low_level;
mod report;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use crate::attributes::{Attributes, Sources, Value};
use crate::environment::Environment;
use crate::index::{AddOptions, Index, Settings, Stage, Storage, Worktree, WritePolicy};
use crate::lockfile::{Lock, LockOptions};
use crate::odb::Odb;
use crate::oid::Oid;
use crate::pathspec::Pathspec;
use crate::repository::Repository;
use crate::rerere::cache::{Cache, RerereId, RR_HAS_POSTIMAGE, RR_HAS_PREIMAGE};
use crate::rerere::conflict::{normalize, read_mmfile};
use crate::rerere::low_level::LL_MERGE_CONFLICT;
use crate::tree::Mode;
use crate::xdiff::{self, EmitOptions, LineKind};
use crate::{Error, Result};

/// What a rerere operation may change besides the cache. Upstream `RERERE_*` flags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Flags {
    /// `None` reads `rerere.autoupdate`; `Some` is `--rerere-autoupdate` or its negation.
    pub autoupdate: Option<bool>,
    pub readonly: bool,
    pub nowait: bool,
}

fn file_path(repository: &Repository, path: &[u8]) -> PathBuf {
    match &repository.work_tree {
        Some(root) => root.join(OsStr::from_bytes(path)),
        None => PathBuf::from(OsStr::from_bytes(path)),
    }
}

fn write_out(out: &mut dyn Write, bytes: &[u8]) -> Result<()> {
    out.write_all(bytes).map_err(|error| {
        if error.kind() == std::io::ErrorKind::BrokenPipe {
            Error::ClosedOutput
        } else {
            Error::fatal(format!("write failure on standard output: {}", crate::error::errno_text(&error)))
        }
    })
}

fn write_line(out: &mut dyn Write, path: &[u8]) -> Result<()> {
    write_out(out, path)?;
    write_out(out, b"\n")
}

struct Workspace<'a> {
    repository: &'a Repository,
    environment: &'a Environment,
    odb: &'a Odb,
    attributes: Attributes,
}

impl<'a> Workspace<'a> {
    fn new(repository: &'a Repository, environment: &'a Environment, odb: &'a Odb) -> Result<Self> {
        let attributes = Attributes::load(
            environment,
            &repository.config,
            repository.work_tree.as_deref(),
            Some(repository.common_dir.as_path()),
        )?;
        Ok(Self { repository, environment, odb, attributes })
    }

    fn marker_size(&self, index: &Index, path: &[u8], err: &mut dyn Write) -> Result<usize> {
        let sources = Sources { repository: Some(self.repository), odb: Some(self.odb), index: Some(index) };
        let values = self.attributes.get(sources, path)?;
        let value = match values.get(b"conflict-marker-size".as_slice()) {
            Some(Value::Value(value)) => Some(value.as_slice()),
            _ => None,
        };
        Ok(conflict::parse_marker_size(value, err))
    }

    fn handle_file(
        &self,
        index: &Index,
        path: &[u8],
        want_hash: bool,
        output: Option<&Path>,
        err: &mut dyn Write,
    ) -> Result<(i32, Option<Oid>)> {
        let marker_size = self.marker_size(index, path, err)?;
        let full = file_path(self.repository, path);
        let mut file = match fs::File::open(&full) {
            Ok(file) => file,
            Err(error) => {
                report::error_errno(err, &[b"could not open '", path, b"'"], &error);
                return Ok((-1, None));
            }
        };
        let mut data = Vec::new();
        if let Err(error) = std::io::Read::read_to_end(&mut file, &mut data) {
            report::error_errno(err, &[b"could not read '", path, b"'"], &error);
            return Ok((-1, None));
        }
        let lock = match output {
            Some(output) => match Lock::try_acquire(output, LockOptions::default()) {
                Ok(lock) => Some(lock),
                Err(error) => {
                    let display = output.as_os_str().as_bytes();
                    report::error_errno(err, &[b"could not write '", display, b"'"], &error);
                    return Ok((-1, None));
                }
            },
            None => None,
        };
        let hash_kind = if want_hash { Some(self.odb.hash()) } else { None };
        let (status, oid, normalized) = normalize(&data, marker_size, hash_kind)?;
        if status < 0 {
            report::error(err, &[b"could not parse conflict hunks in '", path, b"'"]);
            return Ok((-1, None));
        }
        if let Some(mut lock) = lock {
            let written = lock.write_all(&normalized).and_then(|()| lock.commit());
            if let Err(error) = written {
                report::error_errno(err, &[b"there were errors while writing '", path, b"'"], &error);
                return Ok((-1, None));
            }
        }
        Ok((status, oid))
    }

    fn handle_cache(
        &self,
        index: &Index,
        path: &[u8],
        output: Option<&Path>,
        err: &mut dyn Write,
    ) -> Result<(i32, Option<Oid>)> {
        if index.find(path, Stage::Merged)?.is_some() {
            return Ok((-1, None));
        }
        let marker_size = self.marker_size(index, path, err)?;
        let mut mm: [Option<Vec<u8>>; 3] = [None, None, None];
        for entry in index.stages(path)? {
            let slot = match entry.stage {
                Stage::Base => 0,
                Stage::Ours => 1,
                Stage::Theirs => 2,
                Stage::Merged => continue,
            };
            if mm[slot].is_none() {
                let object = match self.odb.read(&entry.oid) {
                    Ok(Some(object)) => object,
                    _ => {
                        let hex = entry.oid.to_string();
                        let parts = [b"unable to read ".as_slice(), hex.as_bytes()];
                        return Err(Error::Fatal(parts.concat()));
                    }
                };
                mm[slot] = Some(object.data);
            }
        }
        let ancestor: &[u8] = mm[0].as_deref().unwrap_or(b"");
        let ours: &[u8] = mm[1].as_deref().unwrap_or(b"");
        let theirs: &[u8] = mm[2].as_deref().unwrap_or(b"");
        let (_ret, result) = low_level::merge(
            self.repository,
            self.environment,
            self.odb,
            &self.attributes,
            index,
            path,
            ancestor,
            None,
            ours,
            b"ours",
            theirs,
            b"theirs",
            err,
        )?;
        let (status, oid, normalized) = normalize(&result, marker_size, Some(self.odb.hash()))?;
        if let Some(output) = output
            && let Ok(mut lock) = Lock::try_acquire(output, LockOptions::default())
        {
            let _ = lock.write_all(&normalized).and_then(|()| lock.commit());
        }
        Ok((status, oid))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConflictType {
    Resolved,
    Punted,
    ThreeStaged,
}

fn check_one_conflict(entries: &[crate::index::Entry], start: usize) -> (usize, ConflictType) {
    let entry = &entries[start];
    if entry.stage == Stage::Merged {
        return (start + 1, ConflictType::Resolved);
    }
    let mut at = start;
    while at < entries.len() && entries[at].stage == Stage::Base {
        at += 1;
    }
    let mut kind = ConflictType::Punted;
    if at + 1 < entries.len() {
        let second = &entries[at];
        let third = &entries[at + 1];
        let regular = |mode: Mode| matches!(mode, Mode::FILE | Mode::EXECUTABLE);
        if second.stage == Stage::Ours
            && third.stage == Stage::Theirs
            && entry.path == third.path
            && regular(second.mode)
            && regular(third.mode)
        {
            kind = ConflictType::ThreeStaged;
        }
    }
    while at < entries.len() && entries[at].path == entry.path {
        at += 1;
    }
    (at, kind)
}

fn find_conflict(index: &Index) -> BTreeSet<Vec<u8>> {
    let entries = index.entries();
    let mut conflicts = BTreeSet::new();
    let mut at = 0usize;
    while at < entries.len() {
        let path = entries[at].path.clone();
        let (next, kind) = check_one_conflict(entries, at);
        if kind == ConflictType::ThreeStaged {
            conflicts.insert(path);
        }
        at = next;
    }
    conflicts
}

pub fn remaining(
    repository: &Repository,
    environment: &Environment,
    index: &Index,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    let _ = environment;
    let Some(mut cache) = Cache::setup(repository, None, true, false)? else { return Ok(()) };
    let rr = cache.read_rr(err)?;
    let mut entries: BTreeMap<Vec<u8>, bool> = rr.keys().map(|path| (path.clone(), false)).collect();
    let all = index.entries();
    let mut at = 0usize;
    while at < all.len() {
        let path = all[at].path.clone();
        let (next, kind) = check_one_conflict(all, at);
        match kind {
            ConflictType::Punted => {
                entries.entry(path).or_insert(false);
            }
            ConflictType::Resolved => {
                if let Some(resolved) = entries.get_mut(&path) {
                    *resolved = true;
                }
            }
            ConflictType::ThreeStaged => {}
        }
        at = next;
    }
    for (path, resolved) in &entries {
        if !*resolved {
            write_line(out, path)?;
        }
    }
    Ok(())
}

pub fn status(
    repository: &Repository,
    flags: Flags,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    let Some(mut cache) = Cache::setup(repository, flags.autoupdate, true, false)? else { return Ok(()) };
    let rr = cache.read_rr(err)?;
    for path in rr.keys() {
        write_line(out, path)?;
    }
    Ok(())
}

fn write_hunk(out: &mut dyn Write, hunk: &xdiff::Hunk) -> Result<()> {
    let mut header = b"@@ -".to_vec();
    header.extend_from_slice(hunk.old_start.to_string().as_bytes());
    if hunk.old_count != 1 {
        header.extend_from_slice(format!(",{}", hunk.old_count).as_bytes());
    }
    header.extend_from_slice(b" +");
    header.extend_from_slice(hunk.new_start.to_string().as_bytes());
    if hunk.new_count != 1 {
        header.extend_from_slice(format!(",{}", hunk.new_count).as_bytes());
    }
    header.extend_from_slice(b" @@\n");
    write_out(out, &header)?;
    for line in &hunk.lines {
        let prefix: &[u8] = match line.kind {
            LineKind::Context => b" ",
            LineKind::Delete => b"-",
            LineKind::Insert => b"+",
        };
        write_out(out, prefix)?;
        write_out(out, &line.text)?;
        if line.text.last() != Some(&b'\n') {
            write_out(out, b"\n\\ No newline at end of file\n")?;
        }
    }
    Ok(())
}

pub fn diff(
    repository: &Repository,
    flags: Flags,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    let Some(mut cache) = Cache::setup(repository, flags.autoupdate, true, false)? else { return Ok(()) };
    let rr = cache.read_rr(err)?;
    for (path, id) in &rr {
        let preimage = cache.path(id, Some(b"preimage"));
        let worktree = file_path(repository, path);
        let unable = || {
            let directory = cache.path(id, None);
            let parts = [b"unable to generate diff for '".as_slice(), directory.as_os_str().as_bytes(), b"'"];
            Error::Fatal(parts.concat())
        };
        let minus = match read_mmfile(&preimage, preimage.as_os_str().as_bytes(), err) {
            Some(data) => data,
            None => return Err(unable()),
        };
        let plus = match read_mmfile(&worktree, path, err) {
            Some(data) => data,
            None => return Err(unable()),
        };
        let emit = EmitOptions {
            ctxlen: 3,
            interhunkctxlen: 0,
            funcnames: false,
            funccontext: false,
            find_func: None,
        };
        let hunks = xdiff::diff(&minus, &plus, 0, &emit);
        write_out(out, b"--- a/")?;
        write_out(out, path)?;
        write_out(out, b"\n+++ b/")?;
        write_out(out, path)?;
        write_out(out, b"\n")?;
        for hunk in &hunks {
            write_hunk(out, hunk)?;
        }
    }
    Ok(())
}

fn err_message(err: &mut dyn Write, parts: &[&[u8]]) {
    let _ = err.write_all(&parts.concat());
}

fn concat(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

fn set_status(cache: &mut Cache, id: &RerereId, bit: u8) {
    if id.variant >= 0
        && let Some(dir) = cache.dirs.dirs.get_mut(&id.hex)
        && let Some(slot) = dir.status.get_mut(id.variant as usize)
    {
        *slot |= bit;
    }
}

fn clear_status(cache: &mut Cache, id: &RerereId, bit: u8) {
    if id.variant >= 0
        && let Some(dir) = cache.dirs.dirs.get_mut(&id.hex)
        && let Some(slot) = dir.status.get_mut(id.variant as usize)
    {
        *slot &= !bit;
    }
}

fn touch_file(path: &Path) -> std::io::Result<()> {
    const NOW: rustix::fs::Timespec = rustix::fs::Timespec { tv_sec: 0, tv_nsec: rustix::fs::UTIME_NOW };
    let times = rustix::fs::Timestamps { last_access: NOW, last_modification: NOW };
    rustix::fs::utimensat(rustix::fs::CWD, path, &times, rustix::fs::AtFlags::empty())
        .map_err(std::io::Error::from)
}

fn copy_new(dst: &Path, src: &Path) -> std::io::Result<()> {
    match fs::symlink_metadata(dst) {
        Ok(_) => return Err(std::io::Error::from_raw_os_error(libc::EEXIST)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let data = fs::read(src)?;
    let mut lock = Lock::try_acquire(dst, LockOptions::default())?;
    lock.write_all(&data)?;
    lock.commit()?;
    Ok(())
}

fn try_merge(
    ws: &Workspace<'_>,
    cache: &Cache,
    index: &Index,
    id: &RerereId,
    path: &[u8],
    cur: &[u8],
    err: &mut dyn Write,
) -> Result<(i32, Vec<u8>)> {
    let preimage = cache.path(id, Some(b"preimage"));
    let postimage = cache.path(id, Some(b"postimage"));
    let base = read_mmfile(&preimage, preimage.as_os_str().as_bytes(), err);
    let other = if base.is_some() {
        read_mmfile(&postimage, postimage.as_os_str().as_bytes(), err)
    } else {
        None
    };
    let (Some(base), Some(other)) = (base, other) else {
        return Ok((LL_MERGE_CONFLICT, Vec::new()));
    };
    low_level::merge(
        ws.repository,
        ws.environment,
        ws.odb,
        &ws.attributes,
        index,
        path,
        &base,
        None,
        cur,
        b"",
        &other,
        b"",
        err,
    )
}

fn merge_one(
    ws: &Workspace<'_>,
    cache: &Cache,
    index: &Index,
    id: &RerereId,
    path: &[u8],
    err: &mut dyn Write,
) -> Result<i32> {
    let thisimage = cache.path(id, Some(b"thisimage"));
    let display = thisimage.as_os_str().as_bytes().to_vec();
    let (status, _) = ws.handle_file(index, path, false, Some(&thisimage), err)?;
    if status < 0 {
        return Ok(1);
    }
    let Some(cur) = read_mmfile(&thisimage, &display, err) else { return Ok(1) };
    let (ret, result) = try_merge(ws, cache, index, id, path, &cur, err)?;
    if ret != 0 {
        return Ok(ret);
    }
    let postimage = cache.path(id, Some(b"postimage"));
    if let Err(error) = touch_file(&postimage) {
        let display = postimage.as_os_str().as_bytes().to_vec();
        report::warning_errno(err, &[b"failed utime() on '", &display, b"'"], &error);
    }
    let full = file_path(ws.repository, path);
    let mut file = match fs::File::create(&full) {
        Ok(file) => file,
        Err(error) => {
            report::error_errno(err, &[b"could not open '", path, b"'"], &error);
            return Ok(1);
        }
    };
    if let Err(error) = file.write_all(&result) {
        report::error_errno(err, &[b"could not write '", path, b"'"], &error);
    }
    if let Err(error) = file.flush() {
        report::error_errno(err, &[b"writing '", path, b"' failed"], &error);
        return Ok(1);
    }
    Ok(0)
}

enum PathOutcome {
    Cleared,
    Keep(RerereId),
}

fn do_rerere_one_path(
    ws: &Workspace<'_>,
    cache: &mut Cache,
    index: &Index,
    path: &[u8],
    original: &RerereId,
    update: &mut BTreeSet<Vec<u8>>,
    err: &mut dyn Write,
) -> Result<PathOutcome> {
    let mut id = original.clone();
    let variant = id.variant;
    if variant >= 0 {
        let (ret, _) = ws.handle_file(index, path, false, None, err)?;
        if ret < 0 {
            return Ok(PathOutcome::Keep(id));
        }
        if ret == 0 {
            let had_postimage = cache
                .dirs
                .dirs
                .get(&id.hex)
                .and_then(|dir| dir.status.get(variant as usize))
                .is_some_and(|&bits| bits & RR_HAS_POSTIMAGE != 0);
            let postimage = cache.path(&id, Some(b"postimage"));
            let source = file_path(ws.repository, path);
            match copy_new(&postimage, &source) {
                Ok(()) => {
                    set_status(cache, &id, RR_HAS_POSTIMAGE);
                    err_message(err, &[b"Recorded resolution for '", path, b"'.\n"]);
                    return Ok(PathOutcome::Cleared);
                }
                Err(error) => {
                    if !had_postimage {
                        let display = postimage.as_os_str().as_bytes().to_vec();
                        report::unlink_or_warn(&postimage, &display, err);
                    }
                    report::error_errno(err, &[b"could not copy resolution for '", path, b"'"], &error);
                    return Ok(PathOutcome::Keep(id));
                }
            }
        }
    }
    let both = RR_HAS_POSTIMAGE | RR_HAS_PREIMAGE;
    let status_nr = cache.dirs.dirs.get(&id.hex).map_or(0, |dir| dir.status.len());
    let complete: Vec<i32> = (0..status_nr)
        .filter(|&variant| {
            cache
                .dirs
                .dirs
                .get(&id.hex)
                .and_then(|dir| dir.status.get(variant))
                .is_some_and(|&bits| bits & both == both)
        })
        .map(|variant| variant as i32)
        .collect();
    for variant in complete {
        let mut vid = id.clone();
        vid.variant = variant;
        if merge_one(ws, cache, index, &vid, path, err)? != 0 {
            continue;
        }
        if id.variant >= 0 && id.variant != variant {
            cache.remove_variant(&id, err);
        }
        if cache.autoupdate {
            update.insert(path.to_vec());
        } else {
            err_message(err, &[b"Resolved '", path, b"' using previous resolution.\n"]);
        }
        return Ok(PathOutcome::Cleared);
    }
    cache.assign_variant(&mut id);
    let variant = id.variant;
    let preimage = cache.path(&id, Some(b"preimage"));
    let (ret, _) = ws.handle_file(index, path, false, Some(&preimage), err)?;
    if ret < 0 {
        return Ok(PathOutcome::Keep(id));
    }
    let stray_bit = cache
        .dirs
        .dirs
        .get(&id.hex)
        .and_then(|dir| dir.status.get(variant as usize))
        .copied()
        .unwrap_or(0);
    if stray_bit & RR_HAS_POSTIMAGE != 0 {
        let postimage = cache.path(&id, Some(b"postimage"));
        if let Err(error) = fs::remove_file(&postimage) {
            let reason = crate::error::errno_text(&error);
            let display = postimage.as_os_str().as_bytes().to_vec();
            return Err(Error::Fatal(concat(&[
                b"cannot unlink stray '".as_slice(),
                &display,
                b"': ",
                reason.as_bytes(),
            ])));
        }
        clear_status(cache, &id, RR_HAS_POSTIMAGE);
    }
    set_status(cache, &id, RR_HAS_PREIMAGE);
    err_message(err, &[b"Recorded preimage for '", path, b"'\n"]);
    Ok(PathOutcome::Keep(id))
}

fn update_paths(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &mut Index,
    directory: &Path,
    update: &BTreeSet<Vec<u8>>,
    err: &mut dyn Write,
) -> Result<()> {
    let index_path = Index::path(repository, environment, directory);
    let prefix = repository.prefix(directory).unwrap_or_default();
    let policy = WritePolicy::load(repository, environment, prefix.as_os_str(), odb.notices())?;
    let lock = Lock::acquire(&index_path, policy.lock_options())?;
    let worktree = Worktree::open(repository, environment, odb)?;
    policy.prepare(index)?;
    worktree.begin_transaction()?;
    let staged: Result<()> = (|| {
        for path in update {
            let meta = worktree.lstat(path).map_err(|error| {
                let reason = crate::error::errno_text(&error);
                Error::Fatal(concat(&[b"unable to stat '", path, b"': ", reason.as_bytes()]))
            })?;
            let old = index.stages(path)?.first().cloned();
            let oid = worktree.hash_file(index, path, &meta, Storage::Write)?;
            let mode = worktree.mode(old.as_ref(), &meta);
            let entry = worktree.entry(path, mode, oid, &meta);
            match index.add(entry, AddOptions::default(), worktree.settings()) {
                Ok(true) => {}
                Ok(false) => {
                    report::error(err, &[b"unable to add '", path, b"' to index"]);
                    return Err(Error::Status(128));
                }
                Err(error) => return Err(error),
            }
            err_message(err, &[b"Staged '", path, b"' using previous resolution.\n"]);
        }
        Ok(())
    })();
    if let Err(error) = staged {
        worktree.abort_transaction();
        return Err(error);
    }
    worktree.commit_transaction()?;
    if index.is_changed() {
        index.write(lock, &policy, &worktree, odb.notices(), || {
            Error::fatal("unable to write new index file")
        })?;
    } else {
        drop(lock);
    }
    Ok(())
}

pub fn repo_rerere(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &mut Index,
    directory: &Path,
    flags: Flags,
    err: &mut dyn Write,
) -> Result<()> {
    let Some(mut cache) = Cache::setup(repository, flags.autoupdate, flags.readonly, flags.nowait)? else {
        return Ok(());
    };
    let mut rr: BTreeMap<Vec<u8>, Option<RerereId>> = cache
        .read_rr(err)?
        .into_iter()
        .map(|(path, id)| (path, Some(id)))
        .collect();
    let ws = Workspace::new(repository, environment, odb)?;
    let conflicts = find_conflict(index);
    for path in &conflicts {
        let (ret, hash) = ws.handle_file(index, path, true, None, err)?;
        if ret != 0 && rr.contains_key(path) {
            if let Some(Some(old)) = rr.get(path) {
                let old = old.clone();
                cache.remove_variant(&old, err);
            }
            rr.remove(path);
        }
        if ret < 1 {
            continue;
        }
        let Some(oid) = hash else { continue };
        let id = cache.new_id(&oid);
        rr.insert(path.clone(), Some(id.clone()));
        let dir = cache.path(&id, None);
        let _ = fs::create_dir_all(&dir);
    }
    let keys: Vec<Vec<u8>> = rr.keys().cloned().collect();
    let mut update = BTreeSet::new();
    for path in keys {
        let Some(Some(id)) = rr.get(&path).cloned() else { continue };
        match do_rerere_one_path(&ws, &mut cache, index, &path, &id, &mut update, err)? {
            PathOutcome::Cleared => {
                rr.insert(path, None);
            }
            PathOutcome::Keep(updated) => {
                rr.insert(path, Some(updated));
            }
        }
    }
    if !update.is_empty() {
        update_paths(repository, environment, odb, index, directory, &update, err)?;
    }
    cache.write_rr(&rr)
}

fn rerere_forget_one_path(
    ws: &Workspace<'_>,
    cache: &mut Cache,
    index: &Index,
    path: &[u8],
    rr: &mut BTreeMap<Vec<u8>, Option<RerereId>>,
    err: &mut dyn Write,
) -> Result<()> {
    let (status, hash) = ws.handle_cache(index, path, None, err)?;
    if status < 1 {
        report::error(err, &[b"could not parse conflict hunks in '", path, b"'"]);
        return Ok(());
    }
    let Some(hash) = hash else {
        report::error(err, &[b"could not parse conflict hunks in '", path, b"'"]);
        return Ok(());
    };
    let mut id = cache.new_id(&hash);
    let status_nr = cache.dirs.dirs.get(&id.hex).map_or(0, |dir| dir.status.len()) as i32;
    let mut variant = 0i32;
    while variant < status_nr {
        id.variant = variant;
        if !cache.has_resolution(&id) {
            variant += 1;
            continue;
        }
        let thisimage = cache.path(&id, Some(b"thisimage"));
        let _ = ws.handle_cache(index, path, Some(&thisimage), err)?;
        let display = thisimage.as_os_str().as_bytes().to_vec();
        let Some(cur) = read_mmfile(&thisimage, &display, err) else {
            report::error(err, &[b"failed to update conflicted state in '", path, b"'"]);
            return Ok(());
        };
        let (ret, _result) = try_merge(ws, cache, index, &id, path, &cur, err)?;
        if ret == 0 {
            break;
        }
        variant += 1;
    }
    if status_nr <= variant {
        report::error(err, &[b"no remembered resolution for '", path, b"'"]);
        return Ok(());
    }
    id.variant = variant;
    let filename = cache.path(&id, Some(b"postimage"));
    if let Err(error) = fs::remove_file(&filename) {
        if error.kind() == std::io::ErrorKind::NotFound {
            report::error(err, &[b"no remembered resolution for '", path, b"'"]);
        } else {
            let display = filename.as_os_str().as_bytes().to_vec();
            report::error_errno(err, &[b"cannot unlink '", &display, b"'"], &error);
        }
        return Ok(());
    }
    let preimage = cache.path(&id, Some(b"preimage"));
    let _ = ws.handle_cache(index, path, Some(&preimage), err)?;
    err_message(err, &[b"Updated preimage for '", path, b"'\n"]);
    rr.insert(path.to_vec(), Some(id));
    err_message(err, &[b"Forgot resolution for '", path, b"'\n"]);
    Ok(())
}

pub fn rerere_forget(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &mut Index,
    pathspec: &Pathspec,
    err: &mut dyn Write,
) -> Result<()> {
    let Some(mut cache) = Cache::setup(repository, Some(false), false, false)? else { return Ok(()) };
    let mut rr: BTreeMap<Vec<u8>, Option<RerereId>> = cache
        .read_rr(err)?
        .into_iter()
        .map(|(path, id)| (path, Some(id)))
        .collect();
    let settings = Settings::from_config(&repository.config)?;
    let notices = crate::odb::Notices::default();
    let matched: Vec<Vec<u8>> = match index.resolved_conflicts() {
        Some(records) => records
            .filter(|(path, _)| pathspec.match_pathspec(path, 0, None, false).is_matched())
            .map(|(path, _)| path.to_vec())
            .collect(),
        None => Vec::new(),
    };
    for path in matched {
        index.unmerge(&path, &settings, &notices)?;
    }
    let _ = notices.write_to(err);
    let ws = Workspace::new(repository, environment, odb)?;
    for path in find_conflict(index) {
        if !pathspec.match_pathspec(&path, 0, None, false).is_matched() {
            continue;
        }
        rerere_forget_one_path(&ws, &mut cache, index, &path, &mut rr, err)?;
    }
    cache.write_rr(&rr)
}

pub fn rerere_clear(repository: &Repository, err: &mut dyn Write) -> Result<()> {
    let Some(mut cache) = Cache::setup(repository, None, false, false)? else { return Ok(()) };
    let rr = cache.read_rr(err)?;
    for id in rr.values() {
        if !cache.has_resolution(id) {
            cache.unlink_rr_item(id, err);
            let directory = cache.path(id, None);
            let _ = fs::remove_dir(&directory);
        }
    }
    let display = cache.merge_rr.as_os_str().as_bytes().to_vec();
    report::unlink_or_warn(&cache.merge_rr, &display, err);
    Ok(())
}

fn unix_now() -> u64 {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => duration.as_secs(),
        Err(_) => 0,
    }
}

fn expiry_cutoff(repository: &Repository, key: &str, default_days: i64, now: u64) -> u64 {
    let default = now.wrapping_sub(default_days as u64 * 86_400);
    let Some(entry) = repository.config.get(key) else { return default };
    let Some(value) = entry.value.as_deref() else { return default };
    if let Some(days) = crate::config::parse_integer(value).filter(|&n| i32::try_from(n).is_ok()) {
        return now.wrapping_sub((days as u64).wrapping_mul(86_400));
    }
    match crate::date::parse_expiry_date(value, now as i64) {
        Some(when) => when,
        None => default,
    }
}

fn gc_cutoffs(repository: &Repository, now: u64) -> (u64, u64) {
    let resolved = expiry_cutoff(repository, "gc.rerereresolved", 60, now);
    let unresolved = expiry_cutoff(repository, "gc.rerereunresolved", 15, now);
    (resolved, unresolved)
}

fn file_mtime(path: &Path) -> u64 {
    match fs::metadata(path) {
        Ok(meta) => meta.mtime() as u64,
        Err(_) => 0,
    }
}

fn id_is_stale(dirs: &crate::rerere::cache::RerereDirs, id: &RerereId, cutoff_resolve: u64, cutoff_noresolve: u64) -> bool {
    let last_used = file_mtime(&dirs.path(id, Some(b"postimage")));
    let (then, cutoff) = if last_used != 0 {
        (last_used, cutoff_resolve)
    } else {
        let created = file_mtime(&dirs.path(id, Some(b"preimage")));
        if created == 0 {
            return false;
        }
        (created, cutoff_noresolve)
    };
    then < cutoff
}

pub fn rerere_gc(repository: &Repository, nowait: bool, err: &mut dyn Write) -> Result<()> {
    let Some(mut cache) = Cache::setup(repository, None, false, nowait)? else { return Ok(()) };
    let _ = cache.read_rr(err)?;
    let now = unix_now();
    let (cutoff_resolve, cutoff_noresolve) = gc_cutoffs(repository, now);
    let entries = match fs::read_dir(&cache.dirs.root) {
        Ok(entries) => entries,
        Err(error) => {
            let reason = crate::error::errno_text(&error);
            return Err(Error::Fatal(concat(&[b"unable to open rr-cache directory: ", reason.as_bytes()])));
        }
    };
    let mut names = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let bytes = name.as_bytes();
        if !cache.dirs.is_cache_dirname(bytes) {
            continue;
        }
        let hex = bytes.to_vec();
        let status_nr = cache.dirs.ensure(&hex).status.len();
        let mut now_empty = true;
        for variant in 0..status_nr {
            let id = RerereId { hex: hex.clone(), variant: variant as i32 };
            if id_is_stale(&cache.dirs, &id, cutoff_resolve, cutoff_noresolve) {
                cache.unlink_rr_item(&id, err);
            }
            let bits = cache
                .dirs
                .dirs
                .get(&hex)
                .and_then(|dir| dir.status.get(variant))
                .copied()
                .unwrap_or(0);
            if bits != 0 {
                now_empty = false;
            }
        }
        if now_empty {
            names.push(hex);
        }
    }
    for name in names {
        let directory = cache.dirs.root.join(OsStr::from_bytes(&name));
        let _ = fs::remove_dir(&directory);
    }
    Ok(())
}

pub fn rerere_gc_needed(repository: &Repository, limit: usize) -> bool {
    let root = repository.common_dir.join("rr-cache");
    let Ok(entries) = fs::read_dir(&root) else { return false };
    let mut dirs = crate::rerere::cache::RerereDirs::new(root, repository.format.hash);
    let now = unix_now();
    let (cutoff_resolve, cutoff_noresolve) = gc_cutoffs(repository, now);
    let mut count = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let bytes = name.as_bytes();
        if !bytes.starts_with(b"17") || !dirs.is_cache_dirname(bytes) {
            continue;
        }
        let hex = bytes.to_vec();
        let status_nr = dirs.ensure(&hex).status.len();
        for variant in 0..status_nr {
            let id = RerereId { hex: hex.clone(), variant: variant as i32 };
            if id_is_stale(&dirs, &id, cutoff_resolve, cutoff_noresolve) {
                count += 256;
                if count >= limit {
                    return true;
                }
            }
        }
    }
    false
}
