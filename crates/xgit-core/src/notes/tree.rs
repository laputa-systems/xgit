use std::cmp::Ordering;

use crate::object::ObjectKind;
use crate::odb::ReadError;
use crate::oid::{HashKind, Oid};
use crate::tree::{self, Mode, TreeEntry};
use crate::{Error, Result};

use super::Notes;

pub const NOTES_INIT_EMPTY: u32 = 1;
pub const NOTES_INIT_WRITABLE: u32 = 2;
pub const NOTES_PRUNE_VERBOSE: u32 = 1;
pub const NOTES_PRUNE_DRYRUN: u32 = 2;

const FOR_EACH_NOTE_DONT_UNPACK_SUBTREES: u32 = 1;
const FOR_EACH_NOTE_YIELD_SUBTREES: u32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CombineNotes {
    Concatenate,
    Overwrite,
    Ignore,
    CatSortUniq,
}

impl CombineNotes {
    pub fn parse(value: &[u8]) -> Option<Self> {
        if value.eq_ignore_ascii_case(b"overwrite") {
            Some(Self::Overwrite)
        } else if value.eq_ignore_ascii_case(b"ignore") {
            Some(Self::Ignore)
        } else if value.eq_ignore_ascii_case(b"concatenate") {
            Some(Self::Concatenate)
        } else if value.eq_ignore_ascii_case(b"cat_sort_uniq") {
            Some(Self::CatSortUniq)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeafType {
    Note,
    Subtree,
}

#[derive(Clone, Copy, Debug)]
struct LeafNode {
    key: [u8; 32],
    val: Oid,
}

#[derive(Debug, Default)]
struct IntNode {
    a: [Pointer; 16],
}

#[derive(Debug, Default)]
enum Pointer {
    #[default]
    Null,
    Internal(Box<IntNode>),
    Note(LeafNode),
    Subtree(LeafNode),
}

type EachNote<'a> = dyn FnMut(&Oid, &Oid, &[u8]) -> Result<()> + 'a;
type PendingEntry = (Vec<u8>, u32, Oid);
type PendingGroup = (Vec<u8>, Vec<PendingEntry>);

#[derive(Debug)]
struct NonNote {
    path: Vec<u8>,
    mode: u32,
    oid: Oid,
}

/// One notes ref's tree.
#[derive(Debug)]
pub struct NotesTree {
    root: Box<IntNode>,
    non_notes: Vec<NonNote>,
    ref_name: Option<Vec<u8>>,
    update_ref: Option<Vec<u8>>,
    combine: CombineNotes,
    initialized: bool,
    dirty: bool,
    hash: HashKind,
}

impl NotesTree {
    pub fn ref_name(&self) -> Option<&[u8]> {
        self.ref_name.as_deref()
    }

    pub fn update_ref(&self) -> Option<&[u8]> {
        self.update_ref.as_deref()
    }

    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn hash(&self) -> HashKind {
        self.hash
    }

    pub(crate) fn init(
        notes: &Notes<'_>,
        notes_ref: Option<&[u8]>,
        combine: Option<CombineNotes>,
        flags: u32,
    ) -> Result<Self> {
        let notes_ref = match notes_ref {
            Some(name) => name.to_vec(),
            None => notes.default_ref()?,
        };
        let combine = combine.unwrap_or(CombineNotes::Concatenate);
        let mut tree = Self {
            root: Box::new(IntNode::default()),
            non_notes: Vec::new(),
            ref_name: Some(notes_ref.clone()),
            update_ref: if flags & NOTES_INIT_WRITABLE != 0 { Some(notes_ref.clone()) } else { None },
            combine,
            initialized: true,
            dirty: false,
            hash: notes.odb.hash(),
        };
        if flags & NOTES_INIT_EMPTY != 0 {
            return Ok(tree);
        }
        let Some(mut object_oid) = notes.resolve_treeish(&notes_ref)? else {
            return Ok(tree);
        };
        if flags & NOTES_INIT_WRITABLE != 0 {
            let resolved = match notes.refs.resolve(&notes_ref)? {
                crate::refs::Resolution::Found { oid, .. } => Some(oid),
                _ => None,
            };
            let Some(oid) = resolved else {
                return Err(Error::fatal(format!(
                    "Cannot use notes ref {}",
                    String::from_utf8_lossy(&notes_ref)
                )));
            };
            object_oid = oid;
        }
        let root_tree = match notes.odb.read_peeled(&object_oid, ObjectKind::Tree) {
            Ok(Some((tree_oid, _object))) => tree_oid,
            Ok(None) => {
                return Err(Error::fatal(format!(
                    "Failed to read notes tree referenced by {} ({})",
                    String::from_utf8_lossy(&notes_ref),
                    object_oid
                )));
            }
            Err(ReadError::Failed(error)) => return Err(error),
            Err(ReadError::Corrupt(summary)) => return Err(Error::Fatal(summary)),
        };
        let subtree = LeafNode { key: [0; 32], val: root_tree };
        let reference = tree.ref_name.clone().unwrap_or_default();
        load_subtree(&mut tree.root, &mut tree.non_notes, 0, &subtree, notes, &reference)?;
        Ok(tree)
    }

    pub fn get_note(&mut self, notes: &Notes<'_>, object: &Oid) -> Result<Option<Oid>> {
        let mut key = [0u8; 32];
        key[..self.hash.raw_len()].copy_from_slice(object.as_raw());
        let reference = self.ref_name.clone().unwrap_or_default();
        find_in(
            &mut self.root,
            &mut self.non_notes,
            &mut 0,
            &key,
            notes,
            self.hash,
            &reference,
        )
    }

    pub fn add_note(
        &mut self,
        notes: &Notes<'_>,
        object: &Oid,
        note: &Oid,
        combine: Option<CombineNotes>,
    ) -> Result<()> {
        let raw = self.hash.raw_len();
        let mut key = [0u8; 32];
        key[..raw].copy_from_slice(object.as_raw());
        let entry = LeafNode { key, val: *note };
        let combine = combine.unwrap_or(self.combine);
        self.dirty = true;
        let reference = self.ref_name.clone().unwrap_or_default();
        insert_in(
            &mut self.root,
            &mut self.non_notes,
            0,
            entry,
            LeafType::Note,
            combine,
            notes,
            self.hash,
            &reference,
        )?;
        Ok(())
    }

    pub fn remove_note(&mut self, notes: &Notes<'_>, object: &Oid) -> Result<bool> {
        let raw = self.hash.raw_len();
        let mut key = [0u8; 32];
        key[..raw].copy_from_slice(object.as_raw());
        let reference = self.ref_name.clone().unwrap_or_default();
        let (removed, _) = remove_in(
            &mut self.root,
            &mut self.non_notes,
            0,
            &key,
            notes,
            self.hash,
            &reference,
        )?;
        if removed.is_some() {
            self.dirty = true;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn copy_note(
        &mut self,
        notes: &Notes<'_>,
        from: &Oid,
        to: &Oid,
        force: bool,
        combine: Option<CombineNotes>,
    ) -> Result<bool> {
        let note = self.get_note(notes, from)?;
        let existing = self.get_note(notes, to)?;
        if !force && existing.is_some() {
            return Ok(true);
        }
        if let Some(note) = note {
            self.add_note(notes, to, &note, combine)?;
        } else if existing.is_some() {
            let null = Oid::null(self.hash);
            self.add_note(notes, to, &null, combine)?;
        }
        Ok(false)
    }
}

impl NotesTree {
    pub fn write(&mut self, notes: &Notes<'_>) -> Result<Oid> {
        let mut collected: Vec<PendingEntry> = Vec::new();
        let reference = self.ref_name.clone().unwrap_or_default();
        let hash = self.hash;
        let mut callback = |_object: &Oid, note: &Oid, path: &[u8]| -> Result<()> {
            let mut path = path.to_vec();
            let mut mode = 0o100_644u32;
            if path.last() == Some(&b'/') {
                path.pop();
                mode = 0o040_000;
            }
            collected.push((path, mode, *note));
            Ok(())
        };
        for_each_note_in(
            &mut self.root,
            &mut self.non_notes,
            0,
            0,
            FOR_EACH_NOTE_DONT_UNPACK_SUBTREES | FOR_EACH_NOTE_YIELD_SUBTREES,
            notes,
            hash,
            &reference,
            &mut callback,
        )?;
        drop(callback);

        let mut entries: Vec<PendingEntry> = Vec::new();
        let mut non_note_index = 0usize;
        for (note_path, mode, oid) in collected {
            while non_note_index < self.non_notes.len() {
                let non_note = &self.non_notes[non_note_index];
                match non_note.path.as_slice().cmp(note_path.as_slice()) {
                    Ordering::Less => {
                        entries.push((non_note.path.clone(), non_note.mode, non_note.oid));
                        non_note_index += 1;
                    }
                    Ordering::Equal => {
                        non_note_index += 1;
                    }
                    Ordering::Greater => break,
                }
            }
            entries.push((note_path, mode, oid));
        }
        for non_note in &self.non_notes[non_note_index..] {
            entries.push((non_note.path.clone(), non_note.mode, non_note.oid));
        }
        build_tree(notes, entries)
    }

    pub fn for_each_note(
        &mut self,
        notes: &Notes<'_>,
        flags: u32,
        callback: &mut EachNote<'_>,
    ) -> Result<()> {
        let reference = self.ref_name.clone().unwrap_or_default();
        for_each_note_in(
            &mut self.root,
            &mut self.non_notes,
            0,
            0,
            flags,
            notes,
            self.hash,
            &reference,
            callback,
        )
    }

    pub fn prune_notes(&mut self, notes: &Notes<'_>, dry_run: bool) -> Result<Vec<Oid>> {
        let mut missing: Vec<Oid> = Vec::new();
        let mut callback = |object: &Oid, _note: &Oid, _path: &[u8]| -> Result<()> {
            if !notes.has_object(object)? {
                missing.push(*object);
            }
            Ok(())
        };
        self.for_each_note(notes, 0, &mut callback)?;
        drop(callback);
        missing.reverse();
        if !dry_run {
            for object in &missing {
                self.remove_note(notes, object)?;
            }
        }
        Ok(missing)
    }
}

fn nibble(n: u8, key: &[u8; 32]) -> usize {
    let byte = key[(n >> 1) as usize];
    if n & 1 == 0 { (byte >> 4) as usize } else { (byte & 0x0f) as usize }
}

fn keys_equal(a: &[u8; 32], b: &[u8; 32], hash: HashKind) -> bool {
    a[..hash.raw_len()] == b[..hash.raw_len()]
}

fn prefix_matches(key: &[u8; 32], subtree: &LeafNode, hash: HashKind) -> bool {
    let len = subtree.key[hash.raw_len() - 1] as usize;
    if len > hash.raw_len() {
        return false;
    }
    key[..len] == subtree.key[..len]
}

fn is_regular(mode: Mode) -> bool {
    mode.bits() & 0o170_000 == 0o100_000
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn hex_to_bytes(out: &mut [u8], text: &[u8]) -> bool {
    if text.len() != out.len() * 2 {
        return false;
    }
    for (byte, pair) in out.iter_mut().zip(text.as_chunks::<2>().0) {
        let (Some(high), Some(low)) = (hex_value(pair[0]), hex_value(pair[1])) else {
            return false;
        };
        *byte = high << 4 | low;
    }
    true
}

fn add_non_note(non_notes: &mut Vec<NonNote>, path: Vec<u8>, mode: u32, oid: Oid) {
    match non_notes.binary_search_by(|item| item.path.cmp(&path)) {
        Ok(index) => {
            non_notes[index].mode = mode;
            non_notes[index].oid = oid;
        }
        Err(index) => non_notes.insert(index, NonNote { path, mode, oid }),
    }
}

#[allow(clippy::too_many_arguments)]
fn add_non_note_path(
    non_notes: &mut Vec<NonNote>,
    subtree: &LeafNode,
    prefix_len: usize,
    name: &[u8],
    mode: Mode,
    oid: Oid,
) {
    let mut path = Vec::with_capacity(prefix_len * 3 + name.len());
    for byte in &subtree.key[..prefix_len] {
        path.push(b"0123456789abcdef"[(byte >> 4) as usize]);
        path.push(b"0123456789abcdef"[(byte & 0x0f) as usize]);
        path.push(b'/');
    }
    path.extend_from_slice(name);
    add_non_note(non_notes, path, mode.bits() as u32, oid);
}

fn load_subtree(
    node: &mut IntNode,
    non_notes: &mut Vec<NonNote>,
    n: u8,
    subtree: &LeafNode,
    notes: &Notes<'_>,
    reference: &[u8],
) -> Result<()> {
    let hash = notes.odb.hash();
    let raw = hash.raw_len();
    let (tree_oid, object) = match notes.odb.read_peeled(&subtree.val, ObjectKind::Tree) {
        Ok(Some(found)) => found,
        Ok(None) => {
            return Err(Error::fatal(format!(
                "Could not read {} for notes-index",
                subtree.val
            )));
        }
        Err(ReadError::Failed(error)) => return Err(error),
        Err(ReadError::Corrupt(summary)) => return Err(Error::Fatal(summary)),
    };
    let prefix_len = subtree.key[raw - 1] as usize;
    if prefix_len >= raw {
        return Err(Error::fatal(format!("prefix_len ({prefix_len}) is out of range")));
    }
    if prefix_len * 2 < n as usize {
        return Err(Error::fatal(format!("prefix_len ({prefix_len}) is too small")));
    }
    for entry in tree::entries(&object.data, tree_oid.kind()) {
        let entry = entry?;
        let path_len = entry.name.len();
        let mut object_oid = [0u8; 32];
        object_oid[..prefix_len].copy_from_slice(&subtree.key[..prefix_len]);
        let leaf_type = if path_len == 2 * (raw - prefix_len) {
            if !is_regular(entry.mode) {
                add_non_note_path(non_notes, subtree, prefix_len, entry.name, entry.mode, entry.oid);
                continue;
            }
            if !hex_to_bytes(&mut object_oid[prefix_len..raw], entry.name) {
                add_non_note_path(non_notes, subtree, prefix_len, entry.name, entry.mode, entry.oid);
                continue;
            }
            LeafType::Note
        } else if path_len == 2 {
            if !entry.mode.is_directory() {
                add_non_note_path(non_notes, subtree, prefix_len, entry.name, entry.mode, entry.oid);
                continue;
            }
            let mut one = [0u8; 1];
            if !hex_to_bytes(&mut one, entry.name) {
                add_non_note_path(non_notes, subtree, prefix_len, entry.name, entry.mode, entry.oid);
                continue;
            }
            let len = prefix_len + 1;
            if len >= raw {
                return Err(Error::fatal(format!("prefix_len ({len}) is out of range")));
            }
            object_oid[prefix_len] = one[0];
            object_oid[raw - 1] = len as u8;
            LeafType::Subtree
        } else {
            add_non_note_path(non_notes, subtree, prefix_len, entry.name, entry.mode, entry.oid);
            continue;
        };
        let leaf = LeafNode { key: object_oid, val: entry.oid };
        if let Err(error) = insert_in(
            node,
            non_notes,
            n,
            leaf,
            leaf_type,
            CombineNotes::Concatenate,
            notes,
            hash,
            reference,
        ) {
            let kind = match leaf_type {
                LeafType::Note => "note",
                LeafType::Subtree => "subtree",
            };
            let key_oid = Oid::from_raw(hash, &object_oid[..raw]).unwrap_or(Oid::null(hash));
            return Err(Error::fatal(format!(
                "Failed to load {} {} into notes tree from {}: {}",
                kind,
                key_oid,
                String::from_utf8_lossy(reference),
                String::from_utf8_lossy(&super::error_text(&error))
            )));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn find_in(
    node: &mut IntNode,
    non_notes: &mut Vec<NonNote>,
    n: &mut u8,
    key: &[u8; 32],
    notes: &Notes<'_>,
    hash: HashKind,
    reference: &[u8],
) -> Result<Option<Oid>> {
    loop {
        let unpack = match &node.a[0] {
            Pointer::Subtree(l) if prefix_matches(key, l, hash) => Some(*l),
            _ => None,
        };
        if let Some(l) = unpack {
            node.a[0] = Pointer::Null;
            load_subtree(node, non_notes, *n, &l, notes, reference)?;
            continue;
        }
        let i = nibble(*n, key);
        enum Action {
            Null,
            Internal,
            Note(LeafNode),
            Subtree(LeafNode),
        }
        let action = match &node.a[i] {
            Pointer::Null => Action::Null,
            Pointer::Internal(_) => Action::Internal,
            Pointer::Note(l) => Action::Note(*l),
            Pointer::Subtree(l) => Action::Subtree(*l),
        };
        match action {
            Action::Null => return Ok(None),
            Action::Internal => {
                *n += 1;
                let Pointer::Internal(child) = &mut node.a[i] else { unreachable!() };
                return find_in(child, non_notes, n, key, notes, hash, reference);
            }
            Action::Note(l) => {
                return Ok(if keys_equal(&l.key, key, hash) { Some(l.val) } else { None });
            }
            Action::Subtree(l) => {
                if prefix_matches(key, &l, hash) {
                    node.a[i] = Pointer::Null;
                    load_subtree(node, non_notes, *n, &l, notes, reference)?;
                    continue;
                }
                return Ok(None);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn insert_in(
    node: &mut IntNode,
    non_notes: &mut Vec<NonNote>,
    n: u8,
    entry: LeafNode,
    ty: LeafType,
    combine: CombineNotes,
    notes: &Notes<'_>,
    hash: HashKind,
    reference: &[u8],
) -> Result<bool> {
    loop {
        let unpack = match &node.a[0] {
            Pointer::Subtree(l) if prefix_matches(&entry.key, l, hash) => Some(*l),
            _ => None,
        };
        if let Some(l) = unpack {
            node.a[0] = Pointer::Null;
            load_subtree(node, non_notes, n, &l, notes, reference)?;
            continue;
        }
        let i = nibble(n, &entry.key);
        enum Action {
            Null,
            Internal,
            Note(LeafNode),
            Subtree(LeafNode),
        }
        let action = match &node.a[i] {
            Pointer::Null => Action::Null,
            Pointer::Internal(_) => Action::Internal,
            Pointer::Note(l) => Action::Note(*l),
            Pointer::Subtree(l) => Action::Subtree(*l),
        };
        match action {
            Action::Null => {
                if entry.val.is_null() {
                    return Ok(false);
                }
                node.a[i] = match ty {
                    LeafType::Note => Pointer::Note(entry),
                    LeafType::Subtree => Pointer::Subtree(entry),
                };
                return Ok(false);
            }
            Action::Internal => {
                let child_n = n + 1;
                let signal = {
                    let Pointer::Internal(child) = &mut node.a[i] else { unreachable!() };
                    insert_in(
                        child,
                        non_notes,
                        child_n,
                        entry,
                        ty,
                        combine,
                        notes,
                        hash,
                        reference,
                    )?
                };
                if signal {
                    let taken = std::mem::replace(&mut node.a[i], Pointer::Null);
                    if let Pointer::Internal(boxed) = taken {
                        match consolidate_box(&boxed) {
                            Some(replacement) => {
                                node.a[i] = replacement;
                                return Ok(true);
                            }
                            None => {
                                node.a[i] = Pointer::Internal(boxed);
                            }
                        }
                    }
                }
                return Ok(false);
            }
            Action::Note(l) => {
                match ty {
                    LeafType::Note => {
                        if keys_equal(&l.key, &entry.key, hash) {
                            if l.val == entry.val {
                                return Ok(false);
                            }
                            let mut current = l.val;
                            combine_value(&mut current, &entry.val, combine, notes)?;
                            if current.is_null() {
                                node.a[i] = Pointer::Null;
                                return Ok(true);
                            }
                            if let Pointer::Note(slot) = &mut node.a[i] {
                                slot.val = current;
                            }
                            return Ok(false);
                        }
                    }
                    LeafType::Subtree => {
                        if prefix_matches(&l.key, &entry, hash) {
                            load_subtree(node, non_notes, n, &entry, notes, reference)?;
                            return Ok(false);
                        }
                    }
                }
                return make_internal(
                    node, non_notes, n, i, Pointer::Note(l), entry, ty, combine, notes, hash, reference,
                );
            }
            Action::Subtree(l) => {
                if prefix_matches(&entry.key, &l, hash) {
                    node.a[i] = Pointer::Null;
                    load_subtree(node, non_notes, n, &l, notes, reference)?;
                    continue;
                }
                return make_internal(
                    node, non_notes, n, i, Pointer::Subtree(l), entry, ty, combine, notes, hash, reference,
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn make_internal(
    node: &mut IntNode,
    non_notes: &mut Vec<NonNote>,
    n: u8,
    index: usize,
    existing: Pointer,
    entry: LeafNode,
    ty: LeafType,
    combine: CombineNotes,
    notes: &Notes<'_>,
    hash: HashKind,
    reference: &[u8],
) -> Result<bool> {
    if entry.val.is_null() {
        return Ok(false);
    }
    let mut new_node = Box::new(IntNode::default());
    let (old_leaf, old_type) = match existing {
        Pointer::Note(l) => (l, LeafType::Note),
        Pointer::Subtree(l) => (l, LeafType::Subtree),
        _ => unreachable!(),
    };
    insert_in(
        &mut new_node,
        non_notes,
        n + 1,
        old_leaf,
        old_type,
        combine,
        notes,
        hash,
        reference,
    )?;
    insert_in(
        &mut new_node,
        non_notes,
        n + 1,
        entry,
        ty,
        combine,
        notes,
        hash,
        reference,
    )?;
    node.a[index] = Pointer::Internal(new_node);
    Ok(false)
}

fn consolidate_box(node: &IntNode) -> Option<Pointer> {
    let mut found: Option<Pointer> = None;
    for pointer in &node.a {
        if matches!(pointer, Pointer::Null) {
            continue;
        }
        if found.is_some() {
            return None;
        }
        found = match pointer {
            Pointer::Note(l) => Some(Pointer::Note(*l)),
            _ => return None,
        };
    }
    match found {
        None => Some(Pointer::Null),
        Some(Pointer::Note(l)) => Some(Pointer::Note(l)),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn remove_in(
    node: &mut IntNode,
    non_notes: &mut Vec<NonNote>,
    n: u8,
    key: &[u8; 32],
    notes: &Notes<'_>,
    hash: HashKind,
    reference: &[u8],
) -> Result<(Option<Oid>, bool)> {
    loop {
        let unpack = match &node.a[0] {
            Pointer::Subtree(l) if prefix_matches(key, l, hash) => Some(*l),
            _ => None,
        };
        if let Some(l) = unpack {
            node.a[0] = Pointer::Null;
            load_subtree(node, non_notes, n, &l, notes, reference)?;
            continue;
        }
        let i = nibble(n, key);
        enum Action {
            Null,
            Internal,
            Note(LeafNode),
            Subtree(LeafNode),
        }
        let action = match &node.a[i] {
            Pointer::Null => Action::Null,
            Pointer::Internal(_) => Action::Internal,
            Pointer::Note(l) => Action::Note(*l),
            Pointer::Subtree(l) => Action::Subtree(*l),
        };
        match action {
            Action::Null => return Ok((None, false)),
            Action::Internal => {
                let child_n = n + 1;
                let (removed, signal) = {
                    let Pointer::Internal(child) = &mut node.a[i] else { unreachable!() };
                    remove_in(child, non_notes, child_n, key, notes, hash, reference)?
                };
                if removed.is_none() {
                    return Ok((None, false));
                }
                if !signal {
                    return Ok((removed, false));
                }
                let taken = std::mem::replace(&mut node.a[i], Pointer::Null);
                if let Pointer::Internal(boxed) = taken {
                    match consolidate_box(&boxed) {
                        Some(replacement) => {
                            node.a[i] = replacement;
                            return Ok((removed, true));
                        }
                        None => {
                            node.a[i] = Pointer::Internal(boxed);
                        }
                    }
                }
                return Ok((removed, false));
            }
            Action::Note(l) => {
                if keys_equal(&l.key, key, hash) {
                    node.a[i] = Pointer::Null;
                    return Ok((Some(l.val), true));
                }
                return Ok((None, false));
            }
            Action::Subtree(l) => {
                if prefix_matches(key, &l, hash) {
                    node.a[i] = Pointer::Null;
                    load_subtree(node, non_notes, n, &l, notes, reference)?;
                    continue;
                }
                return Ok((None, false));
            }
        }
    }
}

fn determine_fanout(tree: &IntNode, n: u8, fanout: u8) -> u8 {
    if n % 2 == 1 || n > 2 * fanout {
        return fanout;
    }
    for pointer in &tree.a {
        match pointer {
            Pointer::Subtree(_) | Pointer::Internal(_) => {}
            _ => return fanout,
        }
    }
    fanout + 1
}

/// Upstream `construct_path_with_fanout`: hex id with slashes after each of `fanout` pairs.
pub fn construct_path_with_fanout(hash_bytes: &[u8], fanout: u8) -> Vec<u8> {
    let mut hex = Vec::with_capacity(hash_bytes.len() * 2);
    for byte in hash_bytes {
        hex.push(b"0123456789abcdef"[(byte >> 4) as usize]);
        hex.push(b"0123456789abcdef"[(byte & 0x0f) as usize]);
    }
    let mut path = Vec::with_capacity(hex.len() + fanout as usize);
    let mut consumed = 0usize;
    for _ in 0..fanout {
        path.extend_from_slice(&hex[consumed..consumed + 2]);
        path.push(b'/');
        consumed += 2;
    }
    path.extend_from_slice(&hex[consumed..]);
    path
}

#[allow(clippy::too_many_arguments)]
fn for_each_note_in(
    root: &mut IntNode,
    non_notes: &mut Vec<NonNote>,
    start_n: u8,
    start_fanout: u8,
    flags: u32,
    notes: &Notes<'_>,
    hash: HashKind,
    reference: &[u8],
    callback: &mut EachNote<'_>,
) -> Result<()> {
    #[allow(clippy::too_many_arguments)]
    fn walk(
        node: &mut IntNode,
        non_notes: &mut Vec<NonNote>,
        n: u8,
        fanout: u8,
        flags: u32,
        notes: &Notes<'_>,
        hash: HashKind,
        reference: &[u8],
        callback: &mut EachNote<'_>,
    ) -> Result<()> {
        let raw = hash.raw_len();
        let fanout = determine_fanout(node, n, fanout);
        for i in 0..16 {
            loop {
                enum Action {
                    Null,
                    Internal,
                    Note(LeafNode),
                    Subtree(LeafNode),
                }
                let action = match &node.a[i] {
                    Pointer::Null => Action::Null,
                    Pointer::Internal(_) => Action::Internal,
                    Pointer::Note(l) => Action::Note(*l),
                    Pointer::Subtree(l) => Action::Subtree(*l),
                };
                match action {
                    Action::Null => break,
                    Action::Internal => {
                        let child_n = n + 1;
                        let Pointer::Internal(child) = &mut node.a[i] else { unreachable!() };
                        walk(
                            child, non_notes, child_n, fanout, flags, notes, hash, reference, callback,
                        )?;
                        break;
                    }
                    Action::Note(l) => {
                        let path = construct_path_with_fanout(&l.key[..raw], fanout);
                        let object = Oid::from_raw(hash, &l.key[..raw]).unwrap_or(Oid::null(hash));
                        callback(&object, &l.val, &path)?;
                        break;
                    }
                    Action::Subtree(l) => {
                        let prefix_len = l.key[raw - 1] as usize;
                        if n < 2 * fanout && flags & FOR_EACH_NOTE_YIELD_SUBTREES != 0 {
                            let mut path = construct_path_with_fanout(&l.key[..raw], fanout);
                            let path_len = prefix_len * 2 + fanout as usize;
                            if path_len > path.len() {
                                return Err(Error::fatal("notes subtree path out of range"));
                            }
                            path.truncate(path_len);
                            if path.last() != Some(&b'/') {
                                path.push(b'/');
                            }
                            let object = Oid::from_raw(hash, &l.key[..raw]).unwrap_or(Oid::null(hash));
                            callback(&object, &l.val, &path)?;
                        }
                        if n >= 2 * fanout || flags & FOR_EACH_NOTE_DONT_UNPACK_SUBTREES == 0 {
                            node.a[i] = Pointer::Null;
                            load_subtree(node, non_notes, n, &l, notes, reference)?;
                            continue;
                        }
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    walk(root, non_notes, start_n, start_fanout, flags, notes, hash, reference, callback)
}

fn combine_value(
    current: &mut Oid,
    new: &Oid,
    combine: CombineNotes,
    notes: &Notes<'_>,
) -> Result<()> {
    match combine {
        CombineNotes::Concatenate => combine_notes_concatenate(current, new, notes),
        CombineNotes::Overwrite => combine_notes_overwrite(current, new, notes),
        CombineNotes::Ignore => combine_notes_ignore(current, new, notes),
        CombineNotes::CatSortUniq => combine_notes_cat_sort_uniq(current, new, notes),
    }
}

/// Upstream `combine_notes_concatenate`.
pub fn combine_notes_concatenate(current: &mut Oid, new: &Oid, notes: &Notes<'_>) -> Result<()> {
    let new_msg = if !new.is_null() {
        match notes.odb.read(new) {
            Ok(Some(object)) if object.kind == ObjectKind::Blob && !object.data.is_empty() => {
                Some(object.data)
            }
            _ => None,
        }
    } else {
        None
    };
    let Some(new_msg) = new_msg else { return Ok(()) };
    let cur_msg = if !current.is_null() {
        match notes.odb.read(current) {
            Ok(Some(object)) if object.kind == ObjectKind::Blob && !object.data.is_empty() => {
                Some(object.data)
            }
            _ => None,
        }
    } else {
        None
    };
    let Some(mut cur_msg) = cur_msg else {
        *current = *new;
        return Ok(());
    };
    if cur_msg.last() == Some(&b'\n') {
        cur_msg.pop();
    }
    cur_msg.extend_from_slice(b"\n\n");
    cur_msg.extend_from_slice(&new_msg);
    let oid = notes.writer.write(ObjectKind::Blob, &cur_msg, || {
        Error::fatal("unable to write note object")
    })?;
    *current = oid;
    Ok(())
}

/// Upstream `combine_notes_overwrite`.
pub fn combine_notes_overwrite(current: &mut Oid, new: &Oid, _notes: &Notes<'_>) -> Result<()> {
    *current = *new;
    Ok(())
}

/// Upstream `combine_notes_ignore`.
pub fn combine_notes_ignore(_current: &mut Oid, _new: &Oid, _notes: &Notes<'_>) -> Result<()> {
    Ok(())
}

/// Upstream `combine_notes_cat_sort_uniq`.
pub fn combine_notes_cat_sort_uniq(
    current: &mut Oid,
    new: &Oid,
    notes: &Notes<'_>,
) -> Result<()> {
    let mut lines: Vec<Vec<u8>> = Vec::new();
    for oid in [&*current, new] {
        if oid.is_null() {
            continue;
        }
        let data = match notes.odb.read(oid) {
            Ok(Some(object)) if object.kind == ObjectKind::Blob && !object.data.is_empty() => {
                object.data
            }
            _ => return Err(Error::failed(b"failed to read note object")),
        };
        for line in data.split(|&byte| byte == b'\n') {
            if !line.is_empty() {
                lines.push(line.to_vec());
            }
        }
    }
    lines.sort();
    lines.dedup();
    let mut buf = Vec::new();
    for line in lines {
        buf.extend_from_slice(&line);
        buf.push(b'\n');
    }
    let oid = notes.writer.write(ObjectKind::Blob, &buf, || {
        Error::fatal("unable to write note object")
    })?;
    *current = oid;
    Ok(())
}

fn build_tree(notes: &Notes<'_>, entries: Vec<(Vec<u8>, u32, Oid)>) -> Result<Oid> {
    let mut children: Vec<TreeEntry> = Vec::new();
    let mut groups: Vec<PendingGroup> = Vec::new();
    for (path, mode, oid) in entries {
        if let Some(slash) = path.iter().position(|&byte| byte == b'/') {
            let component = &path[..slash];
            let rest = &path[slash + 1..];
            if let Some((_, group)) = groups.iter_mut().find(|(name, _)| name.as_slice() == component) {
                group.push((rest.to_vec(), mode, oid));
            } else {
                groups.push((component.to_vec(), vec![(rest.to_vec(), mode, oid)]));
            }
        } else {
            children.push(TreeEntry { mode, name: path, oid });
        }
    }
    for (name, group) in groups {
        let oid = build_tree(notes, group)?;
        children.push(TreeEntry { mode: 0o040_000, name, oid });
    }
    let content = tree::serialize_tree(&mut children);
    notes.writer.write(ObjectKind::Tree, &content, || {
        Error::fatal("Failed to write notes tree to database")
    })
}
