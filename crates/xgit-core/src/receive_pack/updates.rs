//! Accepting or refusing one ref update and running the ref transactions.
//! Ported from `update`, `execute_commands_atomic`, `execute_commands_non_atomic` and
//! `check_aliased_updates` of upstream `builtin/receive-pack.c`.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};
use std::os::unix::ffi::OsStrExt as _;

use crate::config::Config;
use crate::environment::Environment;
use crate::object::ObjectKind;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::refname::{self, RefNameOptions};
use crate::refs::{self, AddFailure, LogPolicy, NewValue, OldValue, Refs, RefUpdate, SymbolicPolicy, Target, UpdateContext};
use crate::repository::Repository;
use crate::revwalk::Walk;
use crate::{Error, Result};

use super::config::{DenyAction, Settings};
use super::namespace::Namespace;
use super::run_hooks;
use super::update_worktree;
use super::wire::{self, Diagnostics};
use super::Command;

const REFUSE_DENY_CURRENT: &[u8] = b"By default, updating the current branch in a non-bare repository\n\
is denied, because it will make the index and work tree inconsistent\n\
with what you pushed, and will require 'git reset --hard' to match\n\
the work tree to HEAD.\n\n\
You can set the 'receive.denyCurrentBranch' configuration variable\n\
to 'ignore' or 'warn' in the remote repository to allow pushing into\n\
its current branch; however, this is not recommended unless you\n\
arranged to update its work tree to match what you pushed in some\n\
other way.\n\n\
To squelch this message and still keep the default behaviour, set\n\
'receive.denyCurrentBranch' configuration variable to 'refuse'.";

const REFUSE_DELETE_CURRENT: &[u8] = b"By default, deleting the current branch is denied, because the next\n\
'git clone' won't result in any file checked out, causing confusion.\n\n\
You can set 'receive.denyDeleteCurrent' configuration variable to\n\
'warn' or 'ignore' in the remote repository to allow deleting the\n\
current branch, with or without a warning message.\n\n\
To squelch this message, you can set it to 'refuse'.";

pub struct State<'a> {
    pub repository: &'a Repository,
    pub environment: &'a Environment,
    pub directory: &'a Path,
    pub config: &'a Config,
    pub settings: &'a Settings,
    pub namespace: &'a Namespace,
    pub refs: &'a Refs,
    pub odb: &'a Odb,
    pub worktrees: &'a [Worktree],
    pub head_name: Option<&'a [u8]>,
}

pub struct Worktree {
    pub path: PathBuf,
    pub git_dir: PathBuf,
    pub head_ref: Option<Vec<u8>>,
    pub is_bare: bool,
}

pub(super) fn error_text(error: &Error) -> Vec<u8> {
    match error {
        Error::Fatal(text) | Error::Unsupported(text) => text.clone(),
        Error::Failed { message, .. } => message.clone(),
        Error::Usage { text, .. } => text.clone(),
        Error::Status(status) => format!("status {status}").into_bytes(),
        Error::ClosedOutput => b"closed output".to_vec(),
    }
}

fn head_symref(path: &Path) -> Option<Vec<u8>> {
    let text = std::fs::read(path).ok()?;
    let text = text.strip_suffix(b"\n").unwrap_or(&text);
    let target = text.strip_prefix(b"ref: ")?;
    let target = target.strip_suffix(b"\n").unwrap_or(target);
    Some(target.to_vec())
}

fn strip_dot_git(path: PathBuf) -> PathBuf {
    let bytes = path.as_os_str().as_bytes();
    match bytes.strip_suffix(b"/.git") {
        Some(base) => PathBuf::from(std::ffi::OsString::from_vec(base.to_vec())),
        None => path,
    }
}

