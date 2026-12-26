//! Verified copy-on-write checkout for linked worktrees.
//!
//! Ported from git-build `src/git-2.56.0/worktree-cow.c`, `worktree-cow.h` and
//! `src/git-2.56.0/src/worktree_cow.rs`.
//!
//! MIT License
//!
//! Copyright (c) 2026 Leandro Ostera
//!
//! Permission is hereby granted, free of charge, to any person obtaining a copy
//! of this software and associated documentation files (the "Software"), to deal
//! in the Software without restriction, including without limitation the rights
//! to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
//! copies of the Software, and to permit persons to whom the Software is
//! furnished to do so, subject to the following conditions:
//!
//! The above copyright notice and this permission notice shall be included in all
//! copies or substantial portions of the Software.
//!
//! THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
//! IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
//! FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
//! AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
//! LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
//! OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
//! SOFTWARE.

mod clone;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use crate::attributes::Direction;
use crate::convert::{CheckoutMetadata, Converter};
use crate::environment::Environment;
use crate::index::{Entry, Index, Settings};
use crate::object::{self, ObjectKind};
use crate::odb::Odb;
use crate::oid::{HashKind, Oid};
use crate::pathspec::Pathspec;
use crate::refs::Refs;
use crate::repository::Repository;
use crate::trace2::{self, RepositoryId};
use crate::tree::{self, Mode, Visit};
use crate::{Error, Result};

/// What accepting one clone candidate did. Upstream `enum cow_checkout_result`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    NotCandidate,
    Verified,
    CloneRejected,
    VerificationRejected,
    FilterFallback,
}

#[derive(Default)]
struct Verification {
    metadata: Option<fs::Metadata>,
    oid: Option<Oid>,
    valid: bool,
}

#[derive(Default)]
struct CowFile {
    name: Option<Vec<u8>>,
    mode: u32,
    symlink: bool,
    cloned: bool,
    verification: Verification,
}

/// The clone candidates of one checkout, indexed like the entries being updated.
pub(crate) struct Prepared {
    files: Vec<CowFile>,
    converter: Converter,
}

fn trace_count(repository: &Repository, key: &str, value: usize) {
    if trace2::enabled() {
        trace2::data_integer(
            "worktree-cow",
            Some(RepositoryId::of(repository)),
            key,
            i64::try_from(value).unwrap_or(i64::MAX),
        );
    }
}

fn supported_filesystem(destination: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        let Ok(fs) = rustix::fs::statfs(destination) else { return false };
        let name: Vec<u8> = fs.f_fstypename.iter().take_while(|&&byte| byte != 0).map(|&byte| byte as u8).collect();
        name == b"apfs"
    }
    #[cfg(target_os = "linux")]
    {
        const XFS_SUPER_MAGIC: u64 = 0x5846_5342;
        let Ok(fs) = rustix::fs::statfs(destination) else { return false };
        fs.f_type as u64 == XFS_SUPER_MAGIC
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = destination;
        false
    }
}

fn graft_file_exists(repository: &Repository, environment: &Environment) -> bool {
    let path = match environment.get("GIT_GRAFT_FILE") {
        Some(value) if value.is_empty() => return false,
        Some(value) => {
            let path = Path::new(value);
            if path.is_absolute() { path.to_path_buf() } else { repository.setup.directory.join(path) }
        }
        None => repository.common_dir.join("info/grafts"),
    };
    fs::symlink_metadata(path).is_ok()
}

