//! The client's shallow boundaries while a fetch deepens or unshallows.
//!
//! Ported from upstream `shallow.c` (`register_shallow`, `setup_alternate_shallow`,
//! `commit_shallow_file`) and the `update_shallow` tail of `fetch-pack.c`.

use std::collections::BTreeSet;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::lockfile::{Lock, LockOptions};
use crate::oid::{HashKind, Oid};
use crate::repository::Repository;
use crate::{Error, Result};

pub struct ClientShallow {
    path: PathBuf,
    set: BTreeSet<Oid>,
    lock: Option<Lock>,
    hash: HashKind,
}

impl ClientShallow {
    pub fn load(repository: &Repository, hash: HashKind) -> Result<Self> {
        let path = repository.common_dir.join("shallow");
        let mut set = BTreeSet::new();
        let text = match std::fs::read(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(Error::io("unable to read", &path, &error)),
        };
        for line in text.split(|&byte| byte == b'\n') {
            if line.is_empty() {
                continue;
            }
            let oid = line
                .get(..hash.hex_len())
                .and_then(|hex| Oid::from_hex(hash, hex))
                .ok_or_else(|| Error::fatal(crate::error::message([&"bad shallow line: " as _, &line as _])))?;
            set.insert(oid);
        }
        Ok(Self { path, set, lock: None, hash })
    }

    pub fn is_empty(&self) -> bool {
        self.set.is_empty()
    }

    pub fn contains(&self, oid: &Oid) -> bool {
        self.set.contains(oid)
    }

    pub fn oids(&self) -> impl Iterator<Item = &Oid> {
        self.set.iter()
    }

    pub fn roots(&self) -> &BTreeSet<Oid> {
        &self.set
    }

    pub fn register(&mut self, oid: Oid) {
        self.set.insert(oid);
    }

    pub fn unregister(&mut self, oid: &Oid) -> bool {
        self.set.remove(oid)
    }

    pub fn setup_alternate(&mut self) -> Result<()> {
        if self.lock.is_some() {
            return Ok(());
        }
        let mut lock = Lock::acquire(&self.path, LockOptions::default())?;
        for oid in &self.set {
            let line = format!("{oid}\n");
            lock.write_all(line.as_bytes())
                .map_err(|error| Error::fatal(format!("write error: {}", crate::error::errno_text(&error))))?;
        }
        self.lock = Some(lock);
        Ok(())
    }

    pub fn alternate_path(&self) -> Option<&Path> {
        self.lock.as_ref().map(Lock::path)
    }

    /// Upstream `update_shallow`: an empty boundary removes `.git/shallow`; otherwise the
    /// prepared lock file takes its place.
    pub fn update(&mut self) -> Result<()> {
        let Some(lock) = self.lock.take() else { return Ok(()) };
        if self.set.is_empty() {
            let _ = std::fs::remove_file(&self.path);
            drop(lock);
        } else {
            lock.commit().map_err(|error| Error::io("unable to write", &self.path, &error))?;
        }
        let _ = self.hash;
        Ok(())
    }

    pub fn rollback(&mut self) {
        self.lock.take();
    }
}

/// The shallow points a server advertised or sent, split into the ones this repository
/// already has and the ones only the server has. Upstream `struct shallow_info`.
pub struct ShallowInfo {
    pub shallow: Vec<Oid>,
    pub ours: Vec<usize>,
    pub theirs: Vec<usize>,
}

impl ShallowInfo {
    pub fn prepare(shallow: Vec<Oid>, existing: &BTreeSet<Oid>, odb: &crate::odb::Odb) -> Result<Self> {
        let mut ours = Vec::new();
        let mut theirs = Vec::new();
        for (index, oid) in shallow.iter().enumerate() {
            if odb.exists(oid).map_err(Error::from)? {
                if existing.contains(oid) {
                    continue;
                }
                ours.push(index);
            } else {
                theirs.push(index);
            }
        }
        Ok(Self { shallow, ours, theirs })
    }

