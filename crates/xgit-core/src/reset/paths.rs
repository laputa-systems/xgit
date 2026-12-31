//! Updating index entries for a pathspec from a tree, as upstream `read_from_tree` does.

use std::collections::BTreeMap;

use crate::diff::DEFAULT_MAX_TREE_DEPTH;
use crate::environment::Environment;
use crate::index::{AddOptions, Entry, Index, Settings, Stage, ensure_full_index};
use crate::loose;
use crate::object::ObjectKind;
use crate::odb::{Notices, Odb};
use crate::oid::Oid;
use crate::pathspec::{Interesting, Pathspec};
use crate::repository::Repository;
use crate::sparse::PatternList;
use crate::tree::{self, Mode};
use crate::{Error, Result};

struct Leaf {
    path: Vec<u8>,
    mode: Mode,
    oid: Oid,
}

#[allow(clippy::too_many_arguments)]
fn collect_at(
    odb: &Odb,
    oid: &Oid,
    data: &[u8],
    base: &mut Vec<u8>,
    depth: i64,
    pathspec: &Pathspec,
    max_depth: i64,
    dirs: &mut BTreeMap<Vec<u8>, Oid>,
    out: &mut Vec<Leaf>,
) -> Result<()> {
    if depth > max_depth {
        return Err(Error::fatal("exceeded maximum allowed tree depth"));
    }
    let mut state = Interesting::EntryNotInteresting;
    for entry in tree::entries(data, oid.kind()) {
        let entry = entry?;
        if state != Interesting::AllEntriesInteresting {
            state = pathspec.tree_entry_interesting(entry.name, entry.mode, base);
            if state == Interesting::AllEntriesNotInteresting {
                break;
            }
            if state == Interesting::EntryNotInteresting {
                continue;
            }
        }
        let base_len = base.len();
        base.extend_from_slice(entry.name);
        if entry.mode == Mode::DIRECTORY {
            base.push(b'/');
            dirs.insert(base.clone(), entry.oid);
            let Some((child_oid, child)) = odb.read_peeled(&entry.oid, ObjectKind::Tree)? else {
                return Err(Error::fatal(format!("unable to read tree ({})", entry.oid)));
            };
            collect_at(odb, &child_oid, &child.data, base, depth + 1, pathspec, max_depth, dirs, out)?;
            base.truncate(base_len);
        } else {
            out.push(Leaf { path: base.clone(), mode: entry.mode, oid: entry.oid });
            base.truncate(base_len);
        }
    }
    Ok(())
}

fn tree_leaves(
    repository: &Repository,
    odb: &Odb,
    tree_oid: &Oid,
    pathspec: &Pathspec,
) -> Result<(Vec<Leaf>, BTreeMap<Vec<u8>, Oid>)> {
    let Some((root_oid, object)) = odb.read_peeled(tree_oid, ObjectKind::Tree)? else {
        return Err(Error::fatal(format!("bad tree object {tree_oid}")));
    };
    let max_depth = repository
        .config
        .integer("core.maxtreedepth")?
        .unwrap_or(DEFAULT_MAX_TREE_DEPTH);
    let mut leaves = Vec::new();
    let mut dirs = BTreeMap::new();
    let mut base = Vec::new();
    collect_at(
        odb,
        &root_oid,
        &object.data,
        &mut base,
        0,
        pathspec,
        max_depth,
        &mut dirs,
        &mut leaves,
    )?;
    Ok((leaves, dirs))
}

struct SparsePatterns {
    list: Option<PatternList>,
}

impl SparsePatterns {
    fn load(repository: &Repository, notices: &Notices) -> Result<Self> {
        if !repository.config.flag("core.sparsecheckout")?.unwrap_or(false) {
            return Ok(Self { list: None });
        }
        let cone = repository.config.flag("core.sparsecheckoutcone")?.unwrap_or(false);
        let ignore_case = repository.config.flag("core.ignorecase")?.unwrap_or(false);
        let list = PatternList::from_repository(&repository.git_dir, cone, ignore_case, notices)?;
        Ok(Self { list })
    }

    fn outside(&self, path: &[u8]) -> bool {
        self.list.as_ref().is_some_and(|list| !list.path_in_sparse_checkout(path))
    }
}

