//! Marking the objects that pruning must keep, and pruning `.git/shallow`.
//!
//! Ported from upstream `reachable.c`, `list-objects.c`, `revision.c` root collection,
//! `pack-mtimes.c` and the pruning half of `shallow.c`.

use std::collections::{BTreeSet, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use crate::commit_object::Headers as CommitHeaders;
use crate::config::Config;
use crate::ctype;
use crate::environment::Environment;
use crate::error::message;
use crate::index::{FullIndex, Index, Stage};
use crate::lockfile::{Lock, LockOptions};
use crate::object::ObjectKind;
use crate::odb::{Notices, Odb, ReadError, Tag};
use crate::oid::Oid;
use crate::packidx::PackIndex;
use crate::permissions::Sharing;
use crate::refs::{Refs, Resolution, Target};
use crate::repository::Repository;
use crate::run_command::{ChildProcess, Stream};
use crate::shallow::Grafts;
use crate::tree::{self, Mode};
use crate::{Error, Result};

/// Where a traversal reports the objects it has marked.
pub trait ProgressSink {
    fn start(&mut self) -> Result<()> {
        Ok(())
    }
    fn update(&mut self, value: u64);
    fn stop(&mut self) {}
}

/// What [`Reachability`] keeps alive.
#[derive(Clone, Copy, Debug)]
pub struct Settings {
    pub mark_reflogs: bool,
    /// Also keep objects newer than this time, and those named by `gc.recentObjectsHook`.
    pub mark_recent: Option<u64>,
    pub exclude_promisor_objects: bool,
}

#[derive(Clone, Copy)]
struct Root {
    oid: Oid,
    kind: ObjectKind,
}

/// The roots of one repository and the objects reachable from them.
pub struct Reachability<'a> {
    odb: &'a Odb,
    repository: &'a Repository,
    environment: &'a Environment,
    directory: &'a Path,
    refs: &'a Refs,
    config: &'a Config,
    settings: Settings,
    roots: Vec<Root>,
    seen: Option<HashSet<Oid>>,
    progress: Option<Box<dyn ProgressSink + 'a>>,
}

