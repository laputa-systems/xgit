//! The in-memory trees a branch accumulates, with upstream `tree_content_set`,
//! `tree_content_remove`, `tree_content_get`, note fanout and tree storage.

use std::cmp::Ordering;

use crate::error::message;
use crate::object::ObjectKind;
use crate::oid::Oid;
use crate::tree::{Mode, entries as tree_entries};
use crate::{Error, Result};

use super::store::LastObject;
use super::{Engine, MAX_PACK_ID};

pub(crate) const S_IFDIR: u16 = 0o040_000;
pub(crate) const S_IFREG: u16 = 0o100_000;
pub(crate) const S_IFLNK: u16 = 0o120_000;
pub(crate) const S_IFGITLINK: u16 = 0o160_000;
const TYPE_MASK: u16 = 0o170_000;
const NO_DELTA: u16 = 0o004_000;

pub(crate) fn is_dir(mode: u16) -> bool {
    mode & TYPE_MASK == S_IFDIR
}

pub(crate) fn is_gitlink(mode: u16) -> bool {
    mode & TYPE_MASK == S_IFGITLINK
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Content {
    pub(crate) entries: Vec<Entry>,
    pub(crate) delta_depth: u32,
}

#[derive(Clone, Debug)]
pub(crate) struct TreePrevious {
    pub(crate) oid: Oid,
    pub(crate) mode: u16,
    pub(crate) no_delta: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub(crate) name: Vec<u8>,
    pub(crate) mode: u16,
    pub(crate) oid: Option<Oid>,
    pub(crate) tree: Option<Box<Content>>,
    pub(crate) previous: Option<TreePrevious>,
}

impl Entry {
    pub(crate) fn root() -> Self {
        Self { name: Vec::new(), mode: S_IFDIR, oid: None, tree: None, previous: None }
    }

    pub(crate) fn empty_dir(name: Vec<u8>) -> Self {
        Self {
            name,
            mode: S_IFDIR,
            oid: None,
            tree: Some(Box::new(Content::default())),
            previous: None,
        }
    }

    /// The tree is about to change: remember the stored version a delta can base on.
    fn mark_dirty(&mut self) {
        let Some(oid) = self.oid.take() else { return };
        if self.previous.is_none() {
            self.previous = Some(TreePrevious { oid, mode: self.mode, no_delta: false });
        }
    }

    /// A whole subtree is replaced, as upstream `NO_DELTA`: the old version is no base.
    fn disable_previous_delta(&mut self) {
        if let Some(previous) = self.previous.as_mut() {
            previous.no_delta = true;
            return;
        }
        if let Some(oid) = self.oid.take() {
            self.previous = Some(TreePrevious { oid, mode: self.mode, no_delta: true });
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Leaf {
    pub(crate) name: Vec<u8>,
    pub(crate) mode: u16,
    pub(crate) oid: Option<Oid>,
    pub(crate) tree: Option<Box<Content>>,
}

fn dup_content(source: &Content) -> Box<Content> {
    let mut entries = Vec::with_capacity(source.entries.len());
    for entry in &source.entries {
        let mut copy = entry.clone();
        copy.tree = if entry.tree.is_some() && entry.oid.is_none() {
            entry.tree.as_ref().map(|tree| dup_content(tree))
        } else {
            None
        };
        entries.push(copy);
    }
    Box::new(Content { entries, delta_depth: source.delta_depth })
}

fn compare(a: &Entry, b: &Entry) -> Ordering {
    crate::tree::compare_names(
        (&a.name, Mode::from_bits(a.mode)),
        (&b.name, Mode::from_bits(b.mode)),
    )
}

fn mark_tree_path_dirty(root: &mut Entry, indices: &[usize]) -> Result<()> {
    let mut node = root;
    node.mark_dirty();
    for &index in indices {
        let Some(tree) = node.tree.as_deref_mut() else {
            return Err(Error::fatal("tree missing"));
        };
        let Some(next) = tree.entries.get_mut(index) else {
            return Err(Error::fatal("tree missing"));
        };
        node = next;
        node.mark_dirty();
    }
    Ok(())
}

impl Engine<'_> {
    pub(super) fn load_tree(&mut self, root: &mut Entry) -> Result<()> {
        if root.tree.is_some() {
            return Ok(());
        }
        let mut content = Content::default();
        if let Some(oid) = root.oid {
            if let Some(record) = self.objects.get(&oid)
                && record.pack_id != MAX_PACK_ID
                && record.kind == ObjectKind::Tree
            {
                content.delta_depth = record.depth;
            }
            let (kind, data) = match self.objects.get(&oid) {
                Some(record) if record.data.is_some() => {
                    (record.kind, record.data.clone().unwrap_or_default())
                }
                _ => match self.odb.read(&oid)? {
                    Some(object) => (object.kind, object.data),
                    None => return Err(Error::fatal(format!("can't load tree {oid}"))),
                },
            };
            if kind != ObjectKind::Tree {
                return Err(Error::fatal(format!("not a tree: {oid}")));
            }
            for item in tree_entries(&data, self.hash) {
                let item = item?;
                let mode = item.mode.bits();
                content.entries.push(Entry {
                    name: item.name.to_vec(),
                    mode,
                    oid: Some(item.oid),
                    tree: None,
                    previous: None,
                });
            }
        }
        root.tree = Some(Box::new(content));
        Ok(())
    }

    pub(super) fn store_tree(&mut self, root: &mut Entry) -> Result<()> {
        if root.oid.is_some() {
            return Ok(());
        }
        if root.tree.is_none() {
            self.load_tree(root)?;
        }
        let Some(tree) = root.tree.as_deref_mut() else { return Ok(()) };
        for entry in tree.entries.iter_mut() {
            if entry.tree.is_some() {
                self.store_tree(entry)?;
            }
        }
        self.store_tree_content(root)
    }

    /// Writes one tree after its subtrees; kept out of the recursive frame so deep trees fit
    /// the stack.
    fn store_tree_content(&mut self, root: &mut Entry) -> Result<()> {
        let Some(tree) = root.tree.as_deref_mut() else { return Ok(()) };
        tree.entries.sort_by(compare);
        let mut data = Vec::new();
        for entry in &tree.entries {
            if entry.mode == 0 {
                continue;
            }
            push_octal(&mut data, u32::from(entry.mode & !NO_DELTA));
            data.push(b' ');
            data.extend_from_slice(&entry.name);
            data.push(0);
            match entry.oid {
                Some(oid) => data.extend_from_slice(oid.as_raw()),
                None => data.extend_from_slice(&[0; 32][..self.hash.raw_len()]),
            }
        }
        let mut last = LastObject::default();
        if let Some(previous) = &root.previous
            && is_dir(previous.mode)
            && !previous.no_delta
            && let Some(record) = self.objects.get(&previous.oid)
            && record.pack_id == self.pack_id
            && record.kind == ObjectKind::Tree
            && let Some(base) = &record.data
        {
            last.data = base.clone();
            last.offset = record.offset;
            last.depth = tree.delta_depth;
        }
        let (oid, _) = self.store_object_with_last(ObjectKind::Tree, &data, 0, Some(&mut last))?;
        tree.delta_depth = last.depth;
        for entry in tree.entries.iter_mut() {
            entry.previous = None;
        }
        root.oid = Some(oid);
        root.previous = None;
        Ok(())
    }

    pub(super) fn tree_content_replace(
        &mut self,
        root: &mut Entry,
        oid: Option<Oid>,
        mode: u16,
        newtree: Option<Box<Content>>,
    ) -> Result<()> {
        if !is_dir(mode) {
            return Err(Error::fatal("root cannot be a non-directory"));
        }
        root.mode = mode;
        root.oid = oid;
        root.tree = newtree;
        root.previous = None;
        Ok(())
    }

    pub(super) fn tree_content_set(
        &mut self,
        root: &mut Entry,
        path: &[u8],
        oid: Option<Oid>,
        mode: u16,
        subtree: Option<Box<Content>>,
    ) -> Result<bool> {
        let mut indices: Vec<usize> = Vec::new();
        let mut node: &mut Entry = root;
        let mut segment = path;
        loop {
            let Some(slash) = segment.iter().position(|&byte| byte == b'/') else {
                if segment.is_empty() {
                    return Err(Error::fatal("empty path component found in input"));
                }
                if !is_dir(mode) && subtree.is_some() {
                    return Err(Error::fatal("non-directories cannot have subtrees"));
                }
                if node.tree.is_none() {
                    self.load_tree(node)?;
                }
                let Some(tree) = node.tree.as_deref_mut() else {
                    return Err(Error::fatal("tree missing"));
                };
                if let Some(index) = tree.entries.iter().position(|entry| entry.name == segment) {
                    let found = &mut tree.entries[index];
                    if !is_dir(mode) && found.mode == mode && found.oid == oid {
                        return Ok(false);
                    }
                    if is_dir(found.mode) {
                        found.disable_previous_delta();
                    }
                    found.mode = mode;
                    found.oid = oid;
                    found.tree = subtree;
                } else {
                    tree.entries.push(Entry {
                        name: segment.to_vec(),
                        mode,
                        oid,
                        tree: subtree,
                        previous: None,
                    });
                }
                mark_tree_path_dirty(root, &indices)?;
                return Ok(true);
            };
            if slash == 0 {
                return Err(Error::fatal("empty path component found in input"));
            }
            if node.tree.is_none() {
                self.load_tree(node)?;
            }
            let name = &segment[..slash];
            let Some(tree) = node.tree.as_deref_mut() else {
                return Err(Error::fatal("tree missing"));
            };
            let index = match tree.entries.iter().position(|entry| entry.name == name) {
                Some(index) => {
                    let found = &mut tree.entries[index];
                    if !is_dir(found.mode) {
                        found.mark_dirty();
                        found.tree = Some(Box::new(Content::default()));
                        found.mode = S_IFDIR;
                    }
                    if found.tree.is_none() {
                        self.load_tree(found)?;
                    }
                    index
                }
                None => {
                    tree.entries.push(Entry::empty_dir(name.to_vec()));
                    tree.entries.len() - 1
                }
            };
            indices.push(index);
            let Some(tree) = node.tree.as_deref_mut() else {
                return Err(Error::fatal("tree missing"));
            };
            node = &mut tree.entries[index];
            segment = &segment[slash + 1..];
        }
    }

    pub(super) fn tree_content_remove(
        &mut self,
        root: &mut Entry,
        path: &[u8],
        backup: Option<&mut Leaf>,
        allow_root: bool,
    ) -> Result<bool> {
        if root.tree.is_none() {
            self.load_tree(root)?;
        }
        if path.is_empty() && allow_root {
            let Some(leaf) = backup else {
                root.mark_dirty();
                root.tree = None;
                root.mode = 0;
                return Ok(true);
            };
            leaf.name = root.name.clone();
            leaf.mode = root.mode;
            leaf.oid = root.oid;
            leaf.tree = root.tree.take();
            root.mark_dirty();
            root.mode = 0;
            return Ok(true);
        }
        let slash = path.iter().position(|&byte| byte == b'/');
        let n = slash.unwrap_or(path.len());
        let name = &path[..n];
        let index = root.tree.as_ref().and_then(|tree| tree.entries.iter().position(|e| e.name == name));
        let Some(index) = index else { return Ok(false) };
        let Some(tree) = root.tree.as_mut() else { return Err(Error::fatal("tree missing")) };
        let entry = &mut tree.entries[index];
        if slash.is_some() && !is_dir(entry.mode) {
            return Ok(true);
        }
        let Some(slash) = slash else {
            return self.remove_entry(root, index, backup);
        };
        if entry.tree.is_none() {
            self.load_tree(entry)?;
        }
        let child_leaf = backup;
        if self.tree_content_remove(entry, &path[slash + 1..], child_leaf, false)? {
            let empty = entry.tree.as_ref().is_none_or(|tree| tree.entries.is_empty());
            if !empty {
                root.mark_dirty();
                return Ok(true);
            }
            return self.remove_entry(root, index, None);
        }
        Ok(false)
    }

    fn remove_entry(
        &mut self,
        root: &mut Entry,
        index: usize,
        backup: Option<&mut Leaf>,
    ) -> Result<bool> {
        let Some(tree) = root.tree.as_mut() else { return Err(Error::fatal("tree missing")) };
        let mut removed = tree.entries.remove(index);
        if let Some(leaf) = backup {
            leaf.name = std::mem::take(&mut removed.name);
            leaf.mode = removed.mode;
            leaf.oid = removed.oid;
            leaf.tree = removed.tree.take();
        }
        root.mark_dirty();
        Ok(true)
    }

    pub(super) fn tree_content_get(
        &mut self,
        root: &mut Entry,
        path: &[u8],
        leaf: &mut Leaf,
        allow_root: bool,
    ) -> Result<bool> {
        let slash = path.iter().position(|&byte| byte == b'/');
        let n = slash.unwrap_or(path.len());
        if n == 0 && !allow_root {
            return Err(Error::fatal("empty path component found in input"));
        }
        if root.tree.is_none() {
            self.load_tree(root)?;
        }
        if n == 0 {
            leaf.name = root.name.clone();
            leaf.mode = root.mode;
            leaf.oid = root.oid;
            leaf.tree = if root.oid.is_none() { root.tree.as_ref().map(|tree| dup_content(tree)) } else { None };
            return Ok(true);
        }
        let name = &path[..n];
        let index = root.tree.as_ref().and_then(|tree| tree.entries.iter().position(|e| e.name == name));
        let Some(index) = index else { return Ok(false) };
        let Some(slash) = slash else {
            let Some(tree) = root.tree.as_ref() else { return Ok(false) };
            let entry = &tree.entries[index];
            leaf.name = entry.name.clone();
            leaf.mode = entry.mode;
            leaf.oid = entry.oid;
            leaf.tree = if entry.tree.is_some() && entry.oid.is_none() {
                entry.tree.as_ref().map(|tree| dup_content(tree))
            } else {
                None
            };
            return Ok(true);
        };
        let Some(tree) = root.tree.as_mut() else { return Ok(false) };
        let entry = &mut tree.entries[index];
        if !is_dir(entry.mode) {
            return Ok(false);
        }
        if entry.tree.is_none() {
            self.load_tree(entry)?;
        }
        self.tree_content_get(entry, &path[slash + 1..], leaf, false)
    }

    pub(super) fn change_note_fanout(&mut self, root: &mut Entry, fanout: u8) -> Result<u64> {
        let hexsz = self.hash.hex_len();
        let mut notes = Vec::new();
        self.collect_notes(root, &mut Vec::new(), &mut Vec::new(), hexsz, &mut notes)?;
        let count = notes.len() as u64;
        if fanout == 0xff {
            return Ok(count);
        }
        for note in notes {
            let real = construct_path_with_fanout(&note.hex_oid, fanout, self.hash)?;
            if real == note.fullpath {
                continue;
            }
            let mut leaf = Leaf::default();
            if !self.tree_content_remove(root, &note.fullpath, Some(&mut leaf), false)? {
                return Err(Error::fatal(message([
                    &"failed to remove path " as _,
                    &note.fullpath as _,
                ])));
            }
            let oid = leaf.oid.or(Some(note.oid));
            self.tree_content_set(root, &real, oid, leaf.mode, leaf.tree)?;
        }
        Ok(count)
    }

    fn collect_notes(
        &mut self,
        root: &mut Entry,
        hex_oid: &mut Vec<u8>,
        fullpath: &mut Vec<u8>,
        hexsz: usize,
        notes: &mut Vec<NoteEntry>,
    ) -> Result<()> {
        if root.tree.is_none() {
            self.load_tree(root)?;
        }
        let Some(count) = root.tree.as_ref().map(|tree| tree.entries.len()) else { return Ok(()) };
        for index in 0..count {
            let (name, mode, oid) = {
                let Some(tree) = root.tree.as_ref() else { return Ok(()) };
                let entry = &tree.entries[index];
                (entry.name.clone(), entry.mode, entry.oid)
            };
            if mode == 0 || name.len() % 2 != 0 {
                continue;
            }
            let old_hex = hex_oid.len();
            let old_path = fullpath.len();
            hex_oid.extend_from_slice(&name);
            if !fullpath.is_empty() {
                fullpath.push(b'/');
            }
            fullpath.extend_from_slice(&name);
            if hex_oid.len() > hexsz || !hex_oid.iter().all(u8::is_ascii_hexdigit) {
                hex_oid.truncate(old_hex);
                fullpath.truncate(old_path);
                continue;
            }
            if hex_oid.len() == hexsz {
                if let Some(oid) = oid {
                    notes.push(NoteEntry {
                        hex_oid: hex_oid.clone(),
                        fullpath: fullpath.clone(),
                        oid,
                    });
                }
            } else if is_dir(mode) {
                let Some(tree) = root.tree.as_mut() else { return Ok(()) };
                let entry = &mut tree.entries[index];
                self.collect_notes(entry, hex_oid, fullpath, hexsz, notes)?;
            }
            hex_oid.truncate(old_hex);
            fullpath.truncate(old_path);
        }
        Ok(())
    }
}

struct NoteEntry {
    hex_oid: Vec<u8>,
    fullpath: Vec<u8>,
    oid: Oid,
}

pub(crate) fn construct_path_with_fanout(hex: &[u8], fanout: u8, hash: crate::oid::HashKind) -> Result<Vec<u8>> {
    if usize::from(fanout) >= hash.raw_len() {
        return Err(Error::fatal(format!("too large fanout ({fanout})")));
    }
    let mut path = Vec::new();
    let mut at = 0usize;
    for _ in 0..fanout {
        path.extend_from_slice(&hex[at..at + 2]);
        path.push(b'/');
        at += 2;
    }
    path.extend_from_slice(&hex[at..]);
    Ok(path)
}

pub(crate) fn convert_num_notes_to_fanout(mut num_notes: u64) -> u8 {
    let mut fanout = 0_u8;
    loop {
        num_notes >>= 8;
        if num_notes == 0 {
            break;
        }
        fanout += 1;
    }
    fanout
}

fn push_octal(out: &mut Vec<u8>, value: u32) {
    let mut digits = [0_u8; 11];
    let mut start = digits.len();
    let mut rest = value;
    loop {
        start -= 1;
        digits[start] = b'0' + (rest & 7) as u8;
        rest >>= 3;
        if rest == 0 {
            break;
        }
    }
    out.extend_from_slice(&digits[start..]);
}
