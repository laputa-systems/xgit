//! Directory rename detection for three-way tree merges, ported from upstream
//! `merge-ort.c` and `diffcore-rename.c`.

use std::collections::{BTreeMap, BTreeSet};

use crate::diff::{FilePair, STATUS_ADDED, STATUS_RENAMED};

pub(crate) const NOT_RELEVANT: u8 = 0;
pub(crate) const RELEVANT_FOR_ANCESTOR: u8 = 1;
pub(crate) const RELEVANT_FOR_SELF: u8 = 2;

pub(crate) type DirRenameMap = BTreeMap<Vec<u8>, BTreeMap<Vec<u8>, i32>>;
pub(crate) type DirRenames = BTreeMap<Vec<u8>, Vec<u8>>;
pub(crate) type CollisionMap = BTreeMap<Vec<u8>, CollisionInfo>;

pub(crate) struct CollisionInfo {
    pub source_files: BTreeSet<Vec<u8>>,
    pub reported_already: bool,
}

fn dirname_at(parts: &[&[u8]], remove: usize) -> Vec<u8> {
    if remove >= parts.len() {
        return Vec::new();
    }
    let kept = &parts[..parts.len() - remove];
    let mut out = Vec::new();
    for (index, part) in kept.iter().enumerate() {
        if index > 0 {
            out.push(b'/');
        }
        out.extend_from_slice(part);
    }
    out
}

/// Upstream `update_dir_rename_counts` in `diffcore-rename.c`.
pub(crate) fn update_dir_rename_counts(
    dirs_removed: &BTreeMap<Vec<u8>, u8>,
    oldname: &[u8],
    newname: &[u8],
    counts: &mut DirRenameMap,
) {
    let old_parts: Vec<&[u8]> = oldname.split(|&byte| byte == b'/').collect();
    let new_parts: Vec<&[u8]> = newname.split(|&byte| byte == b'/').collect();
    let mut first = true;
    let mut k = 1usize;
    while k <= old_parts.len() && k <= new_parts.len() {
        let old_dir = dirname_at(&old_parts, k);
        let Some(&relevance) = dirs_removed.get(&old_dir) else { break };
        let new_dir = dirname_at(&new_parts, k);
        if !first && old_parts[old_parts.len() - k] != new_parts[new_parts.len() - k] {
            break;
        }
        if relevance == RELEVANT_FOR_SELF || first {
            counts
                .entry(old_dir.clone())
                .or_default()
                .entry(new_dir.clone())
                .and_modify(|count| *count += 1)
                .or_insert(1);
        }
        if relevance == NOT_RELEVANT {
            break;
        }
        if old_dir.is_empty() || new_dir.is_empty() {
            break;
        }
        first = false;
        k += 1;
    }
}

/// Upstream `get_provisional_directory_renames`: majority destination per removed directory, and
/// the directories whose destination is not clear.
pub(crate) fn provisional_renames(
    counts: &DirRenameMap,
) -> (DirRenames, Vec<Vec<u8>>) {
    let mut renames = BTreeMap::new();
    let mut splits = Vec::new();
    for (source_dir, targets) in counts {
        let mut max = 0i32;
        let mut bad_max = 0i32;
        let mut best: Option<Vec<u8>> = None;
        for (target_dir, count) in targets {
            if *count == max {
                bad_max = max;
            } else if *count > max {
                max = *count;
                best = Some(target_dir.clone());
            }
        }
        if max == 0 {
            continue;
        }
        if bad_max == max {
            splits.push(source_dir.clone());
        } else if let Some(best) = best {
            renames.insert(source_dir.clone(), best);
        }
    }
    (renames, splits)
}

/// Upstream `handle_directory_level_conflicts`.
pub(crate) fn handle_directory_level_conflicts(renames: &mut [DirRenames; 2]) {
    let duplicated: Vec<Vec<u8>> = renames[0]
        .keys()
        .filter(|dir| renames[1].contains_key(*dir))
        .cloned()
        .collect();
    for dir in duplicated {
        renames[0].remove(&dir);
        renames[1].remove(&dir);
    }
}

/// Upstream `apply_dir_rename`: replaces `old_dir` at the front of `old_path` with `new_dir`.
pub(crate) fn apply_dir_rename(rename_info: &(Vec<u8>, Vec<u8>), old_path: &[u8]) -> Vec<u8> {
    let (old_dir, new_dir) = rename_info;
    let old_len = if new_dir.is_empty() { old_dir.len() + 1 } else { old_dir.len() };
    let mut new_path = new_dir.clone();
    new_path.extend_from_slice(&old_path[old_len.min(old_path.len())..]);
    new_path
}

