//! Turning any text that names an object into its id: ids and unique prefixes, refs, reflog
//! entries, `^`, `~`, `^{type}`, message searches, and paths in a tree or in the index.

mod branch;
mod grafts;
mod reflog;
mod revision;
mod search;
mod short;
mod tracking;

use std::cell::OnceCell;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::environment::Environment;
use crate::error::message;
use crate::index::{Index, Stage};
use crate::odb::Odb;
use crate::oid::Oid;
use crate::refs::Refs;
use crate::repository::Repository;
use crate::tree::{self, Mode, Outcome};
use crate::{Error, Result};

#[doc(inline)]
pub use branch::{BranchKind, BranchRef, branch_ref, branch_ref_with_repository, copy_branchname};

/// What kind of object the caller expects, used only to choose between ids that share a
/// prefix.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Hint {
    /// Whatever `core.disambiguate` says.
    #[default]
    Any,
    Commit,
    /// A commit, or a tag that leads to one.
    Committish,
    Tree,
    /// A tree, a commit, or a tag that leads to one.
    Treeish,
    Blob,
}

/// How to look a name up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub hint: Hint,
    /// Follow symlinks inside the tree of `<tree>:<path>`.
    pub follow_symlinks: bool,
    /// Refuse a name without a path.
    pub require_path: bool,
    /// Fail with upstream's advice on a wrong path instead of [`Answer::Missing`]. Searches
    /// with `:/` are then not made.
    pub explain: bool,
    /// Also accept ids in the repository's other hash. The answer is then in that hash.
    pub any_hash: bool,
    /// Leave out warnings and make unresolved branch marks fail without a diagnostic.
    pub quiet: bool,
}

/// An object found by name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Named {
    pub oid: Oid,
    /// Known for a path in a tree or in the index.
    pub mode: Option<Mode>,
    /// The path in the name, from the top of the tree.
    pub path: Option<Vec<u8>>,
}

/// What a name means. All variants but the first two and `Ambiguous` come from following
/// symlinks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Found(Named),
    Missing,
    /// A short id with more than one match. The candidates are in the notices.
    Ambiguous,
    /// A symlink leads out of the tree, to this path.
    Outside(Vec<u8>),
    Dangling,
    Loop,
    NotDirectory,
}

/// Every `^` and `~` in a name takes stack space, and names may come from standard input.
const MAX_STEPS: usize = 200;

/// The outcome of a lookup without a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lookup {
    Found(Oid),
    Missing,
    Ambiguous,
}

/// Resolves names in one repository. Warnings go to the notices of the refs and objects.
pub struct ObjectNames<'a> {
    repository: &'a Repository,
    environment: &'a Environment,
    directory: &'a Path,
    odb: &'a Odb,
    refs: &'a Refs,
    index: OnceCell<Index>,
    grafts: grafts::Grafts,
    prefix: Option<Vec<u8>>,
    warns_about_ids: bool,
}

impl fmt::Debug for ObjectNames<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ObjectNames").field("directory", &self.directory).finish_non_exhaustive()
    }
}

impl<'a> ObjectNames<'a> {
    /// `directory` is the current directory, where relative paths start.
    pub fn new(
        repository: &'a Repository,
        environment: &'a Environment,
        directory: &'a Path,
        refs: &'a Refs,
        odb: &'a Odb,
    ) -> Self {
        Self {
            repository,
            environment,
            directory,
            odb,
            refs,
            index: OnceCell::new(),
            grafts: grafts::Grafts::default(),
            prefix: None,
            warns_about_ids: true,
        }
    }

    /// Stops looking for refs that are named like a full id. For commands that read many ids.
    pub fn without_id_warnings(self) -> Self {
        Self { warns_about_ids: false, ..self }
    }

    /// Resolves relative paths as if the command ran in this subdirectory of the worktree.
    pub fn with_prefix(mut self, prefix: Vec<u8>) -> Self {
        self.prefix = Some(prefix);
        self
    }

