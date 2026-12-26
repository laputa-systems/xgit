//! Changed-file lists and line counts for `git add -i`.

use std::collections::BTreeMap;

use crate::diff::Options as DiffOptions;
use crate::pathspec::Pathspec;
use crate::Result;

use super::apply::{lines_of, parse_diff_git};
use super::session::Session;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AddDel {
    pub added: u64,
    pub deleted: u64,
    pub seen: bool,
    pub unmerged: bool,
    pub binary: bool,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct FileItem {
    pub name: Vec<u8>,
    pub prefix_length: usize,
    pub index: AddDel,
    pub worktree: AddDel,
}

impl FileItem {
    pub fn new(name: Vec<u8>) -> Self {
        Self { name, prefix_length: 0, index: AddDel::default(), worktree: AddDel::default() }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Filter {
    None,
    WorktreeOnly,
    IndexOnly,
}

struct PatchStat {
    name: Vec<u8>,
    added: u64,
    deleted: u64,
    binary: bool,
    unmerged: bool,
}

fn parse_patch_stats(patch: &[u8]) -> Vec<PatchStat> {
    let mut stats: Vec<PatchStat> = Vec::new();
    let mut in_hunk = false;
    for line in lines_of(patch) {
        if let Some(rest) = line.strip_prefix(b"* Unmerged path ") {
            let name = rest.strip_suffix(b"\n").unwrap_or(rest);
            stats.push(PatchStat {
                name: name.to_vec(),
                added: 0,
                deleted: 0,
                binary: false,
                unmerged: true,
            });
            in_hunk = false;
            continue;
        }
        if line.starts_with(b"diff --git ") {
            let (_, path) = match parse_diff_git(line) {
                Some(paths) => paths,
                None => continue,
            };
            stats.push(PatchStat { name: path, added: 0, deleted: 0, binary: false, unmerged: false });
            in_hunk = false;
            continue;
        }
        let Some(current) = stats.last_mut() else { continue };
        if line.starts_with(b"Binary files ") {
            current.binary = true;
            continue;
        }
        if line.starts_with(b"@@ ") {
            in_hunk = true;
            continue;
        }
        if in_hunk {
            match line.first() {
                Some(b'+') => current.added += 1,
                Some(b'-') => current.deleted += 1,
                _ => {}
            }
        }
    }
    stats
}

fn merge(
    map: &mut BTreeMap<Vec<u8>, FileItem>,
    stats: Vec<PatchStat>,
    to_index: bool,
    skip_unseen: bool,
) {
    for stat in stats {
        if skip_unseen && !map.contains_key(&stat.name) {
            continue;
        }
        let item = map.entry(stat.name.clone()).or_insert_with(|| FileItem::new(stat.name));
        let adddel = if to_index { &mut item.index } else { &mut item.worktree };
        adddel.seen = true;
        adddel.added = stat.added;
        adddel.deleted = stat.deleted;
        if stat.binary {
            adddel.binary = true;
        }
        if stat.unmerged {
            adddel.unmerged = true;
        }
    }
}

pub(crate) fn get_modified_files(
    session: &Session<'_>,
    pathspec: &Pathspec,
    filter: Filter,
) -> Result<(Vec<FileItem>, usize, usize)> {
    let index = session.read_index()?;
    let tree = match session.head_tree()? {
        Some(tree) => tree,
        None => session.empty_tree()?,
    };
    let mut map: BTreeMap<Vec<u8>, FileItem> = BTreeMap::new();
    let order: [bool; 2] = if filter == Filter::IndexOnly { [true, false] } else { [false, true] };
    for (pass, to_index) in order.into_iter().enumerate() {
        let mut options = DiffOptions::new();
        options.output_format = crate::diff::DIFF_FORMAT_PATCH;
        options.detect_rename = 0;
        options.pathspec = pathspec.clone();
        if !to_index {
            options.ignore_dirty_submodules = true;
        }
        options.finalize(session.odb.hash(), &session.repository.config)?;
        let patch = if to_index {
            session.diff_index_cached(&index, &tree, &mut options, true)?
        } else {
            session.diff_files(&index, &mut options, false)?
        };
        let skip_unseen = filter != Filter::None && pass == 1;
        merge(&mut map, parse_patch_stats(&patch), to_index, skip_unseen);
    }
    let files: Vec<FileItem> = map.into_values().collect();
    let binary_count =
        files.iter().filter(|item| item.index.binary || item.worktree.binary).count();
    let unmerged_count =
        files.iter().filter(|item| item.index.unmerged || item.worktree.unmerged).count();
    Ok((files, unmerged_count, binary_count))
}
