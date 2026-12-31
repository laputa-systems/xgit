//! Tree diff generation, ported from upstream `tree-diff.c`.

use std::cmp::Ordering;

use crate::object::ObjectKind;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::pathspec::Interesting;
use crate::tree::{self, Mode};
use crate::{Error, Result};

use super::{
    FilePair, FileSpec, Options, STATUS_ADDED, STATUS_DELETED, STATUS_MODIFIED,
};

#[derive(Clone, Debug)]
struct Item {
    mode: Mode,
    oid: Oid,
    name: Vec<u8>,
}

fn read_items(odb: &Odb, oid: Option<Oid>) -> Result<Vec<Item>> {
    let Some(oid) = oid else { return Ok(Vec::new()) };
    if oid.is_null() {
        return Ok(Vec::new());
    }
    let Some((root, object)) = odb.read_peeled(&oid, ObjectKind::Tree)? else {
        return Err(Error::fatal(format!("unable to read tree ({oid})")));
    };
    let mut items = Vec::new();
    for entry in tree::entries(&object.data, root.kind()) {
        let entry = entry?;
        items.push(Item { mode: entry.mode, oid: entry.oid, name: entry.name.to_vec() });
    }
    Ok(items)
}

fn compare_items(a: &Item, b: &Item) -> Ordering {
    tree::compare_names((&a.name, a.mode), (&b.name, b.mode))
}

fn within_depth(name: &[u8], mut depth: i64, max_depth: i64) -> bool {
    for &byte in name {
        if byte != b'/' {
            continue;
        }
        depth += 1;
        if depth > max_depth {
            return false;
        }
    }
    depth <= max_depth
}

fn is_dir_prefix(path: &[u8], dir: &[u8]) -> bool {
    if path.len() < dir.len() || &path[..dir.len()] != dir {
        return false;
    }
    path.len() == dir.len() || path[dir.len()] == b'/'
}

fn check_recursion_depth(name: &[u8], pathspec: &crate::pathspec::Pathspec, max_depth: i64) -> bool {
    if pathspec.items.is_empty() {
        return within_depth(name, 1, max_depth);
    }
    for item in pathspec.items.iter().rev() {
        let pattern = item.pattern.as_slice();
        if name.len() >= pattern.len() {
            if !is_dir_prefix(name, pattern) {
                continue;
            }
            return within_depth(&name[pattern.len()..], 1, max_depth);
        }
        if is_dir_prefix(pattern, name) {
            return true;
        }
    }
    false
}

fn should_recurse(name: &[u8], opts: &Options) -> bool {
    if !opts.recursive {
        return false;
    }
    if !opts.max_depth_valid {
        return true;
    }
    check_recursion_depth(name, &opts.pathspec, opts.max_depth.unwrap_or(0))
}

fn skip_uninteresting(items: &[Item], index: &mut usize, base: &[u8], opts: &Options) {
    while *index < items.len() {
        let item = &items[*index];
        match opts.pathspec.tree_entry_interesting(&item.name, item.mode, base) {
            Interesting::AllEntriesNotInteresting => {
                *index = items.len();
                break;
            }
            Interesting::EntryNotInteresting => {
                *index += 1;
            }
            _ => break,
        }
    }
}