enum ActionKind {
    Remove,
    Tree { mode: Mode, oid: Oid, skip_worktree: bool },
    IntentToAdd { skip_worktree: bool },
}

struct Action {
    path: Vec<u8>,
    kind: ActionKind,
}

/// Updates the index for every path the pathspec selects from the tree at `tree_oid`.
/// Upstream `read_from_tree`.
pub fn update_index_from_tree(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &mut Index,
    tree_oid: &Oid,
    pathspec: &Pathspec,
    intent_to_add: bool,
) -> Result<()> {
    let sparse = SparsePatterns::load(repository, odb.notices())?;
    if !pathspec.items.is_empty() && pathspec.needs_expanded_index(index, sparse.list.as_ref()) {
        ensure_full_index(index, repository, environment, odb)?;
    }
    let (leaves, dirs) = tree_leaves(repository, odb, tree_oid, pathspec)?;
    if index.has_sparse_directories() {
        let changed = index.entries().iter().any(|entry| {
            if !entry.mode.is_directory() {
                return false;
            }
            if dirs.get(&entry.path) == Some(&entry.oid) {
                return false;
            }
            let selected = pathspec
                .match_pathspec(&entry.path, 0, None, true)
                .is_matched()
                || leaves.iter().any(|leaf| {
                    leaf.path.starts_with(&entry.path) && matches(pathspec, &leaf.path, leaf.mode)
                });
            selected
        });
        if changed {
            ensure_full_index(index, repository, environment, odb)?;
        }
    }
    let settings = Settings::from_config(&repository.config)?;
    let actions = plan(index, &leaves, &dirs, pathspec, intent_to_add, &sparse);
    if actions.is_empty() {
        return Ok(());
    }
    let mut empty_blob = None;
    for action in actions {
        match action.kind {
            ActionKind::Remove => index.remove(&action.path)?,
            ActionKind::Tree { mode, oid, skip_worktree } => {
                let mut entry = Entry::new(action.path, Stage::Merged, mode, oid);
                entry.skip_worktree = skip_worktree;
                index.add(entry, AddOptions { add: true, replace: true }, &settings)?;
            }
            ActionKind::IntentToAdd { skip_worktree } => {
                let oid = match empty_blob {
                    Some(oid) => oid,
                    None => {
                        let writer = loose::Writer::open(odb, &repository.config, environment)?;
                        let oid = writer.write(ObjectKind::Blob, b"", || {
                            Error::fatal("cannot create an empty blob in the object database")
                        })?;
                        empty_blob = Some(oid);
                        oid
                    }
                };
                let mut entry = Entry::new(action.path, Stage::Merged, Mode::FILE, oid);
                entry.intent_to_add = true;
                entry.skip_worktree = skip_worktree;
                index.add(entry, AddOptions { add: true, replace: true }, &settings)?;
            }
        }
    }
    Ok(())
}

fn matches(pathspec: &Pathspec, path: &[u8], mode: Mode) -> bool {
    pathspec
        .match_pathspec(path, 0, None, mode.is_directory() || mode == Mode::GITLINK)
        .is_matched()
}

