//! Commits whose parents are not the ones they name, because the history was cut there.

use std::cell::OnceCell;
use std::collections::{BTreeSet, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::{ErrorKind, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::environment::Environment;
use crate::error::message;
use crate::lockfile::{Lock, LockOptions};
use crate::odb::{Commit, Odb};
use crate::oid::{HashKind, Oid};
use crate::permissions::Sharing;
use crate::refs::Refs;
use crate::repository::Repository;
use crate::{Error, Result};

/// Upstream reads the file in pieces of this size when a line is longer.
const LINE: usize = 1023;

/// The commits at which a shallow repository's history ends, read when the first commit needs
/// them.
#[derive(Clone, Debug, Default)]
pub struct Grafts {
    /// None when nothing can cut the history: outside of a repository, or by request.
    shallow: Option<PathBuf>,
    /// The deprecated file that gives commits other parents.
    replaced: Option<PathBuf>,
    ends: OnceCell<HashSet<Oid>>,
}

impl Grafts {
    pub fn new(repository: &Repository, environment: &Environment, directory: &Path) -> Self {
        let place = |variable: &str, default: &str| match environment.get(variable) {
            Some(path) if path == OsStr::new("") => None,
            Some(path) => Some(directory.join(path)),
            None => Some(repository.common_dir.join(default)),
        };
        Self {
            shallow: place("GIT_SHALLOW_FILE", "shallow"),
            replaced: place("GIT_GRAFT_FILE", "info/grafts"),
            ends: OnceCell::new(),
        }
    }

    /// Leaves a commit the parents that the repository gives it. Upstream
    /// `parse_commit_buffer`.
    pub fn apply(&self, oid: &Oid, commit: &mut Commit) -> Result<()> {
        if self.ends(oid.kind())?.contains(oid) {
            commit.parents.clear();
        }
        Ok(())
    }

    fn ends(&self, hash: HashKind) -> Result<&HashSet<Oid>> {
        if let Some(ends) = self.ends.get() {
            return Ok(ends);
        }
        if let Some(path) = &self.replaced
            && fs::metadata(path).is_ok_and(|metadata| metadata.len() > 0)
        {
            return Err(Error::unsupported("commit parents in a repository with info/grafts"));
        }
        let ends = self.shallow.as_deref().map_or_else(|| Ok(HashSet::new()), |path| read(path, hash))?;
        Ok(self.ends.get_or_init(|| ends))
    }
}

/// Upstream `is_repository_shallow`.
fn read(path: &Path, hash: HashKind) -> Result<HashSet<Oid>> {
    let text = match fs::read(path) {
        Ok(text) => text,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(HashSet::new());
        }
        Err(error) => return Err(Error::io("cannot read", path, &error)),
    };
    text.split_inclusive(|byte| *byte == b'\n')
        .flat_map(|line| line.chunks(LINE))
        .map(|line| {
            let id = line.get(..hash.hex_len()).and_then(|hex| Oid::from_hex(hash, hex));
            id.ok_or_else(|| Error::Fatal(message([&"bad shallow line: " as _, &line as _])))
        })
        .collect()
}

/// Where the repository's shallow file is, or `None` when no file may cut history.
/// Upstream `git_path_shallow` after `setup_git_directory` applies `GIT_SHALLOW_FILE`.
pub fn shallow_path(repository: &Repository, environment: &Environment, directory: &Path) -> Option<PathBuf> {
    match environment.get("GIT_SHALLOW_FILE") {
        Some(path) if path == OsStr::new("") => None,
        Some(path) => Some(directory.join(path)),
        None => Some(repository.common_dir.join("shallow")),
    }
}

/// The shallow boundaries of the served repository and whether its shallow file exists.
/// Upstream `is_repository_shallow`: a file that opens is a shallow repository even when empty.
pub fn repository_shallows(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    hash: HashKind,
) -> Result<(bool, BTreeSet<Oid>)> {
    let Some(path) = shallow_path(repository, environment, directory) else {
        return Ok((false, BTreeSet::new()));
    };
    match fs::metadata(&path) {
        Ok(metadata) if metadata.is_file() => {
            let text = fs::read(&path).map_err(|error| Error::io("cannot read", &path, &error))?;
            Ok((true, parse_ends(&text, hash)?))
        }
        Ok(_) => Ok((false, BTreeSet::new())),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok((false, BTreeSet::new()))
        }
        Err(error) => Err(Error::io("cannot read", &path, &error)),
    }
}

