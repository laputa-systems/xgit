//! Switching branches: `git checkout <branch>`, `-b`, `-B`, `--orphan`, `--detach`.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::advice::Topic;
use crate::branch::{self, Settings as BranchSettings, Track};
use crate::convert::CheckoutMetadata;
use crate::error::message;
use crate::index::{Index, RefreshOptions, Stage, Worktree, WritePolicy};
use crate::object::ObjectKind;
use crate::object_name;
use crate::oid::Oid;
use crate::refs::{LogPolicy, NewValue, RefUpdate, Resolution, SymbolicPolicy, Target, UpdateContext};
use crate::unpack_trees::{
    Merge, Reset, UnpackOptions, unpack_trees_porcelain_with_metadata, unpack_trees_with_metadata,
};
use crate::{Error, Result};

use super::{post_checkout_hook, tracking, Options, Session};

#[derive(Clone, Debug, Default)]
pub struct BranchInfo {
    pub name: Option<Vec<u8>>,
    pub path: Option<Vec<u8>>,
    pub commit: Option<Oid>,
    pub refname: Option<Vec<u8>>,
    pub oid: Option<Oid>,
    pub checkout: Option<Vec<u8>>,
}

fn short_branch(full: &[u8]) -> &[u8] {
    full.strip_prefix(b"refs/heads/").unwrap_or(full)
}

/// Upstream `validate_branchname`. Returns whether the branch exists.
pub fn validate_branchname(session: &mut Session<'_, '_>, name: &[u8]) -> Result<bool> {
    let checked = object_name::branch_ref_with_repository(session.refs, session.repository, name)?;
    if !checked.is_valid {
        let mut text = b"fatal: '".to_vec();
        text.extend_from_slice(name);
        text.extend_from_slice(b"' is not a valid branch name\n");
        session.write_err(&text);
        session.advice(Topic::RefSyntax, b"See 'git help check-ref-format'");
        return Err(Error::Status(128));
    }
    Ok(matches!(session.refs.resolve(&checked.name)?, Resolution::Found { .. }))
}

/// Upstream `validate_new_branchname`.
pub fn validate_new_branchname(session: &mut Session<'_, '_>, name: &[u8], force: bool) -> Result<bool> {
    let exists = validate_branchname(session, name)?;
    if !exists {
        return Ok(false);
    }
    if !force {
        let checked = object_name::branch_ref_with_repository(session.refs, session.repository, name)?;
        let short = short_branch(&checked.name).to_vec();
        return Err(Error::Fatal(message([
            &"a branch named '" as _,
            &short as _,
            &"' already exists" as _,
        ])));
    }
    Ok(true)
}

fn no_wildcard(name: &[u8]) -> bool {
    !name.iter().any(|&byte| matches!(byte, b'*' | b'?' | b'['))
}

fn check_filename(session: &Session<'_, '_>, arg: &[u8]) -> Result<bool> {
    let mut prefix = session.prefix.as_slice();
    let mut arg = arg;
    if let Some(rest) = arg.strip_prefix(b":/") {
        if rest.is_empty() {
            return Ok(true);
        }
        prefix = b"";
        arg = rest;
    } else if let Some(rest) = arg.strip_prefix(b":!").or_else(|| arg.strip_prefix(b":^")) {
        if rest.is_empty() {
            return Ok(true);
        }
        arg = rest;
    }
    let Some(root) = session.repository.work_tree.as_deref() else { return Ok(false) };
    let path = if arg.first() == Some(&b'/') {
        std::path::PathBuf::from(OsStr::from_bytes(arg))
    } else {
        root.join(OsStr::from_bytes(&[prefix, arg].concat()))
    };
    match std::fs::symlink_metadata(&path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => Ok(false),
        Err(error) => Err(Error::io("failed to stat", &path, &error)),
    }
}

struct RemoteBranch {
    remote: Option<Vec<u8>>,
    oid: Option<Oid>,
}

fn parse_remote_branch(
    session: &mut Session<'_, '_>,
    arg: &[u8],
    could_be_checkout_paths: bool,
    command: &str,
) -> Result<RemoteBranch> {
    let result = tracking::unique_tracking_name(session, arg, true)?;
    if result.dst_ref.is_some() && could_be_checkout_paths {
        return Err(Error::Fatal(message([
            &"'" as _,
            &arg as _,
            &"' could be both a local file and a tracking branch.\nPlease use -- (and optionally --no-guess) to disambiguate" as _,
        ])));
    }
    if result.dst_ref.is_none() && result.matches > 1 {
        session.advice(Topic::CheckoutAmbiguousRemoteBranchName, &ambiguous_remotes_advice(arg, &result.remote_names, command));
        return Err(Error::Fatal(super::cat(&[
            b"'",
            arg,
            b"' matched multiple (",
            result.matches.to_string().as_bytes(),
            b") remote tracking branches",
        ])));
    }
    Ok(RemoteBranch { remote: result.dst_ref, oid: result.oid })
}

fn ambiguous_remotes_advice(branch: &[u8], remotes: &[Vec<u8>], command: &str) -> Vec<u8> {
    let mut text = b"Branch name '".to_vec();
    text.extend_from_slice(branch);
    text.extend_from_slice(b"' appears in multiple remotes:\n");
    for remote in remotes {
        text.extend_from_slice(b"  ");
        text.extend_from_slice(remote);
        text.push(b'\n');
    }
    text.extend_from_slice(
        b"If you meant to check out a remote tracking branch on <remote>,\nyou can do so by fully qualifying the name with the --track option:\n\n    git ",
    );
    text.extend_from_slice(command.as_bytes());
    text.extend_from_slice(b" --track <remote>/");
    text.extend_from_slice(branch);
    text.extend_from_slice(
        b"\n\nIf you'd like to always have checkouts of an ambiguous name prefer\none remote, e.g. the 'origin' remote, consider setting\ncheckout.defaultRemote=origin in your config.",
    );
    text
}

/// Upstream `setup_branch_path`.
pub fn setup_branch_path(session: &mut Session<'_, '_>, info: &mut BranchInfo) -> Result<()> {
    let name = info.name.clone().unwrap_or_default();
    let found = session.names().dwim_ref(&name)?;
    if let Some((refname, oid)) = found.first() {
        info.refname = Some(refname.clone());
        info.oid = Some(*oid);
    } else if let Ok(Some(oid)) = session.resolve_committish(&name) {
        info.oid = Some(oid);
    }
    let checked = object_name::branch_ref_with_repository(session.refs, session.repository, &name)?;
    let expanded = short_branch(&checked.name).to_vec();
    if expanded != name {
        info.name = Some(expanded);
    }
    info.path = Some(checked.name);
    Ok(())
}

