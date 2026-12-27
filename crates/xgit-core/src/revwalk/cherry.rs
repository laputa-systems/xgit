//! Patch ids and `--cherry-pick`/`--cherry-mark` matching. Ported from upstream
//! `patch-ids.c`, `diff.c` (`diff_get_patch_id`) and `revision.c` (`cherry_pick_list`).

use std::collections::HashMap;

use crate::object::ObjectKind;
use crate::odb::ReadError;
use crate::oid::{HashKind, Hasher, Oid};
use crate::pathspec::Interesting;
use crate::tree::{self, Mode};
use crate::{Error, Result};

use super::revision::{Revision, PATCHSAME, SHOWN, SYMMETRIC_LEFT};

const CONTEXT: usize = 3;

#[derive(Clone)]
struct FilePair {
    old_mode: u32,
    new_mode: u32,
    old_oid: Option<Oid>,
    new_oid: Option<Oid>,
    path: Vec<u8>,
}

struct Entry {
    mode: Mode,
    name: Vec<u8>,
    oid: Oid,
}

fn read_entries(rev: &Revision<'_>, oid: Oid) -> Result<Vec<Entry>> {
    let object = match rev.odb().read(&oid) {
        Ok(Some(object)) => object,
        Ok(None) => return Ok(Vec::new()),
        Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
        Err(ReadError::Failed(error)) => return Err(error),
    };
    if object.kind != ObjectKind::Tree {
        return Ok(Vec::new());
    }
    let mut entries = Vec::new();
    for entry in tree::entries(&object.data, oid.kind()) {
        let entry = entry?;
        entries.push(Entry { mode: entry.mode, name: entry.name.to_vec(), oid: entry.oid });
    }
    Ok(entries)
}

fn collect_diff(
    rev: &Revision<'_>,
    old: Option<Oid>,
    new: Option<Oid>,
    base: &mut Vec<u8>,
    pairs: &mut Vec<FilePair>,
) -> Result<()> {
    if old.is_some() && old == new {
        return Ok(());
    }
    let old_entries = match old {
        Some(oid) => read_entries(rev, oid)?,
        None => Vec::new(),
    };
    let new_entries = match new {
        Some(oid) => read_entries(rev, oid)?,
        None => Vec::new(),
    };
    let mut old_at = 0usize;
    let mut new_at = 0usize;
    while old_at < old_entries.len() || new_at < new_entries.len() {
        let ordering = if old_at >= old_entries.len() {
            std::cmp::Ordering::Greater
        } else if new_at >= new_entries.len() {
            std::cmp::Ordering::Less
        } else {
            tree::compare_names(
                (&old_entries[old_at].name, old_entries[old_at].mode),
                (&new_entries[new_at].name, new_entries[new_at].mode),
            )
        };
        let (old_entry, new_entry) = match ordering {
            std::cmp::Ordering::Less => {
                let entry = &old_entries[old_at];
                old_at += 1;
                (Some(entry), None)
            }
            std::cmp::Ordering::Greater => {
                let entry = &new_entries[new_at];
                new_at += 1;
                (None, Some(entry))
            }
            std::cmp::Ordering::Equal => {
                let pair = (&old_entries[old_at], &new_entries[new_at]);
                old_at += 1;
                new_at += 1;
                (Some(pair.0), Some(pair.1))
            }
        };
        let name = match (old_entry, new_entry) {
            (Some(o), Some(n)) => {
                if o.mode.is_directory() && n.mode.is_directory() {
                    n.name.clone()
                } else if o.mode.is_directory() {
                    o.name.clone()
                } else {
                    n.name.clone()
                }
            }
            (Some(o), None) => o.name.clone(),
            (None, Some(n)) => n.name.clone(),
            (None, None) => continue,
        };
        let mode = match (old_entry, new_entry) {
            (Some(o), Some(n)) => {
                if o.mode.is_directory() || n.mode.is_directory() {
                    Mode::DIRECTORY
                } else {
                    n.mode
                }
            }
            (Some(o), None) => o.mode,
            (None, Some(n)) => n.mode,
            (None, None) => continue,
        };
        if !rev.prune_data().items.is_empty() {
            let interesting = rev.prune_data().tree_entry_interesting(&name, mode, base);
            if interesting == Interesting::AllEntriesNotInteresting
                || interesting == Interesting::EntryNotInteresting
            {
                continue;
            }
        }
        let base_len = base.len();
        base.extend_from_slice(&name);
        let path = base.clone();
        match (old_entry, new_entry) {
            (Some(o), Some(n)) if o.mode.is_directory() && n.mode.is_directory() => {
                base.push(b'/');
                collect_diff(rev, Some(o.oid), Some(n.oid), base, pairs)?;
            }
            (Some(o), Some(n)) if !o.mode.is_directory() && !n.mode.is_directory() => {
                if o.mode != n.mode || o.oid != n.oid {
                    pairs.push(FilePair {
                        old_mode: u32::from(o.mode.bits()),
                        new_mode: u32::from(n.mode.bits()),
                        old_oid: Some(o.oid),
                        new_oid: Some(n.oid),
                        path,
                    });
                }
            }
            (Some(o), Some(n)) => {
                if o.mode.is_directory() {
                    base.push(b'/');
                    collect_diff(rev, Some(o.oid), None, base, pairs)?;
                    base.truncate(base.len() - 1);
                    pairs.push(FilePair {
                        old_mode: 0,
                        new_mode: u32::from(n.mode.bits()),
                        old_oid: None,
                        new_oid: Some(n.oid),
                        path,
                    });
                } else {
                    pairs.push(FilePair {
                        old_mode: u32::from(o.mode.bits()),
                        new_mode: 0,
                        old_oid: Some(o.oid),
                        new_oid: None,
                        path: path.clone(),
                    });
                    base.push(b'/');
                    collect_diff(rev, None, Some(n.oid), base, pairs)?;
                }
            }
            (Some(o), None) => {
                if o.mode.is_directory() {
                    base.push(b'/');
                    collect_diff(rev, Some(o.oid), None, base, pairs)?;
                } else {
                    pairs.push(FilePair {
                        old_mode: u32::from(o.mode.bits()),
                        new_mode: 0,
                        old_oid: Some(o.oid),
                        new_oid: None,
                        path,
                    });
                }
            }
            (None, Some(n)) => {
                if n.mode.is_directory() {
                    base.push(b'/');
                    collect_diff(rev, None, Some(n.oid), base, pairs)?;
                } else {
                    pairs.push(FilePair {
                        old_mode: 0,
                        new_mode: u32::from(n.mode.bits()),
                        old_oid: None,
                        new_oid: Some(n.oid),
                        path,
                    });
                }
            }
            (None, None) => {}
        }
        base.truncate(base_len);
    }
    Ok(())
}