fn parse_ends(text: &[u8], hash: HashKind) -> Result<BTreeSet<Oid>> {
    text.split_inclusive(|byte| *byte == b'\n')
        .flat_map(|line| line.chunks(LINE))
        .map(|line| {
            let id = line.get(..hash.hex_len()).and_then(|hex| Oid::from_hex(hash, hex));
            id.ok_or_else(|| Error::Fatal(message([&"bad shallow line: " as _, &line as _])))
        })
        .collect()
}

/// Keeps only shallow boundaries whose object is still in the object database.
///
/// Upstream `prune_shallow(PRUNE_QUICK)`; removes the shallow file when none is left.
pub(crate) fn prune_shallow_quick(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    odb: &Odb,
) -> Result<()> {
    let Some(path) = shallow_path(repository, environment, directory) else { return Ok(()) };
    let (is_shallow, ends) =
        repository_shallows(repository, environment, directory, repository.format.hash)?;
    if !is_shallow {
        return Ok(());
    }
    let mut kept = Vec::new();
    for oid in &ends {
        if odb.info(oid).map_err(Error::from)?.is_some() {
            kept.push(*oid);
        }
    }
    let sharing = Sharing::from_config(&repository.config)?;
    let mut lock = Lock::acquire(&path, LockOptions { sharing, ..LockOptions::default() })?;
    if kept.is_empty() {
        let _ = fs::remove_file(&path);
        drop(lock);
        return Ok(());
    }
    for oid in kept {
        lock.write_all(format!("{oid}\n").as_bytes())
            .map_err(|error| Error::io("unable to write", &path, &error))?;
    }
    lock.commit().map_err(|error| Error::io("unable to write", &path, &error))?;
    Ok(())
}

/// The shallow points a peer advertised or sent, split into the ones this repository
/// already has and the ones only the peer has. Upstream `struct shallow_info`.
#[derive(Clone, Debug)]
pub struct ShallowInfo {
    pub shallow: Vec<Oid>,
    pub ours: Vec<usize>,
    pub theirs: Vec<usize>,
}