/// Upstream `setup_new_branch_info_and_source_tree`.
pub fn setup_new_branch_info_and_source_tree(
    session: &mut Session<'_, '_>,
    options: &mut Options,
    info: &mut BranchInfo,
    rev: &Oid,
    arg: &[u8],
) -> Result<()> {
    info.name = Some(if arg == b"@" { b"HEAD".to_vec() } else { arg.to_vec() });
    setup_branch_path(session, info)?;
    let mut rev = *rev;
    let path_valid = info
        .path
        .as_deref()
        .is_some_and(|path| crate::refname::check_refname_format(path, crate::refname::RefNameOptions::default()));
    if path_valid
        && let Some(path) = info.path.clone()
        && let Resolution::Found { oid, .. } = session.refs.resolve(&path)?
    {
        rev = oid;
    } else {
        info.path = None;
    }
    info.commit = session.peel_commit(&rev, true)?;
    if let Some(commit) = info.commit {
        let Some(tree) = session.tree_of_commit(&commit)? else {
            return Err(Error::Fatal(message([
                &"unable to read tree (" as _,
                &commit.to_string() as _,
                &")" as _,
            ])));
        };
        options.source_tree = Some(tree);
    } else {
        let tree = match session.odb.read_peeled(&rev, ObjectKind::Tree) {
            Ok(Some((tree, _))) => tree,
            Ok(None) => {
                return Err(Error::Fatal(message([
                    &"unable to read tree (" as _,
                    &rev.to_string() as _,
                    &")" as _,
                ])));
            }
            Err(error) => return Err(error.into()),
        };
        options.source_tree = Some(tree);
    }
    Ok(())
}

/// Upstream `parse_branchname_arg`. Returns how many words of `args` it consumed.
pub fn parse_branchname_arg(
    session: &mut Session<'_, '_>,
    options: &mut Options,
    args: &[Vec<u8>],
    dwim_new_local_branch_ok: bool,
    info: &mut BranchInfo,
) -> Result<usize> {
    if args.is_empty() {
        return Ok(0);
    }
    let mut has_dash_dash = false;
    if !options.accept_pathspec {
        if args.len() > 1 {
            return Err(Error::fatal("only one reference expected"));
        }
        has_dash_dash = true;
    }
    let mut arg = args[0].clone();
    let mut dash_dash_pos = -1_i32;
    if options.accept_pathspec {
        for (index, word) in args.iter().enumerate() {
            if word == b"--" {
                dash_dash_pos = index as i32;
                break;
            }
        }
    }
    if dash_dash_pos == 0 {
        return Ok(1);
    } else if dash_dash_pos == 1 {
        has_dash_dash = true;
    } else if dash_dash_pos >= 2 {
        let mut text = b"only one reference expected, ".to_vec();
        text.extend_from_slice(dash_dash_pos.to_string().as_bytes());
        text.extend_from_slice(b" given.");
        return Err(Error::fatal(text));
    }
    options.count_checkout_paths = !options.quiet && !has_dash_dash;
    if arg == b"-" {
        arg = b"@{-1}".to_vec();
    }
    let mut rev: Option<Oid> = session.resolve_mb(&arg)?;
    let mut arg_changed = false;
    if rev.is_none() {
        let mut recover_with_dwim = dwim_new_local_branch_ok;
        let could_be_checkout_paths = !has_dash_dash && check_filename(session, &arg)?;
        if !has_dash_dash && !no_wildcard(&arg) {
            recover_with_dwim = false;
        }
        if !(args.len() == 1 && !has_dash_dash) && !(args.len() == 2 && has_dash_dash) && options.accept_pathspec {
            recover_with_dwim = false;
        }
        let mut remote = None;
        if recover_with_dwim {
            let command = if options.accept_pathspec { "checkout" } else { "switch" };
            let found = parse_remote_branch(session, &arg, could_be_checkout_paths, command)?;
            if let Some(dst) = found.remote {
                options.new_branch = Some(arg.clone());
                arg = dst;
                arg_changed = true;
                rev = found.oid;
                remote = Some(());
            } else {
                recover_with_dwim = false;
            }
        }
        let _ = remote;
        if !recover_with_dwim {
            if has_dash_dash {
                return Err(Error::Fatal(message([
                    &"invalid reference: " as _,
                    &arg as _,
                ])));
            }
            return Ok(0);
        }
    }
    let _ = arg_changed;
    let rev = rev.ok_or_else(|| Error::fatal("missing object name"))?;
    let mut consumed = 1usize;
    setup_new_branch_info_and_source_tree(session, options, info, &rev, &arg)?;
    if options.source_tree.is_none() {
        return Err(Error::Fatal(message([
            &"reference is not a tree: " as _,
            &arg as _,
        ])));
    }
    if !has_dash_dash {
        if args.len() > consumed {
            verify_non_filename(session, &arg)?;
        }
    } else if options.accept_pathspec {
        consumed += 1;
    }
    Ok(consumed)
}

fn verify_non_filename(session: &Session<'_, '_>, arg: &[u8]) -> Result<()> {
    if arg.first() == Some(&b'-') {
        return Ok(());
    }
    if check_filename(session, arg)? {
        return Err(Error::Fatal(super::cat(&[
            b"ambiguous argument '",
            arg,
            b"': both revision and filename\nUse '--' to separate paths from revisions, like this:\n'git <command> [<revision>...] -- [<file>...]'",
        ])));
    }
    Ok(())
}

struct OldHead {
    path: Option<Vec<u8>>,
    name: Option<Vec<u8>>,
    commit: Option<Oid>,
    symref: bool,
}