fn compatibility_fallback(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    refs: &Refs,
    updates: &[Entry],
) -> Result<bool> {
    if repository.config.flag("core.sparsecheckout")?.unwrap_or(false)
        || graft_file_exists(repository, environment)
        || !refs.list(b"refs/replace/")?.is_empty()
    {
        return Ok(true);
    }
    if odb.has_promisor_remote() {
        for entry in updates {
            if entry.mode == Mode::GITLINK {
                continue;
            }
            if !odb.exists(&entry.oid).map_err(Error::from)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn tree_of(odb: &Odb, oid: &Oid) -> Option<Oid> {
    match odb.read_peeled(oid, ObjectKind::Tree) {
        Ok(Some((tree, _))) => Some(tree),
        _ => None,
    }
}

fn clonable_mode(mode: Mode, symlinks: bool) -> bool {
    if mode.is_symlink() {
        cfg!(target_os = "macos") && symlinks
    } else {
        matches!(mode, Mode::FILE | Mode::EXECUTABLE)
    }
}

fn record_match(files: &mut [CowFile], pos: usize, entry: &Entry) -> usize {
    let file = &mut files[pos];
    file.name = Some(entry.path.clone());
    file.mode = if entry.mode.bits() & 0o100 != 0 { 0o777 } else { 0o666 };
    file.symlink = entry.mode.is_symlink();
    1
}

fn select_donor(
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    updates: &[Entry],
    destination: &Path,
    target: Option<Oid>,
) -> Result<Option<(PathBuf, Vec<CowFile>)>> {
    let Some(target) = target else { return Ok(None) };
    let Ok(destination_meta) = fs::metadata(destination) else { return Ok(None) };
    let symlinks = repository.config.flag("core.symlinks")?.unwrap_or(true);
    let mut positions: HashMap<&[u8], usize> = HashMap::with_capacity(updates.len());
    for (pos, entry) in updates.iter().enumerate() {
        positions.insert(entry.path.as_slice(), pos);
    }
    let worktrees = crate::worktree::get_worktrees(repository, refs)?;
    let mut best: Option<Vec<CowFile>> = None;
    let mut best_matches = 0usize;
    let mut inspected = 0usize;
    let mut donor_path = None;
    for wt in &worktrees {
        if inspected >= 5 {
            break;
        }
        if wt.is_bare || wt.is_current || wt.head_oid.is_null() {
            continue;
        }
        let source_path = Path::new(OsStr::from_bytes(&wt.path));
        let Ok(source_meta) = fs::metadata(source_path) else { continue };
        if source_meta.dev() != destination_meta.dev() || !source_meta.is_dir() {
            continue;
        }
        inspected += 1;
        let Some(tree_oid) = tree_of(odb, &wt.head_oid) else { continue };
        let exact = tree_oid == target;
        let mut files: Vec<CowFile> =
            std::iter::repeat_with(CowFile::default).take(updates.len()).collect();
        let mut matches = 0usize;
        if exact {
            for (pos, entry) in updates.iter().enumerate() {
                if clonable_mode(entry.mode, symlinks) {
                    matches += record_match(&mut files, pos, entry);
                }
            }
        } else {
            let mut visit = |entry: &tree::Entry<'_>, _base: &[u8], path: &[u8]| -> Result<Visit> {
                if entry.mode.is_directory() {
                    return Ok(Visit::Recurse);
                }
                if !clonable_mode(entry.mode, symlinks) {
                    return Ok(Visit::Skip);
                }
                if let Some(&pos) = positions.get(path) {
                    let candidate = &updates[pos];
                    if (entry.mode.bits() & 0o170000) == (candidate.mode.bits() & 0o170000)
                        && candidate.oid == entry.oid
                    {
                        matches += record_match(&mut files, pos, candidate);
                    }
                }
                Ok(Visit::Skip)
            };
            let pathspec = Pathspec::default();
            if tree::read_tree(odb, &tree_oid, &pathspec, i64::MAX, &mut visit).is_err() {
                continue;
            }
        }
        if matches <= best_matches {
            continue;
        }
        best = Some(files);
        best_matches = matches;
        donor_path = Some(source_path.to_path_buf());
        if exact {
            break;
        }
    }
    Ok(best.map(|files| (donor_path.unwrap_or_default(), files)))
}

fn hash_reader(reader: &mut impl io::Read, size: u64, hash: HashKind) -> Option<Oid> {
    let mut hasher = hash.hasher();
    hasher.update(format!("blob {size}\0").as_bytes());
    let mut buffer = [0_u8; 64 * 1024];
    let mut total = 0_u64;
    loop {
        let count = reader.read(&mut buffer).ok()?;
        if count == 0 {
            break;
        }
        total += u64::try_from(count).ok()?;
        hasher.update(&buffer[..count]);
    }
    (total == size).then(|| hasher.finish().ok()).flatten()
}

fn prehash_clones(odb: &Odb, destination: &Path, files: &mut [CowFile]) {
    for file in files {
        let Some(name) = file.name.clone() else { continue };
        if !file.cloned || file.symlink {
            continue;
        }
        let Ok(mut handle) = clone::open_for_hash(destination, &name) else { continue };
        let Ok(meta) = handle.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let oid = hash_reader(&mut handle, meta.size(), odb.hash());
        let record = &mut file.verification;
        record.metadata = Some(meta);
        record.oid = oid;
        record.valid = oid.is_some();
    }
}

/// Prepares clone candidates for a fresh checkout of `commit` into `destination`.
/// Upstream `worktree_cow_prepare`.
pub(crate) fn prepare(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    updates: &[Entry],
    destination: &Path,
    commit: Oid,
) -> Result<Option<Prepared>> {
    if !supported_filesystem(destination) {
        trace_count(repository, "unsupported_filesystem", 1);
        return Ok(None);
    }
    let refs = Refs::open(repository)?;
    if compatibility_fallback(repository, environment, odb, &refs, updates)? {
        trace_count(repository, "compatibility_fallback", 1);
        return Ok(None);
    }
    let target = tree_of(odb, &commit);
    let Some((donor, mut files)) = select_donor(repository, &refs, odb, updates, destination, target)? else {
        trace_count(repository, "no_usable_donor", 1);
        return Ok(None);
    };
    let mask = crate::system::umask();
    let directories = clone::clone_files(&donor, &mut files, mask, destination)
        .map_err(|_| Error::fatal("could not clean up unsuccessful worktree clones"))?;
    trace_count(repository, "directories", directories);
    prehash_clones(odb, destination, &mut files);
    let mut converter = Converter::load(environment, &repository.config, Some(repository), odb.notices())?;
    converter.set_direction(Direction::Checkout);
    Ok(Some(Prepared { files, converter }))
}

fn has_symlink_leading_path(root: &Path, name: &[u8]) -> bool {
    for (at, &byte) in name.iter().enumerate() {
        if byte == b'/' && at > 0 {
            match fs::symlink_metadata(root.join(OsStr::from_bytes(&name[..at]))) {
                Ok(meta) if meta.is_dir() => {}
                Ok(meta) => return meta.file_type().is_symlink(),
                Err(_) => return false,
            }
        }
    }
    false
}

fn sources<'a>(repository: &'a Repository, odb: &'a Odb, index: &'a Index) -> crate::attributes::Sources<'a> {
    crate::attributes::Sources { repository: Some(repository), odb: Some(odb), index: Some(index) }
}

