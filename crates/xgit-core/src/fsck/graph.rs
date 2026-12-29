//! Object checks, `fsck_walk`, reachability, dangling objects and index reachability.

use std::collections::HashMap;
use std::os::unix::ffi::OsStrExt as _;

use crate::cache_tree::CacheTree;
use crate::commit_object::Headers;
use crate::error::message;
use crate::fsck_object::{Problem, RawEntries};
use crate::index::{Index, Stage};
use crate::object::ObjectKind;
use crate::odb::{Notice, Notices, Object, Tag};
use crate::oid::Oid;
use crate::{Error, Result};

use super::loose::{loose_entries, object_directories};
use super::pack::enumerate_pack_objects;
use super::refs::worktrees;
use super::{Run, Snapshot, State, ERROR_OBJECT, ERROR_REACHABLE, ERROR_REFS};

fn describe_with(names: Option<&HashMap<Oid, Vec<u8>>>, oid: &Oid) -> Vec<u8> {
    let mut text = oid.to_string().into_bytes();
    if let Some(name) = names.and_then(|names| names.get(oid)) {
        text.extend_from_slice(b" (");
        text.extend_from_slice(name);
        text.push(b')');
    }
    text
}

pub(super) fn report_content(
    notices: &Notices,
    names: Option<&HashMap<Oid, Vec<u8>>>,
    oid: &Oid,
    type_name: &str,
    problem: &Problem<'_>,
) -> bool {
    let mut line = Vec::new();
    if problem.msg_type == crate::fsck_object::MsgType::Warn {
        line.extend_from_slice(b"warning in ");
    } else {
        line.extend_from_slice(b"error in ");
    }
    line.extend_from_slice(type_name.as_bytes());
    line.push(b' ');
    line.extend_from_slice(&describe_with(names, oid));
    line.extend_from_slice(b": ");
    line.extend_from_slice(problem.id.name().as_bytes());
    line.extend_from_slice(b": ");
    line.extend_from_slice(problem.message);
    notices.push(Notice::Plain(line));
    problem.msg_type != crate::fsck_object::MsgType::Warn
}

