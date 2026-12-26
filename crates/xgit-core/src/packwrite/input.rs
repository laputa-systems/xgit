//! Reading the object list from standard input: plain object names and revisions.

use std::io::BufRead;

use crate::list_objects::{self, TraversalSink};
use crate::object::ObjectKind;
use crate::odb::ReadError;
use crate::oid::Oid;
use crate::revwalk::RevCommit;
use crate::revwalk::{Revision, UNINTERESTING};
use crate::{Error, Result};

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
        let stdin = std::io::stdin();
        let mut input = stdin.lock();
        while let Some(line) = read_line(&mut input)? {
            if line.starts_with(b"-") {
                let Some(oid) = parse_oid(&line[1..], self.hash) else {
                    let text = format!("expected edge object ID, got garbage:\n {}", String::from_utf8_lossy(&line));
                    return Err(Error::fatal(text));
                };
                self.add_preferred_base(&oid);
                continue;
            }
            let Some(oid) = parse_oid(&line, self.hash) else {
                let text = format!("expected object ID, got garbage:\n {}", String::from_utf8_lossy(&line));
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
        let mut revision = Revision::new(
            self.odb,
            self.repository,
            self.environment,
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
        if exclude_promisor {
            let promises: Vec<Vec<crate::oid::Oid>> = self
                .packs
                .list
                .iter()
                .filter(|pack| pack.promisor)
                .map(|pack| (0..pack.index.len()).filter_map(|at| pack.index.oid(at)).collect())
                .collect();
            for oids in promises {
                for oid in oids {
                    revision.set_flags(oid, UNINTERESTING);
                }
            }
        }
        let mut flags = 0u32;
        let stdin = std::io::stdin();
        let mut input = stdin.lock();
        while let Some(line) = read_line(&mut input)? {
            if line.is_empty() {
                break;
            }
            if line.starts_with(b"-") {
                if line == b"--not" {
                    flags ^= UNINTERESTING;
                    continue;
                }
                if let Some(rest) = line.strip_prefix(b"--shallow ") {
                    if Oid::from_hex(self.hash, rest).is_none() {
                        let text = format!("not an object name '{}'", String::from_utf8_lossy(rest));
                        return Err(Error::fatal(text));
                    }
                    return Err(Error::unsupported("a shallow boundary on standard input"));
                }
                let text = format!("not a rev '{}'", String::from_utf8_lossy(&line));
                return Err(Error::fatal(text));
            }
            if !revision.add_revision_arg(&line, flags)? {
                let text = format!("bad revision '{}'", String::from_utf8_lossy(&line));
                return Err(Error::fatal(text));
            }
        }
        revision
            .prepare()
            .map_err(|_| Error::fatal("revision walk setup failed"))?;
        if sparse_mode {
            sparse::mark_edges_sparse(&mut revision, self.odb, self.hash)?;
        }
        if thin && shallow {
            for commit in revision.prepared_commits().to_vec() {
                if revision.flags_of(&commit) & UNINTERESTING != 0 {
                    self.add_preferred_base(&commit);
                }
            }
        }
        let mut sink = RevisionSink { packer: self, missing, exclude_promisor, best_effort };
        if !sparse_mode {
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
    fn skip_missing(&self, oid: &Oid, kind: ObjectKind) -> Result<bool> {
        let exists = self.packer.odb.exists(oid).map_err(Error::from)?;
        if exists {
            return Ok(false);
        }
        match self.missing {
            Missing::AllowAny => Ok(true),
            Missing::AllowPromisor => Ok(kind != ObjectKind::Commit || self.is_promisor(oid)),
            Missing::Error => {
                if self.best_effort {
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
        }
    }

    fn is_promisor(&self, oid: &Oid) -> bool {
        self.packer
            .packs
            .list
            .iter()
            .any(|pack| pack.promisor && pack.holds(oid).is_some())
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
        if self.skip_missing(&commit.oid, ObjectKind::Commit)? {
            return Ok(());
        }
        if (self.exclude_promisor || self.best_effort) && self.in_promisor_pack(&commit.oid) {
            return Ok(());
        }
        self.packer.add_object_entry(commit.oid, Some(ObjectKind::Commit), b"", false)?;
        Ok(())
    }

    fn show_object(&mut self, oid: Oid, kind: ObjectKind, path: &[u8]) -> Result<()> {
        if self.skip_missing(&oid, kind)? {
            return Ok(());
        }
        if (self.exclude_promisor || self.best_effort) && self.in_promisor_pack(&oid) {
            return Ok(());
        }
        self.packer.add_preferred_base_object(path)?;
        self.packer.add_object_entry(oid, Some(kind), path, false)?;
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

pub(super) fn parse_oid(text: &[u8], hash: crate::oid::HashKind) -> Option<Oid> {
    text.get(..hash.hex_len()).and_then(|hex| Oid::from_hex(hash, hex))
}

#[allow(dead_code)]
fn _error_from_read(error: ReadError) -> Error {
    Error::from(error)
}