fn verify_link(entry: &Entry, odb: &Odb, full: &Path) -> Option<fs::Metadata> {
    let meta = fs::symlink_metadata(full).ok()?;
    if !meta.file_type().is_symlink() || meta.nlink() != 1 {
        return None;
    }
    let target = fs::read_link(full).ok()?;
    let oid = object::hash_object(odb.hash(), ObjectKind::Blob, target.as_os_str().as_bytes()).ok()?;
    (oid == entry.oid).then_some(meta)
}

fn accept_prehashed(
    converter: &Converter,
    repository: &Repository,
    odb: &Odb,
    index: &Index,
    entry: &Entry,
    full: &Path,
    record: &Verification,
) -> Result<Option<fs::Metadata>> {
    let Some(hashed) = &record.metadata else { return Ok(None) };
    if !record.valid || record.oid != Some(entry.oid) {
        return Ok(None);
    }
    let Ok(current) = fs::symlink_metadata(full) else { return Ok(None) };
    if !current.is_file()
        || current.nlink() != 1
        || (current.mode() & 0o100) != (u32::from(entry.mode.bits()) & 0o100)
        || current.dev() != hashed.dev()
        || current.ino() != hashed.ino()
        || current.size() != hashed.size()
        || current.mtime() != hashed.mtime()
        || current.mtime_nsec() != hashed.mtime_nsec()
        || current.ctime() != hashed.ctime()
        || current.ctime_nsec() != hashed.ctime_nsec()
    {
        return Ok(None);
    }
    let conversion = converter.checkout_conversion(sources(repository, odb, index), &entry.path)?;
    if conversion.filter || conversion.rewrites {
        return Ok(None);
    }
    Ok(Some(current))
}

