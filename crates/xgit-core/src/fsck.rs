//! Repository checks behind `git fsck`: object content, links, reachability, indexes and
//! the reference database. Ported from upstream Git `builtin/fsck.c`, `fsck.c` and the
//! reference backends.

mod graph;
mod loose;
mod pack;
mod refs;
mod state;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

use crate::environment::Environment;
use crate::fsck_object::{Checker, Options as FsckOptions, Problem};
use crate::object::ObjectKind;
use crate::odb::{Notice, Notices, Object, Odb, ReadError};
use crate::oid::Oid;
use crate::refs::Refs;
use crate::repository::Repository;
use crate::{Error, Result};

pub use state::Flags;

pub(super) const ERROR_OBJECT: u8 = 0o1;
pub(super) const ERROR_REACHABLE: u8 = 0o2;
pub(super) const ERROR_REFS: u8 = 0o10;

/// What one run of fsck printed and the bitmask upstream returns as its status.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub status: u8,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct State {
    pub kind: Option<ObjectKind>,
    pub has_obj: bool,
    pub reachable: bool,
    pub used: bool,
    pub seen: bool,
}

pub(super) struct Snapshot {
    pub refs: Vec<(Vec<u8>, Oid)>,
    pub now: i64,
}

pub(super) struct Run<'a> {
    pub repository: &'a Repository,
    pub environment: &'a Environment,
    pub directory: &'a Path,
    pub odb: Odb,
    pub refs: Refs,
    pub notices: Notices,
    pub flags: Flags,
    pub states: HashMap<Oid, State>,
    pub names: Option<HashMap<Oid, Vec<u8>>>,
    pub stdout: Vec<u8>,
    pub errors: u8,
    pub checker: Checker,
    pub options: FsckOptions,
    pub big_file: u64,
    pub default_refs: usize,
    pub pending: VecDeque<Oid>,
    pub stderr: Vec<u8>,
    pub commit_graph_prepared: bool,
    promised: Option<HashSet<Oid>>,
}

/// Runs `git fsck`. `arguments` are the object names given after the options.
///
/// # Errors
///
/// Fails for configuration fsck refuses and for repository errors that end the command.
pub fn run(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    flags: &Flags,
    arguments: &[Vec<u8>],
) -> Result<Outcome> {
    let mut run = prepare(repository, environment, directory, flags)?;
    let status = run.execute(arguments)?;
    finish(run, status)
}

/// Runs `git refs verify`: checks the reference database only.
///
/// # Errors
///
/// Fails for configuration fsck refuses and for repository errors that end the command.
pub fn verify_refs(
    repository: &Repository,
    environment: &Environment,
    flags: &Flags,
) -> Result<Outcome> {
    let mut options = FsckOptions::new(repository.format.hash, flags.strict);
    options.apply_config(&repository.config, environment, "fsck")?;
    let notices = Notices::default();
    let check = refs::Check::new(repository, &options, flags, notices.clone());
    let ok = refs::verify_references(&check)?;
    let mut stderr = Vec::new();
    notices
        .write_to(&mut stderr)
        .map_err(|error| Error::io("cannot write", Path::new("stderr"), &error))?;
    Ok(Outcome { status: if ok { 0 } else { 1 }, stdout: Vec::new(), stderr })
}

fn prepare<'a>(
    repository: &'a Repository,
    environment: &'a Environment,
    directory: &'a Path,
    flags: &Flags,
) -> Result<Run<'a>> {
    let refs = Refs::open(repository)?;
    let odb = Odb::open(repository, environment, directory, &refs)?
        .without_replacements()
        .without_lazy_fetch();
    let notices = odb.notices().clone();
    let mut options = FsckOptions::new(odb.hash(), flags.strict);
    options.apply_config(&repository.config, environment, "fsck")?;
    let checker = Checker::new(options.clone(), notices.clone());
    let big_file = repository.config.big_file_threshold()?;
    Ok(Run {
        repository,
        environment,
        directory,
        odb,
        refs,
        notices,
        flags: flags.clone(),
        states: HashMap::new(),
        names: flags.name_objects.then(HashMap::new),
        stdout: Vec::new(),
        errors: 0,
        checker,
        options,
        big_file,
        default_refs: 0,
        pending: VecDeque::new(),
        stderr: Vec::new(),
        commit_graph_prepared: false,
        promised: None,
    })
}

fn finish(mut run: Run<'_>, status: u8) -> Result<Outcome> {
    run.notices.write_to(&mut run.stderr).map_err(|error| Error::io("cannot write", Path::new("stderr"), &error))?;
    Ok(Outcome { status, stdout: run.stdout, stderr: run.stderr })
}