impl<'a> Reachability<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        odb: &'a Odb,
        repository: &'a Repository,
        environment: &'a Environment,
        directory: &'a Path,
        refs: &'a Refs,
        config: &'a Config,
        settings: Settings,
        progress: Option<Box<dyn ProgressSink + 'a>>,
    ) -> Self {
        Self {
            odb,
            repository,
            environment,
            directory,
            refs,
            config,
            settings,
            roots: Vec::new(),
            seen: None,
            progress,
        }
    }

    /// Adds an object named on the command line, parsed now as `parse_object_or_die`.
    pub fn add_root(&mut self, oid: Oid, name: &[u8]) -> Result<()> {
        let kind = parse_object_or_die(self.odb, &oid, Some(name))?;
        self.roots.push(Root { oid, kind });
        Ok(())
    }

    /// Whether the object was marked reachable. The first call performs the traversal.
    pub fn contains(&mut self, oid: &Oid) -> Result<bool> {
        self.prepare()?;
        Ok(self.seen.as_ref().is_some_and(|seen| seen.contains(oid)))
    }

    /// Marks everything reachable once.
    pub fn prepare(&mut self) -> Result<()> {
        if self.seen.is_some() {
            return Ok(());
        }
        let mut progress = self.progress.take();
        if let Some(progress) = progress.as_mut() {
            progress.start()?;
        }
        let outcome = self.prepare_once(&mut progress);
        match outcome {
            Ok(seen) => {
                if let Some(progress) = progress.as_mut() {
                    progress.stop();
                }
                self.seen = Some(seen);
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    fn prepare_once<'p>(&self, progress: &mut Option<Box<dyn ProgressSink + 'p>>) -> Result<HashSet<Oid>> {
        let mut seen = HashSet::new();
        let mut promisor = HashSet::new();
        if self.settings.exclude_promisor_objects && self.odb.has_promisor_remote() {
            self.collect_promisor_objects(&mut promisor)?;
            seen.extend(promisor.iter().copied());
        }
        let mut queue: Vec<Root> = self.roots.clone();
        self.add_index_roots(&mut queue)?;
        self.add_ref_roots(&mut queue)?;
        self.add_head_roots(&mut queue)?;
        self.add_rebase_roots(&mut queue)?;
        if self.settings.mark_reflogs {
            self.add_reflog_roots(&mut queue)?;
        }
        let mut count = 0u64;
        self.walk(queue, &mut seen, false, &promisor, &mut count, progress)?;
        if let Some(timestamp) = self.settings.mark_recent {
            let recent = self.recent_roots(timestamp, &seen, &promisor)?;
            self.walk(recent, &mut seen, true, &promisor, &mut count, progress)?;
        }
        if let Some(progress) = progress.as_mut() {
            progress.update(count);
        }
        Ok(seen)
    }
}

fn parse_object_or_die(odb: &Odb, oid: &Oid, name: Option<&[u8]>) -> Result<ObjectKind> {
    if let Some(kind) = parse_object_gently(odb, oid)? {
        return Ok(kind);
    }
    let label: Vec<u8> = match name {
        Some(name) => name.to_vec(),
        None => oid.to_string().into_bytes(),
    };
    Err(Error::Fatal(message([&"unable to parse object: " as _, &label as _])))
}

fn parse_object_gently(odb: &Odb, oid: &Oid) -> Result<Option<ObjectKind>> {
    let object = match odb.read_verified(oid) {
        Ok(Some(object)) => object,
        Ok(None) => return Ok(None),
        Err(ReadError::Corrupt(_)) => return Ok(None),
        Err(ReadError::Failed(error)) => return Err(error),
    };
    match object.kind {
        ObjectKind::Blob => Ok(Some(ObjectKind::Blob)),
        ObjectKind::Tree => Ok(Some(ObjectKind::Tree)),
        ObjectKind::Commit => match CommitHeaders::parse(oid, &object.data) {
            Ok(_) => Ok(Some(ObjectKind::Commit)),
            Err(error) => {
                report_parse_error(odb.notices(), &error);
                Ok(None)
            }
        },
        ObjectKind::Tag => match Tag::parse(oid, &object.data) {
            Ok(Some(_)) => Ok(Some(ObjectKind::Tag)),
            Ok(None) => Ok(None),
            Err(error) => {
                report_parse_error(odb.notices(), &error);
                Ok(None)
            }
        },
    }
}

fn report_parse_error(notices: &Notices, error: &Error) {
    if let Error::Fatal(text) = error {
        notices.error(text.clone());
    }
}

fn bump<'p>(count: &mut u64, progress: &mut Option<Box<dyn ProgressSink + 'p>>) {
    *count += 1;
    if *count & 1023 == 0
        && let Some(progress) = progress.as_mut()
    {
        progress.update(*count);
    }
}

struct Worktree {
    id: Option<Vec<u8>>,
    git_dir: PathBuf,
    is_current: bool,
}