fn read_head(session: &Session<'_, '_>) -> Result<OldHead> {
    let null = Oid::null(session.odb.hash());
    let mut name = b"HEAD".to_vec();
    let mut symref = false;
    for _ in 0..5 {
        match session.refs.read(&name)? {
            Some(Target::Symbolic(next)) => {
                symref = true;
                name = next;
            }
            Some(Target::Oid(oid)) => {
                let commit = if oid.is_null() { None } else { session.peel_commit(&oid, true)? };
                return Ok(OldHead {
                    path: symref.then(|| name.clone()),
                    name: None,
                    commit,
                    symref,
                });
            }
            Some(Target::Broken) => return Ok(OldHead { path: None, name: None, commit: None, symref: false }),
            None => {
                if name != b"HEAD" {
                    return Ok(OldHead {
                        path: Some(name.clone()),
                        name: None,
                        commit: None,
                        symref: true,
                    });
                }
                return Ok(OldHead { path: None, name: None, commit: None, symref: false });
            }
        }
    }
    let _ = null;
    Ok(OldHead { path: None, name: None, commit: None, symref: false })
}

fn empty_tree(session: &Session<'_, '_>) -> Result<Oid> {
    crate::object::hash_object(session.odb.hash(), ObjectKind::Tree, b"")
}

/// Upstream `reset_tree`.
fn reset_tree(
    session: &mut Session<'_, '_>,
    options: &Options,
    index: &mut Index,
    tree: Oid,
    worktree: bool,
    settings: &crate::index::Settings,
    metadata: CheckoutMetadata,
) -> Result<bool> {
    let unpack_options = UnpackOptions {
        merge: true,
        update: worktree,
        preserve_ignored: !options.force && !options.overwrite_ignore,
        skip_unmerged: !worktree,
        reset: if options.force { Reset::OverwriteUntracked } else { Reset::ProtectUntracked },
        verbose_update: options.show_progress != 0,
        quiet: options.quiet,
        kind: Merge::OneWay,
        head_idx: 1,
        recurse_submodules: false,
        ..UnpackOptions::default()
    };
    let directory = session.repository.work_tree.as_deref().unwrap_or(session.workspace.directory);
    let shadow = crate::submodule::worktree::without_submodule_recurse(
        session.repository,
        session.environment,
        directory,
    )?;
    let repository = shadow.as_ref().unwrap_or(session.repository);
    match unpack_trees_with_metadata(
        repository,
        session.environment,
        session.odb,
        index,
        &[tree],
        &unpack_options,
        settings,
        metadata,
    ) {
        Ok(()) => Ok(true),
        Err(Error::Status(128)) => Ok(false),
        Err(error) => Err(error),
    }
}

pub(super) fn recurse_submodules(session: &Session<'_, '_>, options: &Options) -> Result<bool> {
    match &options.recurse_submodules {
        Some(Some(value)) => match value.as_slice() {
            b"checkout" | b"true" => Ok(true),
            b"on-demand" | b"no" | b"false" => Ok(false),
            other => match crate::config::parse_bool(other) {
                Some(value) => Ok(value),
                None => Err(Error::fatal(super::cat(&[
                    b"bad --recurse-submodules argument: ",
                    other,
                ]))),
            },
        },
        Some(None) => Ok(true),
        None => Ok(session.repository.config.flag("submodule.recurse")?.unwrap_or(false)),
    }
}

/// The shared state of a switch before its tree is merged into the worktree.
struct SwitchState<'a> {
    policy: WritePolicy<'a>,
    lock: crate::lockfile::Lock,
    index: Index,
    worktree: Worktree<'a>,
    new_tree: Oid,
    settings: crate::index::Settings,
    recurse: bool,
    old_entries: Vec<crate::index::Entry>,
}

fn prepare_switch_state<'a>(
    session: &Session<'a, '_>,
    options: &Options,
    new: &BranchInfo,
) -> Result<Box<SwitchState<'a>>> {
    let repository: &'a crate::repository::Repository = session.repository;
    let environment: &'a crate::environment::Environment = session.environment;
    let odb: &'a crate::odb::Odb = session.odb;
    let index_path = session.index_path.to_path_buf();
    let policy: WritePolicy<'a> = WritePolicy::load(
        repository,
        environment,
        OsStr::from_bytes(&session.prefix),
        odb.notices(),
    )?;
    let lock = crate::lockfile::Lock::acquire(&index_path, policy.lock_options())?;
    let mut index = Index::read_with_sparsity(
        repository,
        environment,
        odb,
        &index_path,
        crate::index::FullIndex::NotRequired,
    )?;
    policy.prepare(&mut index)?;
    index.clear_resolve_undo();
    let new_tree = if options.new_orphan_branch.is_some() && options.orphan_from_empty_tree {
        empty_tree(session)?
    } else if let Some(commit) = new.commit {
        match session.tree_of_commit(&commit)? {
            Some(tree) => tree,
            None => {
                return Err(Error::Failed {
                    message: message([
                        &"unable to read tree (" as _,
                        &commit.to_string() as _,
                        &")" as _,
                    ]),
                    status: 1,
                });
            }
        }
    } else {
        return Err(Error::Failed {
            message: b"unable to read tree ()".to_vec(),
            status: 1,
        });
    };
    let settings = crate::index::Settings::from_config(&repository.config)?;
    let worktree = Worktree::open(repository, environment, odb)?;
    let recurse = recurse_submodules(session, options)?;
    let old_entries = index.entries().to_vec();
    Ok(Box::new(SwitchState { policy, lock, index, worktree, new_tree, settings, recurse, old_entries }))
}

/// Upstream `merge_working_tree`. `None` is `MERGE_WORKING_TREE_UNPACK_FAILED`.
fn merge_working_tree(
    session: &mut Session<'_, '_>,
    options: &Options,
    old: &OldHead,
    new: &BranchInfo,
    quiet: bool,
) -> Result<Option<u8>> {
    let state = prepare_switch_state(session, options, new)?;
    if options.discard_changes {
        discard_changes_tree(session, options, new, state)
    } else {
        merge_tree(session, options, old, new, quiet, state)
    }
}