fn read_blob(rev: &Revision<'_>, oid: Option<Oid>) -> Result<Vec<u8>> {
    let Some(oid) = oid else { return Ok(Vec::new()) };
    match rev.odb().read(&oid) {
        Ok(Some(object)) => Ok(object.data),
        Ok(None) => Ok(Vec::new()),
        Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
        Err(ReadError::Failed(error)) => Err(error),
    }
}

fn submodule_text(oid: Option<Oid>) -> Vec<u8> {
    match oid {
        Some(oid) => format!("Subproject commit {oid}\n").into_bytes(),
        None => Vec::new(),
    }
}

fn is_binary(data: &[u8]) -> bool {
    data.iter().take(8000).any(|&byte| byte == 0)
}

fn remove_space(data: &[u8]) -> Vec<u8> {
    data.iter()
        .copied()
        .filter(|byte| !matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r'))
        .collect()
}

fn split_lines(data: &[u8]) -> Vec<&[u8]> {
    let mut lines = Vec::new();
    let mut start = 0usize;
    while start < data.len() {
        let end = data[start..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(data.len(), |offset| start + offset + 1);
        lines.push(&data[start..end]);
        start = end;
    }
    lines
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Equal(usize, usize),
    Delete(usize),
    Insert(usize),
}

fn diff_lines(old: &[&[u8]], new: &[&[u8]]) -> Vec<Op> {
    let n = old.len();
    let m = new.len();
    if n == 0 {
        return (0..m).map(Op::Insert).collect();
    }
    if m == 0 {
        return (0..n).map(Op::Delete).collect();
    }
    let mut lcs = vec![0u32; (n + 1) * (m + 1)];
    let width = m + 1;
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i * width + j] = if old[i] == new[j] {
                lcs[(i + 1) * width + j + 1] + 1
            } else {
                lcs[(i + 1) * width + j].max(lcs[i * width + j + 1])
            };
        }
    }
    let mut ops = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < n && j < m {
        if old[i] == new[j] {
            ops.push(Op::Equal(i, j));
            i += 1;
            j += 1;
        } else if lcs[(i + 1) * width + j] >= lcs[i * width + j + 1] {
            ops.push(Op::Delete(i));
            i += 1;
        } else {
            ops.push(Op::Insert(j));
            j += 1;
        }
    }
    while i < n {
        ops.push(Op::Delete(i));
        i += 1;
    }
    while j < m {
        ops.push(Op::Insert(j));
        j += 1;
    }
    ops
}

