//! Delta islands: which islands each object belongs to, and the rules that keep
//! deltas inside them. Ported from upstream `delta-islands.c`.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::object::ObjectKind;
use crate::odb::ReadError;
use crate::oid::Oid;
use crate::regex::{Flags, LineStart, Regex, Syntax};
use crate::{Error, Result};

use super::PackWrite;
use super::entry::EntrySet;

struct RemoteIsland {
    hash: u64,
    oids: Vec<Oid>,
}

/// The island bitmap of every object that has one, indexed by object id.
pub(crate) struct Islands {
    marks: HashMap<Oid, Vec<u64>>,
    words: usize,
    core_name: Option<Vec<u8>>,
    core_bit: Option<usize>,
}

fn object_kind(odb: &crate::odb::Odb, oid: &Oid) -> Result<Option<ObjectKind>> {
    match odb.info(oid) {
        Ok(Some(info)) => Ok(Some(info.kind)),
        Ok(None) => Ok(None),
        Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
        Err(ReadError::Failed(error)) => Err(error),
    }
}

impl Islands {
    fn set(&mut self, oid: Oid, bit: usize) {
        let bitmap = self.marks.entry(oid).or_insert_with(|| vec![0; self.words]);
        bitmap[bit / 64] |= 1u64 << (bit % 64);
    }

    fn or(&mut self, oid: Oid, marks: &[u64]) {
        match self.marks.get_mut(&oid) {
            Some(bitmap) => {
                for (slot, other) in bitmap.iter_mut().zip(marks) {
                    *slot |= other;
                }
            }
            None => {
                self.marks.insert(oid, marks.to_vec());
            }
        }
    }

    fn has(&self, oid: &Oid) -> Option<&[u64]> {
        self.marks.get(oid).map(Vec::as_slice)
    }

    fn subset(self_marks: &[u64], super_marks: &[u64]) -> bool {
        self_marks.iter().zip(super_marks).all(|(a, b)| a & b == *a)
    }

    pub(super) fn in_same_island(&self, target: &Oid, base: &Oid) -> bool {
        let Some(target_marks) = self.has(target) else { return true };
        let Some(base_marks) = self.has(base) else { return false };
        Self::subset(target_marks, base_marks)
    }

    /// Upstream `island_delta_cmp`: larger island sets sort before their subsets, and
    /// marked objects before unmarked ones.
    pub(super) fn delta_cmp(&self, a: &Oid, b: &Oid) -> i32 {
        let a_marks = self.has(a);
        let b_marks = self.has(b);
        if let Some(a_marks) = a_marks
            && (b_marks.is_none_or(|b_marks| !Self::subset(a_marks, b_marks)))
        {
            return -1;
        }
        if let Some(b_marks) = b_marks
            && (a_marks.is_none_or(|a_marks| !Self::subset(b_marks, a_marks)))
        {
            return 1;
        }
        0
    }

    fn get_bit(&self, bitmap: &[u64], bit: usize) -> bool {
        bitmap.get(bit / 64).is_some_and(|word| word & (1u64 << (bit % 64)) != 0)
    }

    /// Upstream `compute_pack_layers`: the layer of each object for writing, when
    /// `pack.islandcore` names a core island.
    pub(super) fn pack_layers(&self, entries: &EntrySet) -> Option<Vec<u8>> {
        self.core_name.as_ref()?;
        let mut layers = vec![1u8; entries.entries.len()];
        if let Some(core) = self.core_bit {
            for (at, entry) in entries.entries.iter().enumerate() {
                if let Some(bitmap) = self.has(&entry.oid)
                    && self.get_bit(bitmap, core)
                {
                    layers[at] = 0;
                }
            }
        }
        Some(layers)
    }
}

/// One configured `pack.island` expression, with the leading anchor upstream adds.
struct IslandRegex {
    regex: Regex,
}