    /// Every ref that a name can be read as, in rule order, with the full ref name and its id.
    pub fn dwim_ref(&self, name: &[u8]) -> Result<Vec<(Vec<u8>, Oid)>> {
        self.refs_named(name, false)
    }

    /// Every stored object whose id starts with `prefix`, sorted and without duplicates.
    pub fn objects_with_prefix(&self, prefix: &[u8]) -> Result<Vec<Oid>> {
        let Some(prefix) = crate::packidx::OidPrefix::from_hex(self.odb.hash(), prefix) else {
            return Ok(Vec::new());
        };
        let found = self.odb.with_prefix(&prefix).map_err(Error::from)?;
        Ok(found)
    }

    /// The object that `name` means. Upstream `get_oid_with_context`.
    pub fn resolve(&self, name: &[u8], options: &Options) -> Result<Answer> {
        let prefix = self.effective_prefix();
        self.resolve_with(name, options, &prefix, false)
    }

    /// The error that says why `name` names nothing, once a lookup has failed. `Ok` when there
    /// is nothing to add. Upstream `maybe_die_on_misspelt_object_name`.
    pub fn explain_failure(&self, name: &[u8]) -> Result<()> {
        let options = Options { explain: true, ..Options::default() };
        let prefix = self.effective_prefix();
        self.resolve_with(name, &options, &prefix, true).map(|_| ())
    }

    fn effective_prefix(&self) -> Vec<u8> {
        match &self.prefix {
            Some(prefix) => prefix.clone(),
            None => self
                .repository
                .prefix(self.directory)
                .map(|prefix| prefix.as_os_str().as_bytes().to_vec())
                .unwrap_or_default(),
        }
    }

    fn resolve_with(&self, name: &[u8], options: &Options, prefix: &[u8], quiet: bool) -> Result<Answer> {
        let revision = &name[..path_start(name).unwrap_or(name.len())];
        if revision.iter().filter(|byte| matches!(byte, b'^' | b'~')).count() > MAX_STEPS {
            return Err(Error::unsupported(format!("an object name with more than {MAX_STEPS} of ^ and ~")));
        }
        let how = revision::How { hint: options.hint, quiet: quiet || options.quiet, any_hash: options.any_hash };
        let lookup = self.revision(name, how)?;
        if let Lookup::Found(oid) = lookup {
            if options.require_path {
                let text = "<object>:<path> required, only <object> '";
                return Err(Error::Fatal(message([&text as _, &name as _, &"' given" as _])));
            }
            return Ok(Answer::Found(Named { oid, mode: None, path: None }));
        }
        if let Some(rest) = name.strip_prefix(b":") {
            if let Some(pattern) = rest.strip_prefix(b"/").filter(|text| !text.is_empty() && !options.explain) {
                return self.search_all(pattern).map(Answer::from);
            }
            return self.resolve_in_index(rest, options, prefix);
        }
        if let Some(colon) = path_start(name) {
            let (tree, path) = (&name[..colon], &name[colon + 1..]);
            let treeish = revision::How { hint: Hint::Treeish, ..how };
            if let Lookup::Found(oid) = self.revision(tree, treeish)? {
                return self.resolve_in_tree(tree, &oid, path, options, prefix);
            }
            if options.explain {
                return Err(Error::Fatal(message([&"invalid object name '" as _, &tree as _, &"'." as _])));
            }
        }
        Ok(lookup.into())
    }

