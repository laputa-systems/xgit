//! Notes merging, ported from upstream `notes-merge.c`.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use crate::commit_object::Commit;
use crate::diff::{self, FilePair, DIFF_FORMAT_NO_OUTPUT, STATUS_ADDED, STATUS_DELETED, STATUS_MODIFIED};
use crate::object::ObjectKind;
use crate::odb::ReadError;
use crate::oid::Oid;
use crate::revwalk::Walk;
use crate::xmerge::{self, MergeParams};
use crate::{Error, Result};

use super::tree::CombineNotes;
use super::{Notes, NotesTree, create_notes_commit, error_text, update_ref};

pub const NOTES_MERGE_WORKTREE: &str = "NOTES_MERGE_WORKTREE";
pub const NOTES_MERGE_PARTIAL: &[u8] = b"NOTES_MERGE_PARTIAL";
pub const NOTES_MERGE_REF: &[u8] = b"NOTES_MERGE_REF";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotesMergeStrategy {
    Manual,
    Ours,
    Theirs,
    Union,
    CatSortUniq,
}

impl NotesMergeStrategy {
    pub fn parse(value: &[u8]) -> Option<Self> {
        match value {
            b"manual" => Some(Self::Manual),
            b"ours" => Some(Self::Ours),
            b"theirs" => Some(Self::Theirs),
            b"union" => Some(Self::Union),
            b"cat_sort_uniq" => Some(Self::CatSortUniq),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub struct MergeOptions {
    pub local_ref: Vec<u8>,
    pub remote_ref: Vec<u8>,
    pub commit_msg: Vec<u8>,
    pub verbosity: i32,
    pub strategy: NotesMergeStrategy,
    pub has_worktree: bool,
}

#[derive(Debug)]
pub struct MergeOutcome {
    pub result_oid: Oid,
    pub conflicted: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LocalState {
    Uninitialized,
    Oid(Oid),
}

struct Pair {
    base: Oid,
    local: LocalState,
    remote: Oid,
}

fn object_text(error: &ReadError) -> Error {
    match error {
        ReadError::Failed(error) => error.clone(),
        ReadError::Corrupt(summary) => Error::Fatal(summary.clone()),
    }
}

fn read_commit(notes: &Notes<'_>, oid: &Oid) -> Result<Option<Commit>> {
    let object = notes.odb.read(oid).map_err(|error| object_text(&error))?;
    let Some(object) = object else { return Ok(None) };
    if object.kind != ObjectKind::Commit {
        return Ok(None);
    }
    let commit = Commit::parse(&object.data, oid.kind())?;
    Ok(Some(commit))
}

fn path_to_oid(path: &[u8], hash: crate::oid::HashKind) -> Option<Oid> {
    let mut hex = Vec::with_capacity(hash.hex_len());
    for &byte in path {
        if byte != b'/' {
            hex.push(byte);
        }
    }
    if hex.len() != hash.hex_len() {
        return None;
    }
    Oid::from_hex(hash, &hex)
}

fn verify_and_map(pair: &FilePair, hash: crate::oid::HashKind) -> Option<Oid> {
    match pair.status {
        STATUS_MODIFIED => {
            if pair.one.oid.is_null() || pair.two.oid.is_null() {
                return None;
            }
        }
        STATUS_ADDED => {
            if !pair.one.oid.is_null() {
                return None;
            }
        }
        STATUS_DELETED => {
            if !pair.two.oid.is_null() {
                return None;
            }
        }
        _ => return None,
    }
    if pair.one.path != pair.two.path {
        return None;
    }
    path_to_oid(&pair.one.path, hash)
}

fn diff_note_trees(notes: &Notes<'_>, old_tree: &Oid, new_tree: &Oid) -> Result<Vec<(u8, Oid, Oid, Oid)>> {
    let mut pairs = Vec::new();
    let mut options = diff::Options {
        recursive: true,
        output_format: DIFF_FORMAT_NO_OUTPUT,
        ..diff::Options::default()
    };
    diff::diff_trees(
        notes.odb,
        &mut pairs,
        Some(*old_tree),
        Some(*new_tree),
        b"",
        &mut options,
        diff::DEFAULT_MAX_TREE_DEPTH,
    )?;
    let hash = notes.odb.hash();
    let mut out = Vec::new();
    for pair in &pairs {
        let Some(obj) = verify_and_map(pair, hash) else { continue };
        out.push((pair.status, obj, pair.one.oid, pair.two.oid));
    }
    Ok(out)
}

fn diff_tree_remote(notes: &Notes<'_>, base: &Oid, remote: &Oid) -> Result<BTreeMap<Oid, Pair>> {
    let mut changes: BTreeMap<Oid, Pair> = BTreeMap::new();
    let null = Oid::null(notes.odb.hash());
    for (status, obj, one, two) in diff_note_trees(notes, base, remote)? {
        match status {
            STATUS_ADDED => {
                let entry = changes.entry(obj).or_insert(Pair {
                    base: null,
                    local: LocalState::Uninitialized,
                    remote: null,
                });
                entry.remote = two;
            }
            STATUS_DELETED => {
                let entry = changes.entry(obj).or_insert(Pair {
                    base: null,
                    local: LocalState::Uninitialized,
                    remote: null,
                });
                entry.base = one;
            }
            STATUS_MODIFIED => {
                changes.insert(
                    obj,
                    Pair { base: one, local: LocalState::Uninitialized, remote: two },
                );
            }
            _ => {}
        }
    }
    Ok(changes)
}

fn read_mmblob(notes: &Notes<'_>, oid: &Oid) -> Result<Vec<u8>> {
    if oid.is_null() {
        return Ok(Vec::new());
    }
    match notes.read_blob(oid)? {
        Some(data) => Ok(data),
        None => Err(Error::fatal(format!("unable to read {oid}"))),
    }
}

fn worktree_path(notes: &Notes<'_>) -> PathBuf {
    notes.repository.git_dir.join(NOTES_MERGE_WORKTREE)
}

fn display_git_path(git_dir: &Path, name: &str) -> PathBuf {
    if git_dir == Path::new(".") {
        PathBuf::from(name)
    } else {
        git_dir.join(name)
    }
}

pub fn merge_worktree_display(notes: &Notes<'_>) -> PathBuf {
    display_git_path(&notes.repository.setup.git_dir, NOTES_MERGE_WORKTREE)
}

fn is_empty_dir(path: &std::path::Path) -> bool {
    match fs::read_dir(path) {
        Ok(mut entries) => entries.next().is_none(),
        Err(_) => false,
    }
}

fn check_merge_worktree(notes: &Notes<'_>, options: &mut MergeOptions) -> Result<PathBuf> {
    let path = worktree_path(notes);
    if !options.has_worktree {
        if path.exists() && !is_empty_dir(&path) {
            let marker = display_git_path(&notes.repository.setup.git_dir, "NOTES_MERGE_*");
            let mut text = b"You have not concluded your previous notes merge (".to_vec();
            text.extend_from_slice(marker.as_os_str().as_bytes());
            text.extend_from_slice(
                b" exists).\nPlease, use 'git notes merge --commit' or 'git notes merge --abort' to commit/abort the previous merge before you start a new notes merge.",
            );
            return Err(Error::fatal(text));
        }
        fs::create_dir_all(&path).map_err(|error| Error::io("unable to create directory", &path, &error))?;
        options.has_worktree = true;
    } else if !path.exists() {
        let display = display_git_path(&notes.repository.setup.git_dir, NOTES_MERGE_WORKTREE);
        let mut text = b"missing '".to_vec();
        text.extend_from_slice(display.as_os_str().as_bytes());
        text.extend_from_slice(b"'. This should not happen");
        return Err(Error::fatal(text));
    }
    Ok(path)
}

fn write_buf_to_worktree(notes: &Notes<'_>, obj: &Oid, data: &[u8]) -> Result<()> {
    let dir = worktree_path(notes);
    let path = dir.join(obj.to_string());
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| Error::io("unable to create directory for", parent, &error))?;
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o666)
        .open(&path)
        .map_err(|error| Error::io("could not open", &path, &error))?;
    file.write_all(data).map_err(|error| Error::io("notes-merge", &path, &error))?;
    Ok(())
}

fn write_note_to_worktree(notes: &Notes<'_>, obj: &Oid, note: &Oid) -> Result<()> {
    let Some(data) = notes.read_blob(note)? else {
        return Err(Error::fatal(format!("cannot read note {note} for object {obj}")));
    };
    write_buf_to_worktree(notes, obj, &data)
}

fn ll_merge_in_worktree(notes: &Notes<'_>, options: &MergeOptions, obj: &Oid, base: &Oid, local: &Oid, remote: &Oid) -> Result<()> {
    let base_data = read_mmblob(notes, base)?;
    let local_data = read_mmblob(notes, local)?;
    let remote_data = read_mmblob(notes, remote)?;
    let mut params = MergeParams::new(&base_data, &local_data, &remote_data);
    params.ancestor = b"";
    params.file1 = &options.local_ref;
    params.file2 = &options.remote_ref;
    let result = xmerge::merge(&base_data, &local_data, &remote_data, &params);
    write_buf_to_worktree(notes, obj, &result.data)
}

fn ref_label<'a>(reference: &'a [u8], fallback: &'a [u8]) -> &'a [u8] {
    if reference.is_empty() { fallback } else { reference }
}

fn merge_one_change_manual(
    notes: &Notes<'_>,
    options: &mut MergeOptions,
    obj: &Oid,
    pair: &Pair,
    tree: &mut NotesTree,
    out: &mut Vec<u8>,
) -> Result<bool> {
    let obj = *obj;
    let lref = ref_label(&options.local_ref, b"local version").to_vec();
    let rref = ref_label(&options.remote_ref, b"remote version").to_vec();
    if !options.has_worktree {
        options.commit_msg.extend_from_slice(b"\n\nConflicts:\n");
    }
    options.commit_msg.push(b'\t');
    options.commit_msg.extend_from_slice(obj.to_string().as_bytes());
    options.commit_msg.push(b'\n');
    if options.verbosity >= 2 {
        out.extend_from_slice(b"Auto-merging notes for ");
        out.extend_from_slice(obj.to_string().as_bytes());
        out.push(b'\n');
    }
    check_merge_worktree(notes, options)?;
    let local = match pair.local {
        LocalState::Oid(oid) => oid,
        LocalState::Uninitialized => Oid::null(notes.odb.hash()),
    };
    if local.is_null() {
        if options.verbosity >= 1 {
            let mut text = b"CONFLICT (delete/modify): Notes for object ".to_vec();
            text.extend_from_slice(obj.to_string().as_bytes());
            text.extend_from_slice(b" deleted in ");
            text.extend_from_slice(&lref);
            text.extend_from_slice(b" and modified in ");
            text.extend_from_slice(&rref);
            text.extend_from_slice(b". Version from ");
            text.extend_from_slice(&rref);
            text.extend_from_slice(b" left in tree.\n");
            out.extend_from_slice(&text);
        }
        write_note_to_worktree(notes, &obj, &pair.remote)?;
    } else if pair.remote.is_null() {
        if options.verbosity >= 1 {
            let mut text = b"CONFLICT (delete/modify): Notes for object ".to_vec();
            text.extend_from_slice(obj.to_string().as_bytes());
            text.extend_from_slice(b" deleted in ");
            text.extend_from_slice(&rref);
            text.extend_from_slice(b" and modified in ");
            text.extend_from_slice(&lref);
            text.extend_from_slice(b". Version from ");
            text.extend_from_slice(&lref);
            text.extend_from_slice(b" left in tree.\n");
            out.extend_from_slice(&text);
        }
        write_note_to_worktree(notes, &obj, &local)?;
    } else {
        let reason: &[u8] = if pair.base.is_null() { b"add/add" } else { b"content" };
        if options.verbosity >= 1 {
            let mut text = b"CONFLICT (".to_vec();
            text.extend_from_slice(reason);
            text.extend_from_slice(b"): Merge conflict in notes for object ");
            text.extend_from_slice(obj.to_string().as_bytes());
            text.push(b'\n');
            out.extend_from_slice(&text);
        }
        ll_merge_in_worktree(notes, options, &obj, &pair.base, &local, &pair.remote)?;
    }
    tree.remove_note(notes, &obj)?;
    Ok(true)
}

fn diff_tree_local(
    notes: &Notes<'_>,
    changes: &mut BTreeMap<Oid, Pair>,
    base: &Oid,
    local: &Oid,
) -> Result<()> {
    let null = Oid::null(notes.odb.hash());
    for (status, obj, _one, two) in diff_note_trees(notes, base, local)? {
        let Some(entry) = changes.get_mut(&obj) else { continue };
        match status {
            STATUS_DELETED => {
                if entry.local == LocalState::Uninitialized {
                    entry.local = LocalState::Oid(null);
                }
            }
            STATUS_ADDED => match entry.local {
                LocalState::Uninitialized => entry.local = LocalState::Oid(two),
                LocalState::Oid(current) if current.is_null() => entry.local = LocalState::Oid(two),
                _ => {}
            },
            STATUS_MODIFIED if entry.local == LocalState::Uninitialized => {
                entry.local = LocalState::Oid(two);
            }
            _ => {}
        }
    }
    Ok(())
}

fn merge_changes(
    notes: &Notes<'_>,
    options: &mut MergeOptions,
    changes: &BTreeMap<Oid, Pair>,
    tree: &mut NotesTree,
    out: &mut Vec<u8>,
) -> Result<usize> {
    let mut conflicts = 0usize;
    for (obj, pair) in changes {
        if pair.base == pair.remote {
            continue;
        }
        if matches!(pair.local, LocalState::Oid(local) if local == pair.remote) {
            continue;
        }
        let local_unchanged = pair.local == LocalState::Uninitialized
            || matches!(pair.local, LocalState::Oid(local) if local == pair.base);
        if local_unchanged {
            tree.add_note(notes, obj, &pair.remote, Some(CombineNotes::Overwrite))?;
            continue;
        }
        match options.strategy {
            NotesMergeStrategy::Manual => {
                if merge_one_change_manual(notes, options, obj, pair, tree, out)? {
                    conflicts += 1;
                }
            }
            NotesMergeStrategy::Ours => {
                if options.verbosity >= 2 {
                    out.extend_from_slice(b"Using local notes for ");
                    out.extend_from_slice(obj.to_string().as_bytes());
                    out.push(b'\n');
                }
            }
            NotesMergeStrategy::Theirs => {
                if options.verbosity >= 2 {
                    out.extend_from_slice(b"Using remote notes for ");
                    out.extend_from_slice(obj.to_string().as_bytes());
                    out.push(b'\n');
                }
                tree.add_note(notes, obj, &pair.remote, Some(CombineNotes::Overwrite))?;
            }
            NotesMergeStrategy::Union => {
                if options.verbosity >= 2 {
                    out.extend_from_slice(b"Concatenating local and remote notes for ");
                    out.extend_from_slice(obj.to_string().as_bytes());
                    out.push(b'\n');
                }
                tree.add_note(notes, obj, &pair.remote, Some(CombineNotes::Concatenate))
                    .map_err(|error| match error {
                        Error::Unsupported(_) => error,
                        _ => Error::fatal("failed to concatenate notes (combine_notes_concatenate)"),
                    })?;
            }
            NotesMergeStrategy::CatSortUniq => {
                if options.verbosity >= 2 {
                    out.extend_from_slice(b"Concatenating unique lines in local and remote notes for ");
                    out.extend_from_slice(obj.to_string().as_bytes());
                    out.push(b'\n');
                }
                tree.add_note(notes, obj, &pair.remote, Some(CombineNotes::CatSortUniq))
                    .map_err(|error| match error {
                        Error::Unsupported(_) => error,
                        _ => Error::fatal("failed to concatenate notes (combine_notes_cat_sort_uniq)"),
                    })?;
            }
        }
    }
    Ok(conflicts)
}

fn merge_from_diffs(
    notes: &Notes<'_>,
    options: &mut MergeOptions,
    base_tree: &Oid,
    local_tree: &Oid,
    remote_tree: &Oid,
    tree: &mut NotesTree,
    out: &mut Vec<u8>,
) -> Result<usize> {
    let mut changes = diff_tree_remote(notes, base_tree, remote_tree)?;
    diff_tree_local(notes, &mut changes, base_tree, local_tree)?;
    let conflicts = merge_changes(notes, options, &changes, tree, out)?;
    if options.verbosity >= 4 {
        out.extend_from_slice(b"Merge result: ");
        out.extend_from_slice(conflicts.to_string().as_bytes());
        out.extend_from_slice(if tree.is_dirty() {
            b" unmerged notes and a dirty notes tree\n"
        } else {
            b" unmerged notes and a clean notes tree\n"
        });
    }
    Ok(conflicts)
}

fn commit_tree(notes: &Notes<'_>, oid: &Oid) -> Result<Oid> {
    let Some(commit) = read_commit(notes, oid)? else {
        return Err(Error::fatal(format!("Could not parse commit {oid}")));
    };
    Ok(commit.tree)
}

fn empty_tree_oid(notes: &Notes<'_>) -> Result<Oid> {
    crate::object::hash_object(notes.odb.hash(), ObjectKind::Tree, &[])
}

pub fn notes_merge(
    notes: &Notes<'_>,
    tree: &mut NotesTree,
    options: &mut MergeOptions,
    out: &mut Vec<u8>,
) -> Result<MergeOutcome> {
    let hash = notes.odb.hash();
    let null = Oid::null(hash);
    let local_ref = options.local_ref.clone();
    let remote_ref = options.remote_ref.clone();
    if !crate::refname::check_refname_format(&local_ref, crate::refname::RefNameOptions { allow_onelevel: true, refspec_pattern: false }) {
        return Err(Error::fatal(format!(
            "Failed to resolve local notes ref '{}'",
            String::from_utf8_lossy(&local_ref)
        )));
    }
    let mut local_oid = null;
    let mut local_missing = false;
    match notes.refs.resolve(&local_ref)? {
        crate::refs::Resolution::Found { oid, .. } => local_oid = oid,
        crate::refs::Resolution::Missing => local_missing = true,
        _ => {
            return Err(Error::fatal(format!(
                "Failed to resolve local notes ref '{}'",
                String::from_utf8_lossy(&local_ref)
            )));
        }
    }
    let local_valid_name = crate::refname::check_refname_format(&local_ref, crate::refname::RefNameOptions::default());
    let remote_resolved = notes.resolve_oid(&remote_ref)?;
    let remote_commit = match remote_resolved {
        Some(oid) => match read_commit(notes, &oid)? {
            Some(commit) => Some((oid, commit)),
            None => {
                return Err(Error::fatal(format!(
                    "Could not parse remote commit {} ({})",
                    oid,
                    String::from_utf8_lossy(&remote_ref)
                )));
            }
        },
        None => {
            if !crate::refname::check_refname_format(&remote_ref, crate::refname::RefNameOptions::default()) {
                return Err(Error::fatal(format!(
                    "Failed to resolve remote notes ref '{}'",
                    String::from_utf8_lossy(&remote_ref)
                )));
            }
            None
        }
    };
    let local = if local_missing && local_valid_name {
        None
    } else {
        Some((local_oid, read_commit(notes, &local_oid)?.ok_or_else(|| {
            Error::fatal(format!(
                "Could not parse local commit {} ({})",
                local_oid,
                String::from_utf8_lossy(&local_ref)
            ))
        })?))
    };
    let remote = remote_commit;
    let local = match local {
        Some(local) => local,
        None => {
            return match remote {
                Some((oid, _)) => Ok(MergeOutcome { result_oid: oid, conflicted: false }),
                None => Err(Error::fatal(format!(
                    "Cannot merge empty notes ref ({}) into empty notes ref ({})",
                    String::from_utf8_lossy(&remote_ref),
                    String::from_utf8_lossy(&local_ref)
                ))),
            };
        }
    };
    let remote = match remote {
        Some(remote) => remote,
        None => return Ok(MergeOutcome { result_oid: local.0, conflicted: false }),
    };
    let (local_oid, local_commit) = local;
    let (remote_oid, remote_commit) = remote;
    let mut revwalk = Walk::new(notes.odb, notes.repository, notes.environment, &notes.directory);
    let bases = revwalk.merge_bases(local_oid, remote_oid)?;
    let (base_oid, base_tree) = if bases.is_empty() {
        if options.verbosity >= 4 {
            out.extend_from_slice(b"No merge base found; doing history-less merge\n");
        }
        (null, empty_tree_oid(notes)?)
    } else {
        let first = bases[0];
        let tree = commit_tree(notes, &first)?;
        if bases.len() > 1 {
            if options.verbosity >= 3 {
                let short = short_oid(&first);
                out.extend_from_slice(b"Multiple merge bases found. Using the first (");
                out.extend_from_slice(short.as_bytes());
                out.extend_from_slice(b")\n");
            }
        } else if options.verbosity >= 4 {
            let short = short_oid(&first);
            out.extend_from_slice(b"One merge base found (");
            out.extend_from_slice(short.as_bytes());
            out.extend_from_slice(b")\n");
        }
        (first, tree)
    };
    if options.verbosity >= 4 {
        out.extend_from_slice(b"Merging remote commit ");
        out.extend_from_slice(short_oid(&remote_oid).as_bytes());
        out.extend_from_slice(b" into local commit ");
        out.extend_from_slice(short_oid(&local_oid).as_bytes());
        out.extend_from_slice(b" with merge-base ");
        out.extend_from_slice(short_oid(&base_oid).as_bytes());
        out.push(b'\n');
    }
    if remote_oid == base_oid {
        if options.verbosity >= 2 {
            out.extend_from_slice(b"Already up to date.\n");
        }
        return Ok(MergeOutcome { result_oid: local_oid, conflicted: false });
    }
    if local_oid == base_oid {
        if options.verbosity >= 2 {
            out.extend_from_slice(b"Fast-forward\n");
        }
        return Ok(MergeOutcome { result_oid: remote_oid, conflicted: false });
    }
    let conflicts = merge_from_diffs(
        notes,
        options,
        &base_tree,
        &local_commit.tree,
        &remote_commit.tree,
        tree,
        out,
    )?;
    let result_oid = create_notes_commit(
        notes,
        tree,
        Some(vec![local_oid, remote_oid]),
        &options.commit_msg,
    )?;
    Ok(MergeOutcome { result_oid, conflicted: conflicts > 0 })
}

fn short_oid(oid: &Oid) -> String {
    let text = oid.to_string();
    text[..text.len().min(7)].to_owned()
}

fn remove_dir_contents(path: &Path) -> Result<()> {
    let entries = fs::read_dir(path).map_err(|error| Error::io("could not open", path, &error))?;
    for entry in entries {
        let entry = entry.map_err(|error| Error::io("could not read", path, &error))?;
        let child = entry.path();
        let file_type = entry.file_type().map_err(|error| Error::io("could not stat", &child, &error))?;
        if file_type.is_dir() {
            fs::remove_dir_all(&child).map_err(|error| Error::io("failed to remove", &child, &error))?;
        } else {
            fs::remove_file(&child).map_err(|error| Error::io("failed to remove", &child, &error))?;
        }
    }
    Ok(())
}

pub fn merge_abort(notes: &Notes<'_>, verbosity: i32, out: &mut Vec<u8>) -> Result<()> {
    use crate::refs::{LogPolicy, NewValue, RefUpdate, SymbolicPolicy, UpdateContext};
    let context = UpdateContext { repository: notes.repository, environment: notes.environment, odb: notes.odb };
    for (name, symbolic) in [
        (NOTES_MERGE_PARTIAL.to_vec(), SymbolicPolicy::Follow),
        (NOTES_MERGE_REF.to_vec(), SymbolicPolicy::Replace),
    ] {
        let update = RefUpdate {
            name: name.clone(),
            new: Some(NewValue::Deleted),
            old: None,
            symbolic,
            log: LogPolicy::Configured,
            message: Vec::new(),
        };
        notes.refs.update(vec![update], &context).map_err(|_| {
            Error::failed(format!(
                "failed to delete ref {}",
                String::from_utf8_lossy(&name)
            ))
        })?;
    }
    if verbosity >= 3 {
        let display = merge_worktree_display(notes);
        out.extend_from_slice(b"Removing notes merge worktree at ");
        out.extend_from_slice(display.as_os_str().as_bytes());
        out.extend_from_slice(b"/*\n");
    }
    let path = worktree_path(notes);
    remove_dir_contents(&path).map_err(|_| Error::failed(b"failed to remove 'git notes merge' worktree"))
}

fn subject_of(message: &[u8]) -> Vec<u8> {
    let end = message.iter().position(|&byte| byte == b'\n').unwrap_or(message.len());
    let mut line = message[..end].to_vec();
    while line.first().is_some_and(|byte| byte.is_ascii_whitespace()) {
        line.remove(0);
    }
    while line.last().is_some_and(|byte| byte.is_ascii_whitespace()) {
        line.pop();
    }
    line
}

pub fn merge_commit(notes: &Notes<'_>, verbosity: i32, out: &mut Vec<u8>) -> Result<()> {
    use crate::refs::{LogPolicy, NewValue, OldValue, RefUpdate, SymbolicPolicy, Target, UpdateContext};
    let partial_oid = match notes.refs.resolve(NOTES_MERGE_PARTIAL)? {
        crate::refs::Resolution::Found { oid, .. } => oid,
        _ => return Err(Error::fatal("failed to read ref NOTES_MERGE_PARTIAL")),
    };
    let object = notes.odb.read(&partial_oid).map_err(|error| object_text(&error))?;
    let Some(object) = object.filter(|object| object.kind == ObjectKind::Commit) else {
        return Err(Error::fatal("could not find commit from NOTES_MERGE_PARTIAL."));
    };
    let partial = Commit::parse(&object.data, partial_oid.kind())
        .map_err(|_| Error::fatal("could not parse commit from NOTES_MERGE_PARTIAL."))?;
    let parent_oid = partial.parents.first().copied();
    let local_ref = match notes.refs.read(NOTES_MERGE_REF)? {
        Some(Target::Symbolic(target)) => target,
        _ => return Err(Error::fatal("failed to resolve NOTES_MERGE_REF")),
    };
    let mut tree = NotesTree::init(
        notes,
        Some(NOTES_MERGE_PARTIAL),
        Some(CombineNotes::Overwrite),
        0,
    )?;
    let path = worktree_path(notes);
    let display = display_git_path(&notes.repository.setup.git_dir, NOTES_MERGE_WORKTREE);
    if verbosity >= 3 {
        out.extend_from_slice(b"Committing notes in notes merge worktree at ");
        out.extend_from_slice(display.as_os_str().as_bytes());
        out.push(b'\n');
    }
    if partial.message.is_empty() {
        return Err(Error::fatal("partial notes commit has empty message"));
    }
    let entries = fs::read_dir(&path).map_err(|error| {
        let mut text = b"could not open ".to_vec();
        text.extend_from_slice(display.as_os_str().as_bytes());
        text.extend_from_slice(b": ");
        text.extend_from_slice(crate::error::errno_text(&error).as_bytes());
        Error::Fatal(text)
    })?;
    let hash = notes.odb.hash();
    for entry in entries {
        let entry = entry.map_err(|error| Error::io("could not read", &path, &error))?;
        let name = entry.file_name();
        let name_bytes = name.as_bytes();
        let Some(obj_oid) = Oid::from_hex(hash, name_bytes) else {
            if verbosity >= 3 {
                out.extend_from_slice(b"Skipping non-SHA1 entry '");
                out.extend_from_slice(display.as_os_str().as_bytes());
                out.push(b'/');
                out.extend_from_slice(name_bytes);
                out.extend_from_slice(b"'\n");
            }
            continue;
        };
        let mut shown = display.as_os_str().as_bytes().to_vec();
        shown.push(b'/');
        shown.extend_from_slice(name_bytes);
        let file_path = entry.path();
        let data = fs::read(&file_path).map_err(|error| {
            let mut text = b"Failed to stat '".to_vec();
            text.extend_from_slice(&shown);
            text.extend_from_slice(b"': ");
            text.extend_from_slice(crate::error::errno_text(&error).as_bytes());
            Error::Fatal(text)
        })?;
        let blob_oid = notes.writer.write(ObjectKind::Blob, &data, || {
            let mut text = b"Failed to write blob object from '".to_vec();
            text.extend_from_slice(&shown);
            text.push(b'\'');
            Error::fatal(text)
        })?;
        tree.add_note(notes, &obj_oid, &blob_oid, None).map_err(|error| {
            let mut text = b"Failed to add resolved note '".to_vec();
            text.extend_from_slice(&shown);
            text.extend_from_slice(b"' to notes tree: ");
            text.extend_from_slice(&error_text(&error));
            Error::fatal(text)
        })?;
        if verbosity >= 4 {
            out.extend_from_slice(b"Added resolved note for object ");
            out.extend_from_slice(obj_oid.to_string().as_bytes());
            out.extend_from_slice(b": ");
            out.extend_from_slice(blob_oid.to_string().as_bytes());
            out.push(b'\n');
        }
    }
    let result_oid =
        create_notes_commit(notes, &mut tree, Some(partial.parents.clone()), &partial.message)?;
    if verbosity >= 4 {
        out.extend_from_slice(b"Finalized notes merge commit: ");
        out.extend_from_slice(result_oid.to_string().as_bytes());
        out.push(b'\n');
    }
    let mut reflog = b"notes: ".to_vec();
    reflog.extend_from_slice(&subject_of(&partial.message));
    let context = UpdateContext { repository: notes.repository, environment: notes.environment, odb: notes.odb };
    let update = RefUpdate {
        name: local_ref.clone(),
        new: Some(NewValue::Oid(result_oid)),
        old: parent_oid.map(OldValue::Oid),
        symbolic: SymbolicPolicy::Follow,
        log: LogPolicy::Configured,
        message: reflog,
    };
    notes.refs.update(vec![update], &context)?;
    merge_abort(notes, verbosity, out)?;
    Ok(())
}

pub fn find_merge_in_progress(notes: &Notes<'_>, target: &[u8]) -> Result<Option<Vec<u8>>> {
    use crate::refs::Target;
    let mut candidates: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    candidates.push((
        b"main-worktree/NOTES_MERGE_REF".to_vec(),
        notes.repository.common_dir.as_os_str().as_bytes().to_vec(),
    ));
    let linked = notes.repository.common_dir.join("worktrees");
    if let Ok(entries) = fs::read_dir(&linked) {
        let mut ids: Vec<Vec<u8>> = Vec::new();
        for entry in entries.flatten() {
            ids.push(entry.file_name().as_bytes().to_vec());
        }
        ids.sort();
        for id in ids {
            let mut name = b"worktrees/".to_vec();
            name.extend_from_slice(&id);
            name.extend_from_slice(b"/NOTES_MERGE_REF");
            let mut display = notes.repository.common_dir.as_os_str().as_bytes().to_vec();
            display.extend_from_slice(b"/worktrees/");
            display.extend_from_slice(&id);
            candidates.push((name, display));
        }
    }
    for (name, display) in candidates {
        if let Some(Target::Symbolic(reference)) = notes.refs.read(&name)?
            && reference == target
        {
            return Ok(Some(display));
        }
    }
    Ok(None)
}

pub fn update_notes_ref(notes: &Notes<'_>, name: &[u8], oid: &Oid, message: &[u8]) -> Result<()> {
    update_ref(notes, name, oid, message)
}

pub fn set_merge_ref(notes: &Notes<'_>, target: &[u8]) -> Result<()> {
    use crate::refs::{LogPolicy, NewValue, RefUpdate, SymbolicPolicy, UpdateContext};
    let context = UpdateContext { repository: notes.repository, environment: notes.environment, odb: notes.odb };
    let update = RefUpdate {
        name: NOTES_MERGE_REF.to_vec(),
        new: Some(NewValue::Symbolic(target.to_vec())),
        old: None,
        symbolic: SymbolicPolicy::Replace,
        log: LogPolicy::Configured,
        message: Vec::new(),
    };
    notes.refs.update(vec![update], &context)
}