impl Reachability<'_> {
    fn worktrees(&self) -> Vec<Worktree> {
        let main_current = self.repository.git_dir == self.repository.common_dir;
        let mut trees = vec![Worktree {
            id: None,
            git_dir: self.repository.common_dir.clone(),
            is_current: main_current,
        }];
        let linked = self.repository.common_dir.join("worktrees");
        let mut ids: Vec<Vec<u8>> = Vec::new();
        if let Ok(entries) = fs::read_dir(&linked) {
            for entry in entries.flatten() {
                if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    continue;
                }
                let gitdir = entry.path().join("gitdir");
                if !fs::read(&gitdir).is_ok_and(|text| !text.is_empty()) {
                    continue;
                }
                ids.push(entry.file_name().as_bytes().to_vec());
            }
        }
        ids.sort();
        for id in ids {
            let dir = linked.join(OsStr::from_bytes(&id));
            let is_current = self.repository.git_dir == dir
                || fs::canonicalize(&dir).is_ok_and(|dir| dir == self.repository.git_dir);
            trees.push(Worktree { id: Some(id), git_dir: dir, is_current });
        }
        trees
    }

    fn add_index_roots(&self, queue: &mut Vec<Root>) -> Result<()> {
        let current = Index::path(self.repository, self.environment, self.directory);
        let index = Index::read_with_sparsity(
            self.repository,
            self.environment,
            self.odb,
            &current,
            FullIndex::Required,
        )?;
        self.add_index_objects(&index, queue);
        for tree in self.worktrees() {
            if tree.is_current {
                continue;
            }
            let path = tree.git_dir.join("index");
            let index = Index::read_with_sparsity(
                self.repository,
                self.environment,
                self.odb,
                &path,
                FullIndex::Required,
            )?;
            self.add_index_objects(&index, queue);
        }
        Ok(())
    }

    fn add_index_objects(&self, index: &Index, queue: &mut Vec<Root>) {
        for entry in index.entries() {
            if entry.mode == Mode::GITLINK {
                continue;
            }
            queue.push(Root { oid: entry.oid, kind: ObjectKind::Blob });
        }
        if let Some(data) = index.extension(*b"TREE")
            && let Ok(Some(tree)) = crate::cache_tree::CacheTree::read(data, self.odb.hash())
        {
            add_cache_tree(&tree, queue);
        }
        if let Some(records) = index.resolved_conflicts() {
            for (_, record) in records {
                for stage in [Stage::Base, Stage::Ours, Stage::Theirs] {
                    let Some((mode, oid)) = record.stage(stage) else { continue };
                    if mode & 0o170_000 != 0o100_000 {
                        continue;
                    }
                    match self.info(&oid) {
                        Ok(Some(info)) if info.kind != ObjectKind::Blob => {
                            self.odb.notices().warning(format!(
                                "resolve-undo records `{oid}` which is missing"
                            ));
                        }
                        Ok(_) => queue.push(Root { oid, kind: ObjectKind::Blob }),
                        Err(_) => queue.push(Root { oid, kind: ObjectKind::Blob }),
                    }
                }
            }
        }
    }

    fn info(&self, oid: &Oid) -> Result<Option<crate::odb::Info>> {
        match self.odb.info(oid) {
            Ok(info) => Ok(info),
            Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => Err(error),
        }
    }

    fn add_ref_roots(&self, queue: &mut Vec<Root>) -> Result<()> {
        let paranoia = self.environment.flag("GIT_REF_PARANOIA", true)?;
        for entry in self.refs.list_all(b"refs/")? {
            match entry {
                Ok(reference) => {
                    if !paranoia {
                        match self.odb.exists(&reference.oid) {
                            Ok(true) => {}
                            Ok(false) => {
                                self.odb.notices().error(message([
                                    &reference.name as _,
                                    &" does not point to a valid object!" as _,
                                ]));
                                continue;
                            }
                            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                            Err(ReadError::Failed(error)) => return Err(error),
                        }
                    }
                    let kind = parse_object_or_die(self.odb, &reference.oid, Some(&reference.name))?;
                    queue.push(Root { oid: reference.oid, kind });
                }
                Err(unresolved) => {
                    if !paranoia {
                        continue;
                    }
                    if matches!(self.refs.read(&unresolved.name)?, Some(Target::Symbolic(_))) {
                        continue;
                    }
                    return Err(Error::Fatal(message([
                        &"unable to parse object: " as _,
                        &unresolved.name as _,
                    ])));
                }
            }
        }
        Ok(())
    }

    fn add_head_roots(&self, queue: &mut Vec<Root>) -> Result<()> {
        if let Resolution::Found { oid, .. } = self.refs.resolve(b"HEAD")? {
            let kind = parse_object_or_die(self.odb, &oid, Some(b"HEAD"))?;
            queue.push(Root { oid, kind });
        }
        for tree in self.worktrees() {
            if tree.is_current {
                continue;
            }
            let name = match &tree.id {
                None => b"main-worktree/HEAD".to_vec(),
                Some(id) => [&b"worktrees/"[..], id, b"/HEAD"].concat(),
            };
            if let Resolution::Found { oid, .. } = self.refs.resolve(&name)? {
                let kind = parse_object_or_die(self.odb, &oid, Some(&name))?;
                queue.push(Root { oid, kind });
            }
        }
        Ok(())
    }

    fn add_reflog_roots(&self, queue: &mut Vec<Root>) -> Result<()> {
        let names = crate::reflog::expire::all_reflog_names(self.repository, self.refs, false)?;
        for name in names {
            let Some(log) = self.refs.reflog(&name)? else { continue };
            let mut warned = false;
            for entry in &log.entries {
                for oid in [&entry.old, &entry.new] {
                    if oid.is_null() {
                        continue;
                    }
                    match parse_object_gently(self.odb, oid)? {
                        Some(kind) => queue.push(Root { oid: *oid, kind }),
                        None => {
                            if !warned {
                                self.odb.notices().warning(message([
                                    &"reflog of '" as _,
                                    &name as _,
                                    &"' references pruned commits" as _,
                                ]));
                                warned = true;
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn add_rebase_roots(&self, queue: &mut Vec<Root>) -> Result<()> {
        const FILES: [&[u8]; 4] = [
            b"rebase-apply/autostash",
            b"rebase-apply/orig-head",
            b"rebase-merge/autostash",
            b"rebase-merge/orig-head",
        ];
        for tree in self.worktrees() {
            for relative in FILES {
                let path = tree.git_dir.join(OsStr::from_bytes(relative));
                let Some((oid, text)) = read_oneliner_oid(&path, self.odb.hash(), self.odb.notices())? else {
                    continue;
                };
                let kind = parse_object_or_die(self.odb, &oid, Some(&text))?;
                queue.push(Root { oid, kind });
            }
        }
        Ok(())
    }
}

fn add_cache_tree(tree: &crate::cache_tree::CacheTree, queue: &mut Vec<Root>) {
    if tree.entry_count() >= 0 {
        queue.push(Root { oid: tree.oid(), kind: ObjectKind::Tree });
    }
    for (_, child) in tree.children() {
        add_cache_tree(child, queue);
    }
}

fn read_oneliner_oid(path: &Path, hash: crate::oid::HashKind, notices: &Notices) -> Result<Option<(Oid, Vec<u8>)>> {
    let text = match fs::read(path) {
        Ok(text) => text,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => return Ok(None),
        Err(error) => {
            notices.warning(format!(
                "could not read '{}': {}",
                path.as_os_str().as_bytes().escape_ascii(),
                crate::error::errno_text(&error)
            ));
            return Ok(None);
        }
    };
    let mut line = text.as_slice();
    if let Some(stripped) = line.strip_suffix(b"\n") {
        line = stripped;
        if let Some(stripped) = line.strip_suffix(b"\r") {
            line = stripped;
        }
    }
    if line.is_empty() {
        return Ok(None);
    }
    let trimmed = ctype::trim(line);
    if trimmed.len() < hash.hex_len() {
        return Ok(None);
    }
    let Some(oid) = Oid::from_hex(hash, &trimmed[..hash.hex_len()]) else {
        return Ok(None);
    };
    Ok(Some((oid, trimmed.to_vec())))
}

impl Reachability<'_> {
    fn read_object(&self, oid: &Oid) -> Result<Option<crate::odb::Object>> {
        match self.odb.read(oid) {
            Ok(object) => Ok(object),
            Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => Err(error),
        }
    }

    fn walk<'p>(
        &self,
        roots: Vec<Root>,
        seen: &mut HashSet<Oid>,
        ignore_missing_links: bool,
        promisor: &HashSet<Oid>,
        count: &mut u64,
        progress: &mut Option<Box<dyn ProgressSink + 'p>>,
    ) -> Result<()> {
        let grafts = Grafts::new(self.repository, self.environment, self.directory);
        let mut stack: Vec<Root> = roots;
        while let Some(Root { oid, kind }) = stack.pop() {
            if seen.contains(&oid) {
                continue;
            }
            if self.settings.exclude_promisor_objects && promisor.contains(&oid) {
                continue;
            }
            match kind {
                ObjectKind::Blob => {
                    seen.insert(oid);
                    bump(count, progress);
                }
                ObjectKind::Tag => {
                    let Some(object) = self.read_object(&oid)? else {
                        if ignore_missing_links {
                            continue;
                        }
                        return Err(Error::Fatal(message([&"bad object " as _, &oid.to_string() as _])));
                    };
                    if object.kind != ObjectKind::Tag {
                        if ignore_missing_links {
                            continue;
                        }
                        return Err(Error::Fatal(message([
                            &"object " as _,
                            &oid.to_string() as _,
                            &" is a " as _,
                            &object.kind.name() as _,
                            &", not a tag" as _,
                        ])));
                    }
                    let Some(tag) = Tag::parse(&oid, &object.data)? else {
                        return Err(Error::Fatal(format!("bad tag object {oid}").into_bytes()));
                    };
                    seen.insert(oid);
                    bump(count, progress);
                    if seen.contains(&tag.target) {
                        continue;
                    }
                    if self.settings.exclude_promisor_objects && promisor.contains(&tag.target) {
                        continue;
                    }
                    match self.info(&tag.target)? {
                        Some(info) => {
                            if info.kind != tag.kind {
                                return Err(Error::Fatal(message([
                                    &"object " as _,
                                    &tag.target.to_string() as _,
                                    &" is a " as _,
                                    &info.kind.name() as _,
                                    &", not a " as _,
                                    &tag.kind.name() as _,
                                ])));
                            }
                            stack.push(Root { oid: tag.target, kind: tag.kind });
                        }
                        None => {
                            if !ignore_missing_links {
                                return Err(Error::Fatal(message([
                                    &"bad object " as _,
                                    &tag.target.to_string() as _,
                                ])));
                            }
                        }
                    }
                }
                ObjectKind::Commit => {
                    let Some(object) = self.read_object(&oid)? else {
                        if ignore_missing_links {
                            continue;
                        }
                        return Err(Error::Fatal(message([&"unable to parse commit " as _, &oid.to_string() as _])));
                    };
                    if object.kind != ObjectKind::Commit {
                        if ignore_missing_links {
                            continue;
                        }
                        return Err(Error::Fatal(message([&"unable to parse commit " as _, &oid.to_string() as _])));
                    }
                    let mut headers = CommitHeaders::parse(&oid, &object.data)?;
                    grafts.apply(&oid, &mut headers)?;
                    seen.insert(oid);
                    bump(count, progress);
                    if !seen.contains(&headers.tree)
                        && !(self.settings.exclude_promisor_objects && promisor.contains(&headers.tree))
                    {
                        stack.push(Root { oid: headers.tree, kind: ObjectKind::Tree });
                    }
                    for parent in headers.parents {
                        if !seen.contains(&parent)
                            && !(self.settings.exclude_promisor_objects && promisor.contains(&parent))
                        {
                            stack.push(Root { oid: parent, kind: ObjectKind::Commit });
                        }
                    }
                }
                ObjectKind::Tree => {
                    let Some(object) = self.read_object(&oid)? else {
                        if ignore_missing_links
                            || (self.settings.exclude_promisor_objects && promisor.contains(&oid))
                        {
                            continue;
                        }
                        return Err(Error::Fatal(format!("bad tree object {oid}").into_bytes()));
                    };
                    if object.kind != ObjectKind::Tree {
                        if ignore_missing_links
                            || (self.settings.exclude_promisor_objects && promisor.contains(&oid))
                        {
                            continue;
                        }
                        return Err(Error::Fatal(format!("bad tree object {oid}").into_bytes()));
                    }
                    seen.insert(oid);
                    bump(count, progress);
                    for entry in tree::entries(&object.data, oid.kind()) {
                        let entry = entry?;
                        let child_kind = match entry.mode {
                            Mode::DIRECTORY => ObjectKind::Tree,
                            Mode::GITLINK => continue,
                            _ => ObjectKind::Blob,
                        };
                        if seen.contains(&entry.oid)
                            || (self.settings.exclude_promisor_objects && promisor.contains(&entry.oid))
                        {
                            continue;
                        }
                        stack.push(Root { oid: entry.oid, kind: child_kind });
                    }
                }
            }
        }
        Ok(())
    }

    fn local_packs(&self) -> Result<Vec<crate::odb::PackFile>> {
        match self.odb.packs(false) {
            Ok((packs, _)) => Ok(packs),
            Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => Err(error),
        }
    }

    fn recent_roots(
        &self,
        timestamp: u64,
        seen: &HashSet<Oid>,
        promisor: &HashSet<Oid>,
    ) -> Result<Vec<Root>> {
        let mut recent = Vec::new();
        let mut hook = RecentHook { loaded: false, oids: HashSet::new() };
        self.each_local_object(&mut |oid, mtime| {
            if !self.is_recent(oid, mtime, timestamp, &mut hook)? {
                return Ok(());
            }
            let Some(info) = self.info(&oid)? else { return Ok(()) };
            if matches!(info.kind, ObjectKind::Commit | ObjectKind::Tag) {
                parse_object_or_die(self.odb, &oid, None)?;
            }
            if seen.contains(&oid) || promisor.contains(&oid) {
                return Ok(());
            }
            recent.push(Root { oid, kind: info.kind });
            Ok(())
        })?;
        Ok(recent)
    }

    fn is_recent(&self, oid: Oid, mtime: u64, timestamp: u64, hook: &mut RecentHook) -> Result<bool> {
        if mtime > timestamp {
            return Ok(true);
        }
        if !hook.loaded {
            self.load_recent_objects(&mut hook.oids)?;
            hook.loaded = true;
        }
        Ok(hook.oids.contains(&oid))
    }

    fn load_recent_objects(&self, set: &mut HashSet<Oid>) -> Result<()> {
        let programs: Vec<Vec<u8>> = self
            .config
            .get_all("gc.recentobjectshook")
            .filter_map(|entry| entry.value.clone())
            .collect();
        for program in programs {
            let mut child = ChildProcess::new(
                self.environment,
                vec![std::ffi::OsString::from(OsStr::from_bytes(&program))],
            );
            child.shell = true;
            child.stdout = Stream::Pipe;
            let started = child.start(self.odb.notices());
            let Ok(mut running) = started else {
                return Err(Error::fatal("unable to enumerate additional recent objects"));
            };
            let exchange = running.exchange(b"");
            let status = running.finish();
            if exchange.read.is_err() || status != 0 {
                return Err(Error::fatal("unable to enumerate additional recent objects"));
            }
            let output = exchange.output;
            let mut at = 0usize;
            while at < output.len() {
                let end = output[at..]
                    .iter()
                    .position(|&byte| byte == b'\n')
                    .map_or(output.len(), |offset| at + offset);
                let line = &output[at..end];
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                at = if end < output.len() { end + 1 } else { end };
                let Some(oid) = Oid::from_hex(self.odb.hash(), line) else {
                    self.odb.notices().error(message([
                        &"invalid extra cruft tip: '" as _,
                        &line as _,
                        &"'" as _,
                    ]));
                    return Err(Error::fatal("unable to enumerate additional recent objects"));
                };
                set.insert(oid);
            }
        }
        Ok(())
    }

    fn each_local_object(&self, visit: &mut dyn FnMut(Oid, u64) -> Result<()>) -> Result<()> {
        let mut loose = Vec::new();
        self.odb.loose_files(&mut |file| {
            if let Some(oid) = file.oid {
                loose.push((oid, file.path.clone()));
            }
        });
        for (oid, path) in loose {
            let Ok(metadata) = fs::symlink_metadata(&path) else { continue };
            visit(oid, metadata.mtime() as u64)?;
        }
        for pack in self.local_packs()? {
            let index_path = pack.path.with_extension("idx");
            let index = PackIndex::open(&index_path, self.odb.hash())?;
            let mtimes_path = pack.path.with_extension("mtimes");
            let table = if mtimes_path.exists() {
                Some(read_pack_mtimes(&pack.path, &mtimes_path, index.len(), self.odb.hash())?)
            } else {
                None
            };
            let pack_mtime = fs::metadata(&pack.path).map_or(0, |meta| meta.mtime() as u64);
            for position in 0..index.len() {
                let Some(oid) = index.oid(position) else { continue };
                let mtime = table
                    .as_ref()
                    .and_then(|table| table.get(position as usize).copied())
                    .map_or(pack_mtime, u64::from);
                visit(oid, mtime)?;
            }
        }
        Ok(())
    }

    fn collect_promisor_objects(&self, set: &mut HashSet<Oid>) -> Result<()> {
        let mut children = Vec::new();
        for pack in self.local_packs()? {
            if !pack.path.with_extension("promisor").exists() {
                continue;
            }
            let index_path = pack.path.with_extension("idx");
            let index = PackIndex::open(&index_path, self.odb.hash())?;
            for position in 0..index.len() {
                let Some(oid) = index.oid(position) else { continue };
                set.insert(oid);
                let Some(object) = self.read_object(&oid)? else { continue };
                match object.kind {
                    ObjectKind::Tree => {
                        for entry in tree::entries(&object.data, oid.kind()).flatten() {
                            children.push(entry.oid);
                        }
                    }
                    ObjectKind::Commit => {
                        if let Ok(headers) = CommitHeaders::parse(&oid, &object.data) {
                            children.push(headers.tree);
                            children.extend(headers.parents);
                        }
                    }
                    ObjectKind::Tag => {
                        if let Ok(Some(tag)) = Tag::parse(&oid, &object.data) {
                            children.push(tag.target);
                        }
                    }
                    ObjectKind::Blob => {}
                }
            }
        }
        set.extend(children);
        Ok(())
    }
}

struct RecentHook {
    loaded: bool,
    oids: HashSet<Oid>,
}

fn read_pack_mtimes(
    pack: &Path,
    mtimes: &Path,
    count: u32,
    hash: crate::oid::HashKind,
) -> Result<Vec<u32>> {
    let failed = || {
        let name = pack.file_name().map_or_else(Vec::new, |name| name.as_bytes().to_vec());
        Error::Fatal(message([
            &"could not load .mtimes for cruft pack '" as _,
            &name as _,
            &"'" as _,
        ]))
    };
    let data = fs::read(mtimes).map_err(|error| Error::io("failed to read", mtimes, &error))?;
    let u32_at = |at: usize| -> Option<u32> {
        data.get(at..at + 4).and_then(|bytes| bytes.first_chunk::<4>()).map(|bytes| u32::from_be_bytes(*bytes))
    };
    if data.get(..4) != Some(b"MTME") || u32_at(4) != Some(1) {
        return Err(failed());
    }
    let Some(hash_id) = u32_at(8) else { return Err(failed()) };
    let expected_id = if hash == crate::oid::HashKind::Sha1 { 1 } else { 2 };
    if hash_id != expected_id {
        return Err(failed());
    }
    let raw = match hash_id {
        1 => 20u64,
        _ => 32u64,
    };
    let expected = 12u64 + 4 * u64::from(count) + 2 * raw;
    if data.len() as u64 != expected {
        return Err(failed());
    }
    let mut table = Vec::with_capacity(count as usize);
    for position in 0..count as usize {
        let Some(value) = u32_at(12 + 4 * position) else { return Err(failed()) };
        table.push(value);
    }
    Ok(table)
}

/// The path of the shallow file, when the environment names one or the repository has one.
pub fn shallow_path(repository: &Repository, environment: &Environment, directory: &Path) -> Option<PathBuf> {
    match environment.get("GIT_SHALLOW_FILE") {
        Some(path) if path.is_empty() => None,
        Some(path) => Some(directory.join(path)),
        None => Some(repository.common_dir.join("shallow")),
    }
}

fn read_shallow_entries(path: &Path, hash: crate::oid::HashKind) -> Result<Option<Vec<Oid>>> {
    let text = match fs::read(path) {
        Ok(text) => text,
        Err(_) => return Ok(None),
    };
    let mut entries = BTreeSet::new();
    for line in text.split_inclusive(|&byte| byte == b'\n') {
        for chunk in line.chunks(1023) {
            let oid = chunk
                .get(..hash.hex_len())
                .and_then(|hex| Oid::from_hex(hash, hex))
                .ok_or_else(|| Error::Fatal(message([&"bad shallow line: " as _, &chunk as _])))?;
            entries.insert(oid);
        }
    }
    Ok(Some(entries.into_iter().collect()))
}

/// Upstream `prune_shallow`: keeps the shallow boundaries that the traversal marked.
/// Returns whether the repository has a shallow file at all.
pub fn prune_shallow(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    show_only: bool,
    reachable: &mut Reachability<'_>,
    out: &mut dyn Write,
) -> Result<bool> {
    let Some(path) = shallow_path(repository, environment, directory) else { return Ok(false) };
    let Some(entries) = read_shallow_entries(&path, repository.format.hash)? else { return Ok(false) };
    reachable.prepare()?;
    let mut kept = Vec::new();
    for oid in entries {
        if reachable.contains(&oid)? {
            kept.push(oid);
        } else if show_only {
            write_output(out, format!("Removing {oid} from .git/shallow\n").as_bytes())?;
        }
    }
    if show_only {
        return Ok(true);
    }
    let sharing = Sharing::from_config(&repository.config)?;
    let mut lock = Lock::acquire(&path, LockOptions { sharing, ..LockOptions::default() })?;
    if kept.is_empty() {
        let _ = fs::remove_file(&path);
        drop(lock);
        return Ok(true);
    }
    for oid in kept {
        lock.write_all(format!("{oid}\n").as_bytes())
            .map_err(|error| Error::io("unable to write", &path, &error))?;
    }
    lock.commit().map_err(|error| Error::io("unable to write", &path, &error))?;
    Ok(true)
}

fn write_output(out: &mut dyn Write, bytes: &[u8]) -> Result<()> {
    out.write_all(bytes).map_err(|error| {
        if error.kind() == ErrorKind::BrokenPipe {
            Error::ClosedOutput
        } else {
            Error::Fatal(format!(
                "write failure on standard output: {}",
                crate::error::errno_text(&error)
            ).into_bytes())
        }
    })
}