    fn resolve_in_tree(
        &self,
        name: &[u8],
        tree: &Oid,
        path: &[u8],
        options: &Options,
        prefix: &[u8],
    ) -> Result<Answer> {
        let path = self.path_from_top(path)?;
        if options.follow_symlinks {
            return Ok(match tree::find_following_symlinks(self.odb, tree, &path)? {
                Outcome::Found(found) => {
                    Answer::Found(Named { oid: found.oid, mode: found.mode, path: Some(path) })
                }
                Outcome::Missing => Answer::Missing,
                Outcome::Outside(target) => Answer::Outside(target),
                Outcome::Dangling => Answer::Dangling,
                Outcome::Loop => Answer::Loop,
                Outcome::NotDirectory => Answer::NotDirectory,
            });
        }
        match tree::find(self.odb, tree, &path)? {
            Some(found) => Ok(Answer::Found(Named { oid: found.oid, mode: found.mode, path: Some(path) })),
            None if options.explain => self.explain_tree_path(name, tree, &path, prefix),
            None => Ok(Answer::Missing),
        }
    }

    /// Upstream `diagnose_invalid_oid_path`.
    fn explain_tree_path(&self, name: &[u8], tree: &Oid, path: &[u8], prefix: &[u8]) -> Result<Answer> {
        match self.is_on_disk(path) {
            None => return Ok(Answer::Missing),
            Some(true) => {
                return Err(fatal([b"path '", path, b"' exists on disk, but not in '", name, b"'"]));
            }
            Some(false) => {}
        }
        let full = [prefix, path].concat();
        if tree::find(self.odb, tree, &full)?.is_some() {
            return Err(fatal([
                b"path '", &full, b"' exists, but not '", path, b"'\nhint: Did you mean '", name, b":", &full,
                b"' aka '", name, b":./", path, b"'?",
            ]));
        }
        Err(fatal([b"path '", path, b"' does not exist in '", name, b"'"]))
    }

    /// Looks up what follows the colon in `:<path>` or `:<stage>:<path>`.
    fn resolve_in_index(&self, rest: &[u8], options: &Options, prefix: &[u8]) -> Result<Answer> {
        let (stage, path) = match rest {
            [b'0', b':', path @ ..] => (Stage::Merged, path),
            [b'1', b':', path @ ..] => (Stage::Base, path),
            [b'2', b':', path @ ..] => (Stage::Ours, path),
            [b'3', b':', path @ ..] => (Stage::Theirs, path),
            path => (Stage::Merged, path),
        };
        let path = self.path_from_top(path)?;
        let stored = self.index()?;
        let mut expanded: Option<Index> = None;
        let entry = match stored.find(&path, stage) {
            Ok(entry) => entry.cloned(),
            Err(Error::Unsupported(_)) => {
                let index_path = Index::path(self.repository, self.environment, self.directory);
                let mut index = crate::index::Index::read_with_sparsity(
                    self.repository,
                    self.environment,
                    self.odb,
                    &index_path,
                    crate::index::FullIndex::NotRequired,
                )?;
                let icase = self.repository.config.flag("core.ignorecase")?.unwrap_or(false);
                index.expand_to_path(self.repository, self.environment, self.odb, &path, icase)?;
                let found = index.find(&path, stage)?.cloned();
                expanded = Some(index);
                found
            }
            Err(error) => return Err(error),
        };
        let index: &Index = match &expanded {
            Some(index) => index,
            None => stored,
        };
        if let Some(entry) = entry.filter(|entry| !entry.mode.is_directory()) {
            return Ok(Answer::Found(Named { oid: entry.oid, mode: Some(entry.mode), path: Some(path) }));
        }
        if options.explain && !rest.is_empty() && !rest.starts_with(b"/") {
            return self.explain_index_path(index, stage, &path, prefix);
        }
        Ok(Answer::Missing)
    }