    pub fn is_empty(&self) -> bool {
        self.ours.is_empty() && self.theirs.is_empty()
    }

    pub fn remove_nonexistent_theirs(&mut self, odb: &crate::odb::Odb) -> Result<()> {
        let mut kept = Vec::new();
        for &index in &self.theirs {
            if odb.exists(&self.shallow[index]).map_err(Error::from)? {
                kept.push(index);
            }
        }
        self.theirs = kept;
        Ok(())
    }

    fn candidates(&self) -> Vec<usize> {
        self.ours.iter().chain(self.theirs.iter()).copied().collect()
    }
}

/// A shallow file that exists only for this fetch: the repository's own roots plus the
/// server's, so the connectivity check accepts a pack cut at the server's shallow points.
pub struct TemporaryShallow {
    path: PathBuf,
}

impl TemporaryShallow {
    pub fn write(repository: &Repository, existing: &ClientShallow, extra: &[Oid]) -> Result<Option<Self>> {
        let mut lines = Vec::new();
        for oid in existing.oids() {
            lines.extend_from_slice(format!("{oid}\n").as_bytes());
        }
        for oid in extra {
            lines.extend_from_slice(format!("{oid}\n").as_bytes());
        }
        if lines.is_empty() {
            return Ok(None);
        }
        let prefix = [repository.git_dir.join("shallow_").as_os_str().as_bytes(), b""].concat();
        let (name, mut file) = crate::tempfile::create(&prefix).map_err(|error| {
            Error::fatal(format!("unable to create temporary file: {}", crate::error::errno_text(&error)))
        })?;
        file.write_all(&lines)
            .map_err(|error| Error::fatal(format!("write error: {}", crate::error::errno_text(&error))))?;
        drop(file);
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(&name));
        Ok(Some(Self { path }))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TemporaryShallow {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn commit_of(odb: &crate::odb::Odb, oid: &Oid) -> Result<Option<Oid>> {
    let mut current = *oid;
    for _ in 0..100 {
        let Some(object) = odb.read(&current).map_err(Error::from)? else { return Ok(None) };
        match object.kind {
            crate::object::ObjectKind::Tag => {
                let Some(tag) = crate::odb::Tag::parse(&current, &object.data)? else { return Ok(None) };
                current = tag.target;
            }
            crate::object::ObjectKind::Commit => {
                if odb.commit(&current).map_err(Error::from)?.is_none() {
                    return Ok(None);
                }
                return Ok(Some(current));
            }
            _ => return Ok(None),
        }
    }
    Ok(None)
}

fn parents_of(
    odb: &crate::odb::Odb,
    grafts: &crate::shallow::Grafts,
    oid: &Oid,
) -> Result<Option<Vec<Oid>>> {
    let Some(mut headers) = odb.commit(oid).map_err(Error::from)? else { return Ok(None) };
    match grafts.apply(oid, &mut headers) {
        Ok(()) => Ok(Some(headers.parents)),
        Err(Error::Unsupported(_)) => Ok(Some(headers.parents)),
        Err(error) => Err(error),
    }
}

/// Upstream `assign_shallow_commits_to_refs` and `post_assign_shallow`: paints the history
/// of each new ref down to existing refs and the server's shallow points, then reports
/// which refs need shallow roots this repository does not accept yet. With `statuses`
/// `None`, `ours` and `theirs` are narrowed to the entries that new refs reach.
#[allow(clippy::too_many_arguments)]
pub fn assign_shallow_commits_to_refs(
    info: &mut ShallowInfo,
    ref_oids: &[Oid],
    odb: &crate::odb::Odb,
    repository: &Repository,
    refs: &crate::refs::Refs,
    environment: &crate::environment::Environment,
    directory: &Path,
    statuses: Option<&mut Vec<u32>>,
) -> Result<()> {
    use std::collections::{HashMap, HashSet};
    let grafts = crate::shallow::Grafts::new(repository, environment, directory);
    let candidates = info.candidates();
    let words = ref_oids.len().div_ceil(64);

    let mut uninteresting: HashSet<Oid> = HashSet::new();
    let mut local_roots: Vec<Oid> = Vec::new();
    {
        let mut local: Vec<Oid> = refs.list(b"refs/")?.into_iter().map(|r| r.oid).collect();
        if let crate::refs::Resolution::Found { oid, .. } = refs.resolve(b"HEAD")? {
            local.push(oid);
        }
        let mut stack = Vec::new();
        for oid in local {
            if let Some(commit) = commit_of(odb, &oid)? {
                local_roots.push(commit);
                stack.push(commit);
            }
        }
        while let Some(oid) = stack.pop() {
            if !uninteresting.insert(oid) {
                continue;
            }
            if let Some(parents) = parents_of(odb, &grafts, &oid)? {
                stack.extend(parents);
            }
        }
    }
    let bottoms: HashSet<Oid> = candidates.iter().map(|&index| info.shallow[index]).collect();
    let mut bitmaps: HashMap<Oid, Vec<u64>> = HashMap::new();
    for (ref_index, root) in ref_oids.iter().enumerate() {
        let Some(start) = commit_of(odb, root)? else { continue };
        let mut stack = vec![start];
        let mut seen: HashSet<Oid> = HashSet::new();
        let (word, mask) = (ref_index / 64, 1u64 << (ref_index % 64));
        while let Some(oid) = stack.pop() {
            if !seen.insert(oid) {
                continue;
            }
            if uninteresting.contains(&oid) {
                continue;
            }
            let entry = bitmaps.entry(oid).or_insert_with(|| vec![0u64; words]);
            entry[word] |= mask;
            if bottoms.contains(&oid) {
                continue;
            }
            let Some(parents) = parents_of(odb, &grafts, &oid)? else { continue };
            stack.extend(parents);
        }
    }

    let mut counts: Vec<u32> = statuses.as_ref().map_or_else(Vec::new, |_| vec![0; ref_oids.len()]);
    let add_status = |counts: &mut Vec<u32>, bitmap: &[u64]| {
        for (index, count) in counts.iter_mut().enumerate() {
            if bitmap[index / 64] & (1u64 << (index % 64)) != 0 {
                *count += 1;
            }
        }
    };
    let keep_statuses = statuses.is_some();

    let mut kept_theirs = Vec::new();
    for &index in &info.theirs {
        let Some(bitmap) = bitmaps.get(&info.shallow[index]) else { continue };
        if bitmap.iter().all(|&word| word == 0) {
            continue;
        }
        if keep_statuses {
            add_status(&mut counts, bitmap);
        }
        kept_theirs.push(index);
    }
    info.theirs = kept_theirs;

    let temporary: HashSet<Oid> = info.shallow.iter().copied().collect();
    let mut kept_ours = Vec::new();
    for &index in &info.ours {
        let oid = info.shallow[index];
        let Some(bitmap) = bitmaps.get(&oid) else { continue };
        if bitmap.iter().all(|&word| word == 0) {
            continue;
        }
        let mut reached = false;
        if let Some(commit) = commit_of(odb, &oid)? {
            for local in &local_roots {
                let mut stack = vec![*local];
                let mut seen: HashSet<Oid> = HashSet::new();
                while let Some(part) = stack.pop() {
                    if part == commit {
                        reached = true;
                        break;
                    }
                    if !seen.insert(part) || temporary.contains(&part) {
                        continue;
                    }
                    let Some(parents) = parents_of(odb, &grafts, &part)? else { continue };
                    stack.extend(parents);
                }
                if reached {
                    break;
                }
            }
        }
        if reached {
            continue;
        }
        if keep_statuses {
            add_status(&mut counts, bitmap);
        }
        kept_ours.push(index);
    }
    info.ours = kept_ours;
    if let Some(out) = statuses {
        *out = counts;
    }
    Ok(())
}
