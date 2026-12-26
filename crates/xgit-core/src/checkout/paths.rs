//! Restoring paths from a tree or the index, with `--ours`, `--theirs`, `--merge`,
//! `--no-overlay` and the worktree updates of `git checkout <tree> -- <path>`.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::PermissionsExt as _;

use crate::entry::Checkout;
use crate::error::message;
use crate::index::{AddOptions, Entry, Index, Settings, Stage, Trust, Worktree, is_missing};
use crate::lockfile::Lock;
use crate::loose;
use crate::object::ObjectKind;
use crate::oid::Oid;
use crate::repository::Repository;
use crate::tree::{self, Mode, Visit};
use crate::xmerge::{ConflictStyle, MergeParams};
use crate::{Error, Result};

use super::switch::BranchInfo;
use super::{Options, Session, post_checkout_hook};

struct Marks {
    /// Index positions, in index order, with the flags each entry has.
    selected: Vec<Selected>,
}

struct Selected {
    position: usize,
    path: Vec<u8>,
    stage: Stage,
    mode: Mode,
    remove: bool,
}

fn pathspec_error(session: &mut Session<'_, '_>, original: &[u8]) {
    let mut text = b"pathspec '".to_vec();
    text.extend_from_slice(original);
    text.extend_from_slice(b"' did not match any file(s) known to git");
    session.error_line(&text);
}

fn read_tree_some(
    session: &mut Session<'_, '_>,
    options: &Options,
    index: &mut Index,
    tree_oid: Oid,
    settings: &Settings,
    update: &mut BTreeSet<Vec<u8>>,
) -> Result<()> {
    let overlay = options.overlay();
    let mut visit = |entry: &tree::Entry<'_>, _base: &[u8], path: &[u8]| -> Result<Visit> {
        if entry.mode.is_directory() {
            if index.is_sparse() {
                let mut dirpath = path.to_vec();
                dirpath.push(b'/');
                if let Some(old) = index.find(&dirpath, Stage::Merged)?.cloned()
                    && old.mode.is_directory()
                {
                    if old.oid == entry.oid {
                        return Ok(Visit::Skip);
                    }
                    if !overlay {
                        let mut replacement = old.clone();
                        replacement.oid = entry.oid;
                        replacement.skip_worktree = true;
                        index.add(replacement, AddOptions { add: true, replace: true }, settings)?;
                        update.insert(dirpath);
                        return Ok(Visit::Skip);
                    }
                }
            }
            return Ok(Visit::Recurse);
        }
        let same = index
            .find(path, Stage::Merged)?
            .is_some_and(|old| old.mode == entry.mode && !old.intent_to_add && old.oid == entry.oid);
        if !same {
            let new_entry = Entry::new(path.to_vec(), Stage::Merged, entry.mode, entry.oid);
            index.add(new_entry, AddOptions { add: true, replace: true }, settings)?;
        }
        update.insert(path.to_vec());
        Ok(Visit::Skip)
    };
    tree::read_tree(session.odb, &tree_oid, &options.pathspec, i64::MAX, &mut visit)
}

fn unmerge_matching(session: &mut Session<'_, '_>, options: &Options, index: &mut Index) -> Result<()> {
    let paths: Vec<Vec<u8>> = match index.resolved_conflicts() {
        Some(records) => records
            .map(|(path, _)| path.to_vec())
            .filter(|path| options.pathspec.match_pathspec(path, 0, None, false).is_matched())
            .collect(),
        None => return Ok(()),
    };
    let settings = Settings::from_config(&session.repository.config)?;
    for path in paths {
        index.unmerge(&path, &settings, session.odb.notices())?;
    }
    Ok(())
}

fn collect_marks(
    _session: &mut Session<'_, '_>,
    options: &Options,
    index: &Index,
    update: &BTreeSet<Vec<u8>>,
) -> (Marks, Vec<crate::pathspec::Match>) {
    let mut seen = vec![crate::pathspec::Match::NONE; options.pathspec.items.len()];
    let mut marks = Marks { selected: Vec::new() };
    let overlay = options.overlay();
    let has_source = options.source_tree.is_some();
    for (position, entry) in index.entries().iter().enumerate() {
        if !options.ignore_skipworktree && entry.skip_worktree {
            continue;
        }
        let updated = update.contains(&entry.path);
        let mut matched = false;
        let mut remove = false;
        if overlay {
            if has_source && !updated {
                continue;
            }
            matched = options
                .pathspec
                .match_pathspec(&entry.path, 0, Some(&mut seen), entry.mode.is_directory())
                .is_matched();
        } else {
            matched = options
                .pathspec
                .match_pathspec(&entry.path, 0, Some(&mut seen), entry.mode.is_directory())
                .is_matched();
            if matched && has_source && !updated {
                remove = true;
            }
        }
        if matched {
            marks.selected.push(Selected {
                position,
                path: entry.path.clone(),
                stage: entry.stage,
                mode: entry.mode,
                remove,
            });
        }
    }
    (marks, seen)
}

