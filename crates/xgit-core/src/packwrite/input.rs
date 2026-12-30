//! Reading the object list from standard input: plain object names and revisions.

use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::{BufRead, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use crate::environment::Environment;
use crate::error::message;
use crate::interrupt::{create_temporary, finish_temporary};
use crate::list_objects::{self, TraversalSink};
use crate::object::ObjectKind;
use crate::odb::ReadError;
use crate::oid::{HashKind, Oid};
use crate::repository::Repository;
use crate::revwalk::RevCommit;
use crate::revwalk::{Revision, SHOWN, UNINTERESTING};
use crate::tempfile::random_suffix;
use crate::{Error, Result};

use super::BitmapWrite;
use super::Missing;
use super::PackWrite;
use super::sparse;

pub(super) fn read_line(input: &mut dyn BufRead) -> Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    let count = input.read_until(b'\n', &mut line).map_err(|error| {
        Error::fatal(format!("read error on standard input: {}", error))
    })?;
    if count == 0 {
        return Ok(None);
    }
    if line.last() == Some(&b'\n') {
        line.pop();
    }
    Ok(Some(line))
}

impl PackWrite<'_> {
    pub(super) fn read_object_list(&mut self) -> Result<()> {
        while let Some(line) = read_line(&mut *self.input)? {
            if line.starts_with(b"-") {
                let Some(oid) = parse_oid(&line[1..], self.hash) else {
                    let text = format!("expected edge object ID, got garbage:\n {}\n", String::from_utf8_lossy(&line));
                    return Err(Error::fatal(text));
                };
                self.add_preferred_base(&oid);
                continue;
            }
            let Some(oid) = parse_oid(&line, self.hash) else {
                let text = format!("expected object ID, got garbage:\n {}\n", String::from_utf8_lossy(&line));
                return Err(Error::fatal(text));
            };
            let path = if line.len() > self.hash.hex_len() && line[self.hash.hex_len()] == b' ' {
                &line[self.hash.hex_len() + 1..]
            } else {
                b"".as_slice()
            };
            self.add_preferred_base_object(path)?;
            self.add_object_entry(oid, None, path, false)?;
        }
        Ok(())
    }

    pub(super) fn read_revisions(&mut self) -> Result<()> {
        let thin = self.options.thin;
        let shallow = self.options.shallow;
        let sparse_mode = self.options.sparse;
        let missing = self.options.missing;
        let exclude_promisor = self.options.exclude_promisor_objects;
        let best_effort = self.options.exclude_promisor_best_effort;
        let mut lines: Vec<Vec<u8>> = Vec::new();
        while let Some(line) = read_line(&mut *self.input)? {
            if line.is_empty() {
                break;
            }
            lines.push(line);
        }
        let mut shallow_oids: Vec<Oid> = Vec::new();
        for line in &lines {
            let Some(rest) = line.strip_prefix(b"--shallow ") else { continue };
            if rest.len() != self.hash.hex_len() {
                return Err(not_object_name(rest));
            }
            let Some(oid) = Oid::from_hex(self.hash, rest) else {
                return Err(not_object_name(rest));
            };
            shallow_oids.push(oid);
        }
        let mut revision_environment = self.environment.clone();
        let _temporary = if shallow_oids.is_empty() {
            None
        } else {
            let mut ends = existing_shallow_ends(self.repository, self.environment, self.directory, self.hash)?;
            for oid in &shallow_oids {
                if !ends.contains(oid) {
                    ends.push(*oid);
                }
            }
            let path = write_shallow_file(&ends, self.hash)?;
            revision_environment.set("GIT_SHALLOW_FILE", OsString::from(path.clone()));
            Some(TemporaryShallow(path))
        };
        let mut revision = Revision::new(
            self.odb,
            self.repository,
            &revision_environment,
            self.directory,
            self.refs,
            &self.repository.config,
        );
        {
            let options = revision.options_mut();
            options.tree_objects = true;
            options.blob_objects = true;
            options.tag_objects = true;
            options.edge_hint = thin;
            options.edge_hint_aggressive = thin && shallow;
            options.topo_order = self.options.delta_islands;
            options.filter = self.options.filter.clone();
            options.filter_given = self.options.filter.is_some();
            options.unpacked = self.options.rev_list_unpacked;
            options.exclude_promisor_objects = exclude_promisor;
            if missing != Missing::Error || best_effort {
                options.do_not_die_on_missing_objects = true;
            }
        }
        if self.options.rev_list_all {
            revision.add_all_refs(0)?;
        }
        if self.options.rev_list_reflog {
            self.add_reflog_refs(&mut revision)?;
        }
        if self.options.rev_list_index {
            revision.add_indexed_objects(0)?;
        }
        let mut flags = 0u32;
        let mut uninteresting_roots: Vec<Oid> = Vec::new();
        for line in &lines {
            if line.starts_with(b"-") {
                if line == b"--not" {
                    flags ^= UNINTERESTING;
                    self.write_bitmap_index = BitmapWrite::No;
                    continue;
                }
                if line.starts_with(b"--shallow ") {
                    continue;
                }
                let mut text = b"not a rev '".to_vec();
                text.extend_from_slice(line);
                text.push(b'\'');
                return Err(Error::Fatal(text));
            }
            if !revision.add_revision_arg(line, flags)? {
                let mut text = b"bad revision '".to_vec();
                text.extend_from_slice(line);
                text.push(b'\'');
                return Err(Error::Fatal(text));
            }
            if flags & UNINTERESTING != 0 {
                let direct = if line.len() == self.hash.hex_len() {
                    Oid::from_hex(self.hash, line)
                } else {
                    None
                };
                let resolved = match direct {
                    Some(oid) => Some(oid),
                    None => revision.resolve_committish(line)?,
                };
                if let Some(oid) = resolved {
                    uninteresting_roots.push(oid);
                }
            }
        }
        if self.options.use_bitmap_index != Some(false)
            && !self.options.shallow
            && (self.options.thin || crate::trace2::enabled())
        {
            let mut wants: Vec<Oid> = Vec::new();
            let mut haves: Vec<Oid> = Vec::new();
            for oid in revision.pending_oids() {
                if revision.flags_of(&oid) & UNINTERESTING != 0 {
                    haves.push(oid);
                } else {
                    wants.push(oid);
                }
            }
            let boundary =
                crate::bitmap::boundary_traversal(self.environment, &self.repository.config)?;
            let roots = crate::bitmap::walk_bitmap_roots(
                self.odb,
                self.repository,
                &wants,
                &haves,
                boundary,
            )?;
            if let Some(walk) = &roots {
                walk.trace(self.repository);
            }
            self.bitmap_roots = roots;
        }
        if self.options.delta_islands {
            self.load_delta_islands()?;
        }
        revision
            .prepare()
            .map_err(|_| Error::fatal("revision walk setup failed"))?;
        for oid in &uninteresting_roots {
            if !sparse_mode
                && let Some(tree) = revision.tree_of(oid)
            {
                revision.mark_tree_uninteresting_public(tree)?;
            }
            if thin && shallow && revision.flags_of(oid) & SHOWN == 0 {
                revision.set_flags(*oid, SHOWN);
                self.add_preferred_base(oid);
            }
        }
        if thin && shallow {
            for commit in revision.prepared_commits().to_vec() {
                if revision.flags_of(&commit) & UNINTERESTING != 0 {
                    self.add_preferred_base(&commit);
                }
            }
        }
        if self.options.path_walk && self.path_walk_revisions(&mut revision, &uninteresting_roots)? {
            return Ok(());
        }
        let (odb, hash) = (self.odb, self.hash);
        let mut sink = RevisionSink { packer: self, missing, exclude_promisor, best_effort };
        if sparse_mode {
            sparse::mark_edges_sparse(&mut revision, &mut sink, odb, hash, &uninteresting_roots)?;
        } else {
            list_objects::mark_edges_uninteresting(&mut revision, &mut sink)?;
        }
        list_objects::traverse_commit_list_filtered(&mut revision, &mut sink, false)?;
        Ok(())
    }

    fn add_reflog_refs(&mut self, revision: &mut Revision<'_>) -> Result<()> {
        let names = self.refs.reflog_names()?;
        for name in names {
            let Some(log) = self.refs.reflog(&name)? else { continue };
            for entry in log.entries {
                for oid in [entry.old, entry.new] {
                    if oid.is_null() {
                        continue;
                    }
                    let hex = oid.to_string();
                    let _ = revision.add_revision_arg(hex.as_bytes(), 0);
                }
            }
        }
        Ok(())
    }
}

