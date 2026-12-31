//! `git stash`: saving, listing and applying stashed worktree and index states.
//!
//! Ported from upstream Git `builtin/stash.c`.

pub mod apply;
pub mod create;
pub mod export;
pub mod show;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::Path;

use crate::cache_tree::{self, Answer as TreeAnswer, WriteFlags};
use crate::commit_object::Commit as CommitObject;
use crate::environment::Environment;
use crate::error::message;
use crate::ident::{self, IdentFlags, IdentSettings};
use crate::index::{AddOptions, Entry, FullIndex, Index, Settings as IndexSettings, Stage, Worktree, WritePolicy};
use crate::lockfile::Lock;
use crate::loose;
use crate::object::ObjectKind;
use crate::object_name::{Answer, Hint, ObjectNames, Options as NameOptions};
use crate::odb::{Notices, Odb};
use crate::oid::Oid;
use crate::refs::{LogPolicy, NewValue, OldValue, RefUpdate, Refs, Resolution, SymbolicPolicy, UpdateContext};
use crate::repository::Repository;
use crate::tree::{self, Mode};
use crate::{Error, Result};

/// The stash ref's full name.
pub const REF_STASH: &[u8] = b"refs/stash";

/// The trees and commits that make up one stash entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StashInfo {
    /// The revision text that names the entry, as upstream keeps it for messages and drops.
    pub revision: Vec<u8>,
    pub w_commit: Oid,
    pub b_commit: Oid,
    pub i_commit: Oid,
    pub u_commit: Option<Oid>,
    pub w_tree: Oid,
    pub b_tree: Oid,
    pub i_tree: Oid,
    pub u_tree: Option<Oid>,
    pub is_stash_ref: bool,
}

impl StashInfo {
    pub fn has_u(&self) -> bool {
        self.u_tree.is_some()
    }
}

/// A failure in the region of upstream's `error()`, mapped to exit 128 by the command.
pub fn failed(text: impl Into<Vec<u8>>) -> Error {
    Error::Failed { message: text.into(), status: 1 }
}

/// The message of an error value, as upstream prints it after its prefix.
pub fn error_text(error: &Error) -> Vec<u8> {
    match error {
        Error::Fatal(text) | Error::Failed { message: text, .. } => text.clone(),
        Error::Unsupported(what) => what.clone(),
        Error::Usage { text, .. } => text.clone(),
        Error::Status(_) => Vec::new(),
        Error::ClosedOutput => b"closed output".to_vec(),
    }
}

/// Upstream `parse_stash_revision`: the revision text for an optional argument. `None` when
/// there is no stash and no argument.
pub fn parse_stash_revision(refs: &Refs, commit: Option<&[u8]>) -> Result<Option<Vec<u8>>> {
    match commit {
        None => {
            if !ref_exists(refs, REF_STASH)? {
                return Ok(None);
            }
            Ok(Some(b"refs/stash@{0}".to_vec()))
        }
        Some(text) if !text.is_empty() && text.iter().all(u8::is_ascii_digit) => {
            let mut revision = b"refs/stash@{".to_vec();
            revision.extend_from_slice(text);
            revision.push(b'}');
            Ok(Some(revision))
        }
        Some(text) => Ok(Some(text.to_vec())),
    }
}

fn ref_exists(refs: &Refs, name: &[u8]) -> Result<bool> {
    Ok(matches!(refs.resolve(name)?, Resolution::Found { .. }))
}

/// Upstream `repo_dwim_ref` equality to `refs/stash`.
fn is_stash_ref(names: &ObjectNames<'_>, revision: &[u8]) -> Result<Option<bool>> {
    let end = revision.iter().position(|&byte| byte == b'@').unwrap_or(revision.len());
    let symbolic = &revision[..end];
    let found = names.dwim_ref(symbolic)?;
    match found.len() {
        0 => Ok(Some(false)),
        1 => Ok(Some(found[0].0 == REF_STASH)),
        _ => Ok(None),
    }
}