fn hunk_lines(old: &[&[u8]], new: &[&[u8]], out: &mut Vec<Vec<u8>>) {
    let ops = diff_lines(old, new);
    let changes: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter(|(_, op)| !matches!(op, Op::Equal(..)))
        .map(|(index, _)| index)
        .collect();
    if changes.is_empty() {
        return;
    }
    let mut groups: Vec<(usize, usize)> = Vec::new();
    let mut start_change = changes[0];
    let mut last_change = changes[0];
    for &change in changes.iter().skip(1) {
        if change - last_change > 2 * CONTEXT + 1 {
            groups.push((start_change, last_change));
            start_change = change;
        }
        last_change = change;
    }
    groups.push((start_change, last_change));
    for (first, last) in groups {
        let mut begin = first;
        let mut equal = 0usize;
        while begin > 0 && equal < CONTEXT {
            begin -= 1;
            if matches!(ops[begin], Op::Equal(..)) {
                equal += 1;
            } else {
                break;
            }
        }
        let mut end = last;
        let mut equal = 0usize;
        while end + 1 < ops.len() && equal < CONTEXT {
            if matches!(ops[end + 1], Op::Equal(..)) {
                end += 1;
                equal += 1;
            } else {
                break;
            }
        }
        let mut at = begin;
        while at <= end {
            match ops[at] {
                Op::Equal(old_index, _) => {
                    let mut line = vec![b' '];
                    line.extend_from_slice(old[old_index]);
                    out.push(line);
                    at += 1;
                }
                _ => {
                    let block_start = at;
                    while at <= end && !matches!(ops[at], Op::Equal(..)) {
                        at += 1;
                    }
                    for op in &ops[block_start..at] {
                        if let Op::Delete(index) = op {
                            let mut line = vec![b'-'];
                            line.extend_from_slice(old[*index]);
                            out.push(line);
                        }
                    }
                    for op in &ops[block_start..at] {
                        if let Op::Insert(index) = op {
                            let mut line = vec![b'+'];
                            line.extend_from_slice(new[*index]);
                            out.push(line);
                        }
                    }
                }
            }
        }
    }
}

struct PatchHasher {
    kind: HashKind,
    hasher: Hasher,
    result: Vec<u8>,
}

impl PatchHasher {
    fn new(kind: HashKind) -> Self {
        Self { kind, hasher: kind.hasher(), result: vec![0; kind.raw_len()] }
    }

    fn update(&mut self, bytes: &[u8]) {
        self.hasher.update(bytes);
    }

    fn flush(&mut self) -> Result<()> {
        let hasher = std::mem::replace(&mut self.hasher, self.kind.hasher());
        let digest = hasher.finish().map_err(|_| Error::fatal("hash collision detected"))?;
        let raw = digest.as_raw();
        let mut carry: u16 = 0;
        for i in 0..raw.len() {
            carry += u16::from(self.result[i]) + u16::from(raw[i]);
            self.result[i] = (carry & 0xff) as u8;
            carry >>= 8;
        }
        Ok(())
    }

    fn finish(self) -> Result<Oid> {
        Oid::from_raw(self.kind, &self.result)
            .ok_or_else(|| Error::fatal("invalid patch id length"))
    }
}

fn add_mode(hasher: &mut PatchHasher, mode: u32) {
    let text = format!("{mode:06o}");
    hasher.update(text.as_bytes());
}

