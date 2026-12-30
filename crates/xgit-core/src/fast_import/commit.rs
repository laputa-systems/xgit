//! Commit, tag, reset and alias commands, and resolving `from`/`merge`/commit-ish names.

use std::io::Write as _;

use crate::error::message;
use crate::object::ObjectKind;
use crate::object_name::{Answer, ObjectNames, Options as NameOptions};
use crate::oid::Oid;
use crate::refname::{self, RefNameOptions};
use crate::{Error, Result};

use super::options::SignMode;
use super::parse::full_hex_oid;
use super::sign::{SignatureData, finalize_commit_buffer};
use super::tree::convert_num_notes_to_fanout;
use super::{Branch, Engine, Tag, MAX_PACK_ID};

impl Engine<'_> {
    pub(super) fn new_branch_value(&mut self, name: Vec<u8>) -> Result<Branch> {
        if self.branches.contains_key(&name) {
            return Err(Error::fatal(message([
                &"invalid attempt to create duplicate branch: " as _,
                &name as _,
            ])));
        }
        let options = RefNameOptions { allow_onelevel: true, refspec_pattern: false };
        if !refname::check_refname_format(&name, options) {
            return Err(Error::fatal(message([
                &"branch name doesn't conform to Git standards: " as _,
                &name as _,
            ])));
        }
        self.branch_count += 1;
        Ok(Branch::new(name))
    }

    pub(super) fn resolve_objectish(&self, text: &[u8]) -> Result<Option<Oid>> {
        if let Some(oid) = full_hex_oid(self.hash, text) {
            return Ok(Some(oid));
        }
        let names = ObjectNames::new(self.repository, self.environment, &self.directory, self.refs, self.odb)
            .without_id_warnings();
        match names.resolve(text, &NameOptions::default()) {
            Ok(Answer::Found(named)) => Ok(Some(named.oid)),
            Err(error @ Error::Unsupported(_)) => Err(error),
            Ok(_) | Err(_) => Ok(None),
        }
    }

    pub(super) fn parse_new_commit(&mut self, name: Vec<u8>) -> Result<()> {
        let branch = match self.branches.remove(&name) {
            Some(branch) => branch,
            None => self.new_branch_value(name.clone())?,
        };
        let mut branch = branch;
        let result = self.parse_new_commit_body(&mut branch);
        if result.is_ok() {
            self.branches.insert(name, branch);
        }
        result
    }

    fn parse_new_commit_body(&mut self, b: &mut Branch) -> Result<()> {
        self.read_next_command()?;
        self.parse_mark()?;
        self.parse_original_identifier()?;
        let mut author: Option<Vec<u8>> = None;
        if let Some(v) = self.command_buf.strip_prefix(b"author ").map(|rest| rest.to_vec()) {
            author = Some(self.parse_ident(&v)?);
            self.read_next_command()?;
        }
        let mut committer: Option<Vec<u8>> = None;
        if let Some(v) = self.command_buf.strip_prefix(b"committer ").map(|rest| rest.to_vec()) {
            committer = Some(self.parse_ident(&v)?);
            self.read_next_command()?;
        }
        let Some(committer) = committer else {
            return Err(Error::fatal("expected committer but didn't get one"));
        };
        let mut sig_sha1 = SignatureData::default();
        let mut sig_sha256 = SignatureData::default();
        while let Some(v) = self.command_buf.strip_prefix(b"gpgsig ").map(|rest| rest.to_vec()) {
            let mode = self.options.signed_commit_mode.clone();
            match mode {
                SignMode::Abort => {
                    return Err(Error::fatal(
                        "encountered signed commit; use --signed-commits=<mode> to handle it",
                    ));
                }
                SignMode::WarnStrip => {
                    self.warning(b"stripping a commit signature")?;
                    self.discard_one_signature()?;
                }
                SignMode::Strip => self.discard_one_signature()?,
                SignMode::WarnVerbatim => {
                    self.warning(b"importing a commit signature verbatim")?;
                    let sig = self.parse_one_signature(&v)?;
                    self.store_imported_signature(&mut sig_sha1, &mut sig_sha256, sig)?;
                }
                SignMode::Verbatim
                | SignMode::StripIfInvalid
                | SignMode::SignIfInvalid(_)
                | SignMode::AbortIfInvalid => {
                    let sig = self.parse_one_signature(&v)?;
                    self.store_imported_signature(&mut sig_sha1, &mut sig_sha256, sig)?;
                }
            }
            self.read_next_command()?;
        }
        let mut encoding: Option<Vec<u8>> = None;
        if let Some(v) = self.command_buf.strip_prefix(b"encoding ").map(|rest| rest.to_vec()) {
            encoding = Some(v);
            self.read_next_command()?;
        }
        let mut msg = Vec::new();
        self.parse_data(0, &mut msg)?;
        self.read_next_command()?;
        self.parse_from(b)?;
        let merge_list = self.parse_merge()?;
        if b.tree.tree.is_none() {
            self.load_tree(&mut b.tree)?;
        }
        if !b.active {
            b.active = true;
            self.branch_load_count += 1;
        }
        let mut prev_fanout = convert_num_notes_to_fanout(b.num_notes);
        while !self.command_buf.is_empty() {
            let line = self.command_buf.clone();
            if let Some(v) = line.strip_prefix(b"M ") {
                self.file_change_m(v, b)?;
            } else if let Some(v) = line.strip_prefix(b"D ") {
                self.file_change_d(v, b)?;
            } else if let Some(v) = line.strip_prefix(b"R ") {
                self.file_change_cr(v, b, true)?;
            } else if let Some(v) = line.strip_prefix(b"C ") {
                self.file_change_cr(v, b, false)?;
            } else if let Some(v) = line.strip_prefix(b"N ") {
                self.note_change_n(v, b, &mut prev_fanout)?;
            } else if line == b"deleteall" {
                self.file_change_deleteall(b);
            } else if let Some(v) = line.strip_prefix(b"ls ") {
                self.parse_ls_in_branch(v, b)?;
            } else if let Some(v) = line.strip_prefix(b"cat-blob ") {
                self.parse_cat_blob(v.to_vec())?;
            } else {
                self.unread_command = true;
                break;
            }
            if !self.read_next_command()? {
                break;
            }
        }
        let new_fanout = convert_num_notes_to_fanout(b.num_notes);
        if new_fanout != prev_fanout {
            b.num_notes = self.change_note_fanout(&mut b.tree, new_fanout)?;
        }
        self.store_tree(&mut b.tree)?;
        let tree_oid = b.tree.oid.ok_or_else(|| Error::fatal("branch tree was not stored"))?;
        let mut new_data = Vec::new();
        writeln!(&mut new_data, "tree {tree_oid}").ok();
        if let Some(parent) = b.oid {
            writeln!(&mut new_data, "parent {parent}").ok();
        }
        for parent in &merge_list {
            writeln!(&mut new_data, "parent {parent}").ok();
        }
        let author = author.unwrap_or_else(|| committer.clone());
        new_data.extend_from_slice(b"author ");
        new_data.extend_from_slice(&author);
        new_data.push(b'\n');
        new_data.extend_from_slice(b"committer ");
        new_data.extend_from_slice(&committer);
        new_data.push(b'\n');
        if let Some(encoding) = &encoding {
            new_data.extend_from_slice(b"encoding ");
            new_data.extend_from_slice(encoding);
            new_data.push(b'\n');
        }
        let mode = self.options.signed_commit_mode.clone();
        let has_signature = sig_sha1.hash_algo.is_some() || sig_sha256.hash_algo.is_some();
        if matches!(
            mode,
            SignMode::StripIfInvalid | SignMode::SignIfInvalid(_) | SignMode::AbortIfInvalid
        ) && has_signature
        {
            self.handle_commit_signature_if_invalid(&mut new_data, &sig_sha1, &sig_sha256, &msg, mode)?;
        } else {
            finalize_commit_buffer(&mut new_data, Some(&sig_sha1), Some(&sig_sha256), &msg);
        }
        let (oid, duplicate) = self.store_object(ObjectKind::Commit, &new_data, self.next_mark)?;
        if !duplicate {
            b.pack_id = self.pack_id;
        }
        b.oid = Some(oid);
        b.last_commit = self.object_count_by_type[0];
        Ok(())
    }

    fn store_imported_signature(
        &mut self,
        sig_sha1: &mut SignatureData,
        sig_sha256: &mut SignatureData,
        sig: SignatureData,
    ) -> Result<()> {
        match sig.hash_algo.as_deref() {
            Some(b"sha1") => self.store_signature(sig_sha1, sig, b"SHA-1"),
            Some(b"sha256") => self.store_signature(sig_sha256, sig, b"SHA-256"),
            _ => Err(Error::fatal("parse_one_signature() returned unknown hash algo")),
        }
    }

    pub(super) fn parse_objectish(&mut self, b: &mut Branch, objectish: &[u8]) -> Result<bool> {
        let old_tree_oid = b.tree.oid;
        if objectish == b.name.as_slice() {
            return Err(Error::fatal(message([
                &"can't create a branch from itself: " as _,
                &b.name as _,
            ])));
        }
        if let Some(source) = self.branches.get(objectish) {
            b.oid = source.oid;
            b.tree.oid = source.tree.oid;
            b.tree.previous = None;
        } else if objectish.first() == Some(&b':') {
            let mark = self.parse_mark_ref_eol(objectish)?;
            let oid = self.find_mark(mark)?;
            let kind = self.objects.get(&oid).map(|record| record.kind);
            if kind != Some(ObjectKind::Commit) {
                return Err(Error::fatal(format!("mark :{mark} not a commit")));
            }
            if b.oid != Some(oid) {
                b.oid = Some(oid);
                let data = self.objects.get(&oid).and_then(|record| record.data.clone());
                if let Some(data) = data {
                    self.parse_from_commit(b, Some(&data), oid)?;
                } else {
                    self.parse_from_existing(b)?;
                }
            }
        } else if let Some(oid) = self.resolve_objectish(objectish)? {
            if oid.is_null() {
                b.oid = None;
                self.parse_from_existing(b)?;
                b.delete = true;
            } else {
                b.oid = Some(oid);
                self.parse_from_existing(b)?;
            }
        } else {
            return Err(Error::fatal(message([
                &"invalid ref name or SHA1 expression: " as _,
                &objectish as _,
            ])));
        }
        if b.tree.tree.is_some() && old_tree_oid != b.tree.oid {
            b.tree.tree = None;
            b.tree.previous = None;
        }
        self.read_next_command()?;
        Ok(true)
    }

    pub(super) fn parse_from(&mut self, b: &mut Branch) -> Result<bool> {
        let Some(from) = self.command_buf.strip_prefix(b"from ").map(|rest| rest.to_vec()) else {
            return Ok(false);
        };
        self.parse_objectish(b, &from)
    }

    pub(super) fn parse_objectish_with_prefix(&mut self, b: &mut Branch, prefix: &[u8]) -> Result<bool> {
        let Some(base) = self.command_buf.strip_prefix(prefix).map(|rest| rest.to_vec()) else {
            return Ok(false);
        };
        self.parse_objectish(b, &base)
    }

    pub(super) fn parse_merge(&mut self) -> Result<Vec<Oid>> {
        let mut list = Vec::new();
        while let Some(from) = self.command_buf.strip_prefix(b"merge ").map(|rest| rest.to_vec()) {
            let oid = if let Some(branch) = self.branches.get(&from) {
                branch.oid.unwrap_or_else(|| Oid::null(self.hash))
            } else if from.first() == Some(&b':') {
                let mark = self.parse_mark_ref_eol(&from)?;
                let oid = self.find_mark(mark)?;
                let kind = self.objects.get(&oid).map(|record| record.kind);
                if kind != Some(ObjectKind::Commit) {
                    return Err(Error::fatal(format!("mark :{mark} not a commit")));
                }
                oid
            } else if let Some(oid) = self.resolve_objectish(&from)? {
                match self.read_peeled_commit(&oid)? {
                    Some((commit_oid, data)) if data.len() >= self.hash.hex_len() + 6 => commit_oid,
                    _ => {
                        return Err(Error::fatal(message([
                            &"not a valid commit: " as _,
                            &from as _,
                        ])));
                    }
                }
            } else {
                return Err(Error::fatal(message([
                    &"invalid ref name or SHA1 expression: " as _,
                    &from as _,
                ])));
            };
            list.push(oid);
            self.read_next_command()?;
        }
        Ok(list)
    }

    pub(super) fn parse_from_commit(&self, b: &mut Branch, data: Option<&[u8]>, oid: Oid) -> Result<()> {
        let Some(data) = data else {
            return Err(Error::fatal(format!("not a valid commit: {oid}")));
        };
        if data.len() < self.hash.hex_len() + 6 {
            return Err(Error::fatal(format!("not a valid commit: {oid}")));
        }
        if !data.starts_with(b"tree ") {
            return Err(Error::fatal(format!("the commit {oid} is corrupt")));
        }
        let Some(tree) = data.get(5..5 + self.hash.hex_len()).and_then(|hex| Oid::from_hex(self.hash, hex)) else {
            return Err(Error::fatal(format!("the commit {oid} is corrupt")));
        };
        b.tree.oid = Some(tree);
        b.tree.previous = None;
        Ok(())
    }

    pub(super) fn parse_from_existing(&mut self, b: &mut Branch) -> Result<()> {
        let Some(oid) = b.oid else {
            b.tree.oid = None;
            b.tree.previous = None;
            return Ok(());
        };
        if oid.is_null() {
            b.tree.oid = None;
            b.tree.previous = None;
            return Ok(());
        }
        match self.read_peeled_commit(&oid)? {
            Some((commit_oid, data)) => {
                b.oid = Some(commit_oid);
                self.parse_from_commit(b, Some(&data), commit_oid)?;
            }
            None => return Err(Error::fatal(format!("not a valid commit: {oid}"))),
        }
        Ok(())
    }

    pub(super) fn parse_new_tag(&mut self, name: Vec<u8>) -> Result<()> {
        self.read_next_command()?;
        self.parse_mark()?;
        let Some(from) = self.command_buf.strip_prefix(b"from ").map(|rest| rest.to_vec()) else {
            return Err(self.command_error(&[b"expected 'from' command, got '"]));
        };
        let (oid, kind) = if let Some(branch) = self.branches.get(&from) {
            let Some(oid) = branch.oid else {
                return Err(Error::fatal("can't tag an empty branch."));
            };
            (oid, ObjectKind::Commit)
        } else if from.first() == Some(&b':') {
            let mark = self.parse_mark_ref_eol(&from)?;
            let oid = self.find_mark(mark)?;
            let kind = self
                .objects
                .get(&oid)
                .map(|record| record.kind)
                .or(self.object_kind(&oid)?)
                .ok_or_else(|| Error::fatal(format!("not a valid object: {}", String::from_utf8_lossy(&from))))?;
            (oid, kind)
        } else if let Some(oid) = self.resolve_objectish(&from)? {
            let kind = if let Some(record) = self.objects.get(&oid) {
                Some(record.kind)
            } else {
                self.object_kind(&oid)?
            };
            let Some(kind) = kind else {
                return Err(Error::fatal(message([&"not a valid object: " as _, &from as _])));
            };
            (oid, kind)
        } else {
            return Err(Error::fatal(message([
                &"invalid ref name or SHA1 expression: " as _,
                &from as _,
            ])));
        };
        self.read_next_command()?;
        self.parse_original_identifier()?;
        let mut tagger: Option<Vec<u8>> = None;
        if let Some(v) = self.command_buf.strip_prefix(b"tagger ").map(|rest| rest.to_vec()) {
            tagger = Some(self.parse_ident(&v)?);
            self.read_next_command()?;
        }
        let mut msg = Vec::new();
        self.parse_data(0, &mut msg)?;
        let mut data = Vec::new();
        data.extend_from_slice(format!("object {oid}\ntype {}\ntag ", kind.name()).as_bytes());
        data.extend_from_slice(&name);
        data.push(b'\n');
        if let Some(tagger) = &tagger {
            data.extend_from_slice(b"tagger ");
            data.extend_from_slice(tagger);
            data.push(b'\n');
        }
        self.handle_tag_signature(&data, &mut msg, &name)?;
        data.push(b'\n');
        data.extend_from_slice(&msg);
        let (tag_oid, duplicate) = self.store_object(ObjectKind::Tag, &data, self.next_mark)?;
        let pack_id = if duplicate { MAX_PACK_ID } else { self.pack_id };
        self.tags.push(Tag { name, oid: tag_oid, pack_id });
        Ok(())
    }

    pub(super) fn parse_reset_branch(&mut self, name: Vec<u8>) -> Result<()> {
        let mut branch = match self.branches.remove(&name) {
            Some(mut branch) => {
                branch.oid = None;
                branch.tree.oid = None;
                branch.tree.tree = None;
                branch.tree.previous = None;
                branch
            }
            None => self.new_branch_value(name.clone())?,
        };
        let result = (|| -> Result<()> {
            self.read_next_command()?;
            self.parse_from(&mut branch)?;
            if branch.delete
                && let Some(tag_name) = branch.name.strip_prefix(b"refs/tags/").map(|rest| rest.to_vec())
            {
                self.tags.retain(|tag| tag.name != tag_name);
            }
            if !self.command_buf.is_empty() {
                self.unread_command = true;
            }
            Ok(())
        })();
        if result.is_ok() {
            self.branches.insert(name, branch);
        }
        result
    }

    pub(super) fn parse_alias(&mut self) -> Result<()> {
        self.input.skip_optional_lf()?;
        self.read_next_command()?;
        self.parse_mark()?;
        if self.next_mark == 0 {
            return Err(self.command_error(&[b"expected 'mark' command, got "]));
        }
        let mut branch = Branch::new(Vec::new());
        if !self.parse_objectish_with_prefix(&mut branch, b"to ")? {
            return Err(self.command_error(&[b"expected 'to' command, got "]));
        }
        let Some(oid) = branch.oid else {
            return Err(Error::fatal("alias target has no object"));
        };
        if !self.objects.contains_key(&oid) {
            return Err(Error::fatal(format!("object not found: {oid}")));
        }
        let mark = self.next_mark;
        self.insert_mark(mark, oid);
        Ok(())
    }
}