fn discard_changes_tree(
    session: &mut Session<'_, '_>,
    options: &Options,
    new: &BranchInfo,
    mut state: Box<SwitchState<'_>>,
) -> Result<Option<u8>> {
    let work_tree = session.repository.work_tree.as_deref().unwrap_or(session.workspace.directory);
    if state.recurse {
        let gitmodules = crate::submodule::Gitmodules::load(
            session.repository,
            session.odb,
            session.refs,
            &state.index,
        )?;
        let ctx = crate::submodule::worktree::Ctx {
            repository: session.repository,
            environment: session.environment,
            refs: session.refs,
            odb: session.odb,
            work_tree,
        };
        crate::submodule::worktree::remove_before_switch(
            &ctx,
            &gitmodules,
            &state.old_entries,
            state.new_tree,
        )?;
    }
    let metadata = CheckoutMetadata { ref_name: new.refname.clone(), treeish: new.commit, blob: None };
    let ok = reset_tree(session, options, &mut state.index, state.new_tree, true, &state.settings, metadata)?;
    if !ok {
        return Ok(None);
    }
    state.policy.mark_worktree_updated();
    if state.recurse {
        let gitmodules = crate::submodule::Gitmodules::load(
            session.repository,
            session.odb,
            session.refs,
            &state.index,
        )?;
        let ctx = crate::submodule::worktree::Ctx {
            repository: session.repository,
            environment: session.environment,
            refs: session.refs,
            odb: session.odb,
            work_tree,
        };
        crate::submodule::worktree::update_after_switch(
            &ctx,
            &gitmodules,
            &state.old_entries,
            state.index.entries(),
            true,
        )?;
    }
    finish_working_tree(session, options, new, state)
}

fn merge_tree(
    session: &mut Session<'_, '_>,
    options: &Options,
    old: &OldHead,
    new: &BranchInfo,
    quiet: bool,
    mut state: Box<SwitchState<'_>>,
) -> Result<Option<u8>> {
    let stale = state.index.refresh(&state.worktree, RefreshOptions { ignore_missing: true, ..RefreshOptions::default() })?;
    for item in &stale {
        if item.reason == crate::index::Reason::Unmerged {
            let mut line = item.path.clone();
            line.extend_from_slice(b": needs merge\n");
            session.write_out(&line);
        }
    }
    if state.index.entries().iter().any(|entry| entry.stage != Stage::Merged) {
        session.error_line(b"you need to resolve your current index first");
        return Ok(Some(1));
    }
    let old_tree = if let Some(commit) = old.commit {
        match session.tree_of_commit(&commit)? {
            Some(tree) => tree,
            None => {
                return Err(Error::Fatal(message([
                    &"unable to parse commit " as _,
                    &commit.to_string() as _,
                ])));
            }
        }
    } else {
        empty_tree(session)?
    };
    let initial_checkout = state.index.entries().is_empty() && state.index.version() == 0;
    let directory = session.repository.work_tree.as_deref().unwrap_or(session.workspace.directory);
    if state.recurse {
        let gitmodules = crate::submodule::Gitmodules::load(
            session.repository,
            session.odb,
            session.refs,
            &state.index,
        )?;
        let ctx = crate::submodule::worktree::Ctx {
            repository: session.repository,
            environment: session.environment,
            refs: session.refs,
            odb: session.odb,
            work_tree: directory,
        };
        crate::submodule::worktree::remove_before_switch(
            &ctx,
            &gitmodules,
            &state.old_entries,
            state.new_tree,
        )?;
    }
    let unpack_options = UnpackOptions {
        merge: true,
        update: true,
        preserve_ignored: !options.overwrite_ignore,
        initial_checkout,
        quiet,
        verbose_update: options.show_progress != 0,
        kind: Merge::TwoWay,
        head_idx: 1,
        recurse_submodules: false,
        ..UnpackOptions::default()
    };
    let metadata = CheckoutMetadata {
        ref_name: new.refname.clone(),
        treeish: new.commit.or(new.oid),
        blob: None,
    };
    let shadow = crate::submodule::worktree::without_submodule_recurse(
        session.repository,
        session.environment,
        directory,
    )?;
    let unpack_repository = shadow.as_ref().unwrap_or(session.repository);
    match unpack_trees_porcelain_with_metadata(
        unpack_repository,
        session.environment,
        session.odb,
        &mut state.index,
        &[old_tree, state.new_tree],
        &unpack_options,
        &state.settings,
        b"checkout",
        metadata,
    ) {
        Ok(()) => {}
        Err(Error::Status(128)) => return Ok(None),
        Err(error) => return Err(error),
    }
    state.policy.mark_worktree_updated();
    if state.recurse {
        let gitmodules = crate::submodule::Gitmodules::load(
            session.repository,
            session.odb,
            session.refs,
            &state.index,
        )?;
        let ctx = crate::submodule::worktree::Ctx {
            repository: session.repository,
            environment: session.environment,
            refs: session.refs,
            odb: session.odb,
            work_tree: directory,
        };
        crate::submodule::worktree::update_after_switch(
            &ctx,
            &gitmodules,
            &state.old_entries,
            state.index.entries(),
            false,
        )?;
    }
    finish_working_tree(session, options, new, state)
}

fn finish_working_tree(
    session: &mut Session<'_, '_>,
    options: &Options,
    new: &BranchInfo,
    state: Box<SwitchState<'_>>,
) -> Result<Option<u8>> {
    let SwitchState { policy, lock, mut index, .. } = *state;
    let worktree = Worktree::open(session.repository, session.environment, session.odb)?;
    index.write(lock, &policy, &worktree, session.odb.notices(), || {
        Error::fatal("unable to write new index file")
    })?;
    if !options.discard_changes && !options.quiet && new.commit.is_some() {
        show_local_changes(session, options, new)?;
    }
    Ok(Some(0))
}