/// Upstream `get_stash_info`: resolve one stash-like commit and the trees derived from it.
/// Returns `None` when no argument was given and there is no stash.
pub fn get_stash_info(
    repository: &Repository,
    environment: &Environment,
    refs: &Refs,
    odb: &Odb,
    directory: &Path,
    commit: Option<&[u8]>,
) -> Result<Option<StashInfo>> {
    let Some(revision) = parse_stash_revision(refs, commit)? else {
        return Ok(None);
    };
    let names = ObjectNames::new(repository, environment, directory, refs, odb);
    let w_commit = resolve_id(odb, &names, &revision)?;
    let Some((w_commit, w_commit_object)) = odb.read_peeled(&w_commit, ObjectKind::Commit)? else {
        return Err(failed(message([&revision as _, &" is not a valid reference" as _])));
    };
    let w_commit_parsed = CommitObject::parse(&w_commit_object.data, odb.hash())?;
    let not_stash = || Error::Fatal(message([&"'" as _, &revision as _, &"' is not a stash-like commit" as _]));
    let b_commit = *w_commit_parsed.parents.first().ok_or_else(not_stash)?;
    let i_commit = *w_commit_parsed.parents.get(1).ok_or_else(not_stash)?;
    let tree_of = |oid: &Oid| -> Result<Oid> {
        odb.commit(oid)?
            .map(|commit| commit.tree)
            .ok_or_else(not_stash)
    };
    let b_tree = tree_of(&b_commit)?;
    let i_tree = tree_of(&i_commit)?;
    let u_commit = w_commit_parsed.parents.get(2).copied();
    let u_tree = match u_commit {
        Some(oid) => Some(tree_of(&oid)?),
        None => None,
    };
    let is_stash_ref = match is_stash_ref(&names, &revision)? {
        Some(value) => value,
        None => return Err(failed(message([&revision as _, &" is not a valid reference" as _]))),
    };
    Ok(Some(StashInfo {
        revision,
        w_commit,
        b_commit,
        i_commit,
        u_commit,
        w_tree: w_commit_parsed.tree,
        b_tree,
        i_tree,
        u_tree,
        is_stash_ref,
    }))
}

fn resolve_id(_odb: &Odb, names: &ObjectNames<'_>, revision: &[u8]) -> Result<Oid> {
    let answer = match names.resolve(revision, &NameOptions { hint: Hint::Any, ..NameOptions::default() }) {
        Ok(answer) => answer,
        Err(Error::Status(128)) => {
            return Err(failed(message([&revision as _, &" is not a valid reference" as _])));
        }
        Err(error) => return Err(error),
    };
    match answer {
        Answer::Found(named) => Ok(named.oid),
        _ => Err(failed(message([&revision as _, &" is not a valid reference" as _]))),
    }
}

