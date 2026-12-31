//! Choosing which objects go into the pack, and what is known about them.

use crate::attributes::{Sources, Value};
use crate::object::ObjectKind;
use crate::odb::ReadError;
use crate::oid::Oid;
use crate::tree;
use crate::Error;
use crate::Result;

use super::PackWrite;
use super::entry::{Entry, name_hash};

impl PackWrite<'_> {
    pub(super) fn select(&mut self) -> Result<()> {
        self.apply_keep_pack_list();
        if self.options.cruft {
            self.read_cruft()?;
        } else if let Some(mode) = self.options.stdin_packs {
            self.read_stdin_packs(mode)?;
        } else if !self.options.revs {
            self.read_object_list()?;
        } else {
            self.read_revisions()?;
        }
        if self.options.revs {
            if self.options.unpack_unreachable && self.options.unpack_unreachable_expiration != 0 {
                self.collect_recent_objects()?;
            }
            if self.options.keep_unreachable {
                self.add_objects_in_unpacked_packs()?;
            }
            if self.options.pack_loose_unreachable {
                self.add_loose_unreachable()?;
            }
            if self.options.unpack_unreachable {
                self.loosen_unused_packed_objects()?;
            }
        }
        if self.options.include_tag && self.entries.nr_result > 0 {
            self.add_ref_tags()?;
        }
        Ok(())
    }

    fn apply_keep_pack_list(&mut self) {
        for name in &self.options.keep_packs {
            if let Some(&at) = self.packs.by_name.get(name)
                && self.packs.list[at].local
            {
                self.packs.list[at].keep_in_core = true;
            }
        }
    }

    pub(super) fn keep_flags(&self) -> (bool, bool, bool) {
        let disk = self.options.honor_pack_keep
            && self.packs.list.iter().any(|pack| pack.local && pack.keep);
        let core = self.packs.list.iter().any(|pack| pack.keep_in_core);
        let open = self.packs.list.iter().any(|pack| pack.keep_in_core_open);
        (disk, core, open)
    }

    fn exists_in_alternate(&self, oid: &Oid) -> bool {
        for pack in &self.packs.list {
            if !pack.local && pack.holds(oid).is_some() {
                return true;
            }
        }
        let hex = oid.to_string();
        let (shard, rest) = hex.split_at(2);
        for directory in self.odb.alternates() {
            if directory.join(shard).join(rest).is_file() {
                return true;
            }
        }
        false
    }

    /// Upstream `want_object_in_pack_mtime` with the keep, local and incremental flags.
    pub(super) fn want_object(&mut self, oid: &Oid, exclude: bool, mtime: u32) -> Result<bool> {
        if exclude {
            return Ok(true);
        }
        if self.options.local && self.exists_in_alternate(oid) {
            return Ok(false);
        }
        let containing = self.packs.find(oid);
        if self.options.incremental && !containing.is_empty() {
            return Ok(false);
        }
        let (disk, core, open) = self.keep_flags();
        if disk || core || open {
            let kept_cruft = self.packs.list.iter().any(|pack| pack.keep_in_core && pack.cruft);
            if !kept_cruft {
                for at in containing {
                    let pack = &self.packs.list[at];
                    if (disk && pack.keep)
                        || (core && pack.keep_in_core)
                        || (open && pack.keep_in_core_open)
                    {
                        return Ok(false);
                    }
                }
            } else {
                for at in containing {
                    let pack = &self.packs.list[at];
                    let ignored = (disk && pack.keep)
                        || (core && pack.keep_in_core)
                        || (open && pack.keep_in_core_open);
                    if !ignored {
                        continue;
                    }
                    if !pack.cruft {
                        return Ok(false);
                    }
                    let Some(position) = pack.holds(oid) else { continue };
                    if mtime <= pack.mtime_at(position) {
                        return Ok(false);
                    }
                }
            }
        }
        if self.exclusions.by_oid.contains_key(oid) {
            self.exclusions.excluded.push(*oid);
            return Ok(false);
        }
        Ok(true)
    }

    pub(super) fn no_try_delta(&mut self, path: &[u8]) -> Result<bool> {
        if path.is_empty() {
            return Ok(false);
        }
        if self.attributes.is_none() {
            let attributes = crate::attributes::Attributes::load(
                self.environment,
                &self.repository.config,
                self.repository.work_tree.as_deref(),
                Some(self.repository.common_dir.as_path()),
            )?;
            self.attributes = Some(attributes);
        }
        let Some(attributes) = &self.attributes else { return Ok(false) };
        let sources = Sources {
            repository: Some(self.repository),
            odb: Some(self.odb),
            index: None,
        };
        let values = attributes.get(sources, path)?;
        Ok(matches!(values.get(b"delta".as_slice()), Some(Value::False)))
    }

    /// Upstream `add_object_entry`: duplicate handling, exclusion rules and the entry.
    pub(super) fn add_object_entry(
        &mut self,
        oid: Oid,
        kind: Option<ObjectKind>,
        name: &[u8],
        exclude: bool,
    ) -> Result<Option<usize>> {
        self.seen += 1;
        if self.entries.have_duplicate(&oid, exclude).is_some() {
            return Ok(None);
        }
        if !self.want_object(&oid, exclude, 0)? {
            self.skip_bitmap("disabling bitmap writing, as some objects are not being packed");
            return Ok(None);
        }
        let mut entry = Entry::new(oid, kind);
        entry.name_hash = name_hash(self.options.name_hash_version, name);
        entry.no_try_delta = !name.is_empty() && self.no_try_delta(name)?;
        entry.preferred_base = exclude;
        Ok(Some(self.entries.insert(entry)))
    }

    /// Adds an object already found in an existing pack, for `--stdin-packs` and cruft packs.
    pub(super) fn add_object_from_pack(
        &mut self,
        oid: Oid,
        kind: Option<ObjectKind>,
        name: &[u8],
        mtime: u32,
    ) -> Result<Option<usize>> {
        self.seen += 1;
        if self.entries.have_duplicate(&oid, false).is_some() {
            return Ok(None);
        }
        if !self.want_object(&oid, false, mtime)? {
            return Ok(None);
        }
        let mut entry = Entry::new(oid, kind);
        entry.name_hash = name_hash(self.options.name_hash_version, name);
        entry.no_try_delta = !name.is_empty() && self.no_try_delta(name)?;
        entry.cruft_mtime = mtime;
        Ok(Some(self.entries.insert(entry)))
    }

    /// Adds an existing entry or updates the name of one that is already packed.
    pub(super) fn add_cruft_object(
        &mut self,
        oid: Oid,
        kind: Option<ObjectKind>,
        name: &[u8],
        mtime: u32,
    ) -> Result<()> {
        if let Some(at) = self.entries.find(&oid) {
            if !name.is_empty() {
                let hash = name_hash(self.options.name_hash_version, name);
                let no_try = self.no_try_delta(name)?;
                let entry = &mut self.entries.entries[at];
                entry.name_hash = hash;
                entry.no_try_delta = no_try;
            }
            if mtime > self.entries.entries[at].cruft_mtime {
                self.entries.entries[at].cruft_mtime = mtime;
            }
            return Ok(());
        }
        if let Some(at) = self.add_object_from_pack(oid, kind, name, mtime)? {
            self.entries.entries[at].cruft_mtime = mtime;
        }
        Ok(())
    }

    pub(super) fn add_preferred_base(&mut self, oid: &Oid) {
        if self.options.window <= self.pbase_trees.len() as i64 {
            return;
        }
        let Ok(Some((tree_oid, _))) = self.odb.read_peeled(oid, ObjectKind::Tree) else {
            return;
        };
        if self.pbase_trees.contains(&tree_oid) {
            return;
        }
        self.pbase_trees.push(tree_oid);
    }

    /// Upstream `add_preferred_base_object`: names an object at `path` in a boundary tree
    /// as a preferred base, outside the pack.
    pub(super) fn add_preferred_base_object(&mut self, path: &[u8]) -> Result<()> {
        if self.pbase_trees.is_empty() {
            return Ok(());
        }
        let hash = crate::packwrite::entry::name_hash(self.options.name_hash_version, path);
        if !self.pbase_paths.insert(hash) {
            return Ok(());
        }
        let trees = self.pbase_trees.clone();
        for tree_oid in trees {
            let Some((entry_oid, entry_kind)) = self.find_in_tree(&tree_oid, path)? else { continue };
            self.add_object_entry(entry_oid, Some(entry_kind), path, true)?;
        }
        Ok(())
    }

    fn find_in_tree(&self, tree_oid: &Oid, path: &[u8]) -> Result<Option<(Oid, ObjectKind)>> {
        if path.is_empty() {
            return Ok(Some((*tree_oid, ObjectKind::Tree)));
        }
        let mut current = *tree_oid;
        let mut rest = path;
        loop {
            let Some(object) = self.odb.read(&current).map_err(Error::from)? else { return Ok(None) };
            if object.kind != ObjectKind::Tree {
                return Ok(None);
            }
            let (component, tail) = match rest.iter().position(|&byte| byte == b'/') {
                Some(at) => (&rest[..at], Some(&rest[at + 1..])),
                None => (rest, None),
            };
            let mut found = None;
            for entry in tree::entries(&object.data, self.hash) {
                let entry = entry?;
                if entry.name == component {
                    found = Some(entry);
                    break;
                }
            }
            let Some(entry) = found else { return Ok(None) };
            if entry.mode == tree::Mode::GITLINK {
                return Ok(None);
            }
            let kind = entry.mode.object_kind();
            match tail {
                None => return Ok(Some((entry.oid, kind))),
                Some(tail) => {
                    if kind != ObjectKind::Tree {
                        return Ok(None);
                    }
                    current = entry.oid;
                    rest = tail;
                }
            }
        }
    }

    fn add_objects_in_unpacked_packs(&mut self) -> Result<()> {
        let count = self.packs.list.len();
        for at in 0..count {
            let pack = &self.packs.list[at];
            if !pack.local || pack.keep || pack.keep_in_core || pack.keep_in_core_open {
                continue;
            }
            let objects = self.packs.pack_order_objects(at);
            for (oid, _) in objects {
                self.add_object_entry(oid, None, b"", false)?;
            }
        }
        Ok(())
    }

    fn add_loose_unreachable(&mut self) -> Result<()> {
        let mut found: Vec<Oid> = Vec::new();
        self.odb.loose_files(&mut |file| {
            if let Some(oid) = file.oid {
                found.push(oid);
            }
        });
        for oid in found {
            self.add_object_entry(oid, None, b"", false)?;
        }
        Ok(())
    }

    fn collect_recent_objects(&mut self) -> Result<()> {
        let expiration = self.options.unpack_unreachable_expiration;
        let mut roots: Vec<Oid> = Vec::new();
        let mut files = Vec::new();
        self.odb.loose_files(&mut |file| {
            if let Some(oid) = file.oid {
                files.push((oid, file.path.clone()));
            }
        });
        for (oid, path) in files {
            let Some(mtime) = super::packs::loose_object_mtime(&path) else { continue };
            if i64::from(mtime) > expiration {
                roots.push(oid);
            }
        }
        let count = self.packs.list.len();
        for at in 0..count {
            if !self.packs.list[at].local {
                continue;
            }
            let objects = self.packs.pack_order_objects(at);
            for (oid, position) in objects {
                let mtime = self.packs.list[at].mtime_at(position);
                if i64::from(mtime) > expiration {
                    roots.push(oid);
                }
            }
        }
        let extra = self.recent_hook_oids()?;
        for oid in extra {
            roots.push(oid);
        }
        let mut stack = roots;
        while let Some(oid) = stack.pop() {
            if !self.recent_oids.insert(oid) {
                continue;
            }
            let exists = self.odb.exists(&oid).map_err(Error::from)?;
            if !exists {
                continue;
            }
            let Some(object) = self.odb.read(&oid).map_err(Error::from)? else { continue };
            match object.kind {
                crate::object::ObjectKind::Commit => {
                    let headers = crate::commit_object::Headers::parse(&oid, &object.data)?;
                    stack.push(headers.tree);
                    stack.extend(headers.parents);
                }
                crate::object::ObjectKind::Tree => {
                    for entry in tree::entries(&object.data, self.hash) {
                        let entry = entry?;
                        if entry.mode != tree::Mode::GITLINK {
                            stack.push(entry.oid);
                        }
                    }
                }
                crate::object::ObjectKind::Tag => {
                    if let Some(tag) = crate::odb::Tag::parse(&oid, &object.data)? {
                        stack.push(tag.target);
                    }
                }
                crate::object::ObjectKind::Blob => {}
            }
        }
        Ok(())
    }

    pub(super) fn loosen_unused_packed_objects(&mut self) -> Result<()> {
        let expiration = self.options.unpack_unreachable_expiration;
        let mut loose: std::collections::HashSet<Oid> = std::collections::HashSet::new();
        self.odb.loose_files(&mut |file| {
            if let Some(oid) = file.oid {
                loose.insert(oid);
            }
        });
        let writer = crate::loose::Writer::open(self.odb, &self.repository.config, self.environment)?;
        let mut loosened = 0u64;
        let count = self.packs.list.len();
        for at in 0..count {
            if !self.packs.list[at].local
                || self.packs.list[at].keep
                || self.packs.list[at].keep_in_core
                || self.packs.list[at].keep_in_core_open
            {
                continue;
            }
            let pack_mtime = self.packs.list[at].mtime;
            let objects = self.packs.pack_order_objects(at);
            for (oid, _) in objects {
                if self.entries.find(&oid).is_some()
                    || loose.contains(&oid)
                    || self.kept_elsewhere(&oid)
                {
                    continue;
                }
                if expiration != 0
                    && i64::from(pack_mtime) <= expiration
                    && !self.recent_oids.contains(&oid)
                {
                    continue;
                }
                let Some(object) = self.odb.read(&oid).map_err(Error::from)? else {
                    return Err(Error::fatal(format!("cannot read object for {oid}")));
                };
                writer.write_unpacked(object.kind, &object.data, || {
                    Error::fatal(format!("unable to force loose object {oid}"))
                })?;
                loosened += 1;
                loose.insert(oid);
                let hex = oid.to_string();
                let (shard, rest) = hex.split_at(2);
                let path = self.odb.directory().0.join(shard).join(rest);
                let when = rustix::fs::Timespec { tv_sec: i64::from(pack_mtime), tv_nsec: 0 };
                let timestamps = rustix::fs::Timestamps { last_access: when, last_modification: when };
                let _ = rustix::fs::utimensat(rustix::fs::CWD, &path, &timestamps, rustix::fs::AtFlags::empty());
            }
        }
        crate::trace2::data_integer(
            "pack-objects",
            Some(crate::trace2::RepositoryId::of(self.repository)),
            "loosen_unused_packed_objects/loosened",
            i64::try_from(loosened).unwrap_or(i64::MAX),
        );
        Ok(())
    }

    fn kept_elsewhere(&self, oid: &Oid) -> bool {
        self.packs.list.iter().any(|pack| {
            (!pack.local || pack.keep || pack.keep_in_core || pack.keep_in_core_open)
                && pack.holds(oid).is_some()
        })
    }

    fn add_ref_tags(&mut self) -> Result<()> {
        let refs = self.refs.list_all(b"refs/tags/")?;
        for reference in refs {
            let Ok(reference) = reference else { continue };
            let Some((peeled, _)) = self.odb.peel_tags(&reference.oid).map_err(Error::from)? else {
                continue;
            };
            if peeled == reference.oid || self.entries.find(&peeled).is_none() {
                continue;
            }
            self.add_tag_chain(&reference.oid)?;
        }
        Ok(())
    }

    fn add_tag_chain(&mut self, oid: &Oid) -> Result<()> {
        if self.entries.find(oid).is_some() {
            return Ok(());
        }
        let mut current = *oid;
        loop {
            let object = match self.odb.read(&current).map_err(Error::from)? {
                Some(object) if object.kind == ObjectKind::Tag => object,
                _ => {
                    return Err(Error::fatal(format!(
                        "unable to pack objects reachable from tag {oid}"
                    )));
                }
            };
            let tag = match crate::odb::Tag::parse(&current, &object.data)? {
                Some(tag) => tag,
                None => {
                    return Err(Error::fatal(format!(
                        "unable to pack objects reachable from tag {oid}"
                    )));
                }
            };
            self.add_object_entry(current, Some(ObjectKind::Tag), b"", false)?;
            if self.entries.find(&tag.target).is_some() || tag.kind != ObjectKind::Tag {
                return Ok(());
            }
            current = tag.target;
        }
    }

    /// Fetches every missing entry from the promisor remotes in one batch, as upstream
    /// `check_object` calls `prefetch_to_pack`.
    fn prefetch_missing_entries(&mut self) -> Result<()> {
        if !self.odb.has_promisor_remote() {
            return Ok(());
        }
        let mut to_fetch: Vec<Oid> = Vec::new();
        for entry in &self.entries.entries {
            if !self.odb.exists(&entry.oid).map_err(Error::from)? {
                to_fetch.push(entry.oid);
            }
        }
        if to_fetch.is_empty() {
            return Ok(());
        }
        self.odb.fetch_promised(&to_fetch)?;
        self.odb.look_for_new_packs().map_err(Error::from)?;
        Ok(())
    }

    /// Resolves the type and size of every entry, leaving missing objects untyped so the
    /// write path reports them as upstream does.
    pub(super) fn resolve_entries(&mut self) -> Result<()> {
        self.prefetch_missing_entries()?;
        let big_file_threshold = self.repository.config.big_file_threshold()?;
        let mut missing = Vec::new();
        for at in 0..self.entries.entries.len() {
            let oid = self.entries.entries[at].oid;
            let exists = self.odb.exists(&oid).map_err(Error::from)?;
            let info = if exists {
                match self.odb.info(&oid) {
                    Ok(Some(info)) => Some(info),
                    Ok(None) => None,
                    Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                    Err(ReadError::Failed(error)) => return Err(error),
                }
            } else {
                None
            };
            let entry = &mut self.entries.entries[at];
            match info {
                Some(info) => {
                    entry.kind = Some(info.kind);
                    entry.size = info.size;
                    if info.size > big_file_threshold {
                        entry.no_try_delta = true;
                    }
                }
                None => {
                    if entry.preferred_base {
                        missing.push(oid);
                    }
                    entry.kind = None;
                    entry.size = 0;
                }
            }
        }
        if !missing.is_empty() {
            self.warn(format!("object {} cannot be read", missing[0]));
        }
        self.reuse_packed_deltas()?;
        self.break_delta_chains();
        Ok(())
    }

    fn reuse_packed_deltas(&mut self) -> Result<()> {
        if !self.options.reuse_delta {
            return Ok(());
        }
        for at in 0..self.entries.entries.len() {
            if self.entries.entries[at].preferred_base {
                continue;
            }
            let oid = self.entries.entries[at].oid;
            let mut found = None;
            for pack_index in 0..self.packs.list.len() {
                let Some(position) = self.packs.list[pack_index].holds(&oid) else {
                    continue;
                };
                if !self.options.stdout
                    && !self.packs.list[pack_index].crc_matches(position)?
                {
                    continue;
                }
                // A damaged stored delta is not fatal: the entry is packed afresh from the
                // object database, which can still have a sound copy elsewhere.
                let Some((kind, size, delta)) =
                    self.packs.list[pack_index].read_delta(&oid, self.hash).ok().flatten()
                else {
                    continue;
                };
                let base_oid = match kind {
                    crate::pack::EntryKind::OffsetDelta { base } => self.packs.list[pack_index]
                        .index
                        .position_at(base)?
                        .and_then(|position| self.packs.list[pack_index].oid_at(position)),
                    crate::pack::EntryKind::RefDelta { base } => Some(base),
                    crate::pack::EntryKind::Object(_) => None,
                };
                found = Some((size, delta, base_oid));
                break;
            }
            let Some((size, delta, base_oid)) = found else { continue };
            let Some(base_oid) = base_oid else { continue };
            if base_oid == oid {
                continue;
            }
            if !self.in_same_island(&oid, &base_oid) {
                continue;
            }
            if let Some(base_at) = self.entries.find(&base_oid) {
                if base_at == at {
                    continue;
                }
                let entry = &mut self.entries.entries[at];
                entry.delta_base = Some(base_at);
                entry.delta_size = Some(usize::try_from(size).unwrap_or(usize::MAX));
                entry.delta_data = Some(delta);
                continue;
            }
            let external = self.options.thin
                && self
                    .bitmap_roots
                    .as_ref()
                    .is_some_and(|walk| walk.haves_contain(&base_oid));
            if external {
                let entry = &mut self.entries.entries[at];
                entry.delta_ext = Some(base_oid);
                entry.delta_size = Some(usize::try_from(size).unwrap_or(usize::MAX));
                entry.delta_data = Some(delta);
                entry.depth = 1;
            }
        }
        Ok(())
    }

    fn break_delta_chains(&mut self) {
        let limit = self.options.depth.max(0) as u32;
        let count = self.entries.entries.len();
        for at in 0..count {
            if self.entries.entries[at].delta_base.is_none() {
                continue;
            }
            let mut chain: Vec<usize> = Vec::new();
            let mut current = at;
            let mut cycle = false;
            while let Some(base) = self.entries.entries[current].delta_base {
                if chain.contains(&current) || base >= count {
                    cycle = true;
                    break;
                }
                chain.push(current);
                current = base;
            }
            if cycle {
                let entry = &mut self.entries.entries[at];
                entry.delta_base = None;
                entry.delta_data = None;
                entry.delta_size = None;
                entry.depth = 0;
                continue;
            }
            let links = chain.len() as u32;
            for (pos, &index) in chain.iter().enumerate() {
                let remaining = links - pos as u32;
                let depth = remaining % (limit + 1);
                let entry = &mut self.entries.entries[index];
                if depth == 0 {
                    entry.delta_base = None;
                    entry.delta_data = None;
                    entry.delta_size = None;
                    entry.depth = 0;
                } else {
                    entry.depth = depth;
                }
            }
        }
    }
}