fn show_local_changes(session: &mut Session<'_, '_>, _options: &Options, new: &BranchInfo) -> Result<()> {
    let Some(commit) = new.commit else { return Ok(()) };
    let Some(tree) = session.tree_of_commit(&commit)? else { return Ok(()) };
    let index = super::read_index(session)?;
    let config = &session.repository.config;
    let mut diff_options = crate::diff::Options::new();
    diff_options.read_basic_config(config)?;
    diff_options.output_format = crate::diff::DIFF_FORMAT_NAME_STATUS;
    diff_options.recursive = true;
    diff_options.rotate_to_strict = true;
    if let Some(value) = config.string("diff.ignoresubmodules")? {
        let lowered = value.to_ascii_lowercase();
        let argument: &[u8] = match lowered.as_slice() {
            b"none" => b"none",
            b"untracked" => b"untracked",
            b"dirty" => b"dirty",
            b"all" => b"all",
            other => match crate::config::parse_bool(other) {
                Some(true) => b"all",
                Some(false) | None => b"none",
            },
        };
        crate::diff::options::handle_ignore_submodules_arg(&mut diff_options, argument)?;
    }
    diff_options.finalize(session.odb.hash(), config)?;
    let mut attributes = crate::attributes::Attributes::load(
        session.environment,
        config,
        session.repository.work_tree.as_deref(),
        Some(&session.repository.common_dir),
    )?;
    let quote_path = config.flag("core.quotepath")?.unwrap_or(true);
    let sources = crate::attributes::Sources {
        repository: Some(session.repository),
        odb: Some(session.odb),
        index: Some(&index),
    };
    let env = crate::diff::DiffEnv {
        odb: session.odb,
        config,
        attributes: Some(&attributes),
        sources,
        quote_path,
        ellipsis: false,
    };
    let flags = crate::diff_lib::DiffIndexOptions::default();
    let mut out = Vec::new();
    crate::diff_lib::run_diff_index(
        session.repository,
        session.environment,
        session.odb,
        &index,
        &tree,
        b"HEAD",
        &flags,
        &mut diff_options,
        &env,
        &mut out,
    )?;
    let _ = &mut attributes;
    session.write_out(&out);
    Ok(())
}

fn describe_detached_head(session: &mut Session<'_, '_>, label: &str, commit: Oid) -> Result<()> {
    let abbrev = {
        let names = session.names();
        names.abbreviate(&commit, None)?
    };
    let subject = match session.odb.commit(&commit)? {
        Some(headers) => {
            let _ = headers;
            match session.odb.read(&commit)? {
                Some(object) => {
                    let parsed = crate::commit_object::Commit::parse(&object.data, session.odb.hash())?;
                    subject_line(&parsed.message)
                }
                None => Vec::new(),
            }
        }
        None => Vec::new(),
    };
    let ellipsis = session
        .environment
        .get("GIT_PRINT_SHA1_ELLIPSIS")
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"yes"));
    let mut line = Vec::new();
    line.extend_from_slice(label.as_bytes());
    line.push(b' ');
    line.extend_from_slice(&abbrev);
    if ellipsis {
        line.extend_from_slice(b"...");
    }
    line.push(b' ');
    line.extend_from_slice(&subject);
    line.push(b'\n');
    session.write_err(&line);
    Ok(())
}

pub(super) fn subject_line(message: &[u8]) -> Vec<u8> {
    let lines: Vec<&[u8]> = message
        .split(|&byte| byte == b'\n')
        .map(crate::ctype::trim_end)
        .collect();
    let mut parts = Vec::new();
    for line in lines.iter().skip_while(|line| line.is_empty()) {
        if line.is_empty() {
            break;
        }
        parts.push(*line);
    }
    parts.join(&b' ')
}

fn detach_advice_text(new_name: &[u8]) -> Vec<u8> {
    let mut text = b"Note: switching to '".to_vec();
    text.extend_from_slice(new_name);
    text.extend_from_slice(
        b"'.\n\nYou are in 'detached HEAD' state. You can look around, make experimental\nchanges and commit them, and you can discard any commits you make in this\nstate without impacting any branches by switching back to a branch.\n\nIf you want to create a new branch to retain commits you create, you may\ndo so (now or later) by using -c with the switch command. Example:\n\n  git switch -c <new-branch-name>\n\nOr undo this operation with:\n\n  git switch -\n\nTurn off this advice by setting config variable advice.detachedHead to false\n\n",
    );
    text
}

fn orphan_commits(session: &Session<'_, '_>, old: Oid, new: Option<Oid>) -> Result<Vec<Oid>> {
    let mut allowed = std::collections::HashSet::new();
    let reach = |start: Oid, set: &mut std::collections::HashSet<Oid>| -> Result<()> {
        let mut stack = vec![start];
        while let Some(oid) = stack.pop() {
            if !set.insert(oid) {
                continue;
            }
            let Some(commit) = session.odb.commit(&oid)? else { continue };
            stack.extend(commit.parents);
        }
        Ok(())
    };
    for reference in session.refs.list_all(b"refs/")?.into_iter().flatten() {
        if let Ok(Some(oid)) = session.names().peel_to_commit(&reference.oid) {
            reach(oid, &mut allowed)?;
        }
    }
    if let Some(new) = new {
        reach(new, &mut allowed)?;
    }
    let mut lost = Vec::new();
    let mut stack = vec![old];
    let mut seen = std::collections::HashSet::new();
    while let Some(oid) = stack.pop() {
        if !seen.insert(oid) || allowed.contains(&oid) {
            continue;
        }
        let Some(commit) = session.odb.commit(&oid)? else { continue };
        lost.push(oid);
        stack.extend(commit.parents);
    }
    Ok(lost)
}

fn orphaned_commit_warning(session: &mut Session<'_, '_>, old: Oid, new: Option<Oid>) -> Result<()> {
    let lost = orphan_commits(session, old, new)?;
    if lost.is_empty() {
        describe_detached_head(session, "Previous HEAD position was", old)?;
        return Ok(());
    }
    let mut text = Vec::new();
    let count = lost.len();
    if count == 1 {
        text.extend_from_slice(b"Warning: you are leaving 1 commit behind, not connected to\nany of your branches:\n\n");
    } else {
        text.extend_from_slice(
            format!("Warning: you are leaving {count} commits behind, not connected to\nany of your branches:\n\n").as_bytes(),
        );
    }
    let shown: Vec<Oid> = lost.iter().copied().take(4).collect();
    for oid in &shown {
        let abbrev = session.names().abbreviate(oid, None)?;
        let subject = match session.odb.read(oid)? {
            Some(object) => match crate::commit_object::Commit::parse(&object.data, session.odb.hash()) {
                Ok(parsed) => subject_line(&parsed.message),
                Err(_) => Vec::new(),
            },
            None => Vec::new(),
        };
        text.extend_from_slice(b"  ");
        text.extend_from_slice(&abbrev);
        text.push(b' ');
        text.extend_from_slice(&subject);
        text.push(b'\n');
    }
    if count > 4 {
        if count - 4 == 1 {
            let oid = lost[4];
            let abbrev = session.names().abbreviate(&oid, None)?;
            let subject = match session.odb.read(&oid)? {
                Some(object) => match crate::commit_object::Commit::parse(&object.data, session.odb.hash()) {
                    Ok(parsed) => subject_line(&parsed.message),
                    Err(_) => Vec::new(),
                },
                None => Vec::new(),
            };
            text.extend_from_slice(b"  ");
            text.extend_from_slice(&abbrev);
            text.push(b' ');
            text.extend_from_slice(&subject);
            text.push(b'\n');
        } else {
            text.extend_from_slice(format!(" ... and {} more.\n", count - 4).as_bytes());
        }
    }
    text.push(b'\n');
    let advice = crate::advice::Advice::load(session.environment, &session.repository.config)?;
    if advice.is_enabled(Topic::DetachedHead) {
        if count == 1 {
            text.extend_from_slice(b"If you want to keep it by creating a new branch, this may be a good time\nto do so with:\n\n git branch <new-branch-name> ");
        } else {
            text.extend_from_slice(b"If you want to keep them by creating a new branch, this may be a good time\nto do so with:\n\n git branch <new-branch-name> ");
        }
        text.extend_from_slice(&session.names().abbreviate(&old, None)?);
        text.extend_from_slice(b"\n\n");
    }
    session.write_err(&text);
    Ok(())
}