impl ShallowInfo {
    /// Splits the peer's shallow points into ones this repository has and ones it lacks.
    pub fn prepare(shallow: Vec<Oid>, existing: &BTreeSet<Oid>, odb: &Odb) -> Result<Self> {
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

    /// Whether no peer shallow point still needs attention.
    pub fn is_empty(&self) -> bool {
        self.ours.is_empty() && self.theirs.is_empty()
    }

    /// Drops peer-only points whose objects did not arrive in the pack.
    pub fn remove_nonexistent_theirs(&mut self, odb: &Odb) -> Result<()> {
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

/// A shallow file that exists only for one exchange: the repository's own roots plus the
/// peer's, written beside it so a check or unpacker sees both boundaries.
#[derive(Debug)]
pub struct TemporaryShallow {
    path: PathBuf,
}

impl TemporaryShallow {
    /// Writes `existing` and `extra` as the boundaries of a temporary shallow file.
    pub fn write(repository: &Repository, existing: &BTreeSet<Oid>, extra: &[Oid]) -> Result<Option<Self>> {
        let mut lines = Vec::new();
        for oid in existing {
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

    /// The file's path, for `GIT_SHALLOW_FILE`.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TemporaryShallow {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn commit_of(odb: &Odb, oid: &Oid) -> Result<Option<Oid>> {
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

fn parents_of(odb: &Odb, grafts: &Grafts, oid: &Oid) -> Result<Option<Vec<Oid>>> {
    let Some(mut headers) = odb.commit(oid).map_err(Error::from)? else { return Ok(None) };
    match grafts.apply(oid, &mut headers) {
        Ok(()) => Ok(Some(headers.parents)),
        Err(Error::Unsupported(_)) => Ok(Some(headers.parents)),
        Err(error) => Err(error),
    }
}

/// The commits that local refs and HEAD point at, tags peeled. Upstream `add_ref`.
pub fn commit_roots(odb: &Odb, refs: &Refs) -> Result<Vec<Oid>> {
    let mut local: Vec<Oid> = refs.list(b"refs/")?.into_iter().map(|r| r.oid).collect();
    if let crate::refs::Resolution::Found { oid, .. } = refs.resolve(b"HEAD")? {
        local.push(oid);
    }
    let mut roots = Vec::new();
    for oid in local {
        if let Some(commit) = commit_of(odb, &oid)? {
            roots.push(commit);
        }
    }
    Ok(roots)
}

/// Whether `commit` is an ancestor of any of `roots` with the repository's current shallow
/// boundaries. Upstream `repo_in_merge_bases_many`.
pub fn commit_reachable_from_roots(
    odb: &Odb,
    grafts: &Grafts,
    commit: Oid,
    roots: &[Oid],
) -> Result<bool> {
    let mut seen: HashSet<Oid> = HashSet::new();
    let mut stack: Vec<Oid> = roots.to_vec();
    while let Some(part) = stack.pop() {
        if part == commit {
            return Ok(true);
        }
        if !seen.insert(part) {
            continue;
        }
        if let Some(parents) = parents_of(odb, grafts, &part)? {
            stack.extend(parents);
        }
    }
    Ok(false)
}

struct Paint {
    grafts: Grafts,
    uninteresting: HashSet<Oid>,
    local_roots: Vec<Oid>,
}

impl Paint {
    fn new(
        odb: &Odb,
        repository: &Repository,
        refs: &Refs,
        environment: &Environment,
        directory: &Path,
    ) -> Result<Self> {
        let grafts = Grafts::new(repository, environment, directory);
        let mut local_roots = Vec::new();
        let mut uninteresting = HashSet::new();
        let mut stack = Vec::new();
        let mut local: Vec<Oid> = refs.list(b"refs/")?.into_iter().map(|r| r.oid).collect();
        if let crate::refs::Resolution::Found { oid, .. } = refs.resolve(b"HEAD")? {
            local.push(oid);
        }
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
        Ok(Self { grafts, uninteresting, local_roots })
    }

    fn bitmaps(
        &self,
        info: &ShallowInfo,
        ref_oids: &[Oid],
        odb: &Odb,
    ) -> Result<Vec<Option<Vec<u32>>>> {
        let words = ref_oids.len().div_ceil(32);
        let bottoms: HashSet<Oid> = info.candidates().iter().map(|&index| info.shallow[index]).collect();
        let mut bitmaps: std::collections::HashMap<Oid, Vec<u32>> = std::collections::HashMap::new();
        for (ref_index, root) in ref_oids.iter().enumerate() {
            let Some(start) = commit_of(odb, root)? else { continue };
            let mut stack = vec![start];
            let mut seen: HashSet<Oid> = HashSet::new();
            let (word, mask) = (ref_index / 32, 1u32 << (ref_index % 32));
            while let Some(oid) = stack.pop() {
                if !seen.insert(oid) {
                    continue;
                }
                if self.uninteresting.contains(&oid) {
                    continue;
                }
                let entry = bitmaps.entry(oid).or_insert_with(|| vec![0u32; words]);
                entry[word] |= mask;
                if bottoms.contains(&oid) {
                    continue;
                }
                let Some(parents) = parents_of(odb, &self.grafts, &oid)? else { continue };
                stack.extend(parents);
            }
        }
        let mut result = vec![None; info.shallow.len()];
        for &index in &info.candidates() {
            result[index] = bitmaps.get(&info.shallow[index]).cloned();
        }
        Ok(result)
    }

    fn reaches_local(&self, odb: &Odb, commit: Oid, temporary: &HashSet<Oid>) -> Result<bool> {
        for local in &self.local_roots {
            let mut stack = vec![*local];
            let mut seen: HashSet<Oid> = HashSet::new();
            while let Some(part) = stack.pop() {
                if part == commit {
                    return Ok(true);
                }
                if !seen.insert(part) || temporary.contains(&part) {
                    continue;
                }
                if let Some(parents) = parents_of(odb, &self.grafts, &part)? {
                    stack.extend(parents);
                }
            }
        }
        Ok(false)
    }
}

/// The refs that reach each shallow point, for `receive-pack` with `receive.shallowUpdate`.
pub fn used_shallow_commits_to_refs(
    info: &ShallowInfo,
    ref_oids: &[Oid],
    odb: &Odb,
    repository: &Repository,
    refs: &Refs,
    environment: &Environment,
    directory: &Path,
) -> Result<Vec<Option<Vec<u32>>>> {
    Paint::new(odb, repository, refs, environment, directory)?.bitmaps(info, ref_oids, odb)
}

/// Upstream `assign_shallow_commits_to_refs` and `post_assign_shallow`: paints the history
/// of each new ref down to existing refs and the peer's shallow points, then reports which
/// refs need shallow roots this repository does not accept yet. With `statuses` `None`,
/// `ours` and `theirs` are narrowed to the entries that new refs reach.
#[allow(clippy::too_many_arguments)]
pub fn assign_shallow_commits_to_refs(
    info: &mut ShallowInfo,
    ref_oids: &[Oid],
    odb: &Odb,
    repository: &Repository,
    refs: &Refs,
    environment: &Environment,
    directory: &Path,
    statuses: Option<&mut Vec<u32>>,
) -> Result<()> {
    let paint = Paint::new(odb, repository, refs, environment, directory)?;
    let bitmaps = paint.bitmaps(info, ref_oids, odb)?;
    let mut counts: Vec<u32> = statuses.as_ref().map_or_else(Vec::new, |_| vec![0; ref_oids.len()]);
    let add_status = |counts: &mut Vec<u32>, bitmap: &[u32]| {
        for (index, count) in counts.iter_mut().enumerate() {
            if bitmap[index / 32] & (1u32 << (index % 32)) != 0 {
                *count += 1;
            }
        }
    };
    let keep_statuses = statuses.is_some();

    let mut kept_theirs = Vec::new();
    for &index in &info.theirs {
        let Some(bitmap) = bitmaps[index].as_deref() else { continue };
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
        let Some(bitmap) = bitmaps[index].as_deref() else { continue };
        if bitmap.iter().all(|&word| word == 0) {
            continue;
        }
        let reached = match commit_of(odb, &oid)? {
            Some(commit) => paint.reaches_local(odb, commit, &temporary)?,
            None => false,
        };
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

fn commit_parents(odb: &Odb, oid: &Oid, cut: &BTreeSet<Oid>) -> Result<Vec<Oid>> {
    if cut.contains(oid) {
        return Ok(Vec::new());
    }
    let object = match odb.read(oid) {
        Ok(Some(object)) if object.kind == crate::object::ObjectKind::Commit => object,
        Ok(_) | Err(crate::odb::ReadError::Corrupt(_)) => {
            return Err(Error::Fatal(format!("unable to parse commit {oid}").into_bytes()));
        }
        Err(crate::odb::ReadError::Failed(error)) => return Err(error),
    };
    Ok(crate::commit_object::Headers::parse(oid, &object.data)?.parents)
}

fn deref_commit(odb: &Odb, oid: &Oid) -> Result<Option<Oid>> {
    let Some((target, object)) = odb.peel_tags(oid).map_err(Error::from)? else { return Ok(None) };
    Ok((object.kind == crate::object::ObjectKind::Commit).then_some(target))
}

/// What a depth walk found: border commits marked shallow, and every other reachable commit,
/// marked not shallow. Upstream `get_shallow_commits` with its `SHALLOW` and `NOT_SHALLOW`.
pub struct ShallowWalk {
    pub borders: Vec<Oid>,
    pub interior: HashSet<Oid>,
}

/// Commits at `depth` from `heads`, stopping at repository shallow boundaries.
pub fn depth_walk(
    odb: &Odb,
    registered_cuts: &BTreeSet<Oid>,
    repository_is_shallow: bool,
    heads: &[Oid],
    depth: i64,
) -> Result<ShallowWalk> {
    let mut borders = Vec::new();
    let mut border_set = HashSet::new();
    let mut interior = HashSet::new();
    let mut best: std::collections::HashMap<Oid, i64> = std::collections::HashMap::new();
    let mut stack: Vec<Oid> = Vec::new();
    let mut commit: Option<Oid> = None;
    let mut cur_depth: i64 = 0;
    let mut head_at = 0usize;
    loop {
        if commit.is_none() {
            if head_at < heads.len() {
                let head = heads[head_at];
                head_at += 1;
                let Some(commit_oid) = deref_commit(odb, &head)? else { continue };
                best.insert(commit_oid, 0);
                commit = Some(commit_oid);
                cur_depth = 0;
            } else if let Some(next) = stack.pop() {
                cur_depth = best[&next];
                commit = Some(next);
            } else {
                break;
            }
        }
        let Some(oid) = commit.take() else { break };
        cur_depth += 1;
        let is_boundary =
            (depth != INFINITE_DEPTH && cur_depth >= depth) || (repository_is_shallow && registered_cuts.contains(&oid));
        if is_boundary {
            if border_set.insert(oid) {
                borders.push(oid);
            }
            continue;
        }
        interior.insert(oid);
        let parents = commit_parents(odb, &oid, registered_cuts)?;
        let mut next_commit: Option<Oid> = None;
        for (position, parent) in parents.iter().enumerate() {
            match best.get(parent).copied() {
                Some(known) => {
                    if cur_depth >= known {
                        continue;
                    }
                    best.insert(*parent, cur_depth);
                }
                None => {
                    best.insert(*parent, cur_depth);
                }
            }
            if position + 1 < parents.len() {
                stack.push(*parent);
            } else {
                next_commit = Some(*parent);
            }
        }
        if let Some(next) = next_commit {
            cur_depth = best[&next];
            commit = Some(next);
        }
    }
    Ok(ShallowWalk { borders, interior })
}

/// The shallow depth a client's current shallow commits sit at, or 0 when none is under them.
/// Upstream `get_shallows_depth`, for `deepen-relative`.
pub fn shallows_depth(
    odb: &Odb,
    registered_cuts: &BTreeSet<Oid>,
    repository_is_shallow: bool,
    heads: &[Oid],
    shallows: &[Oid],
) -> Result<i64> {
    let mut best: std::collections::HashMap<Oid, i64> = std::collections::HashMap::new();
    let mut stack: Vec<Oid> = Vec::new();
    let mut commit: Option<Oid> = None;
    let mut cur_depth: i64 = 0;
    let mut head_at = 0usize;
    let mut result: i64 = 0;
    loop {
        if commit.is_none() {
            if head_at < heads.len() {
                let head = heads[head_at];
                head_at += 1;
                let Some(commit_oid) = deref_commit(odb, &head)? else { continue };
                best.insert(commit_oid, 0);
                commit = Some(commit_oid);
                cur_depth = 0;
            } else if let Some(next) = stack.pop() {
                cur_depth = best[&next];
                commit = Some(next);
            } else {
                break;
            }
        }
        let Some(oid) = commit.take() else { break };
        cur_depth += 1;
        if shallows.contains(&oid) && (result == 0 || cur_depth < result) {
            result = cur_depth;
        }
        if repository_is_shallow && registered_cuts.contains(&oid) {
            continue;
        }
        let parents = commit_parents(odb, &oid, registered_cuts)?;
        let mut next_commit: Option<Oid> = None;
        for (position, parent) in parents.iter().enumerate() {
            match best.get(parent).copied() {
                Some(known) => {
                    if cur_depth >= known {
                        continue;
                    }
                    best.insert(*parent, cur_depth);
                }
                None => {
                    best.insert(*parent, cur_depth);
                }
            }
            if position + 1 < parents.len() {
                stack.push(*parent);
            } else {
                next_commit = Some(*parent);
            }
        }
        if let Some(next) = next_commit {
            cur_depth = best[&next];
            commit = Some(next);
        }
    }
    Ok(result)
}

const INFINITE_DEPTH: i64 = 0x7fffffff;

/// Upstream `get_shallow_commits`: depth borders, first extending `depth` by the depth of the
/// client's shallow commits when `deepen_relative` is set.
pub fn shallow_commits(
    odb: &Odb,
    registered_cuts: &BTreeSet<Oid>,
    repository_is_shallow: bool,
    heads: &[Oid],
    shallows: &[Oid],
    deepen_relative: bool,
    depth: i64,
) -> Result<ShallowWalk> {
    let mut depth = depth;
    if deepen_relative {
        let current = shallows_depth(odb, registered_cuts, repository_is_shallow, heads, shallows)?;
        if current == 0 {
            return Ok(ShallowWalk { borders: Vec::new(), interior: HashSet::new() });
        }
        depth += current;
    }
    depth_walk(odb, registered_cuts, repository_is_shallow, heads, depth)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::ObjectKind;
    use crate::odb::tests::Fixture;

    #[test]
    fn a_registered_shallow_commit_is_a_border_though_its_object_names_a_parent() {
        let fixture = Fixture::new("shallow-border", HashKind::Sha1);
        let blob = fixture.put(ObjectKind::Blob, b"x");
        let tree = fixture.tree(&[("100644", "f", blob)]);
        let root = fixture.commit(tree, &[], 1, "root");
        let child = fixture.commit(tree, &[root], 2, "child");
        let odb = fixture.odb();
        let cuts = BTreeSet::from([child]);

        let walk = depth_walk(&odb, &cuts, true, &[child], INFINITE_DEPTH).unwrap();
        assert_eq!(walk.borders, vec![child]);
        assert!(walk.interior.is_empty());

        let depth = shallows_depth(&odb, &cuts, true, &[child], &[child]).unwrap();
        assert_eq!(depth, 1);
    }
}