/// Upstream `check_dir_renamed`: the deepest renamed ancestor directory of `path`.
pub(crate) fn check_dir_renamed(
    path: &[u8],
    dir_renames: &DirRenames,
) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut current = path.to_vec();
    while let Some(at) = current.iter().rposition(|&byte| byte == b'/') {
        current.truncate(at);
        if let Some(new_dir) = dir_renames.get(&current) {
            return Some((current.clone(), new_dir.clone()));
        }
    }
    None
}

/// Upstream `compute_collisions`: paths relocated by directory renames, grouped by destination.
pub(crate) fn compute_collisions(dir_renames: &DirRenames, pairs: &[FilePair]) -> CollisionMap {
    let mut collisions: CollisionMap = BTreeMap::new();
    if dir_renames.is_empty() {
        return collisions;
    }
    for pair in pairs {
        if pair.status != STATUS_ADDED && pair.status != STATUS_RENAMED {
            continue;
        }
        let Some(rename_info) = check_dir_renamed(&pair.two.path, dir_renames) else {
            continue;
        };
        let new_path = apply_dir_rename(&rename_info, &pair.two.path);
        let info = collisions
            .entry(new_path)
            .or_insert_with(|| CollisionInfo { source_files: BTreeSet::new(), reported_already: false });
        info.source_files.insert(pair.two.path.clone());
    }
    collisions
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(entries: &[(&[u8], u8)]) -> BTreeMap<Vec<u8>, u8> {
        entries.iter().map(|(path, value)| (path.to_vec(), *value)).collect()
    }

    #[test]
    fn apply_directory_rename_replaces_the_prefix() {
        let rename = (b"old".to_vec(), b"new".to_vec());
        assert_eq!(apply_dir_rename(&rename, b"old/a/b"), b"new/a/b");
        let to_root = (b"old/sub".to_vec(), Vec::new());
        assert_eq!(apply_dir_rename(&to_root, b"old/sub/file"), b"file");
    }

    #[test]
    fn provisional_renames_choose_a_unique_majority() {
        let mut counts: DirRenameMap = BTreeMap::new();
        counts.insert(
            b"old".to_vec(),
            [(b"new".to_vec(), 2), (b"other".to_vec(), 1)].into_iter().collect(),
        );
        counts.insert(
            b"split".to_vec(),
            [(b"a".to_vec(), 1), (b"b".to_vec(), 1)].into_iter().collect(),
        );
        let (renames, splits) = provisional_renames(&counts);
        assert_eq!(renames.get(b"old".as_slice()).map(Vec::as_slice), Some(b"new".as_slice()));
        assert!(!renames.contains_key(b"split".as_slice()));
        assert_eq!(splits, vec![b"split".to_vec()]);
    }

    #[test]
    fn check_dir_renamed_finds_the_deepest_ancestor() {
        let mut renames: DirRenames = BTreeMap::new();
        renames.insert(b"a".to_vec(), b"x".to_vec());
        renames.insert(b"a/b".to_vec(), b"y".to_vec());
        assert_eq!(
            check_dir_renamed(b"a/b/c/file", &renames),
            Some((b"a/b".to_vec(), b"y".to_vec()))
        );
        assert_eq!(check_dir_renamed(b"z/f", &renames), None);
    }

    #[test]
    fn update_dir_rename_counts_walks_matching_trailing_dirs() {
        let removed = map(&[(b"old", RELEVANT_FOR_SELF), (b"old/sub", RELEVANT_FOR_ANCESTOR)]);
        let mut counts = DirRenameMap::new();
        update_dir_rename_counts(&removed, b"old/sub/x", b"new/sub/x", &mut counts);
        let votes = |dir: &[u8], target: &[u8]| {
            counts.get(dir).and_then(|targets| targets.get(target)).copied()
        };
        assert_eq!(votes(b"old/sub", b"new/sub"), Some(1));
        assert_eq!(votes(b"old", b"new"), Some(1));
    }

    #[test]
    fn update_dir_rename_counts_skips_unrelated_dirs() {
        let removed = map(&[(b"old", RELEVANT_FOR_SELF)]);
        let mut counts = DirRenameMap::new();
        update_dir_rename_counts(&removed, b"other/x", b"new/x", &mut counts);
        assert!(counts.is_empty());
    }
}
