//! Resolving object names (`HEAD:path`, `rev^{type}`, `:index-path`, short ids, reflogs),
//! replacements, and compatibility object ids.
//!
//! Adapted from upstream Git `object-name.c`, `tree-walk.c`, `refs.c`, `replace-object.c`,
//! `object-file-convert.c`, `loose.c` and `log-tree.c` (commit message search).

use std::collections::{BinaryHeap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;

use crate::object::{self, ObjectKind};
use crate::oid::{HashKind, Oid};
use crate::pack::index as git_index;
use crate::pack::store::{CompatMaps, ObjectStore, ReadFailure};
use crate::pack::tree::{self, TreeEntry};

#[derive(Clone, Debug)]
pub struct RepoInfo {
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
    pub work_tree: Option<PathBuf>,
    pub hash: HashKind,
    pub compat: Option<HashKind>,
    pub primary_objects: PathBuf,
    pub env_alternates: Vec<PathBuf>,
    pub index_file: PathBuf,
    pub replace_enabled: bool,
    pub cwd: PathBuf,
}

pub struct Resolver {
    pub info: RepoInfo,
    pub store: ObjectStore,
}

#[derive(Clone, Copy, Debug)]
pub struct Resolved {
    pub display: Oid,
    pub storage: Oid,
    pub compat: bool,
    pub mode: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct LoadedObject {
    pub resolved: Resolved,
    pub kind: ObjectKind,
    pub data: Vec<u8>,
    pub disk_size: u64,
    pub delta_base: Oid,
}

#[derive(Clone, Debug)]
pub enum ResolveOutcome {
    Found(Resolved),
    Missing,
    Ambiguous,
    Dangling,
    Loop,
    NotDir,
    SymlinkPath(Vec<u8>),
}

#[derive(Clone, Copy)]
struct ParsedOid {
    display: Oid,
    storage: Oid,
    compat: bool,
}

enum ParseOutcome {
    Found(ParsedOid),
    Ambiguous,
    Missing,
}

impl Resolver {
    pub fn new(info: RepoInfo) -> Self {
        let store = ObjectStore::new(
            info.hash,
            info.compat,
            info.primary_objects.clone(),
            info.env_alternates.clone(),
        );
        Self { info, store }
    }

    pub fn display_kind(&self, compat: bool) -> HashKind {
        if compat {
            self.info.compat.unwrap_or(self.info.hash)
        } else {
            self.info.hash
        }
    }

    fn resolved(&self, display: Oid, storage: Oid, compat: bool, mode: Option<u32>) -> Resolved {
        Resolved { display, storage, compat, mode }
    }

    fn parsed(&self, parsed: ParsedOid, mode: Option<u32>) -> Resolved {
        self.resolved(parsed.display, parsed.storage, parsed.compat, mode)
    }


    pub fn exists(&self, resolved: &Resolved) -> bool {
        self.store.exists(&resolved.storage)
    }

    /// Reads the object named by `resolved`, applying replacement unless `lookup_replace` is
    /// false, and converting to the compatibility hash representation when requested.
    pub fn load(&self, resolved: &Resolved, lookup_replace: bool) -> Result<LoadedObject, ReadFailure> {
        let mut storage = resolved.storage;
        if lookup_replace {
            storage = self.replace_target(storage);
        }
        let raw = self.store.lookup(&storage)?;
        if resolved.compat {
            let Some(compat) = self.info.compat else {
                return Err(ReadFailure::corrupt(vec![b"compat hash not configured".to_vec()]));
            };
            let mut maps = self.store.compat_maps();
            let mut visiting = HashSet::new();
            let data = convert_object(
                &self.store,
                self.info.hash,
                compat,
                raw.kind,
                &raw.data,
                &mut maps,
                &mut visiting,
            )
            .ok_or_else(|| ReadFailure::corrupt(vec![b"failed to convert object".to_vec()]))?;
            let delta_base = if raw.delta_base.is_null() {
                Oid::null(compat)
            } else {
                convert_oid(
                    &self.store,
                    self.info.hash,
                    compat,
                    raw.delta_base,
                    &mut maps,
                    &mut visiting,
                )
                .unwrap_or_else(|| Oid::null(compat))
            };
            Ok(LoadedObject {
                resolved: *resolved,
                kind: raw.kind,
                data,
                disk_size: raw.disk_size,
                delta_base,
            })
        } else {
            let delta_base = if raw.delta_base.is_null() {
                Oid::null(self.info.hash)
            } else {
                raw.delta_base
            };
            Ok(LoadedObject {
                resolved: *resolved,
                kind: raw.kind,
                data: raw.data,
                disk_size: raw.disk_size,
                delta_base,
            })
        }
    }

    /// Peels tags (and commits to their tree when `expected` is a tree) until the requested
    /// type is reached. Mirrors upstream `odb_read_object_peeled`.
    pub fn peel_to_type(&self, resolved: &Resolved, expected: ObjectKind) -> Result<LoadedObject, ReadFailure> {
        let mut current = *resolved;
        for _ in 0..10 {
            let loaded = self.load(&current, true)?;
            if loaded.kind == expected {
                return Ok(loaded);
            }
            let reference = match (loaded.kind, expected) {
                (ObjectKind::Tag, _) => b"object ".as_slice(),
                (ObjectKind::Commit, ObjectKind::Tree) => b"tree ".as_slice(),
                _ => return Err(ReadFailure::missing()),
            };
            let Some(next) = parse_oid_line(&loaded.data, reference, current.display.kind()) else {
                return Err(ReadFailure::missing());
            };
            let storage = if current.compat {
                let maps = self.store.compat_maps();
                maps.compat_to_storage.get(&next).copied().unwrap_or(next)
            } else {
                next
            };
            current = Resolved { display: next, storage, compat: current.compat, mode: None };
        }
        Err(ReadFailure::missing())
    }

    fn display_for_storage(&self, storage: Oid, compat: bool) -> Oid {
        if !compat {
            return storage;
        }
        self.compat_of_storage(storage).unwrap_or(storage)
    }

    fn compat_of_storage(&self, storage: Oid) -> Option<Oid> {
        let compat = self.info.compat?;
        let mut maps = self.store.compat_maps();
        let mut visiting = HashSet::new();
        convert_oid(&self.store, self.info.hash, compat, storage, &mut maps, &mut visiting)
    }

    fn replace_target(&self, storage: Oid) -> Oid {
        if !self.info.replace_enabled {
            return storage;
        }
        let mut current = storage;
        for _ in 0..10 {
            let mut name = b"refs/replace/".to_vec();
            name.extend_from_slice(current.to_string().as_bytes());
            let Some(next) = self.resolve_ref_exact(&name) else { break };
            if next == current || next.kind() != self.info.hash {
                break;
            }
            current = next;
        }
        current
    }

    fn read_ref_file(&self, path: &PathBuf, depth: usize) -> Option<Oid> {
        if depth > 10 {
            return None;
        }
        let data = fs::read(path).ok()?;
        let text = trim_newlines(&data);
        if let Some(target) = text.strip_prefix(b"ref:") {
            let target = trim_newlines(&target[1..]);
            let mut resolved = self.resolve_ref_exact(target);
            if resolved.is_none() {
                resolved = self.resolve_ref_exact(&[b"refs/".as_slice(), target].concat());
            }
            return resolved;
        }
        Oid::from_hex(self.info.hash, text)
    }

    fn packed_ref(&self, name: &[u8]) -> Option<Oid> {
        let data = fs::read(self.info.common_dir.join("packed-refs")).ok()?;
        for line in data.split(|&byte| byte == b'\n') {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line.is_empty() || line[0] == b'#' || line[0] == b'^' {
                continue;
            }
            let Some(space) = line.iter().position(|&byte| byte == b' ') else { continue };
            if &line[space + 1..] == name {
                return Oid::from_hex(self.info.hash, &line[..space]);
            }
        }
        None
    }

    fn resolve_ref_exact(&self, name: &[u8]) -> Option<Oid> {
        if name == b"HEAD" {
            return self.read_ref_file(&self.info.git_dir.join("HEAD"), 0);
        }
        let first = self.info.git_dir.join(OsStr::from_bytes(name));
        if let Some(oid) = self.read_ref_file(&first, 0) {
            return Some(oid);
        }
        if self.info.common_dir != self.info.git_dir {
            let shared = self.info.common_dir.join(OsStr::from_bytes(name));
            if let Some(oid) = self.read_ref_file(&shared, 0) {
                return Some(oid);
            }
        }
        self.packed_ref(name)
    }

    fn resolve_ref_dwim(&self, name: &[u8]) -> Option<Oid> {
        if name == b"HEAD" {
            return self.resolve_ref_exact(b"HEAD");
        }
        let candidates: Vec<Vec<u8>> = vec![
            name.to_vec(),
            [b"refs/".as_slice(), name].concat(),
            [b"refs/tags/".as_slice(), name].concat(),
            [b"refs/heads/".as_slice(), name].concat(),
            [b"refs/remotes/".as_slice(), name].concat(),
            [b"refs/remotes/".as_slice(), name, b"/HEAD"].concat(),
        ];
        for candidate in candidates {
            if let Some(oid) = self.resolve_ref_exact(&candidate) {
                return Some(oid);
            }
        }
        None
    }

    pub fn resolve(&self, name: &[u8], follow_symlinks: bool) -> ResolveOutcome {
        match self.parse_oid_1(name) {
            ParseOutcome::Found(parsed) => return ResolveOutcome::Found(self.parsed(parsed, None)),
            ParseOutcome::Ambiguous => return ResolveOutcome::Ambiguous,
            ParseOutcome::Missing => {}
        }
        if name.first() == Some(&b':') {
            return self.resolve_index_path(name);
        }
        if let Some(colon) = find_path_colon(name) {
            let treeish = &name[..colon];
            let filename = &name[colon + 1..];
            let parsed = match self.parse_oid_1(treeish) {
                ParseOutcome::Found(parsed) => parsed,
                _ => return ResolveOutcome::Missing,
            };
            let root = self.parsed(parsed, None);
            return if follow_symlinks {
                self.follow_symlinks(&root, filename)
            } else {
                self.lookup_tree_path(&root, filename)
            };
        }
        ResolveOutcome::Missing
    }

    fn resolve_index_path(&self, name: &[u8]) -> ResolveOutcome {
        if name.len() > 2 && name[1] == b'/' {
            return ResolveOutcome::Missing;
        }
        let (stage, path) = if name.len() >= 3 && name[2] == b':' && (b'0'..=b'3').contains(&name[1]) {
            (name[1] - b'0', &name[3..])
        } else {
            (0, &name[1..])
        };
        let path = self.relative_path(path);
        match git_index::lookup(&self.info.index_file, self.info.hash, &path, stage) {
            Ok(Some((oid, mode))) => ResolveOutcome::Found(self.resolved(oid, oid, false, Some(mode))),
            _ => ResolveOutcome::Missing,
        }
    }

    fn relative_path(&self, path: &[u8]) -> Vec<u8> {
        if !path.starts_with(b"./") && !path.starts_with(b"../") {
            return path.to_vec();
        }
        let Some(root) = &self.info.work_tree else { return path.to_vec() };
        let Ok(relative) = self.info.cwd.strip_prefix(root) else { return path.to_vec() };
        let mut full = relative.as_os_str().as_bytes().to_vec();
        if !full.is_empty() && !full.ends_with(b"/") {
            full.push(b'/');
        }
        full.extend_from_slice(path);
        normalize_path(&full)
    }

    fn parse_oid_1(&self, name: &[u8]) -> ParseOutcome {
        if let Some(found) = self.peel_onion(name) {
            return found;
        }
        if let Some(found) = self.reflog_oid(name) {
            return ParseOutcome::Found(found);
        }
        if name.len() == self.info.hash.hex_len()
            && name.iter().all(u8::is_ascii_hexdigit)
            && let Some(oid) = Oid::from_hex(self.info.hash, name)
        {
            return ParseOutcome::Found(ParsedOid { display: oid, storage: oid, compat: false });
        }
        if let Some(compat_kind) = self.info.compat
            && name.len() == compat_kind.hex_len()
            && name.iter().all(u8::is_ascii_hexdigit)
            && let Some(oid) = Oid::from_hex(compat_kind, name)
        {
            let maps = self.store.compat_maps();
            if let Some(&storage) = maps.compat_to_storage.get(&oid) {
                return ParseOutcome::Found(ParsedOid { display: oid, storage, compat: true });
            }
            return ParseOutcome::Missing;
        }
        if let Some(oid) = self.resolve_ref_dwim(name) {
            return ParseOutcome::Found(ParsedOid { display: oid, storage: oid, compat: false });
        }
        if name.len() >= 4
            && name.len() < self.info.hash.hex_len()
            && name.iter().all(u8::is_ascii_hexdigit)
        {
            let prefix: Vec<u8> = name.iter().map(u8::to_ascii_lowercase).collect();
            let matches = self.store.prefix_matches(&prefix);
            return match matches.len() {
                0 => ParseOutcome::Missing,
                1 => ParseOutcome::Found(ParsedOid {
                    display: matches[0],
                    storage: matches[0],
                    compat: false,
                }),
                _ => ParseOutcome::Ambiguous,
            };
        }
        ParseOutcome::Missing
    }

    fn reflog_oid(&self, name: &[u8]) -> Option<ParsedOid> {
        if name.last() != Some(&b'}') || name.len() < 4 {
            return None;
        }
        let mut at = None;
        for index in (0..name.len() - 1).rev() {
            if name[index] == b'@' && name[index + 1] == b'{' {
                let mark = &name[index + 2..name.len() - 1];
                if mark.first() == Some(&b'-') && index != 0 {
                    continue;
                }
                if mark.iter().all(|byte| byte.is_ascii_digit()) && !mark.is_empty() {
                    at = Some(index);
                    break;
                }
                if mark.is_empty() {
                    at = Some(index);
                    break;
                }
                // upstream or push marks are not handled; keep looking left
            }
        }
        let at = at?;
        let reference = &name[..at];
        let oid = if reference.is_empty() {
            self.resolve_ref_exact(b"HEAD")?
        } else {
            self.resolve_ref_dwim(reference)?
        };
        Some(ParsedOid { display: oid, storage: oid, compat: false })
    }

    fn peel_onion(&self, name: &[u8]) -> Option<ParseOutcome> {
        if name.len() < 4 || name.last() != Some(&b'}') {
            return None;
        }
        let mut brace = name.len() - 1;
        loop {
            if name[brace] == b'{' && brace > 0 && name[brace - 1] == b'^' {
                break;
            }
            if brace == 0 {
                return None;
            }
            brace -= 1;
        }
        let prefix = &name[..brace - 1];
        let spec = &name[brace + 1..name.len() - 1];
        let prefix_parsed = match self.parse_oid_1(prefix) {
            ParseOutcome::Found(parsed) => parsed,
            ParseOutcome::Ambiguous => return Some(ParseOutcome::Ambiguous),
            ParseOutcome::Missing => return Some(ParseOutcome::Missing),
        };
        let mut current = prefix_parsed;
        let (expected, search) = if spec.is_empty() || spec == b"object" {
            (None, None)
        } else if let Some(rest) = spec.strip_prefix(b"/") {
            (Some(ObjectKind::Commit), Some(rest))
        } else {
            let kind = ObjectKind::from_name(spec)?;
            (Some(kind), None)
        };
        // `^{}` and `^{object}` peel tags; a type peels until that type is reached.
        let mut kind = match self.load(&self.parsed(current, None), true) {
            Ok(loaded) => loaded.kind,
            Err(_) => return Some(ParseOutcome::Missing),
        };
        let peel_any = spec.is_empty() || spec == b"object";
        loop {
            if peel_any && kind != ObjectKind::Tag {
                break;
            }
            if !peel_any && Some(kind) == expected {
                break;
            }
            let ok = self.load(&self.parsed(current, None), true).ok();
            let Some(loaded) = ok else { return Some(ParseOutcome::Missing) };
            let reference = match (kind, expected) {
                (ObjectKind::Tag, _) => b"object ".as_slice(),
                (ObjectKind::Commit, Some(ObjectKind::Tree)) => b"tree ".as_slice(),
                _ => return Some(ParseOutcome::Missing),
            };
            let Some(next) = parse_oid_line(&loaded.data, reference, current.display.kind()) else {
                return Some(ParseOutcome::Missing);
            };
            let storage = if current.compat {
                let maps = self.store.compat_maps();
                maps.compat_to_storage.get(&next).copied().unwrap_or(next)
            } else {
                next
            };
            current = ParsedOid { display: next, storage, compat: current.compat };
            kind = match self.load(&self.parsed(current, None), true) {
                Ok(loaded) => loaded.kind,
                Err(_) => return Some(ParseOutcome::Missing),
            };
        }
        if let Some(pattern) = search {
            let found = self.search_commit_message(current, pattern)?;
            current = found;
        }
        Some(ParseOutcome::Found(current))
    }

    fn search_commit_message(&self, start: ParsedOid, pattern: &[u8]) -> Option<ParsedOid> {
        let (negative, pattern) = if pattern.first() == Some(&b'!') {
            let rest = &pattern[1..];
            if rest.first() == Some(&b'-') {
                (true, &rest[1..])
            } else if rest.first() == Some(&b'!') {
                (false, rest)
            } else {
                return None;
            }
        } else {
            (false, pattern)
        };
        let anchored = pattern.first() == Some(&b'^');
        let pattern = if anchored { &pattern[1..] } else { pattern };
        let mut heap: BinaryHeap<(i64, Oid)> = BinaryHeap::new();
        let initial = self.commit_time(start.storage).unwrap_or(0);
        heap.push((initial, start.storage));
        let mut seen: HashSet<Oid> = HashSet::new();
        while let Some((_, oid)) = heap.pop() {
            if !seen.insert(oid) {
                continue;
            }
            let raw = self.store.lookup(&oid).ok()?;
            if raw.kind != ObjectKind::Commit {
                continue;
            }
            let body = match raw.data.windows(2).position(|pair| pair == b"\n\n") {
                Some(at) => &raw.data[at + 2..],
                None => &raw.data[..],
            };
            let matches = if anchored { body.starts_with(pattern) } else { contains(body, pattern) };
            if matches != negative {
                return Some(ParsedOid { display: oid, storage: oid, compat: false });
            }
            for parent in parse_oid_lines(&raw.data, b"parent ", self.info.hash) {
                if !seen.contains(&parent) {
                    let timestamp = self.commit_time(parent).unwrap_or(0);
                    heap.push((timestamp, parent));
                }
            }
        }
        None
    }

    fn commit_time(&self, oid: Oid) -> Option<i64> {
        let raw = self.store.lookup(&oid).ok()?;
        if raw.kind != ObjectKind::Commit {
            return None;
        }
        for line in raw.data.split(|&byte| byte == b'\n') {
            if let Some(rest) = line.strip_prefix(b"committer ") {
                let mut parts = rest.rsplit(|&byte| byte == b' ');
                let _timezone = parts.next()?;
                let timestamp = parts.next()?;
                return std::str::from_utf8(timestamp).ok()?.parse().ok();
            }
        }
        None
    }

    fn peel_to_tree(&self, storage: Oid) -> Option<Oid> {
        let mut current = self.replace_target(storage);
        for _ in 0..10 {
            let raw = self.store.lookup(&current).ok()?;
            match raw.kind {
                ObjectKind::Tree => return Some(current),
                ObjectKind::Commit => {
                    current = self.replace_target(parse_oid_line(&raw.data, b"tree ", self.info.hash)?);
                }
                ObjectKind::Tag => {
                    current = self.replace_target(parse_oid_line(&raw.data, b"object ", self.info.hash)?);
                }
                ObjectKind::Blob => return None,
            }
        }
        None
    }

    fn load_tree_storage(&self, root_storage: Oid) -> Option<(Oid, Vec<TreeEntry>)> {
        let tree_oid = self.peel_to_tree(root_storage)?;
        let raw = self.store.lookup(&tree_oid).ok()?;
        if raw.kind != ObjectKind::Tree {
            return None;
        }
        let entries = tree::parse_with(&raw.data, self.info.hash).ok()?;
        Some((tree_oid, entries))
    }

    fn lookup_tree_path(&self, root: &Resolved, filename: &[u8]) -> ResolveOutcome {
        let filename = self.relative_path(filename);
        let Some((tree_oid, entries)) = self.load_tree_storage(root.storage) else {
            return ResolveOutcome::Missing;
        };
        if filename.is_empty() {
            let display = self.display_for_storage(tree_oid, root.compat);
            return ResolveOutcome::Found(self.resolved(display, tree_oid, root.compat, None));
        }
        let mut remaining = filename.as_slice();
        let mut current_tree = tree_oid;
        let mut current_entries = entries;
        loop {
            let mut components = remaining.splitn(2, |&byte| byte == b'/');
            let Some(component) = components.next() else { return ResolveOutcome::Missing };
            let rest = components.next();
            let Some(entry) = current_entries.iter().find(|entry| entry.name == component) else {
                return ResolveOutcome::Missing;
            };
            if tree::is_dir(entry.mode) {
                if let Some(next) = rest {
                    let Some((next_tree, next_entries)) = self.load_tree_storage(entry.oid) else {
                        return ResolveOutcome::Missing;
                    };
                    current_tree = next_tree;
                    current_entries = next_entries;
                    remaining = next;
                    continue;
                }
                let storage = entry.oid;
                let display = self.display_for_storage(storage, root.compat);
                return ResolveOutcome::Found(self.resolved(display, storage, root.compat, Some(entry.mode)));
            }
            if rest.is_some() {
                return ResolveOutcome::Missing;
            }
            let _ = current_tree;
            let storage = entry.oid;
            let display = self.display_for_storage(storage, root.compat);
            return ResolveOutcome::Found(self.resolved(display, storage, root.compat, Some(entry.mode)));
        }
    }

    fn follow_symlinks(&self, root: &Resolved, filename: &[u8]) -> ResolveOutcome {
        let filename = self.relative_path(filename);
        let Some((root_tree, _)) = self.load_tree_storage(root.storage) else {
            return ResolveOutcome::Missing;
        };
        let mut namebuf: Vec<u8> = filename;
        let mut stack: Vec<(Oid, Vec<TreeEntry>)> = Vec::new();
        let mut pending: Option<Oid> = Some(root_tree);
        let mut follows_remaining = 40usize;
        let mut retval = ResolveOutcome::Missing;
        loop {
            if let Some(next) = pending.take() {
                let Some((tree_oid, entries)) = self.load_tree_storage(next) else {
                    return retval;
                };
                stack.push((tree_oid, entries));
                if namebuf.is_empty() {
                    let tree_oid = stack[stack.len() - 1].0;
                    let display = self.display_for_storage(tree_oid, root.compat);
                    return ResolveOutcome::Found(self.resolved(display, tree_oid, root.compat, None));
                }
                if stack[stack.len() - 1].1.is_empty() {
                    return retval;
                }
            }
            while namebuf.first() == Some(&b'/') {
                namebuf.remove(0);
            }
            let slash = namebuf.iter().position(|&byte| byte == b'/');
            let component_len = slash.unwrap_or(namebuf.len());
            let component = namebuf[..component_len].to_vec();
            let has_remainder = slash.is_some();
            if component.is_empty() {
                let tree_oid = stack[stack.len() - 1].0;
                let display = self.display_for_storage(tree_oid, root.compat);
                return ResolveOutcome::Found(self.resolved(display, tree_oid, root.compat, None));
            }
            if component == b".." {
                if stack.len() == 1 {
                    return ResolveOutcome::SymlinkPath(namebuf);
                }
                stack.pop();
                let remove = if has_remainder { component_len + 1 } else { component_len };
                namebuf.drain(0..remove);
                if namebuf.is_empty() {
                    let tree_oid = stack[stack.len() - 1].0;
                    let display = self.display_for_storage(tree_oid, root.compat);
                    return ResolveOutcome::Found(self.resolved(display, tree_oid, root.compat, None));
                }
                continue;
            }
            let entry = stack[stack.len() - 1].1.iter().find(|entry| entry.name == component).cloned();
            let Some(entry) = entry else {
                return retval;
            };
            if tree::is_dir(entry.mode) {
                if !has_remainder {
                    let storage = entry.oid;
                    let display = self.display_for_storage(storage, root.compat);
                    return ResolveOutcome::Found(self.resolved(display, storage, root.compat, Some(entry.mode)));
                }
                namebuf.drain(0..component_len + 1);
                pending = Some(entry.oid);
                continue;
            }
            if tree::is_regular(entry.mode) || tree::is_gitlink(entry.mode) {
                if !has_remainder {
                    let storage = entry.oid;
                    let display = self.display_for_storage(storage, root.compat);
                    return ResolveOutcome::Found(self.resolved(display, storage, root.compat, Some(entry.mode)));
                }
                return ResolveOutcome::NotDir;
            }
            if tree::is_symlink(entry.mode) {
                if follows_remaining == 0 {
                    return ResolveOutcome::Loop;
                }
                follows_remaining -= 1;
                retval = ResolveOutcome::Dangling;
                let Ok(blob) = self.store.lookup(&entry.oid) else {
                    return ResolveOutcome::Dangling;
                };
                if blob.kind != ObjectKind::Blob {
                    return ResolveOutcome::Dangling;
                }
                if blob.data.first() == Some(&b'/') {
                    return ResolveOutcome::SymlinkPath(blob.data);
                }
                namebuf.splice(0..component_len, blob.data);
                continue;
            }
            return ResolveOutcome::Missing;
        }
    }
}

fn parse_oid_line(data: &[u8], prefix: &[u8], kind: HashKind) -> Option<Oid> {
    let rest = data.strip_prefix(prefix)?;
    let end = rest.iter().position(|&byte| byte == b'\n').unwrap_or(rest.len());
    Oid::from_hex(kind, &rest[..end])
}

fn parse_oid_lines(data: &[u8], prefix: &[u8], kind: HashKind) -> Vec<Oid> {
    data.split(|&byte| byte == b'\n')
        .filter_map(|line| Oid::from_hex(kind, line.strip_prefix(prefix)?))
        .collect()
}

fn trim_newlines(text: &[u8]) -> &[u8] {
    let end = text.iter().rposition(|byte| !matches!(byte, b'\n' | b'\r')).map_or(0, |last| last + 1);
    &text[..end]
}

fn find_path_colon(name: &[u8]) -> Option<usize> {
    let mut depth = 0usize;
    let mut index = 0usize;
    while index < name.len() {
        let byte = name[index];
        if (byte == b'@' || byte == b'^') && name.get(index + 1) == Some(&b'{') {
            depth += 1;
            index += 2;
            continue;
        }
        if depth > 0 && byte == b'}' {
            depth -= 1;
        } else if depth == 0 && byte == b':' {
            return Some(index);
        }
        index += 1;
    }
    None
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|window| window == needle)
}

fn normalize_path(path: &[u8]) -> Vec<u8> {
    let mut parts: Vec<&[u8]> = Vec::new();
    for part in path.split(|&byte| byte == b'/') {
        match part {
            b"" | b"." => {}
            b".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join(&b'/')
}

fn convert_oid(
    store: &ObjectStore,
    hash: HashKind,
    compat: HashKind,
    storage: Oid,
    maps: &mut CompatMaps,
    visiting: &mut HashSet<Oid>,
) -> Option<Oid> {
    if storage.is_null() {
        return Some(Oid::null(compat));
    }
    if let Some(&mapped) = maps.storage_to_compat.get(&storage) {
        return Some(mapped);
    }
    if !visiting.insert(storage) {
        return None;
    }
    let raw = store.lookup(&storage).ok()?;
    let converted = convert_object(store, hash, compat, raw.kind, &raw.data, maps, visiting)?;
    visiting.remove(&storage);
    let oid = object::hash_object(compat, raw.kind, &converted).ok()?;
    maps.add(storage, oid);
    Some(oid)
}

fn convert_object(
    store: &ObjectStore,
    hash: HashKind,
    compat: HashKind,
    kind: ObjectKind,
    data: &[u8],
    maps: &mut CompatMaps,
    visiting: &mut HashSet<Oid>,
) -> Option<Vec<u8>> {
    match kind {
        ObjectKind::Blob => Some(data.to_vec()),
        ObjectKind::Tree => {
            let entries = tree::parse_with(data, hash).ok()?;
            let mut out = Vec::with_capacity(data.len() + entries.len() * (compat.raw_len().saturating_sub(hash.raw_len())));
            for entry in entries {
                out.extend_from_slice(format!("{:o} ", entry.mode).as_bytes());
                out.extend_from_slice(&entry.name);
                out.push(0);
                let mapped = convert_oid(store, hash, compat, entry.oid, maps, visiting)?;
                out.extend_from_slice(mapped.as_raw());
            }
            Some(out)
        }
        ObjectKind::Commit => convert_commit(store, hash, compat, data, maps, visiting),
        ObjectKind::Tag => {
            let newline = data.iter().position(|&byte| byte == b'\n').unwrap_or(data.len());
            let first = &data[..newline];
            let oid = Oid::from_hex(hash, first.strip_prefix(b"object ")?)?;
            let mapped = convert_oid(store, hash, compat, oid, maps, visiting)?;
            let mut out = format!("object {mapped}\n").into_bytes();
            if newline < data.len() {
                out.extend_from_slice(&data[newline + 1..]);
            }
            Some(out)
        }
    }
}

fn convert_commit(
    store: &ObjectStore,
    hash: HashKind,
    compat: HashKind,
    data: &[u8],
    maps: &mut CompatMaps,
    visiting: &mut HashSet<Oid>,
) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(data.len());
    let mut at = 0usize;
    while at < data.len() {
        let end = data[at..].iter().position(|&byte| byte == b'\n').map_or(data.len(), |offset| at + offset);
        let line = &data[at..end];
        let mut next = if end < data.len() { end + 1 } else { end };
        if line.is_empty() {
            out.extend_from_slice(&data[at..]);
            break;
        }
        if let Some(hex) = line.strip_prefix(b"tree ") {
            let oid = Oid::from_hex(hash, hex)?;
            let mapped = convert_oid(store, hash, compat, oid, maps, visiting)?;
            out.extend_from_slice(format!("tree {mapped}\n").as_bytes());
        } else if let Some(hex) = line.strip_prefix(b"parent ") {
            let oid = Oid::from_hex(hash, hex)?;
            let mapped = convert_oid(store, hash, compat, oid, maps, visiting)?;
            out.extend_from_slice(format!("parent {mapped}\n").as_bytes());
        } else if line.starts_with(b"author ")
            || line.starts_with(b"committer ")
            || line.starts_with(b"encoding ")
            || line.starts_with(b"gpgsig")
            || line.starts_with(b" ")
        {
            out.extend_from_slice(line);
            out.push(b'\n');
        } else {
            return None;
        }
        while next < data.len() && data[next] == b' ' {
            let line_end =
                data[next..].iter().position(|&byte| byte == b'\n').map_or(data.len(), |offset| next + offset);
            out.extend_from_slice(&data[next..line_end]);
            out.push(b'\n');
            next = if line_end < data.len() { line_end + 1 } else { line_end };
        }
        at = next;
    }
    Some(out)
}

/// Re-exported only so the command layer can name the failure type without depending on the
/// store submodule path.
pub type StoreFailure = ReadFailure;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colons_inside_revision_braces_are_not_paths() {
        assert_eq!(find_path_colon(b"HEAD:hello"), Some(4));
        assert_eq!(find_path_colon(b"other^{/testing:}:hello"), Some(17));
        assert_eq!(find_path_colon(b"foo{bar:hello"), Some(7));
        assert_eq!(find_path_colon(b"foo@@{0}:hello"), Some(8));
        assert_eq!(find_path_colon(b"HEAD"), None);
    }

    #[test]
    fn relative_paths_fold_dots() {
        assert_eq!(normalize_path(b"dir/../morx"), b"morx");
        assert_eq!(normalize_path(b"a/./b"), b"a/b");
    }
}