/// Upstream `checkout_paths`.
pub fn checkout_paths(session: &mut Session<'_, '_>, options: &mut Options, info: &BranchInfo) -> Result<u8> {
    if options.track.is_some() {
        return Err(Error::fatal("'--track' cannot be used with updating paths"));
    }
    if options.new_branch_log {
        return Err(Error::fatal("'-l' cannot be used with updating paths"));
    }
    if options.ignore_unmerged && options.patch_mode {
        return Err(Error::Fatal(super::cat(&[
            b"'",
            options.ignore_unmerged_opt.as_bytes(),
            b"' cannot be used with updating paths",
        ])));
    }
    if options.force_detach {
        return Err(Error::fatal("'--detach' cannot be used with updating paths"));
    }
    if options.merge_enabled() && options.patch_mode {
        return Err(Error::fatal("options '--merge' and '--patch' cannot be used together"));
    }
    if options.ignore_unmerged && options.merge_enabled() {
        return Err(Error::Fatal(super::cat(&[
            b"options '",
            options.ignore_unmerged_opt.as_bytes(),
            b"' and '-m' cannot be used together",
        ])));
    }
    if let Some(name) = options.new_branch.clone() {
        return Err(Error::Fatal(message([
            &"Cannot update paths and switch to branch '" as _,
            &name as _,
            &"' at the same time." as _,
        ])));
    }
    if options.checkout_worktree == 0 && options.checkout_index == 0 {
        return Err(Error::fatal("neither '--staged' or '--worktree' is specified"));
    }
    if options.checkout_worktree == 0 && options.from_treeish.is_none() {
        return Err(Error::fatal("'--worktree' must be used when '--source' is not specified"));
    }
    if options.merge_enabled() || options.writeout_stage != 0 {
        if options.source_tree.is_some() {
            return Err(Error::fatal("'--merge', '--ours', or '--theirs' cannot be used when checking out of a tree"));
        }
    }
    if options.patch_mode {
        return super::patch::checkout_patch(session, options, info);
    }
    let policy = crate::index::WritePolicy::load(
        session.repository,
        session.environment,
        OsStr::from_bytes(&session.prefix),
        session.odb.notices(),
    )?;
    let lock = Lock::acquire(session.index_path, policy.lock_options())?;
    let mut index = Index::read_with_sparsity(
        session.repository,
        session.environment,
        session.odb,
        session.index_path,
        crate::index::FullIndex::NotRequired,
    )
    .map_err(|_| Error::failed("index file corrupt"))?;
    policy.prepare(&mut index)?;
    let settings = Settings::from_config(&session.repository.config)?;
    let mut update = BTreeSet::new();
    if let Some(tree_oid) = options.source_tree
        && let Err(error) = read_tree_some(session, options, &mut index, tree_oid, &settings, &mut update)
    {
        return Err(match error {
            Error::Failed { message: text, .. } => Error::Fatal(message([
                &text as _,
                &" (unable to read tree)" as _,
            ])),
            other => other,
        });
    }
    if options.merge_enabled() {
        unmerge_matching(session, options, &mut index)?;
    }
    let (marks, seen) = collect_marks(session, options, &index, &update);
    let unmatched = options.pathspec.unmatched(&seen);
    if !unmatched.is_empty() {
        for original in unmatched {
            let original = original.to_vec();
            pathspec_error(session, &original);
        }
        drop(lock);
        return Ok(1);
    }
    let mut errs = false;
    let mut reported = BTreeSet::new();
    let mut index_pos = 0usize;
    while index_pos < index.entries().len() {
        let entry = index.entries()[index_pos].clone();
        let mut end = index_pos + 1;
        while end < index.entries().len() && index.entries()[end].path == entry.path {
            end += 1;
        }
        let matched = marks.selected.iter().find(|selected| selected.position == index_pos);
        if let Some(selected) = matched
            && selected.stage != Stage::Merged
            && reported.insert(entry.path.clone())
        {
            if options.ignore_unmerged {
                if !options.quiet {
                    let mut text = b"path '".to_vec();
                    text.extend_from_slice(&entry.path);
                    text.extend_from_slice(b"' is unmerged");
                    session.warning_line(&text);
                }
            } else if options.writeout_stage != 0 {
                let present = index
                    .entries()
                    .iter()
                    .any(|other| other.path == entry.path && other.stage as u8 == options.writeout_stage);
                if !present && options.overlay() {
                    let mut text = b"path '".to_vec();
                    text.extend_from_slice(&entry.path);
                    text.extend_from_slice(if options.writeout_stage == 2 {
                        b"' does not have our version"
                    } else {
                        b"' does not have their version"
                    });
                    session.error_line(&text);
                    errs = true;
                }
            } else if options.merge_enabled() {
                let has_ours = index.entries().iter().any(|other| other.path == entry.path && other.stage == Stage::Ours);
                let has_theirs =
                    index.entries().iter().any(|other| other.path == entry.path && other.stage == Stage::Theirs);
                if !has_ours || !has_theirs {
                    let mut text = b"path '".to_vec();
                    text.extend_from_slice(&entry.path);
                    text.extend_from_slice(b"' does not have all necessary versions");
                    session.error_line(&text);
                    errs = true;
                }
            } else {
                let mut text = b"path '".to_vec();
                text.extend_from_slice(&entry.path);
                text.extend_from_slice(b"' is unmerged");
                session.error_line(&text);
                errs = true;
            }
        }
        let _ = end;
        index_pos += 1;
    }
    if errs {
        drop(lock);
        return Ok(1);
    }
    if options.checkout_worktree != 0 {
        let (checkouts, conflicts) = checkout_worktree(session, options, &mut index, &marks, info)?;
        if !checkouts.is_empty() || !conflicts.is_empty() {
            if options.count_checkout_paths {
                if !conflicts.is_empty() {
                    let mut text = if conflicts.len() == 1 {
                        b"Recreated 1 merge conflict\n".to_vec()
                    } else {
                        format!("Recreated {} merge conflicts\n", conflicts.len()).into_bytes()
                    };
                    if conflicts.len() == 1 {
                        text = b"Recreated 1 merge conflict\n".to_vec();
                    }
                    session.write_err(&text);
                }
                let mut text = if checkouts.len() == 1 {
                    b"Updated 1 path ".to_vec()
                } else {
                    format!("Updated {} paths ", checkouts.len()).into_bytes()
                };
                if let Some(tree) = options.source_tree {
                    text.extend_from_slice(b"from ");
                    text.extend_from_slice(&session.names().abbreviate(&tree, None)?);
                    text.push(b'\n');
                } else if conflicts.is_empty() || !checkouts.is_empty() {
                    text.extend_from_slice(b"from the index\n");
                } else {
                    text.clear();
                }
                if !text.is_empty() {
                    session.write_err(&text);
                }
            }
        } else if options.count_checkout_paths {
            let mut text = b"Updated 0 paths ".to_vec();
            if let Some(tree) = options.source_tree {
                text.extend_from_slice(b"from ");
                text.extend_from_slice(&session.names().abbreviate(&tree, None)?);
                text.push(b'\n');
            } else {
                text.extend_from_slice(b"from the index\n");
            }
            session.write_err(&text);
        }
    } else {
        remove_marks(session, &mut index, &marks)?;
    }
    let checkout_index = if options.checkout_worktree != 0 && options.checkout_index == 0 && options.source_tree.is_none() {
        true
    } else {
        options.checkout_index != 0
    };
    if checkout_index {
        let worktree = Worktree::open(session.repository, session.environment, session.odb)?;
        index.write(lock, &policy, &worktree, session.odb.notices(), || {
            Error::fatal("unable to write new index file")
        })?;
    } else {
        drop(lock);
    }
    let head = match session.refs.resolve(b"HEAD")? {
        crate::refs::Resolution::Found { oid, .. } => session.peel_commit(&oid, true)?,
        _ => None,
    };
    let hook = post_checkout_hook(session, head, head, false)?;
    Ok(if hook != 0 { 1 } else { 0 })
}