/// Upstream `check_stash_topology`: two or three parents, an index commit with the first
/// commit as its parent, and an untracked commit with none.
pub fn check_stash_topology(odb: &Odb, stash: &Oid) -> Result<bool> {
    let Some(commit) = odb.commit(stash)? else { return Ok(false) };
    if commit.parents.len() < 2 || commit.parents.len() > 3 {
        return Ok(false);
    }
    let p1 = commit.parents[0];
    let p2 = commit.parents[1];
    let Some(index_commit) = odb.commit(&p2)? else { return Ok(false) };
    if index_commit.parents.len() != 1 || index_commit.parents[0] != p1 {
        return Ok(false);
    }
    if let Some(p3) = commit.parents.get(2) {
        let Some(third) = odb.commit(p3)? else { return Ok(false) };
        if !third.parents.is_empty() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Author and committer lines shared by the commits of one stash.
#[derive(Clone, Debug)]
pub struct Identity {
    pub author: Vec<u8>,
    pub committer: Vec<u8>,
}

/// Upstream `prepare_fallback_ident("git stash", "git@stash")` followed by the identity of
/// the invocation.
pub fn stash_identity(repository: &Repository, environment: &Environment) -> Result<Identity> {
    let mut environment = environment.clone();
    for (name, value) in [
        ("GIT_AUTHOR_NAME", "git stash"),
        ("GIT_AUTHOR_EMAIL", "git@stash"),
        ("GIT_COMMITTER_NAME", "git stash"),
        ("GIT_COMMITTER_EMAIL", "git@stash"),
    ] {
        if environment.get(name).is_none() {
            environment.set(name, value);
        }
    }
    let settings = IdentSettings::from_config(&repository.config)?;
    let author = ident::author_info(&environment, &settings, IdentFlags::STRICT)
        .map_err(ident::report_failure)?;
    let committer = ident::committer_info(&environment, &settings, IdentFlags::STRICT)
        .map_err(ident::report_failure)?;
    Ok(Identity { author, committer })
}

/// Writes one commit object with the raw headers and message stored as given.
pub fn write_commit(
    writer: &loose::Writer<'_>,
    tree: Oid,
    parents: &[Oid],
    message: &[u8],
    identity: &Identity,
) -> Result<Oid> {
    if message.contains(&0) {
        return Err(Error::Failed {
            message: b"a NUL byte in commit log message not allowed.".to_vec(),
            status: 1,
        });
    }
    let commit = CommitObject {
        tree,
        parents: parents.to_vec(),
        author: identity.author.clone(),
        committer: identity.committer.clone(),
        encoding: None,
        extra_headers: Vec::new(),
        message: message.to_vec(),
    };
    let data = commit.to_bytes();
    writer.write(ObjectKind::Commit, &data, || Error::failed("failed to write commit object"))
}

/// Flattens a tree into worktree-relative paths.
pub fn flatten_tree(odb: &Odb, tree_oid: &Oid) -> Result<BTreeMap<Vec<u8>, (Mode, Oid)>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![(Vec::new(), *tree_oid)];
    while let Some((prefix, oid)) = stack.pop() {
        let Some((root, object)) = odb.read_peeled(&oid, ObjectKind::Tree)? else {
            return Err(Error::fatal(format!("unable to read tree ({oid})")));
        };
        let mut children = Vec::new();
        for entry in tree::entries(&object.data, root.kind()) {
            let entry = entry?;
            let mut path = prefix.clone();
            path.extend_from_slice(entry.name);
            if entry.mode.is_directory() {
                let mut child = path;
                child.push(b'/');
                children.push((child, entry.oid));
            } else {
                out.insert(path, (entry.mode, entry.oid));
            }
        }
        for child in children.into_iter().rev() {
            stack.push(child);
        }
    }
    Ok(out)
}

/// Writes a tree holding exactly these entries.
pub fn write_tree_from_entries(
    repository: &Repository,
    odb: &Odb,
    writer: &loose::Writer<'_>,
    entries: &BTreeMap<Vec<u8>, (Mode, Oid)>,
) -> Result<Oid> {
    let settings = IndexSettings::from_config(&repository.config)?;
    let mut index = Index::empty(odb.hash());
    for (path, (mode, oid)) in entries {
        let entry = Entry::new(path.clone(), Stage::Merged, *mode, *oid);
        index.add(entry, AddOptions { add: true, replace: true }, &settings)?;
    }
    match cache_tree::write_tree(&mut index, odb, writer, WriteFlags::default(), None)? {
        TreeAnswer::Tree(oid) => Ok(oid),
        TreeAnswer::UnmergedIndex => Err(Error::failed("unmerged index")),
        TreeAnswer::PrefixNotFound => Err(Error::fatal("prefix not found")),
    }
}

/// The tree of an index, through its cache tree.
pub fn write_index_tree(index: &mut Index, odb: &Odb, writer: &loose::Writer<'_>) -> Result<Oid> {
    match cache_tree::write_tree(index, odb, writer, WriteFlags::default(), None)? {
        TreeAnswer::Tree(oid) => Ok(oid),
        TreeAnswer::UnmergedIndex => Err(Error::failed("cannot write tree of unmerged index")),
        TreeAnswer::PrefixNotFound => Err(Error::fatal("prefix not found")),
    }
}

/// Acquires the index lock and loads its settings, reporting a lock failure the way upstream
/// `write_locked_index` callers see it.
pub fn lock_index<'a>(
    repository: &'a Repository,
    environment: &Environment,
    prefix: &OsStr,
    index_path: &Path,
    notices: &Notices,
) -> Result<(Lock, WritePolicy<'a>)> {
    let policy = WritePolicy::load(repository, environment, prefix, notices)?;
    match Lock::acquire(index_path, policy.lock_options()) {
        Ok(lock) => Ok((lock, policy)),
        Err(error) => {
            notices.error(error_text(&error));
            Err(failed("could not write index"))
        }
    }
}

/// Writes an index that was changed in memory.
pub fn write_locked_index(
    index: &mut Index,
    lock: Lock,
    policy: &WritePolicy<'_>,
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    notices: &Notices,
) -> Result<()> {
    let worktree = Worktree::open(repository, environment, odb)?;
    index.write(lock, policy, &worktree, notices, || failed("could not write index"))
}

/// Upstream `repo_refresh_and_write_index(REFRESH_QUIET)`: refreshes the index and writes it
/// back when it changed.
pub fn refresh_and_write_index(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index_path: &Path,
    prefix: &OsStr,
    notices: &Notices,
) -> Result<Index> {
    let (lock, policy) = lock_index(repository, environment, prefix, index_path, notices)?;
    let mut index = Index::read_with_sparsity(
        repository,
        environment,
        odb,
        index_path,
        FullIndex::NotRequired,
    )?;
    policy.prepare(&mut index)?;
    let worktree = Worktree::open(repository, environment, odb)?;
    let _ = index.refresh(&worktree, crate::index::RefreshOptions::default())?;
    if index.is_changed() {
        index.write(lock, &policy, &worktree, notices, || failed("could not write index"))?;
    } else {
        drop(lock);
    }
    Ok(index)
}