fn plan(
    index: &Index,
    leaves: &[Leaf],
    dirs: &BTreeMap<Vec<u8>, Oid>,
    pathspec: &Pathspec,
    intent_to_add: bool,
    sparse: &SparsePatterns,
) -> Vec<Action> {
    let entries = index.entries();
    let mut actions = Vec::new();
    let mut leaf_at = 0usize;
    let mut entry_at = 0usize;
    while leaf_at < leaves.len() || entry_at < entries.len() {
        let leaf_path = leaves.get(leaf_at).map(|leaf| leaf.path.as_slice());
        let entry_path = entries.get(entry_at).map(|entry| entry.path.as_slice());
        let take_leaf = match (leaf_path, entry_path) {
            (Some(leaf), Some(entry)) => leaf <= entry,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => break,
        };
        if take_leaf {
            let leaf = &leaves[leaf_at];
            leaf_at += 1;
            if !matches(pathspec, &leaf.path, leaf.mode) {
                continue;
            }
            let group = entries.get(entry_at).filter(|entry| entry.path == leaf.path);
            let group_end = group.map_or(entry_at, |_| {
                let path = leaf.path.as_slice();
                let count = entries[entry_at..].iter().take_while(|entry| entry.path == path).count();
                entry_at + count
            });
            let same_path = group.is_some();
            let group_slice = &entries[entry_at..group_end];
            let merged = group_slice.iter().find(|entry| entry.stage == Stage::Merged);
            if same_path {
                entry_at = group_end;
            }
            let unmerged = group_slice.iter().any(|entry| entry.stage != Stage::Merged);
            if !unmerged
                && let Some(merged) = merged
                && merged.mode == leaf.mode
                && merged.oid == leaf.oid
            {
                continue;
            }
            let skip_worktree = match merged {
                Some(merged) => merged.skip_worktree,
                None => sparse.outside(&leaf.path),
            };
            actions.push(Action {
                path: leaf.path.clone(),
                kind: ActionKind::Tree { mode: leaf.mode, oid: leaf.oid, skip_worktree },
            });
            continue;
        }
        let path = entries[entry_at].path.clone();
        let start = entry_at;
        while entry_at < entries.len() && entries[entry_at].path == path {
            entry_at += 1;
        }
        let group = &entries[start..entry_at];
        let merged = group.iter().find(|entry| entry.stage == Stage::Merged);
        let mode = merged.unwrap_or(&group[0]).mode;
        if !matches(pathspec, &path, mode) {
            continue;
        }
        if let Some(merged) = merged
            && merged.mode.is_directory()
            && dirs.get(&path) == Some(&merged.oid)
        {
            while leaf_at < leaves.len() && leaves[leaf_at].path.starts_with(&path) {
                leaf_at += 1;
            }
            continue;
        }
        if intent_to_add {
            let skip_worktree = match merged {
                Some(merged) => merged.skip_worktree,
                None => sparse.outside(&path),
            };
            actions.push(Action {
                path,
                kind: ActionKind::IntentToAdd { skip_worktree },
            });
        } else {
            actions.push(Action { path, kind: ActionKind::Remove });
        }
    }
    actions
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oid::HashKind;
    use crate::pathspec::{Global, Magic, ParseFlags, ParseOptions};

    fn default_sparse() -> SparsePatterns {
        SparsePatterns { list: None }
    }

    #[test]
    fn tree_leaves_add_missing_index_paths() {
        let index = Index::empty(HashKind::Sha1);
        let oid = Oid::null(HashKind::Sha1);
        let leaves = vec![Leaf { path: b"a".to_vec(), mode: Mode::FILE, oid }];
        let dirs = BTreeMap::new();
        let actions = plan(&index, &leaves, &dirs, &Pathspec::default(), false, &default_sparse());
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].path, b"a");
        assert!(matches!(
            actions[0].kind,
            ActionKind::Tree { mode: Mode::FILE, oid: got, skip_worktree: false } if got == oid
        ));
    }

    #[test]
    fn gitlink_pathspec_with_trailing_slash_matches() {
        let index = Index::empty(HashKind::Sha1);
        let oid = Oid::null(HashKind::Sha1);
        let leaves = vec![Leaf { path: b"init".to_vec(), mode: Mode::GITLINK, oid }];
        let options = ParseOptions {
            flags: ParseFlags { prefer_full: true, ..ParseFlags::default() },
            globals: Global::default(),
            ..ParseOptions::default()
        };
        let pathspec = Pathspec::parse(&options, Magic::NONE, &[b"init/".as_slice()]).unwrap();
        let dirs = BTreeMap::new();
        let actions = plan(&index, &leaves, &dirs, &pathspec, false, &default_sparse());
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].path, b"init");
    }

    #[test]
    fn pathspec_limits_which_tree_leaves_change() {
        let index = Index::empty(HashKind::Sha1);
        let oid = Oid::null(HashKind::Sha1);
        let leaves = vec![
            Leaf { path: b"a".to_vec(), mode: Mode::FILE, oid },
            Leaf { path: b"b".to_vec(), mode: Mode::FILE, oid },
        ];
        let options = ParseOptions {
            flags: ParseFlags { prefer_full: true, ..ParseFlags::default() },
            globals: Global::default(),
            ..ParseOptions::default()
        };
        let pathspec = Pathspec::parse(&options, Magic::NONE, &[b"b".as_slice()]).unwrap();
        let dirs = BTreeMap::new();
        let actions = plan(&index, &leaves, &dirs, &pathspec, false, &default_sparse());
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].path, b"b");
    }
}