fn real_or_given(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

pub(super) fn worktrees(repository: &Repository, config: &Config) -> Result<Vec<Worktree>> {
    let main_git_dir = real_or_given(&repository.common_dir);
    let main_path = strip_dot_git(main_git_dir.clone());
    let named_dot_git = repository.common_dir.file_name() == Some(std::ffi::OsStr::new(".git"));
    let main_bare = match config.flag("core.bare")? {
        Some(bare) => bare,
        None => !named_dot_git && repository.is_bare(),
    };
    let mut found = vec![Worktree {
        path: main_path,
        git_dir: main_git_dir,
        head_ref: head_symref(&repository.common_dir.join("HEAD")),
        is_bare: main_bare,
    }];
    let linked = repository.common_dir.join("worktrees");
    if let Ok(entries) = std::fs::read_dir(&linked) {
        for entry in entries.flatten() {
            let directory = entry.path();
            let gitdir_file = directory.join("gitdir");
            let Ok(text) = std::fs::read(&gitdir_file) else { continue };
            let mut line = text.as_slice();
            while line.last().is_some_and(|byte| matches!(byte, b'\n' | b'\r')) {
                line = &line[..line.len() - 1];
            }
            let raw = PathBuf::from(std::ffi::OsString::from_vec(line.to_vec()));
            let path = if raw.is_absolute() {
                raw
            } else {
                real_or_given(&directory.join(raw))
            };
            let path = strip_dot_git(path);
            found.push(Worktree {
                path,
                git_dir: directory.clone(),
                head_ref: head_symref(&directory.join("HEAD")),
                is_bare: false,
            });
        }
    }
    Ok(found)
}

pub(super) fn head_name(refs: &Refs) -> Result<Option<Vec<u8>>> {
    let mut current = b"HEAD".to_vec();
    for _ in 0..=5 {
        match refs.read(&current)? {
            Some(Target::Symbolic(next)) => current = next,
            Some(Target::Oid(_)) | Some(Target::Broken) => return Ok(Some(current)),
            None => return Ok(Some(current)),
        }
    }
    Ok(None)
}

pub(super) fn check_aliased_updates(
    refs: &Refs,
    odb: &Odb,
    namespace: &Namespace,
    commands: &mut [Command],
    diag: &mut Diagnostics<'_>,
) -> Result<()> {
    for index in 0..commands.len() {
        if commands[index].error_string.is_some() {
            continue;
        }
        let name = commands[index].ref_name.clone();
        let stored = namespace.store(&name);
        let Some(Target::Symbolic(mut target)) = refs.read(&stored)? else { continue };
        let mut broken = false;
        for _ in 0..=5 {
            match refs.read(&target)? {
                Some(Target::Symbolic(next)) => target = next,
                Some(Target::Oid(_)) | None => break,
                Some(Target::Broken) => {
                    broken = true;
                    break;
                }
            }
        }
        if broken {
            diag.rp_error(&wire::concat(&[b"refusing update to broken symref '", &name, b"'"]))?;
            commands[index].skip_update = true;
            commands[index].error_string = Some(b"broken symref".to_vec());
            continue;
        }
        let Some(dst) = commands.iter().position(|command| command.ref_name == target) else {
            let Some(logical) = namespace.strip(&target) else { continue };
            let Some(dst) = commands.iter().position(|command| command.ref_name == logical) else {
                continue;
            };
            finish_aliased_check(commands, index, dst, &name, logical, odb, diag)?;
            continue;
        };
        let logical = target.clone();
        finish_aliased_check(commands, index, dst, &name, &logical, odb, diag)?;
    }
    Ok(())
}

fn finish_aliased_check(
    commands: &mut [Command],
    index: usize,
    dst: usize,
    name: &[u8],
    target: &[u8],
    odb: &Odb,
    diag: &mut Diagnostics<'_>,
) -> Result<()> {
    commands[index].skip_update = true;
    let same = commands[index].old_oid == commands[dst].old_oid
        && commands[index].new_oid == commands[dst].new_oid;
    if same {
        return Ok(());
    }
    commands[dst].skip_update = true;
    let abbrev = |oid: &Oid| -> Result<Vec<u8>> {
        let digits = odb.unique_digits(oid, 7).map_err(Error::from)?;
        let text = oid.to_string();
        Ok(text.as_bytes()[..digits].to_vec())
    };
    let message = wire::concat(&[
        b"refusing inconsistent update between symref '",
        name,
        b"' (",
        &abbrev(&commands[index].old_oid)?,
        b"..",
        &abbrev(&commands[index].new_oid)?,
        b") and its target '",
        target,
        b"' (",
        &abbrev(&commands[dst].old_oid)?,
        b"..",
        &abbrev(&commands[dst].new_oid)?,
        b")",
    ]);
    diag.rp_error(&message)?;
    commands[index].error_string = Some(b"inconsistent aliased update".to_vec());
    commands[dst].error_string = Some(b"inconsistent aliased update".to_vec());
    Ok(())
}

fn add_failure(
    transaction: &mut refs::Transaction<'_>,
    update: RefUpdate,
    deleting: bool,
    diag: &mut Diagnostics<'_>,
) -> Result<Option<Vec<u8>>> {
    match transaction.add(update) {
        Ok(()) => Ok(None),
        Err(AddFailure::Rejected(rejected)) => {
            diag.rp_error(&rejected.details)?;
            Ok(Some(if deleting {
                b"failed to delete".to_vec()
            } else {
                rejected.reason.message().to_vec()
            }))
        }
        Err(AddFailure::Error(Error::Unsupported(text))) => Err(Error::Unsupported(text)),
        Err(AddFailure::Error(error)) => {
            diag.rp_error(&error_text(&error))?;
            Ok(Some(if deleting {
                b"failed to delete".to_vec()
            } else {
                b"failed to update ref".to_vec()
            }))
        }
    }
}

fn update(
    state: &State<'_>,
    commands: &mut [Command],
    index: usize,
    transaction: &mut refs::Transaction<'_>,
    shallow: &mut super::shallow::ShallowState,
    diag: &mut Diagnostics<'_>,
) -> Result<Option<Vec<u8>>> {
    let name = commands[index].ref_name.clone();
    let old_oid = commands[index].old_oid;
    let new_oid = commands[index].new_oid;
    let deleting = new_oid.is_null();
    let allowed = match name.strip_prefix(b"refs/") {
        Some(rest) => refname::check_refname_format(
            rest,
            RefNameOptions { allow_onelevel: deleting, refspec_pattern: false },
        ),
        None => false,
    };
    if !allowed {
        diag.rp_error(&wire::concat(&[
            b"refusing to update funny ref '",
            &name,
            b"' remotely",
        ]))?;
        return Ok(Some(b"funny refname".to_vec()));
    }
    let namespaced_name = state.namespace.store(&name);
    let worktree = state
        .worktrees
        .iter()
        .find(|worktree| !worktree.is_bare && worktree.head_ref.as_deref() == Some(name.as_slice()));
    let mut do_update_worktree = false;
    if worktree.is_some() {
        match state.settings.deny_current_branch {
            DenyAction::Ignore => {}
            DenyAction::Warn => diag.rp_warning(b"updating the current branch")?,
            DenyAction::Refuse | DenyAction::Unconfigured => {
                diag.rp_error(&wire::concat(&[b"refusing to update checked out branch: ", &name]))?;
                if state.settings.deny_current_branch == DenyAction::Unconfigured {
                    diag.rp_error(REFUSE_DENY_CURRENT)?;
                }
                return Ok(Some(b"branch is currently checked out".to_vec()));
            }
            DenyAction::UpdateInstead => {
                do_update_worktree = true;
            }
        }
    }
    if !deleting && !state.odb.exists(&new_oid).map_err(Error::from)? {
        diag.error(&format!("unpack should have generated {new_oid}, but I can't find it!").into_bytes())?;
        return Ok(Some(b"bad pack".to_vec()));
    }
    if !old_oid.is_null() && deleting {
        if state.settings.deny_deletes && name.starts_with(b"refs/heads/") {
            diag.rp_error(&wire::concat(&[b"denying ref deletion for ", &name]))?;
            return Ok(Some(b"deletion prohibited".to_vec()));
        }
        if worktree.is_some() || state.head_name == Some(namespaced_name.as_slice()) {
            match state.settings.deny_delete_current {
                DenyAction::Ignore => {}
                DenyAction::Warn => diag.rp_warning(b"deleting the current branch")?,
                DenyAction::Refuse | DenyAction::Unconfigured | DenyAction::UpdateInstead => {
                    if state.settings.deny_delete_current == DenyAction::Unconfigured {
                        diag.rp_error(REFUSE_DELETE_CURRENT)?;
                    }
                    diag.rp_error(&wire::concat(&[
                        b"refusing to delete the current branch: ",
                        &name,
                    ]))?;
                    return Ok(Some(b"deletion of the current branch prohibited".to_vec()));
                }
            }
        }
    }
    if state.settings.deny_non_fast_forwards && !deleting && !old_oid.is_null() && name.starts_with(b"refs/heads/") {
        let old_info = state.odb.info(&old_oid).map_err(Error::from)?;
        let new_info = state.odb.info(&new_oid).map_err(Error::from)?;
        let is_commit = |info: Option<crate::odb::Info>| info.is_some_and(|info| info.kind == ObjectKind::Commit);
        if !is_commit(old_info) || !is_commit(new_info) {
            diag.error(&wire::concat(&[b"bad sha1 objects for ", &name]))?;
            return Ok(Some(b"bad ref".to_vec()));
        }
        let mut walk = Walk::new(state.odb, state.repository, state.environment, state.directory);
        if !walk.is_ancestor(old_oid, new_oid)? {
            diag.rp_error(&wire::concat(&[
                b"denying non-fast-forward ",
                &name,
                b" (you should pull first)",
            ]))?;
            return Ok(Some(b"non-fast-forward".to_vec()));
        }
    }
    let arguments = vec![
        OsString::from_vec(name.clone()),
        OsString::from_vec(old_oid.to_string().into_bytes()),
        OsString::from_vec(new_oid.to_string().into_bytes()),
    ];
    let hook = run_hooks::run_hook(
        state.repository,
        state.config,
        state.directory,
        "update",
        &arguments,
        None,
        state.environment,
        diag,
    )?;
    if hook.status != 0 {
        diag.rp_error(&wire::concat(&[b"hook declined to update ", &name]))?;
        return Ok(Some(b"hook declined".to_vec()));
    }
    if do_update_worktree
        && let Some(worktree) = worktree
        && let Some(reason) = update_worktree::update_worktree(
            state.repository,
            state.environment,
            state.directory,
            state.config,
            worktree,
            &new_oid,
            diag,
        )?
    {
        return Ok(Some(reason));
    }
    if deleting {
        let old_parses = state.odb.info(&old_oid).map_err(Error::from)?.is_some();
        let old_for_transaction = if old_parses {
            Some(old_oid)
        } else {
            if state.refs.read(&namespaced_name)?.is_some() {
                diag.rp_warning(b"allowing deletion of corrupt ref")?;
            } else {
                diag.rp_warning(b"deleting a non-existent ref")?;
                commands[index].did_not_exist = true;
            }
            None
        };
        let change = RefUpdate {
            name: namespaced_name,
            new: Some(NewValue::Deleted),
            old: old_for_transaction.map(OldValue::Oid),
            symbolic: SymbolicPolicy::Follow,
            log: LogPolicy::Configured,
            message: b"push".to_vec(),
        };
        add_failure(transaction, change, true, diag)
    } else {
        if shallow.pending(&commands[index])
            && !shallow.update_shallow_ref(
                &commands[index],
                state.repository,
                state.config,
                state.refs,
                state.odb,
                diag,
            )?
        {
            return Ok(Some(b"shallow error".to_vec()));
        }
        let change = RefUpdate {
            name: namespaced_name,
            new: Some(NewValue::Oid(new_oid)),
            old: Some(OldValue::Oid(old_oid)),
            symbolic: SymbolicPolicy::Follow,
            log: LogPolicy::Configured,
            message: b"push".to_vec(),
        };
        add_failure(transaction, change, false, diag)
    }
}

fn should_process(command: &Command) -> bool {
    command.error_string.is_none()
        && !command.skip_update
        && command.proc_receive == super::ProcReceiveState::Unmatched
}

pub(super) fn execute_non_atomic(
    state: &State<'_>,
    commands: &mut [Command],
    shallow: &mut super::shallow::ShallowState,
    diag: &mut Diagnostics<'_>,
) -> Result<()> {
    for phase in 0..2u8 {
        let context = UpdateContext {
            repository: state.repository,
            environment: state.environment,
            odb: state.odb,
        };
        let mut transaction: Option<refs::Transaction<'_>> = None;
        for index in 0..commands.len() {
            if !should_process(&commands[index]) {
                continue;
            }
            let deletion = commands[index].new_oid.is_null();
            if (phase == 0) != deletion {
                continue;
            }
            if transaction.is_none() {
                transaction = Some(state.refs.batch_transaction(&context));
            }
            let Some(current) = transaction.as_mut() else {
                return Err(Error::fatal("BUG: transaction is missing"));
            };
            let outcome = update(state, commands, index, current, shallow, diag)?;
            commands[index].error_string = outcome;
        }
        let Some(mut current) = transaction.take() else { continue };
        match current.commit() {
            Ok(()) => {
                let mut failed: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
                for rejected in current.rejections() {
                    diag.rp_error(&rejected.details)?;
                    failed.insert(rejected.name.clone(), rejected.reason.message().to_vec());
                }
                if !failed.is_empty() {
                    for command in commands.iter_mut() {
                        if let Some(reason) = failed.get(&command.ref_name) {
                            command.error_string = Some(reason.clone());
                        }
                    }
                }
            }
            Err(Error::Unsupported(text)) => return Err(Error::Unsupported(text)),
            Err(error) => {
                diag.rp_error(&error_text(&error))?;
                let reported = b"failed to update refs".to_vec();
                for command in commands.iter_mut() {
                    command.error_string = Some(reported.clone());
                }
            }
        }
    }
    Ok(())
}

fn fail_atomic(commands: &mut [Command], reported: &[u8]) {
    for command in commands.iter_mut() {
        if command.error_string.is_none() {
            command.error_string = Some(reported.to_vec());
        }
    }
}

pub(super) fn execute_atomic(
    state: &State<'_>,
    commands: &mut [Command],
    shallow: &mut super::shallow::ShallowState,
    diag: &mut Diagnostics<'_>,
) -> Result<()> {
    let context = UpdateContext {
        repository: state.repository,
        environment: state.environment,
        odb: state.odb,
    };
    let mut transaction = state.refs.transaction(&context);
    for index in 0..commands.len() {
        if !should_process(&commands[index]) {
            continue;
        }
        let outcome = update(state, commands, index, &mut transaction, shallow, diag)?;
        let failed = outcome.is_some();
        commands[index].error_string = outcome;
        if failed {
            fail_atomic(commands, b"atomic push failure");
            return Ok(());
        }
    }
    match transaction.commit() {
        Ok(()) => Ok(()),
        Err(Error::Unsupported(text)) => Err(Error::Unsupported(text)),
        Err(error) => {
            diag.rp_error(&error_text(&error))?;
            fail_atomic(commands, b"atomic transaction failed");
            Ok(())
        }
    }
}