fn matches_conversion(
    converter: &Converter,
    repository: &Repository,
    odb: &Odb,
    index: &Index,
    entry: &Entry,
    bytes: &[u8],
) -> Result<bool> {
    let Ok(bytes_oid) = object::hash_object(odb.hash(), ObjectKind::Blob, bytes) else { return Ok(false) };
    let expected = if bytes_oid == entry.oid {
        bytes.to_vec()
    } else {
        match odb.read(&entry.oid) {
            Ok(Some(object)) if object.kind == ObjectKind::Blob => object.data,
            _ => return Ok(false),
        }
    };
    let metadata = CheckoutMetadata {
        blob: (!entry.oid.is_null()).then_some(entry.oid),
        ..CheckoutMetadata::default()
    };
    let Ok(converted) = converter.convert_to_worktree(
        sources(repository, odb, index),
        &entry.path,
        expected,
        &metadata,
    ) else {
        return Ok(false);
    };
    Ok(converted == bytes)
}

fn verify_clone(
    converter: &Converter,
    repository: &Repository,
    odb: &Odb,
    index: &Index,
    entry: &Entry,
    file: &mut fs::File,
) -> Result<(Outcome, Option<fs::Metadata>)> {
    let Ok(meta) = file.metadata() else { return Ok((Outcome::VerificationRejected, None)) };
    if !meta.is_file()
        || meta.nlink() != 1
        || (meta.mode() & 0o100) != (u32::from(entry.mode.bits()) & 0o100)
    {
        return Ok((Outcome::VerificationRejected, None));
    }
    let conversion = converter.checkout_conversion(sources(repository, odb, index), &entry.path)?;
    if conversion.filter {
        return Ok((Outcome::FilterFallback, None));
    }
    if !conversion.rewrites {
        let Some(oid) = hash_reader(file, meta.size(), odb.hash()) else {
            return Ok((Outcome::VerificationRejected, None));
        };
        return Ok(if oid == entry.oid {
            (Outcome::Verified, Some(meta))
        } else {
            (Outcome::VerificationRejected, None)
        });
    }
    if meta.size() > repository.config.big_file_threshold()? {
        return Ok((Outcome::VerificationRejected, None));
    }
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return Ok((Outcome::VerificationRejected, None));
    }
    let accepted = matches_conversion(converter, repository, odb, index, entry, &bytes)?;
    Ok(if accepted {
        (Outcome::Verified, Some(meta))
    } else {
        (Outcome::VerificationRejected, None)
    })
}

/// Accepts the clone candidate at `pos` when its bytes, mode and metadata still match `entry`.
/// Upstream `worktree_cow_accept`.
pub(crate) fn accept(
    prepared: &Prepared,
    pos: usize,
    entry: &Entry,
    repository: &Repository,
    odb: &Odb,
    index: &mut Index,
    settings: &Settings,
    destination: &Path,
) -> Result<Outcome> {
    let Some(file) = prepared.files.get(pos) else { return Ok(Outcome::NotCandidate) };
    let Some(name) = file.name.as_deref() else { return Ok(Outcome::NotCandidate) };
    if !file.cloned {
        return Ok(Outcome::CloneRejected);
    }
    if has_symlink_leading_path(destination, name) {
        return Ok(Outcome::VerificationRejected);
    }
    let full = destination.join(OsStr::from_bytes(name));
    let mut result = Outcome::VerificationRejected;
    let mut metadata = None;
    if file.symlink {
        if let Some(meta) = verify_link(entry, odb, &full) {
            result = Outcome::Verified;
            metadata = Some(meta);
        }
    } else {
        if let Some(meta) =
            accept_prehashed(&prepared.converter, repository, odb, index, entry, &full, &file.verification)?
        {
            result = Outcome::Verified;
            metadata = Some(meta);
        }
        if result != Outcome::Verified
            && let Ok(mut handle) = clone::open_no_follow(&full)
        {
            let (outcome, meta) =
                verify_clone(&prepared.converter, repository, odb, index, entry, &mut handle)?;
            result = outcome;
            metadata = meta;
        }
    }
    if result == Outcome::Verified {
        if let Some(meta) = metadata {
            index.record_written(entry, &meta, settings);
        }
        return Ok(Outcome::Verified);
    }
    if let Err(error) = fs::remove_file(&full)
        && error.kind() != io::ErrorKind::NotFound
    {
        return Err(Error::io(
            "cannot remove rejected worktree clone",
            Path::new(OsStr::from_bytes(name)),
            &error,
        ));
    }
    Ok(result)
}