fn patch_id(rev: &Revision<'_>, commit: Oid) -> Result<Option<Oid>> {
    let Some(&at) = rev.index.get(&commit) else { return Ok(None) };
    let parents = rev.nodes[at].parents.clone();
    if parents.len() > 1 {
        return Ok(None);
    }
    let Some(tree) = rev.tree_of(&commit) else { return Ok(None) };
    let parent_tree = parents.first().and_then(|parent| rev.tree_of(parent));
    let mut pairs = Vec::new();
    let mut base = Vec::new();
    collect_diff(rev, parent_tree, Some(tree), &mut base, &mut pairs)?;
    let kind = rev.odb().hash();
    let mut hasher = PatchHasher::new(kind);
    let gitlink = u32::from(Mode::GITLINK.bits());
    for pair in pairs {
        let old_data = if pair.old_mode == gitlink {
            submodule_text(pair.old_oid)
        } else {
            read_blob(rev, pair.old_oid)?
        };
        let new_data = if pair.new_mode == gitlink {
            submodule_text(pair.new_oid)
        } else {
            read_blob(rev, pair.new_oid)?
        };
        let path = remove_space(&pair.path);
        hasher.update(b"diff--git");
        hasher.update(b"a/");
        hasher.update(&path);
        hasher.update(b"b/");
        hasher.update(&path);
        if pair.old_mode == 0 {
            hasher.update(b"newfilemode");
            add_mode(&mut hasher, pair.new_mode);
        } else if pair.new_mode == 0 {
            hasher.update(b"deletedfilemode");
            add_mode(&mut hasher, pair.old_mode);
        } else if pair.old_mode != pair.new_mode {
            hasher.update(b"oldmode");
            add_mode(&mut hasher, pair.old_mode);
            hasher.update(b"newmode");
            add_mode(&mut hasher, pair.new_mode);
        }
        if is_binary(&old_data) || is_binary(&new_data) {
            let old_oid = pair.old_oid.unwrap_or_else(|| Oid::null(kind));
            let new_oid = pair.new_oid.unwrap_or_else(|| Oid::null(kind));
            hasher.update(old_oid.to_string().as_bytes());
            hasher.update(new_oid.to_string().as_bytes());
        } else {
            if pair.old_mode == 0 {
                hasher.update(b"---/dev/null");
                hasher.update(b"+++b/");
                hasher.update(&path);
            } else if pair.new_mode == 0 {
                hasher.update(b"---a/");
                hasher.update(&path);
                hasher.update(b"+++/dev/null");
            } else {
                hasher.update(b"---a/");
                hasher.update(&path);
                hasher.update(b"+++b/");
                hasher.update(&path);
            }
            let old_lines = split_lines(&old_data);
            let new_lines = split_lines(&new_data);
            let mut lines = Vec::new();
            hunk_lines(&old_lines, &new_lines, &mut lines);
            for line in lines {
                if line.len() > 12 && line.starts_with(b"\\ ") {
                    continue;
                }
                let filtered = remove_space(&line);
                hasher.update(&filtered);
            }
        }
        hasher.flush()?;
    }
    Ok(Some(hasher.finish()?))
}

pub(super) fn cherry_pick_list(rev: &mut Revision<'_>, list: &mut [Oid]) -> Result<()> {
    let mut left_count = 0usize;
    let mut right_count = 0usize;
    for &oid in list.iter() {
        let flags = rev.flags_of(&oid);
        if flags & crate::revwalk::BOUNDARY != 0 {
            continue;
        }
        if flags & SYMMETRIC_LEFT != 0 {
            left_count += 1;
        } else {
            right_count += 1;
        }
    }
    if left_count == 0 || right_count == 0 {
        return Ok(());
    }
    let left_first = left_count < right_count;
    let mut groups: HashMap<Oid, Vec<Oid>> = HashMap::new();
    for &oid in list.iter() {
        let flags = rev.flags_of(&oid);
        if flags & crate::revwalk::BOUNDARY != 0 {
            continue;
        }
        let is_left = flags & SYMMETRIC_LEFT != 0;
        if left_first != is_left {
            continue;
        }
        if let Some(id) = patch_id(rev, oid)? {
            groups.entry(id).or_default().push(oid);
        }
    }
    let cherry_flag = if rev.options.cherry_mark { PATCHSAME } else { SHOWN };
    for &oid in list.iter() {
        let flags = rev.flags_of(&oid);
        if flags & crate::revwalk::BOUNDARY != 0 {
            continue;
        }
        let is_left = flags & SYMMETRIC_LEFT != 0;
        if left_first == is_left {
            continue;
        }
        let Some(id) = patch_id(rev, oid)? else { continue };
        if let Some(matches) = groups.get(&id) {
            rev.set_flags(oid, cherry_flag);
            let matches = matches.clone();
            for other in matches {
                rev.set_flags(other, cherry_flag);
            }
        }
    }
    Ok(())
}