impl Run<'_> {
    fn execute(&mut self, arguments: &[Vec<u8>]) -> Result<u8> {
        let mut include_reflogs = self.flags.include_reflogs;
        let mut full = self.flags.full;
        if self.flags.write_lost_and_found {
            full = true;
            include_reflogs = false;
        }
        if self.flags.check_references {
            if self.flags.verbose {
                self.plain("Checking ref database");
            }
            if !self.verify_references()? {
                self.errors |= ERROR_REFS;
            }
        }
        let snapshot = self.snapshot_refs(arguments, &mut include_reflogs)?;
        if self.flags.connectivity_only {
            self.enumerate_all()?;
        } else {
            let loose_errors = self.scan_loose(full)?;
            let pack_errors = self.scan_packs(full)?;
            let bitmap_errors = self.verify_bitmap_files(full)?;
            let midx_errors = self.verify_midx(full)?;
            let graph_errors = self.verify_commit_graphs(full)?;
            if loose_errors || pack_errors || bitmap_errors || midx_errors || graph_errors {
                self.errors |= ERROR_OBJECT;
            }
            let odb = &self.odb;
            let mut read = |oid: &Oid| read_object(odb, oid);
            let notices = self.notices.clone();
            let names = self.names.clone();
            let hash = self.odb.hash();
            let mut report = |problem: &Problem<'_>| {
                let oid = problem.oid.copied().unwrap_or_else(|| Oid::null(hash));
                graph::report_content(&notices, names.as_ref(), &oid, "blob", problem)
            };
            if self.checker.finish(&mut read, &mut report)? {
                self.errors |= ERROR_OBJECT;
            }
        }
        self.process_refs(&snapshot, include_reflogs)?;
        let keep_cache = self.flags.keep_cache_objects || arguments.is_empty();
        if keep_cache {
            self.check_indexes()?;
        }
        self.check_connectivity()?;
        Ok(self.errors)
    }

    pub(super) fn out(&mut self, bytes: &[u8]) {
        self.stdout.extend_from_slice(bytes);
        self.stdout.push(b'\n');
    }

    pub(super) fn error(&self, text: impl Into<Vec<u8>>) {
        self.notices.error(text);
    }

    pub(super) fn plain(&self, text: impl Into<Vec<u8>>) {
        self.notices.push(Notice::Plain(text.into()));
    }

    pub(super) fn describe(&self, oid: &Oid) -> Vec<u8> {
        let mut text = oid.to_string().into_bytes();
        if let Some(name) = self.names.as_ref().and_then(|names| names.get(oid)) {
            text.extend_from_slice(b" (");
            text.extend_from_slice(name);
            text.push(b')');
        }
        text
    }

    pub(super) fn put_name(&mut self, oid: Oid, name: Vec<u8>) {
        if let Some(names) = &mut self.names {
            names.entry(oid).or_insert(name);
        }
    }

    pub(super) fn objerror(&mut self, oid: &Oid, kind: Option<ObjectKind>, text: &str) {
        self.errors |= ERROR_OBJECT;
        let mut line = b"error in ".to_vec();
        line.extend_from_slice(self.printable_type(oid, kind).as_bytes());
        line.push(b' ');
        line.extend_from_slice(&self.describe(oid));
        line.extend_from_slice(b": ");
        line.extend_from_slice(text.as_bytes());
        self.plain(line);
    }

    pub(super) fn printable_type(&self, oid: &Oid, kind: Option<ObjectKind>) -> &'static str {
        if let Some(kind) = kind {
            return kind.name();
        }
        match self.odb.info(oid) {
            Ok(Some(info)) => info.kind.name(),
            _ => "unknown",
        }
    }

    pub(super) fn state(&mut self, oid: &Oid) -> &mut State {
        self.states.entry(*oid).or_default()
    }

    pub(super) fn known_state(&self, oid: &Oid) -> Option<&State> {
        self.states.get(oid)
    }

    pub(super) fn lookup(&mut self, oid: &Oid, kind: ObjectKind) -> Option<Oid> {
        let state = self.states.entry(*oid).or_default();
        match state.kind {
            None => {
                state.kind = Some(kind);
                Some(*oid)
            }
            Some(existing) if existing == kind => Some(*oid),
            Some(existing) => {
                let text = format!("object {oid} is a {}, not a {}", existing.name(), kind.name());
                self.notices.error(text);
                None
            }
        }
    }

    pub(super) fn is_promised(&mut self, oid: &Oid) -> Result<bool> {
        if self.promised.is_none() {
            let objects = if crate::promisor::has_remote(self.repository)? {
                crate::promisor::promisor_objects(&self.odb)?
            } else {
                HashSet::new()
            };
            self.promised = Some(objects);
        }
        Ok(self.promised.as_ref().is_some_and(|objects| objects.contains(oid)))
    }
}

pub(super) fn read_object(odb: &Odb, oid: &Oid) -> Result<Option<Object>> {
    match odb.read(oid) {
        Ok(found) => Ok(found),
        Err(ReadError::Corrupt(_)) => Ok(None),
        Err(ReadError::Failed(error)) => Err(error),
    }
}
