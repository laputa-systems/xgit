//! Commits whose parents are not the ones they name, because the history was cut there.

use std::cell::OnceCell;
use std::collections::{BTreeSet, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::environment::Environment;
use crate::error::message;
use crate::odb::{Commit, Odb};
use crate::oid::{HashKind, Oid};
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