impl PackWrite<'_> {
    fn island_config(
        &mut self,
    ) -> Result<(Vec<IslandRegex>, Option<Vec<u8>>)> {
        let utf8 = crate::regex::uses_utf8(self.environment);
        let flags = Flags { utf8, ..Flags::default() };
        let mut regexes = Vec::new();
        let mut core_name = None;
        for entry in self.repository.config.entries() {
            match entry.key.as_slice() {
                b"pack.island" => {
                    let Some(value) = entry.value.as_deref() else {
                        return Err(Error::failed(b"missing value for 'pack.island'".to_vec()));
                    };
                    let mut pattern = Vec::with_capacity(value.len() + 1);
                    if value.first() != Some(&b'^') {
                        pattern.push(b'^');
                    }
                    pattern.extend_from_slice(value);
                    let regex = Regex::compile(&pattern, Syntax::Extended, flags).map_err(|_| {
                        let mut text = b"failed to load island regex for 'pack.island': ".to_vec();
                        text.extend_from_slice(&pattern);
                        Error::Fatal(text)
                    })?;
                    regexes.push(IslandRegex { regex });
                }
                b"pack.islandcore" => {
                    let Some(value) = entry.value.as_deref() else {
                        return Err(Error::failed(b"missing value for 'pack.islandcore'".to_vec()));
                    };
                    core_name = Some(value.to_vec());
                }
                _ => {}
            }
        }
        Ok((regexes, core_name))
    }

    fn add_ref_to_island(
        islands: &mut BTreeMap<Vec<u8>, RemoteIsland>,
        name: Vec<u8>,
        oid: Oid,
    ) {
        let mut raw = [0u8; 8];
        if let Some(bytes) = oid.as_raw().get(..8) {
            raw.copy_from_slice(bytes);
        }
        let hash = u64::from_ne_bytes(raw);
        let island = islands.entry(name).or_insert_with(|| RemoteIsland { hash: 0, oids: Vec::new() });
        island.oids.push(oid);
        island.hash = island.hash.wrapping_add(hash);
    }

    /// Upstream `load_delta_islands`.
    pub(super) fn load_delta_islands(&mut self) -> Result<()> {
        let (regexes, core_name) = self.island_config()?;
        let mut remote_islands: BTreeMap<Vec<u8>, RemoteIsland> = BTreeMap::new();
        let references = self.refs.list(b"refs/")?;
        for reference in references {
            let mut matched = None;
            for regex in regexes.iter().rev() {
                match regex.regex.find_captures(&reference.name, LineStart::Yes) {
                    Ok(Some(groups)) => {
                        matched = Some(groups);
                        break;
                    }
                    _ => continue,
                }
            }
            let Some(groups) = matched else { continue };
            if groups.len() > 15 && groups[15].is_some() {
                self.warn("island regex from config has too many capture groups (max=14)");
            }
            let mut name = Vec::new();
            for group in groups.iter().skip(1).take(15) {
                let Some(range) = group else { continue };
                if !name.is_empty() {
                    name.push(b'-');
                }
                name.extend_from_slice(&reference.name[range.clone()]);
            }
            Self::add_ref_to_island(&mut remote_islands, name, reference.oid);
        }
        let core_hash = core_name
            .as_ref()
            .and_then(|name| remote_islands.get(name))
            .map(|island| island.hash);
        let mut deduplicated: Vec<RemoteIsland> = Vec::new();
        let mut hashes = HashSet::new();
        for (_, island) in remote_islands {
            if hashes.insert(island.hash) {
                deduplicated.push(island);
            }
        }
        let words = ((deduplicated.len() / 64) + 1).max(1);
        let mut simulated = Islands {
            marks: HashMap::new(),
            words,
            core_name,
            core_bit: None,
        };
        let mut bit = 0usize;
        for island in deduplicated {
            let is_core = core_hash == Some(island.hash);
            if is_core {
                simulated.core_bit = Some(bit);
            }
            for start in &island.oids {
                let mut current = *start;
                let mut seen = HashSet::new();
                loop {
                    if !seen.insert(current) {
                        break;
                    }
                    let Some(kind) = object_kind(self.odb, &current)? else { break };
                    simulated.set(current, bit);
                    if kind != ObjectKind::Tag {
                        break;
                    }
                    let object = match self.odb.read(&current) {
                        Ok(Some(object)) => object,
                        Ok(None) => break,
                        Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                        Err(ReadError::Failed(error)) => return Err(error),
                    };
                    let Some(tag) = crate::odb::Tag::parse(&current, &object.data)? else { break };
                    current = tag.target;
                }
            }
            bit += 1;
        }
        self.islands = Some(simulated);
        Ok(())
    }

    pub(super) fn record_tree_depth(&mut self, oid: &Oid, name: &[u8]) {
        let depth = if name.is_empty() { 0 } else { 1 + name.iter().filter(|&&b| b == b'/').count() as u32 };
        if let Some(at) = self.entries.find(oid) {
            let entry = &mut self.entries.entries[at];
            if depth > entry.tree_depth {
                entry.tree_depth = depth;
            }
        }
    }

    /// Upstream `propagate_island_marks`: give a commit's tree and parents the commit's
    /// island marks.
    pub(super) fn propagate_island_marks(&mut self, oid: &Oid, tree: &Oid, parents: &[Oid]) {
        let Some(islands) = self.islands.as_mut() else { return };
        let Some(root_marks) = islands.has(oid).map(<[u64]>::to_vec) else { return };
        islands.or(*tree, &root_marks);
        for parent in parents {
            islands.or(*parent, &root_marks);
        }
    }

    /// Upstream `resolve_tree_islands`: walk trees from shallowest to deepest,
    /// propagating marks to their entries so every object of a tree inherits them.
    pub(super) fn resolve_tree_islands(&mut self) -> Result<()> {
        if self.islands.is_none() {
            return Ok(());
        }
        let mut todo: Vec<(u32, usize)> = Vec::new();
        for (at, entry) in self.entries.entries.iter().enumerate() {
            if entry.kind == Some(ObjectKind::Tree) {
                todo.push((entry.tree_depth, at));
            }
        }
        todo.sort_by_key(|&(depth, _)| depth);
        let hash = self.hash;
        for (_, at) in todo {
            let oid = self.entries.entries[at].oid;
            let Some(root_marks) = self.islands.as_ref().and_then(|islands| islands.has(&oid)).map(<[u64]>::to_vec)
            else {
                continue;
            };
            let object = match self.odb.read(&oid) {
                Ok(Some(object)) => object,
                Ok(None) => continue,
                Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                Err(ReadError::Failed(error)) => return Err(error),
            };
            if object.kind != ObjectKind::Tree {
                continue;
            }
            let mut children = Vec::new();
            for entry in crate::tree::entries(&object.data, hash) {
                let entry = entry?;
                if entry.mode != crate::tree::Mode::GITLINK {
                    children.push(entry.oid);
                }
            }
            let Some(islands) = self.islands.as_mut() else { break };
            for child in children {
                if self.entries.find(&child).is_some() {
                    islands.or(child, &root_marks);
                }
            }
        }
        Ok(())
    }

    pub(super) fn in_same_island(&self, target: &Oid, base: &Oid) -> bool {
        self.islands.as_ref().is_none_or(|islands| islands.in_same_island(target, base))
    }

    pub(super) fn pack_layers(&self) -> Option<Vec<u8>> {
        self.islands.as_ref().and_then(|islands| islands.pack_layers(&self.entries))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oid::HashKind;

    fn oid(n: u8) -> Oid {
        Oid::from_raw(HashKind::Sha1, &[n; 20]).unwrap()
    }

    fn islands(bits: &[(Oid, &[usize])], words: usize, core_bit: Option<usize>) -> Islands {
        let mut marks = HashMap::new();
        for (id, set) in bits {
            let mut bitmap = vec![0u64; words];
            for &bit in *set {
                bitmap[bit / 64] |= 1u64 << (bit % 64);
            }
            marks.insert(*id, bitmap);
        }
        Islands { marks, words, core_name: core_bit.map(|_| b"core".to_vec()), core_bit }
    }

    #[test]
    fn deltas_are_allowed_only_against_superset_islands() {
        let (root, one, two) = (oid(1), oid(2), oid(3));
        let islands = islands(&[(root, &[0, 1]), (one, &[0]), (two, &[1])], 1, None);
        assert!(islands.in_same_island(&one, &root));
        assert!(islands.in_same_island(&two, &root));
        assert!(!islands.in_same_island(&root, &one));
        assert!(!islands.in_same_island(&one, &two));
        assert!(islands.in_same_island(&oid(4), &oid(5)));
        assert!(!islands.in_same_island(&one, &oid(5)));
    }

    #[test]
    fn larger_island_sets_sort_first() {
        let (root, one, two, unmarked) = (oid(1), oid(2), oid(3), oid(4));
        let islands = islands(&[(root, &[0, 1]), (one, &[0]), (two, &[1])], 1, None);
        assert_eq!(islands.delta_cmp(&root, &one), -1);
        assert_eq!(islands.delta_cmp(&one, &root), 1);
        assert_eq!(islands.delta_cmp(&one, &two), -1);
        assert_eq!(islands.delta_cmp(&one, &one), 0);
        assert_eq!(islands.delta_cmp(&one, &unmarked), -1);
    }

    #[test]
    fn core_island_objects_go_in_the_first_layer() {
        let (core, other) = (oid(1), oid(2));
        let islands = islands(&[(core, &[0, 1]), (other, &[1])], 1, Some(0));
        let mut entries = EntrySet::default();
        entries.insert(super::super::entry::Entry::new(core, Some(crate::object::ObjectKind::Blob)));
        entries.insert(super::super::entry::Entry::new(other, Some(crate::object::ObjectKind::Blob)));
        assert_eq!(islands.pack_layers(&entries), Some(vec![0, 1]));
    }
}