pub(super) struct RevisionSink<'p, 'a> {
    pub packer: &'p mut PackWrite<'a>,
    pub missing: Missing,
    pub exclude_promisor: bool,
    pub best_effort: bool,
}

impl RevisionSink<'_, '_> {
    fn skip_missing(&self, oid: &Oid) -> Result<bool> {
        let exists = self.packer.odb.exists(oid).map_err(Error::from)?;
        if exists {
            return Ok(false);
        }
        match self.missing {
            Missing::AllowAny => Ok(true),
            Missing::AllowPromisor => crate::promisor::is_promisor_object(self.packer.odb, oid),
            Missing::Error => {
                if self.best_effort {
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
        }
    }

    fn in_promisor_pack(&self, oid: &Oid) -> bool {
        self.packer
            .packs
            .list
            .iter()
            .any(|pack| pack.promisor && pack.holds(oid).is_some())
    }
}

impl TraversalSink for RevisionSink<'_, '_> {
    fn show_commit(&mut self, commit: &RevCommit) -> Result<()> {
        if self.skip_missing(&commit.oid)? {
            return Ok(());
        }
        if (self.exclude_promisor || self.best_effort) && self.in_promisor_pack(&commit.oid) {
            return Ok(());
        }
        self.packer.add_object_entry(commit.oid, Some(ObjectKind::Commit), b"", false)?;
        if self.packer.write_bitmap_index != BitmapWrite::No {
            self.packer.bitmap_commits.push(commit.oid);
        }
        if self.packer.islands.is_some() {
            let (oid, tree, parents) = (commit.oid, commit.tree, commit.parents.clone());
            self.packer.propagate_island_marks(&oid, &tree, &parents);
        }
        Ok(())
    }

    fn show_object(&mut self, oid: Oid, kind: ObjectKind, path: &[u8]) -> Result<()> {
        if self.skip_missing(&oid)? {
            return Ok(());
        }
        if (self.exclude_promisor || self.best_effort) && self.in_promisor_pack(&oid) {
            return Ok(());
        }
        self.packer.add_preferred_base_object(path)?;
        self.packer.add_object_entry(oid, Some(kind), path, false)?;
        if self.packer.islands.is_some() {
            self.packer.record_tree_depth(&oid, path);
        }
        Ok(())
    }

    fn show_edge(&mut self, oid: Oid) -> Result<()> {
        self.packer.add_preferred_base(&oid);
        Ok(())
    }

    fn trace_skip_tree(&mut self, _path: &[u8]) -> Result<()> {
        Ok(())
    }
}

fn not_object_name(rest: &[u8]) -> Error {
    let mut text = b"not an object name '".to_vec();
    text.extend_from_slice(rest);
    text.push(b'\'');
    Error::Fatal(text)
}

fn existing_shallow_ends(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    hash: HashKind,
) -> Result<Vec<Oid>> {
    let path = match environment.get("GIT_SHALLOW_FILE") {
        Some(value) if value.is_empty() => None,
        Some(value) => Some(directory.join(value)),
        None => Some(repository.common_dir.join("shallow")),
    };
    let Some(path) = path else { return Ok(Vec::new()) };
    let text = match std::fs::read(&path) {
        Ok(text) => text,
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {
            return Ok(Vec::new());
        }
        Err(error) => return Err(Error::io("cannot read", &path, &error)),
    };
    text.split_inclusive(|byte| *byte == b'\n')
        .flat_map(|line| line.chunks(1023))
        .map(|line| {
            let id = line.get(..hash.hex_len()).and_then(|hex| Oid::from_hex(hash, hex));
            id.ok_or_else(|| Error::Fatal(message([&"bad shallow line: " as _, &line as _])))
        })
        .collect()
}

fn write_shallow_file(ends: &[Oid], _hash: HashKind) -> Result<PathBuf> {
    let path = std::env::temp_dir().join(format!("xgit-shallow-{}-{}", std::process::id(), random_suffix()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true).mode(0o600);
    let mut file = create_temporary(&path, || options.open(&path))
        .map_err(|error| Error::io("unable to create", &path, &error))?;
    for oid in ends {
        writeln!(file, "{oid}").map_err(|error| Error::io("write error on", &path, &error))?;
    }
    drop(file);
    Ok(path)
}

struct TemporaryShallow(PathBuf);

impl Drop for TemporaryShallow {
    fn drop(&mut self) {
        let _ = finish_temporary(&self.0, || std::fs::remove_file(&self.0));
    }
}

pub(super) fn parse_oid(text: &[u8], hash: crate::oid::HashKind) -> Option<Oid> {
    text.get(..hash.hex_len()).and_then(|hex| Oid::from_hex(hash, hex))
}

#[allow(dead_code)]
fn _error_from_read(error: ReadError) -> Error {
    Error::from(error)
}