    /// Upstream `diagnose_invalid_index_path`.
    fn explain_index_path(&self, index: &Index, stage: Stage, path: &[u8], prefix: &[u8]) -> Result<Answer> {
        let digit = |stage: Stage| (stage as u8).to_string().into_bytes();
        if let Some(entry) = index.stages(path)?.first().filter(|entry| !entry.mode.is_directory()) {
            return Err(fatal([
                b"path '", path, b"' is in the index, but not at stage ", &digit(stage),
                b"\nhint: Did you mean ':", &digit(entry.stage), b":", path, b"'?",
            ]));
        }
        let full = [prefix, path].concat();
        if let Some(entry) = index.stages(&full)?.first().filter(|entry| !entry.mode.is_directory()) {
            let found = digit(entry.stage);
            return Err(fatal([
                b"path '", &full, b"' is in the index, but not '", path, b"'\nhint: Did you mean ':", &found, b":",
                &full, b"' aka ':", &found, b":./", path, b"'?",
            ]));
        }
        match self.is_on_disk(path) {
            None => Ok(Answer::Missing),
            Some(true) => Err(fatal([b"path '", path, b"' exists on disk, but not in the index"])),
            Some(false) => {
                Err(fatal([b"path '", path, b"' does not exist (neither on disk nor in the index)"]))
            }
        }
    }

    fn index(&self) -> Result<&Index> {
        if let Some(index) = self.index.get() {
            return Ok(index);
        }
        let path = Index::path(self.repository, self.environment, self.directory);
        let index = Index::read(&path, self.repository.format.hash, self.refs.notices())?;
        Ok(self.index.get_or_init(|| index))
    }

    /// Whether a path from the worktree root exists. `None` when that cannot be told.
    fn is_on_disk(&self, path: &[u8]) -> Option<bool> {
        if path.is_empty() {
            return Some(false);
        }
        let root = self.repository.work_tree.as_deref().unwrap_or(self.directory);
        match fs::symlink_metadata(root.join(std::ffi::OsStr::from_bytes(path))) {
            Ok(_) => Some(true),
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Some(false),
            Err(_) => None,
        }
    }

    /// Resolves a path that starts with `./` or `../` against the current directory. Any other
    /// path already starts at the top.
    fn path_from_top(&self, path: &[u8]) -> Result<Vec<u8>> {
        if !path.starts_with(b"./") && !path.starts_with(b"../") {
            return Ok(path.to_vec());
        }
        let root = self.repository.work_tree.as_deref();
        let Some(root) = root else {
            return Err(Error::fatal("relative path syntax can't be used outside working tree"));
        };
        if self.repository.prefix(self.directory).is_none() && self.prefix.is_none() {
            return Err(Error::fatal("relative path syntax can't be used outside working tree"));
        }
        let joined = [&self.effective_prefix()[..], path].concat();
        let mut parts: Vec<&[u8]> = Vec::new();
        for part in joined.split(|&byte| byte == b'/') {
            match part {
                b"" | b"." => {}
                b".." => {
                    if parts.pop().is_none() {
                        let root = root.as_os_str().as_bytes();
                        return Err(fatal([b"'", path, b"' is outside repository at '", root, b"'"]));
                    }
                }
                _ => parts.push(part),
            }
        }
        let is_directory = [&b"/"[..], b"/.", b"/.."].iter().any(|end| joined.ends_with(end));
        let mut normal = parts.join(&b'/');
        if is_directory && !normal.is_empty() {
            normal.push(b'/');
        }
        Ok(normal)
    }
}

impl From<Lookup> for Answer {
    fn from(lookup: Lookup) -> Self {
        match lookup {
            Lookup::Found(oid) => Self::Found(Named { oid, mode: None, path: None }),
            Lookup::Missing => Self::Missing,
            Lookup::Ambiguous => Self::Ambiguous,
        }
    }
}

fn fatal<const N: usize>(parts: [&[u8]; N]) -> Error {
    Error::Fatal(parts.concat())
}

/// The colon that separates a tree from a path. Colons inside `@{...}` and `^{...}` do not
/// count.
fn path_start(name: &[u8]) -> Option<usize> {
    let (mut at, mut depth) = (0, 0_usize);
    while at < name.len() {
        match name[at] {
            b'@' | b'^' if name.get(at + 1) == Some(&b'{') => {
                at += 1;
                depth += 1;
            }
            b'}' if depth > 0 => depth -= 1,
            b':' if depth == 0 => return Some(at),
            _ => {}
        }
        at += 1;
    }
    None
}

#[cfg(test)]
mod tests;
