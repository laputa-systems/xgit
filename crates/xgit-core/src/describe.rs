//! Describing commits by tags. Behavior follows upstream `builtin/describe.c`.
//!
//! The pieces live in submodules: the refs that name commits, the commit walk that picks
//! the nearest tag, blob descriptions, `--contains` naming, and the dirty worktree check.

mod blob;
mod commit;
mod contains;
mod dirty;
mod names;

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Write;
use std::path::Path;

use crate::environment::Environment;
use crate::error::message;
use crate::object::ObjectKind;
use crate::object_name::{Answer, ObjectNames, Options as NameOptions};
use crate::odb::{Odb, ReadError};
use crate::oid::Oid;
use crate::refs::Refs;
use crate::repository::Repository;
use crate::{Error, Result};

#[doc(inline)]
pub use dirty::{check_worktree, WorktreeState};
pub use contains::{contains, ContainsOptions};

use names::Names;

/// Upstream `MAX_TAGS` (`FLAG_BITS - 1`).
pub const MAX_TAGS: usize = 28;
/// Upstream `DEFAULT_CANDIDATES`.
pub const DEFAULT_CANDIDATES: usize = 10;

/// What the command line asks for, after parsing.
#[derive(Clone, Debug)]
pub struct Options {
    pub debug: bool,
    pub all: bool,
    pub tags: bool,
    pub long_format: bool,
    pub first_parent: bool,
    /// Below zero asks for `core.abbrev`; zero prints full ids; positive is the minimum.
    pub abbrev: i64,
    pub max_candidates: usize,
    pub patterns: Vec<Vec<u8>>,
    pub exclude_patterns: Vec<Vec<u8>>,
    pub always: bool,
}

/// Describes objects against the refs of one repository. Ref names are read once, and the
/// map from commits to names once, then reused for every object on the command line.
#[derive(Debug)]
pub struct Describe<'a> {
    repository: &'a Repository,
    environment: &'a Environment,
    directory: &'a Path,
    refs: &'a Refs,
    odb: &'a Odb,
    names: &'a ObjectNames<'a>,
    options: &'a Options,
    entries: Names,
    commit_names: HashMap<Oid, usize>,
    have_util: bool,
}

impl<'a> Describe<'a> {
    pub fn new(
        repository: &'a Repository,
        environment: &'a Environment,
        directory: &'a Path,
        refs: &'a Refs,
        odb: &'a Odb,
        names: &'a ObjectNames<'a>,
        options: &'a Options,
    ) -> Result<Self> {
        let entries = names::collect(repository, refs, odb, options)?;
        Ok(Self {
            repository,
            environment,
            directory,
            refs,
            odb,
            names,
            options,
            entries,
            commit_names: HashMap::new(),
            have_util: false,
        })
    }

    pub fn names_found(&self) -> bool {
        !self.entries.is_empty()
    }

    /// Upstream `describe()`: resolve one argument and print its description into `out`.
    pub fn describe_one(&mut self, argument: &[u8], suffix: Option<&[u8]>) -> Result<Vec<u8>> {
        if self.options.debug {
            let mut text = b"describe ".to_vec();
            text.extend_from_slice(argument);
            self.notice_debug(text);
        }
        let oid = match self.names.resolve(argument, &NameOptions::default())? {
            Answer::Found(named) => named.oid,
            _ => {
                return Err(Error::Fatal(message([
                    &"Not a valid object name " as _,
                    &argument as _,
                ])))
            }
        };
        let mut out = Vec::new();
        if let Some(commit) = commit::lookup_commit(self.odb, &oid)? {
            self.describe_commit(&commit, suffix, &mut out)?;
        } else {
            let is_blob = match self.odb.info(&oid) {
                Ok(Some(info)) => info.kind == ObjectKind::Blob,
                Ok(None) => false,
                Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                Err(ReadError::Failed(error)) => return Err(error),
            };
            if is_blob {
                blob::describe_blob(self, &oid, suffix, &mut out)?;
            } else {
                return Err(Error::Fatal(message([
                    &argument as _,
                    &" is neither a commit nor blob" as _,
                ])));
            }
        }
        Ok(out)
    }

    pub(crate) fn odb(&self) -> &'a Odb {
        self.odb
    }

    pub(crate) fn repository(&self) -> &'a Repository {
        self.repository
    }

    pub(crate) fn environment(&self) -> &'a Environment {
        self.environment
    }

    pub(crate) fn directory(&self) -> &'a Path {
        self.directory
    }

    pub(crate) fn names(&self) -> &'a ObjectNames<'a> {
        self.names
    }

    pub(crate) fn notice_warning(&self, text: Vec<u8>) {
        self.refs.notices().warning(text);
    }

    pub(crate) fn notice_debug(&self, text: Vec<u8>) {
        if self.options.debug {
            self.refs.notices().push(crate::odb::Notice::Plain(text));
        }
    }

    pub(crate) fn ensure_commit_names(&mut self) -> Result<()> {
        if self.have_util {
            return Ok(());
        }
        for (index, entry) in self.entries.iter().enumerate() {
            if let Some(commit) = commit::lookup_commit(self.odb, &entry.peeled)? {
                self.commit_names.insert(commit, index);
            }
        }
        self.have_util = true;
        Ok(())
    }
}

/// Prints the `--contains` answer for the arguments.
#[allow(clippy::too_many_arguments)]
pub fn describe_contains(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    refs: &Refs,
    odb: &Odb,
    names: &ObjectNames<'_>,
    options: &Options,
    arguments: &[OsString],
    out: &mut dyn Write,
) -> Result<u8> {
    contains(
        repository,
        environment,
        directory,
        refs,
        odb,
        names,
        &ContainsOptions {
            all: options.all,
            always: options.always,
            patterns: &options.patterns,
            exclude_patterns: &options.exclude_patterns,
        },
        arguments,
        out,
    )
}