fn remove_marks(session: &mut Session<'_, '_>, index: &mut Index, marks: &Marks) -> Result<()> {
    let mut removed = Vec::new();
    for selected in &marks.selected {
        if selected.remove {
            unlink_entry(session.repository, &selected.path, selected.mode)?;
            removed.push(selected.path.clone());
        }
    }
    if !removed.is_empty() {
        for path in &removed {
            index.remove(path)?;
        }
        remove_scheduled_dirs(session.repository, &removed);
    }
    Ok(())
}

fn checkout_worktree(
    session: &mut Session<'_, '_>,
    options: &Options,
    index: &mut Index,
    marks: &Marks,
    info: &BranchInfo,
) -> Result<(Vec<Vec<u8>>, Vec<Vec<u8>>)> {
    let mut state = Checkout::new(session.repository, session.environment, session.odb)?;
    state.force = true;
    state.refresh_cache = true;
    let worktree = Worktree::open(session.repository, session.environment, session.odb)?;
    let mut checkouts = Vec::new();
    let mut conflicts = Vec::new();
    let mut removed = Vec::new();
    let mut at = 0usize;
    let entries: Vec<Entry> = index.entries().to_vec();
    while at < entries.len() {
        let entry = entries[at].clone();
        let mut end = at + 1;
        while end < entries.len() && entries[end].path == entry.path {
            end += 1;
        }
        let selected = marks.selected.iter().find(|selected| selected.position == at);
        if let Some(selected) = selected {
            if selected.remove {
                unlink_entry(session.repository, &entry.path, entry.mode)?;
                removed.push(entry.path.clone());
                at = end;
                continue;
            }
            if entry.stage == Stage::Merged {
                let changed = file_would_change(&worktree, index, &entry)?;
                if state.checkout_entry(index, &entry, None)? && changed {
                    checkouts.push(entry.path.clone());
                }
            } else if options.writeout_stage != 0 {
                let found = entries[at..end]
                    .iter()
                    .find(|other| other.stage as u8 == options.writeout_stage)
                    .cloned();
                if let Some(stage_entry) = found {
                    let changed = file_would_change(&worktree, index, &stage_entry)?;
                    if state.checkout_entry(index, &stage_entry, None)? && changed {
                        checkouts.push(stage_entry.path.clone());
                    }
                } else if !options.overlay() {
                    unlink_entry(session.repository, &entry.path, entry.mode)?;
                    removed.push(entry.path.clone());
                }
            } else if options.merge_enabled() {
                if checkout_merged(session, options, index, &mut state, &entries[at..end], info)? {
                    conflicts.push(entry.path.clone());
                }
            } else if options.ignore_unmerged {
                // warned earlier, nothing written
            }
        }
        at = end;
    }
    if !removed.is_empty() {
        for path in &removed {
            index.remove(path)?;
        }
        remove_scheduled_dirs(session.repository, &removed);
    }
    Ok((checkouts, conflicts))
}

