//! Object selection from packs (`--stdin-packs`) and for cruft packs (`--cruft`).

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::io::{Read as _, Write as _};
use std::os::unix::ffi::OsStringExt as _;
use std::path::PathBuf;

use crate::commit_object::Headers;
use crate::object::ObjectKind;
use crate::odb::{ReadError, Tag};
use crate::oid::Oid;
use crate::run_command::{ChildProcess, Stream};
use crate::tree;
use crate::{Error, Result};

use super::entry::{Entry, name_hash};
use super::input::read_line;
use super::packs::loose_object_mtime;
use super::{PackWrite, StdinPacks};

const INCLUDE: u8 = 1;
const EXCLUDE_CLOSED: u8 = 2;
const EXCLUDE_OPEN: u8 = 4;

struct LooseObject {
    oid: Oid,
    path: PathBuf,
    kind: ObjectKind,
}

impl PackWrite<'_> {
    fn loose_objects(&mut self) -> Result<Vec<LooseObject>> {
        let mut files = Vec::new();
        self.odb.loose_files(&mut |file| {
            if let Some(oid) = file.oid {
                files.push((oid, file.path.clone()));
            }
        });
        let mut objects = Vec::new();
        for (oid, path) in files {
            let exists = self.odb.exists(&oid).map_err(Error::from)?;
            if !exists {
                self.warn(format!("loose object at {} could not be examined", path.display()));
                continue;
            }
            let kind = match self.odb.info(&oid) {
                Ok(Some(info)) => info.kind,
                Ok(None) => {
                    self.warn(format!("loose object at {} could not be examined", path.display()));
                    continue;
                }
                Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                Err(ReadError::Failed(error)) => return Err(error),
            };
            objects.push(LooseObject { oid, path, kind });
        }
        Ok(objects)
    }

    fn kind_of(&self, oid: &Oid) -> Result<Option<ObjectKind>> {
        match self.odb.info(oid) {
            Ok(Some(info)) => Ok(Some(info.kind)),
            Ok(None) => Ok(None),
            Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => Err(error),
        }
    }

    fn pack_has(&self, oid: &Oid, test: impl Fn(&super::packs::PackInfo) -> bool) -> bool {
        self.packs.list.iter().any(|pack| test(pack) && pack.holds(oid).is_some())
    }

    fn in_kept_pack(&self, oid: &Oid) -> bool {
        self.pack_has(oid, |pack| pack.keep_in_core)
    }

    fn in_closed_pack(&self, oid: &Oid) -> bool {
        self.pack_has(oid, |pack| pack.keep_in_core)
    }

    fn excluded_promisor(&self, oid: &Oid) -> bool {
        self.options.exclude_promisor_objects
            && self.pack_has(oid, |pack| pack.promisor)
    }

    pub(super) fn read_stdin_packs(&mut self, mode: StdinPacks) -> Result<()> {
        let stdin = std::io::stdin();
        let mut input = stdin.lock();
        // Ordered so a failure names missing packs deterministically.
        let mut kinds: BTreeMap<Vec<u8>, u8> = BTreeMap::new();
        while let Some(line) = read_line(&mut input)? {
            if line.is_empty() {
                continue;
            }
            let (kind, key) = if let Some(rest) = line.strip_prefix(b"^") {
                (EXCLUDE_CLOSED, rest.to_vec())
            } else if mode == StdinPacks::Follow && line.starts_with(b"!") {
                (EXCLUDE_OPEN, line[1..].to_vec())
            } else {
                (INCLUDE, line.clone())
            };
            *kinds.entry(key).or_insert(0) |= kind;
        }
        let mut selected: Vec<(usize, u8)> = Vec::new();
        let mut missing: Option<Vec<u8>> = None;
        for (name, kind) in &kinds {
            let Some(&at) = self.packs.by_name.get(name) else {
                missing.get_or_insert_with(|| name.clone());
                continue;
            };
            selected.push((at, *kind));
        }
        if let Some(name) = missing {
            let mut text = b"could not find pack '".to_vec();
            text.extend_from_slice(&name);
            text.push(b'\'');
            return Err(Error::Fatal(text));
        }
        for (at, kind) in &selected {
            let pack = &mut self.packs.list[*at];
            if kind & INCLUDE != 0
                && self.options.exclude_promisor_objects
                && pack.promisor
            {
                let mut text = b"packfile ".to_vec();
                text.extend_from_slice(pack.path.to_string_lossy().as_bytes());
                text.extend_from_slice(b" is a promisor but --exclude-promisor-objects was given");
                return Err(Error::Fatal(text));
            }
            if kind & EXCLUDE_CLOSED != 0 {
                pack.keep_in_core = true;
            }
            if kind & EXCLUDE_OPEN != 0 {
                pack.keep_in_core_open = true;
            }
        }
        selected.sort_by(|a, b| {
            let (pa, pb) = (&self.packs.list[a.0], &self.packs.list[b.0]);
            pb.mtime.cmp(&pa.mtime).then_with(|| pa.name.cmp(&pb.name))
        });

        let mut roots: Vec<Oid> = Vec::new();
        let mut extra_roots: Vec<(Oid, ObjectKind)> = Vec::new();
        let mut extra_seen: HashSet<Oid> = HashSet::new();
        for (at, kind) in selected {
            if kind & (INCLUDE | EXCLUDE_OPEN) == 0 {
                continue;
            }
            let objects = self.packs.pack_order_objects(at);
            for (oid, _) in objects {
                if self.entries.find(&oid).is_some() {
                    continue;
                }
                self.stdin_packs_found += 1;
                let kind = self.kind_of(&oid)?.ok_or_else(|| {
                    Error::fatal(format!("could not get type of object {oid}"))
                })?;
                if kind == ObjectKind::Commit {
                    roots.push(oid);
                } else if mode == StdinPacks::Follow
                    && (kind == ObjectKind::Tree || kind == ObjectKind::Tag)
                    && extra_seen.insert(oid)
                {
                    extra_roots.push((oid, kind));
                }
                if !self.want_object(&oid, false, 0)? {
                    continue;
                }
                self.entries.insert(Entry::new(oid, Some(kind)));
            }
        }
        if self.options.rev_list_unpacked {
            for loose in self.loose_objects()? {
                self.add_object_entry(loose.oid, Some(loose.kind), b"", false)?;
                if loose.kind == ObjectKind::Commit {
                    roots.push(loose.oid);
                } else if mode == StdinPacks::Follow
                    && (loose.kind == ObjectKind::Tree || loose.kind == ObjectKind::Tag)
                    && extra_seen.insert(loose.oid)
                {
                    extra_roots.push((loose.oid, loose.kind));
                }
            }
        }
        let mut visited: HashSet<Oid> = HashSet::new();
        match mode {
            StdinPacks::Standard => {
                for oid in roots {
                    self.walk_hints(oid, &mut visited)?;
                }
            }
            StdinPacks::Follow => {
                let halt_closed = self.packs.list.iter().any(|pack| pack.keep_in_core_open);
                for oid in roots {
                    self.walk_follow(oid, ObjectKind::Commit, b"", halt_closed, &mut visited)?;
                }
                for (oid, kind) in extra_roots {
                    if !visited.contains(&oid) {
                        self.walk_follow(oid, kind, b"", halt_closed, &mut visited)?;
                    }
                }
            }
        }
        let repository = crate::trace2::RepositoryId::of(self.repository);
        crate::trace2::data_integer("pack-objects", Some(repository), "stdin_packs_found", self.stdin_packs_found);
        crate::trace2::data_integer("pack-objects", Some(repository), "stdin_packs_hints", self.stdin_packs_hints);
        Ok(())
    }

    fn hint_object(&mut self, oid: &Oid, path: &[u8]) -> Result<()> {
        if self.excluded_promisor(oid) {
            return Ok(());
        }
        let Some(at) = self.entries.find(oid) else { return Ok(()) };
        let hash = name_hash(self.options.name_hash_version, path);
        let no_try = !path.is_empty() && self.no_try_delta(path)?;
        let entry = &mut self.entries.entries[at];
        entry.name_hash = hash;
        entry.no_try_delta = no_try;
        self.stdin_packs_hints += 1;
        Ok(())
    }

    fn walk_hints(&mut self, oid: Oid, visited: &mut HashSet<Oid>) -> Result<()> {
        if !visited.insert(oid) || self.excluded_promisor(&oid) {
            return Ok(());
        }
        let exists = self.odb.exists(&oid).map_err(Error::from)?;
        if !exists {
            return Ok(());
        }
        let object = match self.odb.read(&oid) {
            Ok(Some(object)) if object.kind == ObjectKind::Commit => object,
            Ok(_) => return Ok(()),
            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => return Err(error),
        };
        let headers = Headers::parse(&oid, &object.data)?;
        self.walk_hints_tree(headers.tree, b"", visited)?;
        for parent in headers.parents {
            self.walk_hints(parent, visited)?;
        }
        Ok(())
    }

    fn walk_hints_tree(&mut self, oid: Oid, path: &[u8], visited: &mut HashSet<Oid>) -> Result<()> {
        if !visited.insert(oid) {
            return Ok(());
        }
        let exists = self.odb.exists(&oid).map_err(Error::from)?;
        if !exists {
            return Ok(());
        }
        let object = match self.odb.read(&oid) {
            Ok(Some(object)) if object.kind == ObjectKind::Tree => object,
            Ok(_) => return Ok(()),
            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => return Err(error),
        };
        self.hint_object(&oid, path)?;
        for entry in tree::entries(&object.data, self.hash) {
            let entry = entry?;
            if entry.mode == tree::Mode::GITLINK {
                continue;
            }
            let child = child_path(path, entry.name);
            if entry.mode.is_directory() {
                self.walk_hints_tree(entry.oid, &child, visited)?;
            } else {
                self.hint_object(&entry.oid, &child)?;
            }
        }
        Ok(())
    }

    fn walk_follow(
        &mut self,
        oid: Oid,
        kind: ObjectKind,
        path: &[u8],
        halt_closed: bool,
        visited: &mut HashSet<Oid>,
    ) -> Result<()> {
        if visited.contains(&oid)
            || (halt_closed && self.in_closed_pack(&oid))
            || self.excluded_promisor(&oid)
        {
            return Ok(());
        }
        visited.insert(oid);
        let exists = self.odb.exists(&oid).map_err(Error::from)?;
        if !exists {
            return Ok(());
        }
        match kind {
            ObjectKind::Commit => {
                self.add_object_entry(oid, Some(ObjectKind::Commit), b"", false)?;
                let object = match self.odb.read(&oid) {
                    Ok(Some(object)) if object.kind == ObjectKind::Commit => object,
                    Ok(_) => return Ok(()),
                    Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                    Err(ReadError::Failed(error)) => return Err(error),
                };
                let headers = Headers::parse(&oid, &object.data)?;
                self.walk_follow(headers.tree, ObjectKind::Tree, b"", halt_closed, visited)?;
                for parent in headers.parents {
                    self.walk_follow(parent, ObjectKind::Commit, b"", halt_closed, visited)?;
                }
            }
            ObjectKind::Tree => {
                self.add_object_entry(oid, Some(ObjectKind::Tree), path, false)?;
                let object = match self.odb.read(&oid) {
                    Ok(Some(object)) if object.kind == ObjectKind::Tree => object,
                    Ok(_) => return Ok(()),
                    Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                    Err(ReadError::Failed(error)) => return Err(error),
                };
                for entry in tree::entries(&object.data, self.hash) {
                    let entry = entry?;
                    if entry.mode == tree::Mode::GITLINK {
                        continue;
                    }
                    let child = child_path(path, entry.name);
                    let kind = entry.mode.object_kind();
                    self.walk_follow(entry.oid, kind, &child, halt_closed, visited)?;
                }
            }
            ObjectKind::Blob => {
                self.add_object_entry(oid, Some(ObjectKind::Blob), path, false)?;
            }
            ObjectKind::Tag => {
                self.add_object_entry(oid, Some(ObjectKind::Tag), b"", false)?;
                let object = match self.odb.read(&oid) {
                    Ok(Some(object)) if object.kind == ObjectKind::Tag => object,
                    Ok(_) => return Ok(()),
                    Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                    Err(ReadError::Failed(error)) => return Err(error),
                };
                let Some(tag) = Tag::parse(&oid, &object.data)? else { return Ok(()) };
                let Some(target_kind) = self.kind_of(&tag.target)? else { return Ok(()) };
                self.walk_follow(tag.target, target_kind, b"", halt_closed, visited)?;
            }
        }
        Ok(())
    }

    pub(super) fn read_cruft(&mut self) -> Result<()> {
        let stdin = std::io::stdin();
        let mut input = stdin.lock();
        let mut fresh: Vec<Vec<u8>> = Vec::new();
        let mut discard: Vec<Vec<u8>> = Vec::new();
        while let Some(line) = read_line(&mut input)? {
            if line.is_empty() {
                continue;
            }
            if let Some(name) = line.strip_prefix(b"-") {
                discard.push(name.to_vec());
            } else {
                fresh.push(line);
            }
        }
        fresh.sort();
        discard.sort();
        let fresh_set: HashSet<Vec<u8>> = fresh.iter().cloned().collect();
        let discard_set: HashSet<Vec<u8>> = discard.iter().cloned().collect();
        let mut matched_fresh: HashSet<Vec<u8>> = HashSet::new();
        let mut matched_discard: HashSet<Vec<u8>> = HashSet::new();
        for pack in &mut self.packs.list {
            if fresh_set.contains(&pack.name) {
                pack.keep_in_core = true;
                matched_fresh.insert(pack.name.clone());
            } else if discard_set.contains(&pack.name) {
                pack.keep_in_core = false;
                matched_discard.insert(pack.name.clone());
            } else {
                pack.keep_in_core = true;
            }
            pack.keep_in_core_open = false;
        }
        for name in fresh.iter().chain(discard.iter()) {
            let matched = matched_fresh.contains(name) || matched_discard.contains(name);
            if !matched {
                let mut text = b"could not find pack '".to_vec();
                text.extend_from_slice(name);
                text.push(b'\'');
                return Err(Error::Fatal(text));
            }
        }
        let timestamp = self.options.cruft_expiration.unwrap_or(0);
        if timestamp != 0 {
            self.enumerate_recent_cruft(timestamp, &fresh_set)?;
        } else {
            self.enumerate_all_cruft(&fresh_set)?;
        }
        Ok(())
    }

    fn enumerate_recent_cruft(&mut self, timestamp: i64, fresh: &HashSet<Vec<u8>>) -> Result<()> {
        let mut roots: Vec<(Oid, ObjectKind)> = Vec::new();
        let loose = self.loose_objects()?;
        for loose in loose {
            if self.in_kept_pack(&loose.oid) {
                continue;
            }
            let Some(mtime) = loose_object_mtime(&loose.path) else { continue };
            if !self.is_recent(&loose.oid, mtime, timestamp)? {
                continue;
            }
            roots.push((loose.oid, loose.kind));
            self.add_cruft_object(loose.oid, Some(loose.kind), b"", mtime)?;
        }
        let pack_count = self.packs.list.len();
        for at in 0..pack_count {
            if !self.packs.list[at].local {
                continue;
            }
            let objects = self.packs.pack_order_objects(at);
            for (oid, position) in objects {
                if self.in_kept_pack(&oid) {
                    continue;
                }
                let mtime = self.packs.list[at].mtime_at(position);
                if !self.is_recent(&oid, mtime, timestamp)? {
                    continue;
                }
                let Some(kind) = self.kind_of(&oid)? else { continue };
                roots.push((oid, kind));
                self.add_cruft_object(oid, Some(kind), b"", mtime)?;
            }
        }
        for pack in &mut self.packs.list {
            pack.keep_in_core = fresh.contains(&pack.name);
            pack.keep_in_core_open = false;
        }
        let mut visited: HashSet<Oid> = HashSet::new();
        for (oid, kind) in roots {
            self.walk_cruft(oid, kind, b"", timestamp, &mut visited)?;
        }
        Ok(())
    }

    fn enumerate_all_cruft(&mut self, _fresh: &HashSet<Vec<u8>>) -> Result<()> {
        let pack_count = self.packs.list.len();
        for at in 0..pack_count {
            let pack = &self.packs.list[at];
            if !pack.local || pack.keep_in_core || pack.keep {
                continue;
            }
            let objects = self.packs.pack_order_objects(at);
            for (oid, position) in objects {
                let mtime = self.packs.list[at].mtime_at(position);
                self.add_cruft_object(oid, None, b"", mtime)?;
            }
        }
        for loose in self.loose_objects()? {
            let Some(mtime) = loose_object_mtime(&loose.path) else { continue };
            self.add_cruft_object(loose.oid, Some(loose.kind), b"", mtime)?;
        }
        Ok(())
    }

    fn is_recent(&mut self, oid: &Oid, mtime: u32, timestamp: i64) -> Result<bool> {
        if i64::from(mtime) > timestamp {
            return Ok(true);
        }
        if self.recent_hook_oids.is_none() {
            let oids = self.load_recent_hooks()?;
            self.recent_hook_oids = Some(oids);
        }
        Ok(self.recent_hook_oids.as_ref().is_some_and(|set| set.contains(oid)))
    }

    pub(super) fn recent_hook_oids(&mut self) -> Result<HashSet<Oid>> {
        if self.recent_hook_oids.is_none() {
            let oids = self.load_recent_hooks()?;
            self.recent_hook_oids = Some(oids);
        }
        Ok(self.recent_hook_oids.clone().unwrap_or_default())
    }

    fn load_recent_hooks(&mut self) -> Result<HashSet<Oid>> {
        let mut oids = HashSet::new();
        let programs: Vec<Vec<u8>> = self
            .repository
            .config
            .get_all("gc.recentobjectshook")
            .map(|entry| entry.string().map(<[u8]>::to_vec))
            .collect::<Result<Vec<_>>>()?;
        for program in programs {
            let fail = || Error::fatal("unable to enumerate additional recent objects");
            let mut child = ChildProcess::new(
                self.environment,
                vec![OsString::from_vec(program.clone())],
            );
            child.shell = true;
            child.stdout = Stream::Pipe;
            child.stderr = Stream::Inherit;
            let mut running = child.start(self.odb.notices()).map_err(|_| fail())?;
            let mut output = Vec::new();
            if let Some(mut stdout) = running.stdout.take() {
                stdout.read_to_end(&mut output).map_err(|_| fail())?;
            }
            let status = running.finish();
            let mut valid = status == 0;
            for line in output.split_inclusive(|&byte| byte == b'\n') {
                let line = line.strip_suffix(b"\n").unwrap_or(line);
                let rest = line.strip_prefix(line.get(..self.hash.hex_len()).unwrap_or(line));
                let Some(oid) = line
                    .get(..self.hash.hex_len())
                    .and_then(|hex| Oid::from_hex(self.hash, hex))
                else {
                    let text = format!("invalid extra cruft tip: '{}'", String::from_utf8_lossy(line));
                    let _ = writeln!(std::io::stderr().lock(), "error: {text}");
                    valid = false;
                    break;
                };
                let _ = rest;
                oids.insert(oid);
            }
            if !valid {
                return Err(fail());
            }
        }
        Ok(oids)
    }

    fn walk_cruft(
        &mut self,
        oid: Oid,
        kind: ObjectKind,
        path: &[u8],
        mtime: i64,
        visited: &mut HashSet<Oid>,
    ) -> Result<()> {
        if visited.contains(&oid) || self.in_kept_pack(&oid) {
            return Ok(());
        }
        visited.insert(oid);
        let exists = self.odb.exists(&oid).map_err(Error::from)?;
        if !exists {
            return Ok(());
        }
        let stored = u32::try_from(mtime.max(0)).unwrap_or(u32::MAX);
        match kind {
            ObjectKind::Commit => {
                self.add_cruft_object(oid, Some(ObjectKind::Commit), b"", stored)?;
                let object = match self.odb.read(&oid) {
                    Ok(Some(object)) if object.kind == ObjectKind::Commit => object,
                    Ok(_) => return Ok(()),
                    Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                    Err(ReadError::Failed(error)) => return Err(error),
                };
                let headers = Headers::parse(&oid, &object.data)?;
                self.walk_cruft(headers.tree, ObjectKind::Tree, b"", mtime, visited)?;
                for parent in headers.parents {
                    self.walk_cruft(parent, ObjectKind::Commit, b"", mtime, visited)?;
                }
            }
            ObjectKind::Tree => {
                self.add_cruft_object(oid, Some(ObjectKind::Tree), path, stored)?;
                let object = match self.odb.read(&oid) {
                    Ok(Some(object)) if object.kind == ObjectKind::Tree => object,
                    Ok(_) => return Ok(()),
                    Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                    Err(ReadError::Failed(error)) => return Err(error),
                };
                for entry in tree::entries(&object.data, self.hash) {
                    let entry = entry?;
                    if entry.mode == tree::Mode::GITLINK {
                        continue;
                    }
                    let child = child_path(path, entry.name);
                    self.walk_cruft(entry.oid, entry.mode.object_kind(), &child, mtime, visited)?;
                }
            }
            ObjectKind::Blob => {
                self.add_cruft_object(oid, Some(ObjectKind::Blob), path, stored)?;
            }
            ObjectKind::Tag => {
                self.add_cruft_object(oid, Some(ObjectKind::Tag), b"", stored)?;
                let object = match self.odb.read(&oid) {
                    Ok(Some(object)) if object.kind == ObjectKind::Tag => object,
                    Ok(_) => return Ok(()),
                    Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                    Err(ReadError::Failed(error)) => return Err(error),
                };
                let Some(tag) = Tag::parse(&oid, &object.data)? else { return Ok(()) };
                let Some(target_kind) = self.kind_of(&tag.target)? else { return Ok(()) };
                self.walk_cruft(tag.target, target_kind, b"", mtime, visited)?;
            }
        }
        Ok(())
    }
}

fn child_path(base: &[u8], name: &[u8]) -> Vec<u8> {
    if base.is_empty() {
        return name.to_vec();
    }
    let mut path = Vec::with_capacity(base.len() + 1 + name.len());
    path.extend_from_slice(base);
    path.push(b'/');
    path.extend_from_slice(name);
    path
}