fn tree_gitlink_ignored(opts: &Options, pair: &FilePair) -> bool {
    let is_gitlink = |spec: &FileSpec| spec.is_valid() && spec.mode & 0o170_000 == 0o160_000;
    if !is_gitlink(&pair.one) && !is_gitlink(&pair.two) {
        return false;
    }
    if opts.ignore_submodules {
        return true;
    }
    if opts.override_submodule_config {
        return false;
    }
    let Some(runtime) = opts.runtime() else { return false };
    let Some(repository) = &runtime.repository else { return false };
    let Some(root) = repository.work_tree.as_deref() else { return false };
    let path = if pair.two.is_valid() { &pair.two.path } else { &pair.one.path };
    let Ok(text) = std::fs::read(root.join(".gitmodules")) else { return false };
    let entries = crate::config::parse_text(&text).0;
    let Some(name) = entries.iter().find_map(|entry| {
        let key = entry.key.strip_prefix(b"submodule.")?;
        let dot = key.iter().rposition(|&byte| byte == b'.')?;
        (&key[dot + 1..] == b"path" && entry.value.as_deref() == Some(path.as_slice()))
            .then(|| &key[..dot])
    }) else {
        return false;
    };
    let key = [b"submodule.".as_slice(), name, b".ignore".as_slice()].concat();
    let ignore = repository
        .config
        .entries()
        .iter()
        .rev()
        .find(|entry| entry.key == key)
        .and_then(|entry| entry.string().ok().map(Vec::from))
        .or_else(|| {
            entries
                .iter()
                .rev()
                .find(|entry| entry.key == key)
                .and_then(|entry| entry.value.clone())
        });
    matches!(ignore.as_deref(), Some(b"all"))
}

fn push_pair(pairs: &mut Vec<FilePair>, pair: FilePair, opts: &mut Options) {
    if tree_gitlink_ignored(opts, &pair) {
        return;
    }
    if opts.reverse {
        let mut pair = pair;
        std::mem::swap(&mut pair.one, &mut pair.two);
        pairs.push(pair);
    } else {
        pairs.push(pair);
    }
    if !opts.diff_from_contents {
        opts.has_changes = true;
    }
}

fn emit_path(
    odb: &Odb,
    pairs: &mut Vec<FilePair>,
    base: &mut Vec<u8>,
    old: Option<&Item>,
    new: Option<&Item>,
    opts: &mut Options,
) -> Result<Option<(Option<Oid>, Option<Oid>)>> {
    let (path, isdir): (&[u8], bool) = if let Some(new) = new {
        (new.name.as_slice(), new.mode.is_directory())
    } else if let Some(old) = old {
        (old.name.as_slice(), old.mode.is_directory())
    } else {
        return Ok(None);
    };
    let old_baselen = base.len();
    let mut recurse = false;
    let mut emitthis = true;
    if isdir {
        base.extend_from_slice(path);
        if should_recurse(base, opts) {
            recurse = true;
            emitthis = opts.tree_in_recursive;
        }
        base.truncate(old_baselen);
    }
    if emitthis {
        let fullpath = {
            let mut full = base.to_vec();
            full.extend_from_slice(path);
            full
        };
        let hash = odb.hash();
        let pair = match (old, new) {
            (Some(old), Some(new)) => {
                let one = FileSpec::present(fullpath.clone(), old.mode, old.oid);
                let two = FileSpec::present(fullpath, new.mode, new.oid);
                let mut pair = FilePair::new(one, two);
                if old.mode.bits() == new.mode.bits()
                    && old.oid == new.oid
                    && !opts.find_copies_harder
                {
                    None
                } else {
                    pair.status = STATUS_MODIFIED;
                    Some(pair)
                }
            }
            (None, Some(new)) => {
                let one = FileSpec::absent(fullpath.clone(), hash);
                let two = FileSpec::present(fullpath, new.mode, new.oid);
                let mut pair = FilePair::new(one, two);
                pair.status = STATUS_ADDED;
                Some(pair)
            }
            (Some(old), None) => {
                let one = FileSpec::present(fullpath.clone(), old.mode, old.oid);
                let two = FileSpec::absent(fullpath, hash);
                let mut pair = FilePair::new(one, two);
                pair.status = STATUS_DELETED;
                Some(pair)
            }
            (None, None) => None,
        };
        if let Some(pair) = pair {
            push_pair(pairs, pair, opts);
        }
    }
    if recurse {
        let old_child = old.filter(|item| item.mode.is_directory()).map(|item| item.oid);
        let new_child = new.filter(|item| item.mode.is_directory()).map(|item| item.oid);
        base.extend_from_slice(path);
        base.push(b'/');
        return Ok(Some((old_child, new_child)));
    }
    Ok(None)
}