fn file_would_change(worktree: &Worktree<'_>, index: &Index, entry: &Entry) -> Result<bool> {
    match worktree.lstat(&entry.path) {
        Ok(meta) => {
            let mut probe = entry.clone();
            probe.skip_worktree = false;
            Ok(!worktree.matches(index, &probe, &meta, Trust::Files)?)
        }
        Err(error) if is_missing(&error) => Ok(true),
        Err(_) => Ok(true),
    }
}

pub(super) fn write_worktree(session: &Session<'_, '_>, path: &[u8], content: &[u8], mode: Mode) -> Result<()> {
    let root = session.repository.work_tree.as_deref().ok_or_else(|| {
        Error::fatal("this operation must be run in a work tree")
    })?;
    let full = root.join(OsStr::from_bytes(path));
    if let Some(parent) = full.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if mode == Mode::SYMLINK {
        let _ = fs::remove_file(&full);
        std::os::unix::fs::symlink(OsStr::from_bytes(content), &full)
            .map_err(|error| Error::io("unable to create symlink", &full, &error))?;
        return Ok(());
    }
    fs::write(&full, content).map_err(|error| Error::io("unable to write file", &full, &error))?;
    let permissions = if mode == Mode::EXECUTABLE { 0o755 } else { 0o644 };
    let _ = fs::set_permissions(&full, fs::Permissions::from_mode(permissions));
    Ok(())
}