impl Run<'_> {
    pub(super) fn fsck_object_buffer(
        &mut self,
        oid: &Oid,
        kind: ObjectKind,
        _size: u64,
        data: Option<&[u8]>,
    ) -> Result<bool> {
        let parsed = match kind {
            ObjectKind::Blob | ObjectKind::Tree => true,
            ObjectKind::Commit => self.parse_commit_for_scan(oid, data.unwrap_or_default())?,
            ObjectKind::Tag => self.parse_tag_for_scan(oid, data.unwrap_or_default())?,
        };
        if !parsed {
            let line = message([&oid.to_string() as _, &": object corrupt or missing" as _]);
            self.error(line);
            self.errors |= ERROR_OBJECT;
            return Ok(true);
        }
        {
            let state = self.state(oid);
            if let Some(known) = state.kind.filter(|known| *known != kind) {
                let line = format!("object {oid} is a {}, not a {}", known.name(), kind.name());
                self.notices.error(line);
                self.errors |= ERROR_OBJECT;
                return Ok(true);
            }
            state.kind = Some(kind);
            state.has_obj = true;
            state.seen = true;
            state.reachable = false;
        }
        if self.flags.verbose {
            let mut line = b"Checking ".to_vec();
            line.extend_from_slice(kind.name().as_bytes());
            line.push(b' ');
            line.extend_from_slice(&self.describe(oid));
            self.plain(line);
        }
        let walk = self.walk_children(oid, kind, data, false)?;
        if walk != 0 {
            self.objerror(oid, Some(kind), "broken links");
        }
        let names = self.names.clone();
        let notices = self.notices.clone();
        let mut report = |problem: &Problem<'_>| report_content(&notices, names.as_ref(), oid, kind.name(), problem);
        let failed = self.checker.check(oid, kind, data, &mut report)?;
        if failed {
            self.errors |= ERROR_OBJECT;
        }
        if kind == ObjectKind::Commit && !failed {
            let content = data.unwrap_or_default();
            if let Ok(mut headers) = Headers::parse(oid, content)
                && self.apply_shallow_grafts(oid, &mut headers).is_ok()
                && headers.parents.is_empty()
                && self.flags.show_root
            {
                let mut line = b"root ".to_vec();
                line.extend_from_slice(&self.describe(oid));
                self.out(&line);
            }
        }
        if kind == ObjectKind::Tag
            && self.flags.show_tags
            && !failed
            && let Some(Ok(Some(tag))) = data.map(|bytes| Tag::parse(oid, bytes))
        {
            let mut line = b"tagged ".to_vec();
            line.extend_from_slice(tag.kind.name().as_bytes());
            line.push(b' ');
            line.extend_from_slice(&self.describe(&tag.target));
            line.extend_from_slice(b" (");
            line.extend_from_slice(&tag.name);
            line.extend_from_slice(b") in ");
            line.extend_from_slice(&self.describe(oid));
            self.out(&line);
        }
        Ok(failed)
    }

    fn apply_shallow_grafts(&self, oid: &Oid, headers: &mut Headers) -> Result<()> {
        let grafts = crate::shallow::Grafts::new(self.repository, self.environment, self.directory);
        match grafts.apply(oid, headers) {
            Ok(()) | Err(Error::Unsupported(_)) => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn parse_commit_for_scan(&mut self, oid: &Oid, data: &[u8]) -> Result<bool> {
        let hash = self.odb.hash();
        let hex_len = hash.hex_len();
        let tree_entry_len = hex_len + 5;
        if data.len() <= tree_entry_len + 1 || !data.starts_with(b"tree ") || data[tree_entry_len] != b'\n' {
            self.error(format!("bogus commit object {oid}"));
            return Ok(false);
        }
        let Some(tree) = Oid::from_hex(hash, &data[5..5 + hex_len]) else {
            self.error(format!("bad tree pointer in commit {oid}"));
            return Ok(false);
        };
        if self.lookup(&tree, ObjectKind::Tree).is_none() {
            self.error(format!("bad tree pointer {tree} in commit {oid}"));
            return Ok(false);
        }
        let parent_entry_len = hex_len + 7;
        let mut rest = &data[tree_entry_len + 1..];
        let mut parents = Vec::new();
        while rest.len() > parent_entry_len && rest.starts_with(b"parent ") {
            if rest.len() <= parent_entry_len + 1
                || Oid::from_hex(hash, &rest[7..7 + hex_len]).is_none()
                || rest[parent_entry_len] != b'\n'
            {
                self.error(format!("bad parents in commit {oid}"));
                return Ok(false);
            }
            let Some(parent) = Oid::from_hex(hash, &rest[7..7 + hex_len]) else {
                self.error(format!("bad parents in commit {oid}"));
                return Ok(false);
            };
            parents.push(parent);
            rest = &rest[parent_entry_len + 1..];
        }
        let mut headers = Headers { tree, parents, date: 0 };
        self.apply_shallow_grafts(oid, &mut headers)?;
        for parent in &headers.parents {
            if self.lookup(parent, ObjectKind::Commit).is_none() {
                self.error(format!("bad parent {parent} in commit {oid}"));
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn parse_tag_for_scan(&mut self, oid: &Oid, data: &[u8]) -> Result<bool> {
        match Tag::parse(oid, data) {
            Ok(Some(tag)) => {
                if self.lookup(&tag.target, tag.kind).is_none() {
                    let line = message([
                        &"bad tag pointer to " as _,
                        &tag.target.to_string() as _,
                        &" in " as _,
                        &oid.to_string() as _,
                    ]);
                    self.error(line);
                    return Ok(false);
                }
                Ok(true)
            }
            Ok(None) => Ok(false),
            Err(error @ Error::Fatal(_)) => {
                if let Error::Fatal(text) = error {
                    self.error(text);
                }
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }
}

fn walk_mode_is_gitlink(mode: u32) -> bool {
    mode & 0o170000 == 0o160000
}

fn walk_mode_kind(mode: u32) -> Option<ObjectKind> {
    match mode & 0o170000 {
        0o040000 => Some(ObjectKind::Tree),
        0o100000 | 0o120000 => Some(ObjectKind::Blob),
        _ => None,
    }
}

impl Run<'_> {
    pub(super) fn mark_object_reachable(&mut self, oid: &Oid) -> Result<()> {
        let _ = self.mark_object(Some(oid), None, None)?;
        Ok(())
    }

    pub(super) fn mark_object(
        &mut self,
        oid: Option<&Oid>,
        expected: Option<ObjectKind>,
        parent: Option<Oid>,
    ) -> Result<i32> {
        let Some(oid) = oid else {
            let Some(parent) = parent else { return Ok(1) };
            self.broken_link(&parent, expected, None);
            return Ok(1);
        };
        if let Some(expected_kind) = expected {
            let actual = self.known_state(oid).and_then(|state| state.kind);
            if let Some(actual) = actual
                && actual != expected_kind
                && let Some(parent) = parent
            {
                let parent_kind = self.known_state(&parent).and_then(|state| state.kind);
                self.objerror(&parent, parent_kind, "wrong object type in link");
            }
        }
        let has_obj = {
            let state = self.state(oid);
            if state.reachable {
                return Ok(0);
            }
            state.reachable = true;
            state.has_obj
        };
        if self.is_promised(oid)? {
            return Ok(0);
        }
        if !has_obj {
            if let Some(parent) = parent {
                let exists = match self.odb.exists(oid) {
                    Ok(exists) => exists,
                    Err(crate::odb::ReadError::Corrupt(_)) => true,
                    Err(crate::odb::ReadError::Failed(error)) => return Err(error),
                };
                if !exists {
                    self.broken_link(&parent, expected, Some(oid));
                    self.errors |= ERROR_REACHABLE;
                }
            }
            return Ok(1);
        }
        self.pending.push_back(*oid);
        Ok(0)
    }

    fn broken_link(&mut self, parent: &Oid, expected: Option<ObjectKind>, child: Option<&Oid>) {
        let parent_kind = self.known_state(parent).and_then(|state| state.kind);
        let parent_type = self.printable_type(parent, parent_kind).to_string();
        let parent_desc = self.describe(parent);
        let child_type = match expected {
            Some(kind) => kind.name().to_string(),
            None => match child {
                Some(oid) => self
                    .printable_type(oid, self.known_state(oid).and_then(|state| state.kind))
                    .to_string(),
                None => "unknown".to_string(),
            },
        };
        let child_desc = match child {
            Some(oid) => self.describe(oid),
            None => b"unknown".to_vec(),
        };
        let mut line = format!("broken link from {parent_type:>7} ").into_bytes();
        line.extend_from_slice(&parent_desc);
        line.extend_from_slice(format!("\n              to {child_type:>7} ").as_bytes());
        line.extend_from_slice(&child_desc);
        self.out(&line);
        self.errors |= ERROR_REACHABLE;
    }

    fn edge(&mut self, child: &Oid, expected: ObjectKind, parent: &Oid, reachable: bool) -> Result<i32> {
        let looked = self.lookup(child, expected);
        if !reachable {
            return Ok(match looked {
                Some(child) => {
                    self.state(&child).used = true;
                    0
                }
                None => 1,
            });
        }
        match looked {
            Some(child) => self.mark_object(Some(&child), Some(expected), Some(*parent)),
            None => self.mark_object(None, Some(expected), Some(*parent)),
        }
    }

    fn load_for_walk(&mut self, oid: &Oid, kind: ObjectKind) -> Result<Option<Object>> {
        match self.odb.read(oid) {
            Ok(Some(object)) => {
                if object.kind != kind {
                    self.error(format!("Object {oid} not a {}", kind.name()));
                    return Ok(None);
                }
                Ok(Some(object))
            }
            Ok(None) => {
                self.error(format!("Could not read {oid}"));
                Ok(None)
            }
            Err(crate::odb::ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
            Err(crate::odb::ReadError::Failed(error)) => Err(error),
        }
    }

    pub(super) fn walk_children(
        &mut self,
        oid: &Oid,
        kind: ObjectKind,
        data: Option<&[u8]>,
        reachable: bool,
    ) -> Result<i32> {
        if kind == ObjectKind::Blob {
            return Ok(0);
        }
        if let Some(bytes) = data {
            return self.walk_data(oid, kind, bytes, reachable);
        }
        let Some(object) = self.load_for_walk(oid, kind)? else { return Ok(-1) };
        self.walk_data(oid, kind, &object.data, reachable)
    }

    fn walk_data(&mut self, oid: &Oid, kind: ObjectKind, bytes: &[u8], reachable: bool) -> Result<i32> {
        match kind {
            ObjectKind::Blob => Ok(0),
            ObjectKind::Tree => self.walk_tree(oid, bytes, reachable),
            ObjectKind::Commit => self.walk_commit(oid, bytes, reachable),
            ObjectKind::Tag => self.walk_tag(oid, bytes, reachable),
        }
    }

    fn walk_tag(&mut self, oid: &Oid, bytes: &[u8], reachable: bool) -> Result<i32> {
        let tag = match Tag::parse(oid, bytes) {
            Ok(Some(tag)) => tag,
            Ok(None) => return Ok(-1),
            Err(Error::Fatal(text)) => {
                self.error(text);
                return Ok(-1);
            }
            Err(error) => return Err(error),
        };
        if let Some(name) = self.names.as_ref().and_then(|names| names.get(oid)).cloned() {
            self.put_name(tag.target, name);
        }
        self.edge(&tag.target, tag.kind, oid, reachable)
    }

    fn walk_commit(&mut self, oid: &Oid, bytes: &[u8], reachable: bool) -> Result<i32> {
        self.prepare_commit_graph()?;
        let mut headers = match Headers::parse(oid, bytes) {
            Ok(headers) => headers,
            Err(Error::Fatal(text)) => {
                self.error(text);
                return Ok(-1);
            }
            Err(error) => return Err(error),
        };
        self.apply_shallow_grafts(oid, &mut headers)?;
        let name = self.names.as_ref().and_then(|names| names.get(oid)).cloned();
        if let Some(name) = &name {
            let mut tree_name = name.clone();
            tree_name.push(b':');
            self.put_name(headers.tree, tree_name);
        }
        let mut result = self.edge(&headers.tree, ObjectKind::Tree, oid, reachable)?;
        if result < 0 {
            return Ok(result);
        }
        let mut generation = 0_usize;
        let mut name_prefix_len = 0_usize;
        if let Some(name) = &name {
            let mut len = name.len();
            if len > 0 && name[len - 1] == b'^' {
                generation = 1;
                name_prefix_len = len - 1;
            } else {
                let mut power = 1_usize;
                while len > 0 && name[len - 1].is_ascii_digit() {
                    generation = generation.saturating_add(
                        power.saturating_mul(usize::from(name[len - 1] - b'0')),
                    );
                    power = power.saturating_mul(10);
                    len -= 1;
                }
                if power > 1 && len > 0 && name[len - 1] == b'~' {
                    name_prefix_len = len - 1;
                } else {
                    generation = 0;
                    name_prefix_len = len;
                }
            }
        }
        let mut counter = 0_usize;
        for parent in &headers.parents {
            let first = counter == 0;
            counter += 1;
            if let Some(name) = &name {
                let child_name = if !first {
                    let mut child = name.clone();
                    child.extend_from_slice(format!("^{counter}").as_bytes());
                    child
                } else if generation > 0 {
                    let mut child = name[..name_prefix_len].to_vec();
                    child.extend_from_slice(format!("~{}", generation + 1).as_bytes());
                    child
                } else {
                    let mut child = name.clone();
                    child.push(b'^');
                    child
                };
                self.put_name(*parent, child_name);
            }
            let child = self.edge(parent, ObjectKind::Commit, oid, reachable)?;
            if child < 0 {
                return Ok(child);
            }
            if result == 0 {
                result = child;
            }
        }
        Ok(result)
    }

    fn walk_tree(&mut self, oid: &Oid, bytes: &[u8], reachable: bool) -> Result<i32> {
        let hash = self.odb.hash();
        let name = self.names.as_ref().and_then(|names| names.get(oid)).cloned();
        let mut result = 0_i32;
        let entries = RawEntries::new(bytes, hash);
        for decoded in entries {
            let entry = match decoded {
                Ok(entry) => entry,
                Err(_) => return Ok(-1),
            };
            if walk_mode_is_gitlink(entry.mode) {
                continue;
            }
            let Some(kind) = walk_mode_kind(entry.mode) else {
                let line = message([
                    &"in tree " as _,
                    &self.describe(oid) as _,
                    &": entry " as _,
                    &entry.name as _,
                    &format!(" has bad mode {:06o}", entry.mode) as _,
                ]);
                self.error(line);
                return Ok(-1);
            };
            let looked = self.lookup(&entry.oid, kind);
            if let Some(parent_name) = &name
                && looked.is_some()
            {
                let mut child_name = parent_name.clone();
                child_name.extend_from_slice(entry.name);
                if entry.is_directory() {
                    child_name.push(b'/');
                }
                self.put_name(entry.oid, child_name);
            }
            let child = if reachable {
                match looked {
                    Some(child) => self.mark_object(Some(&child), Some(kind), Some(*oid))?,
                    None => self.mark_object(None, Some(kind), Some(*oid))?,
                }
            } else {
                match looked {
                    Some(child) => {
                        self.state(&child).used = true;
                        0
                    }
                    None => 1,
                }
            };
            if child < 0 {
                return Ok(child);
            }
            if result == 0 {
                result = child;
            }
        }
        Ok(result)
    }
}

impl Run<'_> {
    fn prepare_commit_graph(&mut self) -> Result<()> {
        if self.commit_graph_prepared {
            return Ok(());
        }
        self.commit_graph_prepared = true;
        let mut object_dirs = vec![self.odb.directory().0.to_path_buf()];
        object_dirs.extend(self.odb.alternates());
        let _ = crate::commit_graph::prepare_commit_graph(
            self.repository,
            self.environment,
            &self.refs,
            &self.notices,
            &object_dirs,
        )?;
        Ok(())
    }

    pub(super) fn verify_commit_graphs(&mut self, full: bool) -> Result<bool> {
        if !self.repository.config.flag("core.commitgraph")?.unwrap_or(true) {
            return Ok(false);
        }
        let settings = crate::commit_graph::ReaderSettings::from_config(&self.repository.config)?;
        let directories = object_directories(self);
        let object_dirs: Vec<std::path::PathBuf> =
            directories.iter().map(|(actual, _)| actual.clone()).collect();
        let hash = self.odb.hash();
        let progress = self
            .flags
            .show_progress
            .unwrap_or_else(|| std::io::IsTerminal::is_terminal(&std::io::stderr()));
        let mut errors = false;
        for (index, (actual, _)) in directories.into_iter().enumerate() {
            if index > 0 && !full {
                break;
            }
            let opened = crate::commit_graph::open_for_verify(
                &actual,
                &object_dirs,
                hash,
                &settings,
                &self.notices,
            )?;
            let Some(graph) = opened.graph else {
                if opened.opened {
                    errors = true;
                }
                continue;
            };
            let status = crate::commit_graph::verify(
                &graph,
                crate::commit_graph::VerifyFlags { shallow: false, progress },
                &self.odb,
                self.environment,
                &self.notices,
                &mut self.stderr,
            )?;
            if status != 0 || opened.incomplete {
                errors = true;
            }
            if opened.incomplete {
                self.notices.error("one or more commit-graph chain files could not be loaded");
            }
        }
        Ok(errors)
    }

    pub(super) fn process_refs(&mut self, snapshot: &Snapshot, include_reflogs: bool) -> Result<()> {
        for (name, oid) in &snapshot.refs {
            let object = match self.odb.read(oid) {
                Ok(Some(object)) => object,
                Ok(None) => continue,
                Err(crate::odb::ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                Err(crate::odb::ReadError::Failed(error)) => return Err(error),
            };
            {
                let state = self.state(oid);
                state.kind.get_or_insert(object.kind);
                state.used = true;
            }
            self.put_name(*oid, name.clone());
            self.mark_object_reachable(oid)?;
        }
        if include_reflogs {
            let names = crate::reflog::expire::all_reflog_names(self.repository, &self.refs, false)?;
            for name in names {
                let Some(log) = self.refs.reflog(&name)? else { continue };
                for entry in &log.entries {
                    if snapshot.now != 0 && entry.time > snapshot.now {
                        continue;
                    }
                    if self.flags.verbose {
                        let line = format!("Checking reflog {}->{}", entry.old, entry.new);
                        self.plain(line);
                    }
                    self.handle_reflog_oid(&name, &entry.old, 0)?;
                    self.handle_reflog_oid(&name, &entry.new, entry.time)?;
                }
            }
        }
        if self.default_refs == 0 {
            self.plain("notice: No default references");
            self.flags.show_unreachable = false;
        }
        Ok(())
    }

    fn handle_reflog_oid(&mut self, refname: &[u8], oid: &Oid, timestamp: i64) -> Result<()> {
        if oid.is_null() {
            return Ok(());
        }
        let has_obj = self.known_state(oid).is_some_and(|state| state.has_obj);
        if has_obj {
            if timestamp != 0 {
                let mut name = refname.to_vec();
                name.extend_from_slice(format!("@{{{timestamp}}}").as_bytes());
                self.put_name(*oid, name);
            }
            self.state(oid).used = true;
            self.mark_object_reachable(oid)?;
        } else if !self.is_promised(oid)? {
            let line = message([
                &refname as _,
                &": invalid reflog entry " as _,
                &oid.to_string() as _,
            ]);
            self.error(line);
            self.errors |= ERROR_REACHABLE;
        }
        Ok(())
    }

    pub(super) fn enumerate_all(&mut self) -> Result<()> {
        let mut oids = Vec::new();
        for (actual, display) in object_directories(self) {
            loose_entries(self, &actual, &display, &mut |entry| {
                if let Some(oid) = entry.oid {
                    oids.push(oid);
                }
            });
        }
        enumerate_pack_objects(self, &mut |oid| oids.push(oid));
        for oid in oids {
            self.state(&oid).has_obj = true;
        }
        Ok(())
    }

    pub(super) fn check_indexes(&mut self) -> Result<()> {
        for wt in worktrees(self.repository)? {
            let actual = wt.git_dir.join("index");
            let display = wt.display_git_dir.join("index");
            let display_bytes = display.as_os_str().as_encoded_bytes().to_vec();
            let hash = self.odb.hash();
            let index = match Index::read(&actual, hash, &self.notices) {
                Ok(index) => index,
                Err(error @ (Error::Fatal(_) | Error::Failed { .. })) => {
                    let text = match error {
                        Error::Fatal(text) | Error::Failed { message: text, .. } => text,
                        _ => Vec::new(),
                    };
                    self.error(text);
                    self.errors |= ERROR_OBJECT;
                    continue;
                }
                Err(error) => return Err(error),
            };
            if let Err(error) = index.verify_order() {
                let text = match error {
                    Error::Fatal(text) | Error::Failed { message: text, .. } => text,
                    other => return Err(other),
                };
                self.error(text);
                self.errors |= ERROR_OBJECT;
                continue;
            }
            for entry in index.entries() {
                if entry.mode.bits() & 0o170000 == 0o160000 {
                    continue;
                }
                let Some(oid) = self.lookup(&entry.oid, ObjectKind::Blob) else { continue };
                self.state(&oid).used = true;
                let mut name = if wt.is_current {
                    Vec::new()
                } else {
                    let mut prefix = display_bytes.clone();
                    prefix.push(b':');
                    prefix
                };
                if wt.is_current {
                    name.push(b':');
                }
                name.extend_from_slice(&entry.path);
                self.put_name(oid, name);
                self.mark_object_reachable(&oid)?;
            }
            if let Some(data) = index.extension(*b"TREE")
                && let Some(tree) = CacheTree::read(data, hash)?
            {
                self.check_cache_tree(&tree, &display_bytes)?;
            }
            if let Some(records) = index.resolved_conflicts() {
                let mut conflicts = Vec::new();
                for (path, record) in records {
                    let mut stages = Vec::new();
                    for (at, stage) in Stage::UNMERGED.into_iter().enumerate() {
                        if let Some((mode, oid)) = record.stage(stage) {
                            stages.push((at, mode, oid));
                        }
                    }
                    conflicts.push((path.to_vec(), stages));
                }
                for (path, stages) in conflicts {
                    for (at, mode, oid) in stages {
                        if mode & 0o170000 != 0o100000 {
                            continue;
                        }
                        let present = match self.odb.read_verified(&oid) {
                            Ok(Some(_)) => true,
                            Ok(None) | Err(crate::odb::ReadError::Corrupt(_)) => false,
                            Err(crate::odb::ReadError::Failed(error)) => return Err(error),
                        };
                        if !present {
                            let line = message([
                                &oid.to_string() as _,
                                &": invalid sha1 pointer in resolve-undo of " as _,
                                &display_bytes as _,
                            ]);
                            self.error(line);
                            self.errors |= ERROR_REFS;
                            continue;
                        }
                        self.state(&oid).used = true;
                        let mut name = format!(":({at}):").into_bytes();
                        name.extend_from_slice(&path);
                        self.put_name(oid, name);
                        self.mark_object_reachable(&oid)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn check_cache_tree(&mut self, tree: &CacheTree, index_path: &[u8]) -> Result<bool> {
        if self.flags.verbose {
            let mut line = b"Checking cache tree of ".to_vec();
            line.extend_from_slice(index_path);
            self.plain(line);
        }
        let mut failed = false;
        if tree.entry_count() >= 0 {
            let oid = tree.oid();
            let found = match self.odb.read_verified(&oid) {
                Ok(Some(object)) => Some(object),
                Ok(None) | Err(crate::odb::ReadError::Corrupt(_)) => None,
                Err(crate::odb::ReadError::Failed(error)) => return Err(error),
            };
            let Some(object) = found else {
                let line = message([
                    &oid.to_string() as _,
                    &": invalid sha1 pointer in cache-tree of " as _,
                    &index_path as _,
                ]);
                self.error(line);
                self.errors |= ERROR_REFS;
                return Ok(true);
            };
            {
                let state = self.state(&oid);
                state.kind.get_or_insert(object.kind);
                state.used = true;
            }
            self.put_name(oid, b":".to_vec());
            self.mark_object_reachable(&oid)?;
            if object.kind != ObjectKind::Tree {
                self.objerror(&oid, Some(object.kind), "non-tree in cache-tree");
                failed = true;
            }
        }
        for (_, child) in tree.children() {
            failed |= self.check_cache_tree(child, index_path)?;
        }
        Ok(failed)
    }

    fn traverse_reachable(&mut self) -> Result<()> {
        while let Some(oid) = self.pending.pop_back() {
            let mut kind = self.known_state(&oid).and_then(|state| state.kind);
            if kind.is_none() {
                let object = match self.odb.read(&oid) {
                    Ok(object) => object,
                    Err(crate::odb::ReadError::Corrupt(text)) => {
                        self.error(text);
                        self.errors |= ERROR_OBJECT;
                        continue;
                    }
                    Err(crate::odb::ReadError::Failed(error)) => return Err(error),
                };
                if let Some(object) = object {
                    kind = Some(object.kind);
                    self.state(&oid).kind = Some(object.kind);
                }
            }
            let Some(kind) = kind else { continue };
            let result = self.walk_children(&oid, kind, None, true)?;
            let _ = result;
        }
        Ok(())
    }

    pub(super) fn check_connectivity(&mut self) -> Result<()> {
        self.traverse_reachable()?;
        if self.flags.connectivity_only && (self.flags.show_dangling || self.flags.write_lost_and_found) {
            let mut oids = Vec::new();
            for (actual, display) in object_directories(self) {
                loose_entries(self, &actual, &display, &mut |entry| {
                    if let Some(oid) = entry.oid {
                        oids.push(oid);
                    }
                });
            }
            enumerate_pack_objects(self, &mut |oid| oids.push(oid));
            for oid in oids {
                let Some(state) = self.known_state(&oid).cloned() else { continue };
                if !state.has_obj || state.reachable {
                    continue;
                }
                let kind = match state.kind {
                    Some(kind) => Some(kind),
                    None => match self.odb.info(&oid) {
                        Ok(Some(info)) => Some(info.kind),
                        _ => None,
                    },
                };
                if let Some(kind) = kind {
                    self.state(&oid).kind = Some(kind);
                    let _ = self.walk_children(&oid, kind, None, false)?;
                }
            }
        }
        let mut all: Vec<Oid> = self.states.keys().copied().collect();
        all.sort();
        for oid in all {
            let Some(state) = self.known_state(&oid).cloned() else { continue };
            if self.flags.verbose {
                let mut line = b"Checking ".to_vec();
                line.extend_from_slice(&self.describe(&oid));
                self.plain(line);
            }
            if state.reachable {
                self.check_reachable_object(&oid, &state)?;
            } else {
                self.check_unreachable_object(&oid, &state)?;
            }
        }
        Ok(())
    }

    fn check_reachable_object(&mut self, oid: &Oid, state: &State) -> Result<()> {
        if state.has_obj {
            return Ok(());
        }
        if self.is_promised(oid)? {
            return Ok(());
        }
        if self.odb.packed(oid).unwrap_or(false) {
            return Ok(());
        }
        let type_name = self.printable_type(oid, state.kind);
        let mut line = format!("missing {type_name} ").into_bytes();
        line.extend_from_slice(&self.describe(oid));
        self.out(&line);
        self.errors |= ERROR_REACHABLE;
        Ok(())
    }

    fn check_unreachable_object(&mut self, oid: &Oid, state: &State) -> Result<()> {
        if !state.has_obj {
            return Ok(());
        }
        let type_name = self.printable_type(oid, state.kind);
        let described = self.describe(oid);
        if self.flags.show_unreachable {
            let mut line = format!("unreachable {type_name} ").into_bytes();
            line.extend_from_slice(&described);
            self.out(&line);
            return Ok(());
        }
        if !state.used {
            if self.flags.show_dangling {
                let mut line = format!("dangling {type_name} ").into_bytes();
                line.extend_from_slice(&described);
                self.out(&line);
            }
            if self.flags.write_lost_and_found {
                self.write_lost_and_found(oid, state.kind, &described)?;
            }
        }
        Ok(())
    }

    fn write_lost_and_found(&mut self, oid: &Oid, kind: Option<ObjectKind>, described: &[u8]) -> Result<()> {
        let kind = match kind {
            Some(kind) => kind,
            None => match self.odb.info(oid) {
                Ok(Some(info)) => info.kind,
                _ => return Ok(()),
            },
        };
        let subdir = if kind == ObjectKind::Commit { "commit" } else { "other" };
        let directory = self.repository.git_dir.join("lost-found").join(subdir);
        if std::fs::create_dir_all(&directory).is_err() {
            self.error("could not create lost-found");
            return Ok(());
        }
        let path = directory.join(std::ffi::OsStr::from_bytes(described));
        if kind == ObjectKind::Blob {
            let object = match self.odb.read(oid) {
                Ok(Some(object)) => object,
                Ok(None) => return Ok(()),
                Err(crate::odb::ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                Err(crate::odb::ReadError::Failed(error)) => return Err(error),
            };
            std::fs::write(&path, &object.data).map_err(|error| Error::io("could not write", &path, &error))?;
        } else {
            let mut content = described.to_vec();
            content.push(b'\n');
            std::fs::write(&path, content).map_err(|error| Error::io("could not write", &path, &error))?;
        }
        Ok(())
    }
}