/// The update context for ref transactions.
pub fn update_context<'a>(
    repository: &'a Repository,
    environment: &'a Environment,
    odb: &'a Odb,
) -> UpdateContext<'a> {
    UpdateContext { repository, environment, odb }
}

/// Upstream `do_clear_stash`.
pub fn clear_stash(refs: &Refs, context: &UpdateContext<'_>) -> Result<()> {
    let current = match refs.resolve(REF_STASH)? {
        Resolution::Found { oid, .. } => oid,
        _ => return Ok(()),
    };
    let update = RefUpdate {
        name: REF_STASH.to_vec(),
        new: Some(NewValue::Deleted),
        old: Some(OldValue::Oid(current)),
        symbolic: SymbolicPolicy::Follow,
        log: LogPolicy::Configured,
        message: Vec::new(),
    };
    refs.update(vec![update], context)
}

/// Whether the stash ref has a reflog, which upstream tests before recording a new entry.
pub fn stash_reflog_exists(refs: &Refs) -> Result<bool> {
    Ok(refs.reflog(REF_STASH)?.is_some())
}

/// Upstream `do_store_stash`: sets the stash ref with an always-written reflog entry.
#[allow(clippy::too_many_arguments)]
pub fn store_stash(
    refs: &Refs,
    context: &UpdateContext<'_>,
    w_commit: Oid,
    stash_msg: &[u8],
    quiet: bool,
) -> Result<()> {
    let update = RefUpdate {
        name: REF_STASH.to_vec(),
        new: Some(NewValue::Oid(w_commit)),
        old: None,
        symbolic: SymbolicPolicy::Follow,
        log: LogPolicy::Always,
        message: stash_msg.to_vec(),
    };
    match refs.update(vec![update], context) {
        Ok(()) => Ok(()),
        Err(_error) => {
            if !quiet {
                let mut text = b"Cannot update ".to_vec();
                text.extend_from_slice(REF_STASH);
                text.extend_from_slice(b" with ");
                text.extend_from_slice(w_commit.to_string().as_bytes());
                context.odb.notices().error(text);
            }
            Err(failed([b"Cannot update ".as_slice(), REF_STASH, b" with ", &w_commit.to_string().as_bytes()].concat()))
        }
    }
}

/// Upstream `reflog_is_empty`.
pub fn stash_reflog_is_empty(refs: &Refs) -> Result<bool> {
    match refs.reflog(REF_STASH)? {
        Some(log) => Ok(log.entries.is_empty()),
        None => Ok(true),
    }
}

fn reflog_selector_position(revision: &[u8]) -> Option<usize> {
    let start = revision.iter().rposition(|&byte| byte == b'@')?;
    let rest = revision.get(start + 1..)?.strip_prefix(b"{")?.strip_suffix(b"}")?;
    if rest.is_empty() || !rest.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(rest).ok()?.parse().ok()
}

/// Upstream `do_drop_stash`'s reflog deletion. Returns an error when the entry cannot be dropped.
pub fn drop_stash_entry(
    refs: &Refs,
    context: &UpdateContext<'_>,
    info: &StashInfo,
) -> Result<()> {
    let log = refs.reflog(REF_STASH)?.unwrap_or_default();
    let target = match reflog_selector_position(&info.revision) {
        Some(position) => log.entries.len().checked_sub(position + 1),
        None => log.entries.iter().rposition(|entry| entry.new == info.w_commit),
    };
    let Some(target) = target.filter(|index| *index < log.entries.len()) else {
        return Err(failed([info.revision.as_slice(), b": Could not drop stash entry"].concat()));
    };
    let mut at = 0usize;
    let mut drops = |_entry: &crate::reflog::ReflogEntry| {
        let drop_it = at == target;
        at += 1;
        drop_it
    };
    let expiry = crate::refs::ReflogExpiry {
        drops: &mut drops,
        rewrite: true,
        update_ref: true,
        dry_run: false,
    };
    if let Err(error) = refs.expire_reflog(REF_STASH, expiry, context) {
        let _ = error;
        return Err(failed([info.revision.as_slice(), b": Could not drop stash entry"].concat()));
    }
    if stash_reflog_is_empty(refs)? {
        let _ = clear_stash(refs, context);
    }
    Ok(())
}
