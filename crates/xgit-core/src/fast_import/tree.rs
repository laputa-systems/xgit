//! The in-memory trees a branch accumulates, with upstream `tree_content_set`,
//! `tree_content_remove`, `tree_content_get`, note fanout and tree storage.

use std::cmp::Ordering;

use crate::error::message;
use crate::object::ObjectKind;
use crate::oid::Oid;
use crate::tree::{Mode, entries as tree_entries};
use crate::{Error, Result};

use super::Engine;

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
}

#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub(crate) name: Vec<u8>,
    pub(crate) mode: u16,
    pub(crate) oid: Option<Oid>,
    pub(crate) tree: Option<Box<Content>>,
}

impl Entry {
    pub(crate) fn root() -> Self {
        Self { name: Vec::new(), mode: S_IFDIR, oid: None, tree: None }
    }

    pub(crate) fn empty_dir(name: Vec<u8>) -> Self {
        Self { name, mode: S_IFDIR, oid: None, tree: Some(Box::new(Content::default())) }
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
    Box::new(Content { entries })
}

fn compare(a: &Entry, b: &Entry) -> Ordering {
    crate::tree::compare_names(
        (&a.name, Mode::from_bits(a.mode)),
        (&b.name, Mode::from_bits(b.mode)),
    )
}

impl Engine<'_> {
    pub(super) fn load_tree(&mut self, root: &mut Entry) -> Result<()> {
        if root.tree.is_some() {
            return Ok(());
        }
        let mut content = Content::default();
        if let Some(oid) = root.oid {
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
        let (oid, _) = self.store_object(ObjectKind::Tree, &data, 0)?;
        root.oid = Some(oid);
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
        let slash = path.iter().position(|&byte| byte == b'/');
        let n = slash.unwrap_or(path.len());
        if n == 0 {
            return Err(Error::fatal("empty path component found in input"));
        }
        if slash.is_none() && !is_dir(mode) && subtree.is_some() {
            return Err(Error::fatal("non-directories cannot have subtrees"));
        }
        if root.tree.is_none() {
            self.load_tree(root)?;
        }
        let name = &path[..n];
        let index = root.tree.as_ref().and_then(|tree| tree.entries.iter().position(|e| e.name == name));
        if let Some(index) = index {
            let Some(tree) = root.tree.as_mut() else { return Err(Error::fatal("tree missing")) };
            let found = &mut tree.entries[index];
            match slash {
                None => {
                    if !is_dir(mode) && found.mode == mode && found.oid == oid {
                        return Ok(false);
                    }
                    found.mode = mode;
                    found.oid = oid;
                    found.tree = subtree;
                    root.oid = None;
                    return Ok(true);
                }
                Some(slash) => {
                    if !is_dir(found.mode) {
                        found.tree = Some(Box::new(Content::default()));
                        found.mode = S_IFDIR;
                    }
                    if found.tree.is_none() {
                        self.load_tree(found)?;
                    }
                    if self.tree_content_set(found, &path[slash + 1..], oid, mode, subtree)? {
                        root.oid = None;
                        return Ok(true);
                    }
                    return Ok(false);
                }
            }
        }
        let mut entry = Entry { name: name.to_vec(), mode: 0, oid: None, tree: None };
        let result = match slash {
            Some(slash) => {
                entry = Entry::empty_dir(name.to_vec());
                self.tree_content_set(&mut entry, &path[slash + 1..], oid, mode, subtree)?;
                true
            }
            None => {
                entry.mode = mode;
                entry.oid = oid;
                entry.tree = subtree;
                true
            }
        };
        let Some(tree) = root.tree.as_mut() else { return Err(Error::fatal("tree missing")) };
        tree.entries.push(entry);
        root.oid = None;
        Ok(result)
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
                root.tree = None;
                root.mode = 0;
                root.oid = None;
                return Ok(true);
            };
            leaf.name = root.name.clone();
            leaf.mode = root.mode;
            leaf.oid = root.oid;
            leaf.tree = root.tree.take();
            root.mode = 0;
            root.oid = None;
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
                root.oid = None;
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
        root.oid = None;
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