pub(super) fn read_blob_mm(session: &Session<'_, '_>, oid: &Oid) -> Result<Vec<u8>> {
    if oid.is_null() {
        return Ok(Vec::new());
    }
    match session.odb.read(oid)? {
        Some(object) if object.kind == ObjectKind::Blob => Ok(object.data),
        _ => Err(Error::Fatal(message([
            &"unable to read blob object " as _,
            &oid.to_string() as _,
        ]))),
    }
}

fn conflict_style(options: &Options, config: &crate::config::Config) -> ConflictStyle {
    if let Some(style) = options.conflict_style_name {
        return style;
    }
    if let Ok(Some(value)) = config.string("merge.conflictstyle")
        && let Some(style) = ConflictStyle::parse(value)
    {
        return style;
    }
    ConflictStyle::Merge
}

#[allow(clippy::too_many_arguments)]
fn checkout_merged(
    session: &mut Session<'_, '_>,
    options: &Options,
    index: &mut Index,
    state: &mut Checkout<'_>,
    group: &[Entry],
    info: &BranchInfo,
) -> Result<bool> {
    let path = group[0].path.clone();
    let mut stages: [Option<Entry>; 3] = [None, None, None];
    for entry in group {
        match entry.stage {
            Stage::Base => stages[0] = Some(entry.clone()),
            Stage::Ours => stages[1] = Some(entry.clone()),
            Stage::Theirs => stages[2] = Some(entry.clone()),
            Stage::Merged => {}
        }
    }
    let (ours_entry, theirs_entry) = match (&stages[1], &stages[2]) {
        (Some(ours), Some(theirs)) => (ours.clone(), theirs.clone()),
        _ => {
            let mut text = b"path '".to_vec();
            text.extend_from_slice(&path);
            text.extend_from_slice(b"' does not have necessary versions");
            session.error_line(&text);
            return Ok(false);
        }
    };
    let ancestor = match &stages[0] {
        Some(entry) => read_blob_mm(session, &entry.oid)?,
        None => Vec::new(),
    };
    let ours = read_blob_mm(session, &ours_entry.oid)?;
    let theirs = read_blob_mm(session, &theirs_entry.oid)?;
    let style = conflict_style(options, &session.repository.config);
    let params = MergeParams { style, ..MergeParams::new(b"base", b"ours", b"theirs") };
    let result = crate::xmerge::merge(&ancestor, &ours, &theirs, &params);
    if result.conflicts > 0 && ours == theirs {
        // identical sides never conflict
    }
    let writer = loose::Writer::open(session.odb, &session.repository.config, session.environment)?;
    let oid = writer.write(ObjectKind::Blob, &result.data, || {
        Error::Fatal(message([&"Unable to add merge result for '" as _, &path as _, &"'" as _]))
    })?;
    let mut transient = Entry::new(path.clone(), Stage::Merged, ours_entry.mode, oid);
    transient.stage = Stage::Ours;
    let _ = info;
    let wrote = state.checkout_entry(index, &transient, None)?;
    let _ = wrote;
    Ok(true)
}

fn unlink_entry(repository: &Repository, path: &[u8], mode: Mode) -> Result<()> {
    let Some(root) = repository.work_tree.as_deref() else { return Ok(()) };
    let full = root.join(OsStr::from_bytes(path));
    let result = match std::fs::symlink_metadata(&full) {
        Ok(meta) if meta.is_dir() && mode == Mode::GITLINK => fs::remove_dir(&full),
        Ok(_) => fs::remove_file(&full),
        Err(_) => Ok(()),
    };
    match result {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            let _ = error;
        }
    }
    Ok(())
}

fn remove_scheduled_dirs(repository: &Repository, removed: &[Vec<u8>]) {
    let Some(root) = repository.work_tree.as_deref() else { return };
    let mut dirs: Vec<Vec<u8>> = Vec::new();
    for path in removed {
        let mut at = path.len();
        while let Some(slash) = path[..at].iter().rposition(|&byte| byte == b'/') {
            if slash == 0 {
                break;
            }
            let dir = path[..slash].to_vec();
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
            at = slash;
        }
    }
    dirs.sort_by_key(|dir| std::cmp::Reverse(dir.len()));
    for dir in dirs {
        let _ = fs::remove_dir(root.join(OsStr::from_bytes(&dir)));
    }
}