fn autocreates_reflog(session: &Session<'_, '_>, refname: &[u8]) -> Result<bool> {
    let usual = refname == b"HEAD"
        || refname.starts_with(b"refs/heads/")
        || refname.starts_with(b"refs/remotes/")
        || refname.starts_with(b"refs/notes/");
    let config = &session.repository.config;
    Ok(match config.get("core.logallrefupdates") {
        None => !session.repository.is_bare() && usual,
        Some(entry) => match entry.value.as_deref() {
            Some(value) if value.eq_ignore_ascii_case(b"always") => true,
            Some(_) => entry.flag()? && usual,
            None => entry.flag()? && usual,
        },
    })
}

fn delete_pseudoref(session: &mut Session<'_, '_>, name: &[u8]) -> Result<bool> {
    if session.refs.read(name)?.is_none() {
        return Ok(false);
    }
    let context = UpdateContext {
        repository: session.repository,
        environment: session.environment,
        odb: session.odb,
    };
    let update = RefUpdate {
        name: name.to_vec(),
        new: Some(NewValue::Deleted),
        old: None,
        symbolic: SymbolicPolicy::Replace,
        log: LogPolicy::Never,
        message: Vec::new(),
    };
    session.refs.update(vec![update], &context)?;
    Ok(true)
}

fn have_finished_the_last_pick(git_dir: &Path) -> bool {
    let Ok(data) = std::fs::read(git_dir.join("sequencer").join("todo")) else { return false };
    match data.iter().position(|&byte| byte == b'\n') {
        None => true,
        Some(position) => position + 1 == data.len(),
    }
}

/// Upstream `sequencer_post_commit_cleanup`.
fn sequencer_post_commit_cleanup(session: &mut Session<'_, '_>, verbose: bool) -> Result<()> {
    let mut need_cleanup = false;
    if delete_pseudoref(session, b"CHERRY_PICK_HEAD")? {
        if verbose {
            session.warning_line(b"cancelling a cherry picking in progress");
        }
        need_cleanup = true;
    }
    if delete_pseudoref(session, b"REVERT_HEAD")? {
        if verbose {
            session.warning_line(b"cancelling a revert in progress");
        }
        need_cleanup = true;
    }
    delete_pseudoref(session, b"AUTO_MERGE")?;
    if need_cleanup && have_finished_the_last_pick(&session.repository.git_dir) {
        let _ = std::fs::remove_dir_all(session.repository.git_dir.join("sequencer"));
    }
    Ok(())
}

/// Upstream `remove_branch_state`.
fn remove_branch_state(
    session: &mut Session<'_, '_>,
    options: &Options,
    merge_conflicts: bool,
) -> Result<()> {
    sequencer_post_commit_cleanup(session, !options.quiet)?;
    let git_dir = session.repository.git_dir.clone();
    let _ = std::fs::remove_file(git_dir.join("SQUASH_MSG"));
    let _ = std::fs::remove_file(git_dir.join("MERGE_HEAD"));
    if !merge_conflicts {
        let _ = std::fs::remove_file(git_dir.join("MERGE_LABELS"));
    }
    let _ = std::fs::remove_file(git_dir.join("MERGE_RR"));
    let _ = std::fs::remove_file(git_dir.join("MERGE_MSG"));
    let _ = std::fs::remove_file(git_dir.join("MERGE_MODE"));
    super::autostash::save_ref(session, "MERGE_AUTOSTASH")?;
    Ok(())
}