struct WalkFrame {
    old_items: Vec<Item>,
    new_items: Vec<Item>,
    old_index: usize,
    new_index: usize,
    depth: i64,
    base_len: usize,
}

fn open_frame(
    odb: &Odb,
    old_oid: Option<Oid>,
    new_oid: Option<Oid>,
    depth: i64,
    max_depth: i64,
    base_len: usize,
) -> Result<WalkFrame> {
    if depth > max_depth {
        return Err(Error::fatal("exceeded maximum allowed tree depth"));
    }
    let old_items = read_items(odb, old_oid)?;
    let new_items = read_items(odb, new_oid)?;
    Ok(WalkFrame { old_items, new_items, old_index: 0, new_index: 0, depth, base_len })
}

fn walk(
    odb: &Odb,
    pairs: &mut Vec<FilePair>,
    old_oid: Option<Oid>,
    new_oid: Option<Oid>,
    base: &mut Vec<u8>,
    opts: &mut Options,
    depth: i64,
    max_depth: i64,
) -> Result<()> {
    let root_base_len = base.len();
    let mut stack = vec![open_frame(odb, old_oid, new_oid, depth, max_depth, base.len())?];
    while let Some(mut frame) = stack.pop() {
        opts.pathspec.recursive = opts.recursive;
        let mut descended = false;
        loop {
            if opts.quick
                && opts.has_changes
                && opts.filter.is_none()
                && opts.pickaxe.is_none()
                && opts.find_object.is_none()
            {
                break;
            }
            if !opts.pathspec.items.is_empty() {
                skip_uninteresting(&frame.old_items, &mut frame.old_index, base, opts);
                skip_uninteresting(&frame.new_items, &mut frame.new_index, base, opts);
            }
            let old = frame.old_items.get(frame.old_index);
            let new = frame.new_items.get(frame.new_index);
            if old.is_none() && new.is_none() {
                break;
            }
            let cmp = match (new, old) {
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (None, None) => Ordering::Equal,
                (Some(new), Some(old)) => compare_items(new, old),
            };
            let child = match cmp {
                Ordering::Equal => {
                    let (Some(new_item), Some(old_item)) = (new, old) else { break };
                    let child = if old_item.oid != new_item.oid
                        || old_item.mode.bits() != new_item.mode.bits()
                        || opts.find_copies_harder
                    {
                        emit_path(odb, pairs, base, Some(old_item), Some(new_item), opts)?
                    } else {
                        None
                    };
                    frame.old_index += 1;
                    frame.new_index += 1;
                    child
                }
                Ordering::Less => {
                    let Some(new_item) = new else { break };
                    let child = emit_path(odb, pairs, base, None, Some(new_item), opts)?;
                    frame.new_index += 1;
                    child
                }
                Ordering::Greater => {
                    let Some(old_item) = old else { break };
                    let child = emit_path(odb, pairs, base, Some(old_item), None, opts)?;
                    frame.old_index += 1;
                    child
                }
            };
            if let Some((old_child, new_child)) = child {
                let child_depth = frame.depth + 1;
                stack.push(frame);
                stack.push(open_frame(
                    odb,
                    old_child,
                    new_child,
                    child_depth,
                    max_depth,
                    base.len(),
                )?);
                descended = true;
                break;
            }
        }
        if !descended {
            let restore = stack.last().map_or(root_base_len, |parent| parent.base_len);
            base.truncate(restore);
        }
    }
    Ok(())
}

/// Upstream `diff_tree_oid`: collect the differences between two trees.
pub fn diff_trees(
    odb: &Odb,
    pairs: &mut Vec<FilePair>,
    old_tree: Option<Oid>,
    new_tree: Option<Oid>,
    base: &[u8],
    opts: &mut Options,
    max_depth: i64,
) -> Result<()> {
    let mut base = base.to_vec();
    walk(odb, pairs, old_tree, new_tree, &mut base, opts, 0, max_depth)
}