fn update_refs_for_switch(
    session: &mut Session<'_, '_>,
    options: &Options,
    old: &OldHead,
    new: &mut BranchInfo,
    settings: &BranchSettings,
    merge_conflicts: bool,
) -> Result<()> {
    let workspace = session.workspace;
    let context = UpdateContext {
        repository: session.repository,
        environment: session.environment,
        odb: session.odb,
    };
    let mut new_log = options.new_branch_log;
    if let Some(new_branch) = options.new_branch.clone() {
        if let Some(orphan) = options.new_orphan_branch.clone() {
            let refname = [b"refs/heads/".as_slice(), &orphan].concat();
            if new_log
                && !autocreates_reflog(session, &refname)?
                && let Err(error) = session.refs.create_reflog(&refname, &context)
            {
                let text = match error {
                    Error::Fatal(text) | Error::Failed { message: text, .. } | Error::Unsupported(text) => text,
                    other => format!("status {}", other.status()).into_bytes(),
                };
                let mut line = b"Can not do reflog for '".to_vec();
                line.extend_from_slice(&orphan);
                line.extend_from_slice(b"': ");
                line.extend_from_slice(&text);
                line.push(b'\n');
                session.write_err(&line);
                return Ok(());
            }
        } else {
            let start_name = new.name.clone().unwrap_or_default();
            let target_ref = [b"refs/heads/".as_slice(), &new_branch].concat();
            let clobber_current =
                options.new_branch_force.is_some() && old.path.as_deref() == Some(target_ref.as_slice());
            if clobber_current {
                let oid = match new.commit {
                    Some(oid) => oid,
                    None => session.resolve_mb(&start_name)?.ok_or_else(|| {
                        Error::Fatal(message([
                            &"not a valid object name: '" as _,
                            &start_name as _,
                            &"'" as _,
                        ]))
                    })?,
                };
                let mut message_text = if options.branch_exists {
                    b"branch: Reset to ".to_vec()
                } else {
                    b"branch: Created from ".to_vec()
                };
                message_text.extend_from_slice(&start_name);
                let update = RefUpdate {
                    name: target_ref,
                    new: Some(NewValue::Oid(oid)),
                    old: None,
                    symbolic: SymbolicPolicy::Replace,
                    log: if new_log { LogPolicy::Always } else { LogPolicy::Configured },
                    message: message_text,
                };
                session.refs.update(vec![update], &context)?;
            } else {
                let mut out = Vec::new();
                let mut err = Vec::new();
                let track = options.track.unwrap_or(Track::Never);
                let status = branch::create_branch(
                    workspace,
                    &new_branch,
                    &start_name,
                    options.new_branch_force.is_some(),
                    new_log,
                    options.quiet,
                    track,
                    settings.auto_rebase,
                    false,
                    &mut out,
                    &mut err,
                )?;
                let _ = status;
                if !err.is_empty() {
                    session.write_err(&err);
                }
                if !out.is_empty() {
                    session.write_out(&out);
                }
            }
        }
        let _ = &mut new_log;
        new.name = Some(new_branch);
        new.refname = None;
        setup_branch_path(session, new)?;
    }
    let old_desc: Option<Vec<u8>> = old
        .name
        .clone()
        .or_else(|| old.commit.map(|oid| oid.to_string().into_bytes()));
    let reflog_msg = if let Some(action) = session.environment.get("GIT_REFLOG_ACTION") {
        action.as_bytes().to_vec()
    } else {
        let mut msg = b"checkout: moving from ".to_vec();
        msg.extend_from_slice(old_desc.as_deref().unwrap_or(b"(invalid)"));
        msg.extend_from_slice(b" to ");
        msg.extend_from_slice(new.name.as_deref().unwrap_or(b"(invalid)"));
        msg
    };
    let new_name = new.name.clone().unwrap_or_default();
    if new_name == b"HEAD" && new.path.is_none() && !options.force_detach {
        // Nothing to do.
    } else if options.force_detach || new.path.is_none() {
        let Some(commit) = new.commit else {
            return Err(Error::fatal("Cannot switch branch to a non-commit"));
        };
        let update = RefUpdate {
            name: b"HEAD".to_vec(),
            new: Some(NewValue::Oid(commit)),
            old: None,
            symbolic: SymbolicPolicy::Replace,
            log: LogPolicy::Configured,
            message: reflog_msg.clone(),
        };
        session.refs.update(vec![update], &context)?;
        if !options.quiet {
            let advice = crate::advice::Advice::load(session.environment, &session.repository.config)?;
            if old.path.is_some() && advice.is_enabled(Topic::DetachedHead) && !options.force_detach {
                let text = detach_advice_text(&new_name);
                session.write_err(&text);
            }
            describe_detached_head(session, "HEAD is now at", commit)?;
        }
    } else if let Some(path) = new.path.clone() {
        let update = RefUpdate {
            name: b"HEAD".to_vec(),
            new: Some(NewValue::Symbolic(path.clone())),
            old: None,
            symbolic: SymbolicPolicy::Replace,
            log: LogPolicy::Configured,
            message: reflog_msg.clone(),
        };
        if session.refs.update(vec![update], &context).is_err() {
            return Err(Error::fatal("unable to update HEAD"));
        }
        if !options.quiet {
            let mut line = Vec::new();
            if old.path.as_deref() == Some(path.as_slice()) {
                if options.new_branch_force.is_some() {
                    line.extend_from_slice(b"Reset branch '");
                    line.extend_from_slice(&new_name);
                    line.extend_from_slice(b"'\n");
                } else {
                    line.extend_from_slice(b"Already on '");
                    line.extend_from_slice(&new_name);
                    line.extend_from_slice(b"'\n");
                }
            } else if options.new_branch.is_some() {
                if options.branch_exists {
                    line.extend_from_slice(b"Switched to and reset branch '");
                } else {
                    line.extend_from_slice(b"Switched to a new branch '");
                }
                line.extend_from_slice(&new_name);
                line.extend_from_slice(b"'\n");
            } else {
                line.extend_from_slice(b"Switched to branch '");
                line.extend_from_slice(&new_name);
                line.extend_from_slice(b"'\n");
            }
            session.write_err(&line);
        }
        if let (Some(old_path), Some(old_name)) = (old.path.clone(), old.name.clone()) {
            let exists = matches!(session.refs.resolve(&old_path)?, Resolution::Found { .. });
            if !exists && session.refs.reflog(&old_path)?.is_some() {
                let _ = session.refs.delete_reflog(&old_path, &context);
                let _ = old_name;
            }
        }
    }
    remove_branch_state(session, options, merge_conflicts)?;
    if !options.quiet && !options.force_detach && (new.path.is_some() || new_name == b"HEAD") {
        tracking::report_tracking(session, &new_name)?;
    }
    Ok(())
}

fn die_if_switching_to_a_branch_in_use(session: &mut Session<'_, '_>, options: &Options, full_ref: &[u8]) -> Result<()> {
    if options.ignore_other_worktrees {
        return Ok(());
    }
    let head = read_head(session)?;
    let current = head.path.clone();
    if current.as_deref().is_some_and(|current| current == full_ref) {
        return Ok(());
    }
    if let Some(path) = branch::checked_out_path_ignoring_current(session.workspace, full_ref)? {
        let mut text = b"'".to_vec();
        text.extend_from_slice(short_branch(full_ref));
        text.extend_from_slice(b"' is already used by worktree at '");
        text.extend_from_slice(&path);
        text.extend_from_slice(b"'");
        return Err(Error::Fatal(text));
    }
    Ok(())
}

/// Upstream `switch_branches`.
fn switch_branches(
    session: &mut Session<'_, '_>,
    options: &Options,
    mut new: BranchInfo,
    settings: &BranchSettings,
) -> Result<u8> {
    let head = read_head(session)?;
    let old = OldHead {
        name: head.name.clone().or_else(|| {
            head.path.as_deref().and_then(|path| path.strip_prefix(b"refs/heads/")).map(<[u8]>::to_vec)
        }),
        ..head
    };
    let mut do_merge = !options.only_merge_on_switching_branches;
    if options.new_orphan_branch.is_some() && options.orphan_from_empty_tree {
        new.commit = None;
        new.name = Some(b"(empty)".to_vec());
        do_merge = true;
    }
    if new.name.is_none() {
        new.name = Some(b"HEAD".to_vec());
        new.commit = old.commit;
        if new.commit.is_none() {
            return Err(Error::fatal("You are on a branch yet to be born"));
        }
        if options.only_merge_on_switching_branches {
            do_merge = false;
        }
    }
    let mut created_autostash = false;
    let mut autostash_result = super::autostash::ApplyResult::Clean;
    if do_merge {
        let mut outcome = merge_working_tree(session, options, &old, &new, options.merge_enabled())?;
        if outcome.is_none() && options.merge_enabled() {
            let mut autostash_msg = b"autostash while switching to '".to_vec();
            autostash_msg.extend_from_slice(new.name.as_deref().unwrap_or_default());
            autostash_msg.push(b'\'');
            super::autostash::create_ref(session, "CHECKOUT_AUTOSTASH_HEAD", &autostash_msg, true)?;
            created_autostash = true;
            outcome = merge_working_tree(session, options, &old, &new, false)?;
            let old_label = if let Some(name) = old.name.clone() {
                Some(name)
            } else if let Some(commit) = old.commit {
                Some(session.names().abbreviate(&commit, None)?)
            } else {
                None
            };
            let labels = super::autostash::Labels {
                base: old_label.as_deref(),
                ours: new.name.as_deref(),
                theirs: Some(b"local"),
            };
            autostash_result = super::autostash::apply_ref(
                session,
                options,
                "CHECKOUT_AUTOSTASH_HEAD",
                &labels,
                &autostash_msg,
            )?;
        }
        match outcome {
            None => return Ok(1),
            Some(0) => {}
            Some(code) => return Ok(code),
        }
    }
    if !options.quiet
        && old.path.is_none()
        && let Some(old_commit) = old.commit
        && new.commit != Some(old_commit)
    {
        orphaned_commit_warning(session, old_commit, new.commit)?;
    }
    if autostash_result == super::autostash::ApplyResult::Conflict && !options.quiet {
        session.write_err(b"\n");
    }
    update_refs_for_switch(
        session,
        options,
        &old,
        &mut new,
        settings,
        autostash_result == super::autostash::ApplyResult::Conflict,
    )?;
    if created_autostash && !options.quiet && new.commit.is_some() {
        session.write_out(b"The following paths have local changes:\n");
        show_local_changes(session, options, &new)?;
    }
    let hook = post_checkout_hook(session, old.commit, new.commit, true)?;
    Ok(if hook != 0 { 1 } else { 0 })
}

/// Upstream `checkout_branch`.
pub fn checkout_branch(session: &mut Session<'_, '_>, options: &mut Options, new: BranchInfo) -> Result<u8> {
    let noop_switch = new.name.is_none() && options.new_branch.is_none() && !options.force_detach;
    if !options.pathspec.items.is_empty() {
        return Err(Error::fatal("paths cannot be used with switching branches"));
    }
    if options.patch_mode {
        return Err(Error::fatal("'--patch' cannot be used with switching branches"));
    }
    if options.overlay_mode != -1 {
        return Err(Error::fatal("'--[no]-overlay' cannot be used with switching branches"));
    }
    if options.writeout_stage != 0 {
        let msg: &[u8] = if noop_switch {
            b"'--ours/--theirs' needs the paths to check out"
        } else {
            b"'--ours/--theirs' cannot be used with switching branches"
        };
        return Err(Error::fatal(msg.to_vec()));
    }
    if options.force && options.merge_enabled() {
        return Err(Error::fatal("'-f' cannot be used with '-m'"));
    }
    if options.discard_changes && options.merge_enabled() {
        return Err(Error::fatal("'--discard-changes' cannot be used with '--merge'"));
    }
    if options.force_detach && options.new_branch.is_some() {
        return Err(Error::fatal("'--detach' cannot be used with '-b/-B/--orphan'"));
    }
    let settings = BranchSettings::load(&session.repository.config)?;
    if options.new_orphan_branch.is_some() {
        if options.track.is_some() {
            return Err(Error::fatal("'--orphan' cannot be used with '-t'"));
        }
        if options.orphan_from_empty_tree && new.name.is_some() {
            return Err(Error::fatal("'--orphan' cannot take <start-point>"));
        }
    } else if options.force_detach {
        if options.track.is_some() {
            return Err(Error::fatal("'--detach' cannot be used with '-t'"));
        }
    } else if options.track.is_none() {
        options.track = Some(settings.track);
    }
    if let (Some(name), None) = (new.name.clone(), new.commit) {
        return Err(Error::Fatal(message([
            &"Cannot switch branch to a non-commit '" as _,
            &name as _,
            &"'" as _,
        ])));
    }
    if noop_switch && !options.switch_branch_doing_nothing_is_ok {
        return Err(Error::fatal("missing branch or commit argument"));
    }
    if let Some(path) = new.path.clone()
        && !options.force_detach
        && options.new_branch.is_none()
    {
        die_if_switching_to_a_branch_in_use(session, options, &path)?;
    }
    if let Some(new_branch) = options.new_branch.clone()
        && options.new_branch_force.is_some()
    {
        let full = [b"refs/heads/".as_slice(), &new_branch].concat();
        die_if_switching_to_a_branch_in_use(session, options, &full)?;
    }
    if new.commit.is_none() && options.new_branch.is_some() {
        let head = read_head(session)?;
        if head.symref && head.commit.is_none() && let Some(name) = options.new_branch.clone() {
            let branch_ref = [b"refs/heads/".as_slice(), &name].concat();
            let context = UpdateContext {
                repository: session.repository,
                environment: session.environment,
                odb: session.odb,
            };
            let update = RefUpdate {
                name: b"HEAD".to_vec(),
                new: Some(NewValue::Symbolic(branch_ref)),
                old: None,
                symbolic: SymbolicPolicy::Replace,
                log: LogPolicy::Configured,
                message: b"checkout -b".to_vec(),
            };
            session.refs.update(vec![update], &context)?;
            if !options.quiet {
                let mut line = b"Switched to a new branch '".to_vec();
                line.extend_from_slice(&name);
                line.extend_from_slice(b"'\n");
                session.write_err(&line);
            }
            return Ok(0);
        }
    }
    switch_branches(session, options, new, &settings)
}
