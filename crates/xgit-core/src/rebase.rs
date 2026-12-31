//! `git rebase`: port of upstream `builtin/rebase.c`.
//!
//! The merge backend drives the sequencer replay steps in [`pick`], [`ops`] and the
//! instruction sheet in [`todo`].

mod ops;
mod options;
mod pick;
mod state;
mod todo;

use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::object::ObjectKind;
use crate::oid::Oid;
use crate::refs::{Refs, Resolution};
use crate::revwalk::Walk;
use crate::repository::Repository;
use crate::sequencer::{self, Failure, SResult, Session};
use crate::{Error, Result};

pub use options::{Action, Backend, Empty, Options, DIFFSTAT, FORCE, NO_QUIET, VERBOSE};
pub use todo::{TodoCommand, TodoList};

use pick::ReplayCtx;

fn die(text: impl Into<Vec<u8>>) -> Error {
    Error::Fatal(text.into())
}

fn resolve_commit(
    names: &crate::object_name::ObjectNames<'_>,
    odb: &crate::odb::Odb,
    name: &[u8],
) -> Result<Option<Oid>> {
    let answer = names.resolve(
        name,
        &crate::object_name::Options {
            hint: crate::object_name::Hint::Any,
            ..crate::object_name::Options::default()
        },
    )?;
    let crate::object_name::Answer::Found(named) = answer else {
        return Ok(None);
    };
    Ok(odb
        .read_peeled(&named.oid, ObjectKind::Commit)
        .map_err(Error::from)?
        .map(|(oid, _)| oid))
}

fn merge_base(
    odb: &crate::odb::Odb,
    repository: &Repository,
    environment: &crate::environment::Environment,
    directory: &Path,
    one: Oid,
    two: Oid,
) -> Result<Vec<Oid>> {
    let mut walk = Walk::new(odb, repository, environment, directory);
    walk.merge_bases(one, two)
}

fn can_fast_forward(
    odb: &crate::odb::Odb,
    repository: &Repository,
    environment: &crate::environment::Environment,
    directory: &Path,
    onto: Oid,
    upstream: Option<Oid>,
    restrict_revision: Option<Oid>,
    head: Oid,
    branch_base: Oid,
) -> Result<bool> {
    if branch_base.is_null() {
        return Ok(false);
    }
    if branch_base != onto {
        return Ok(false);
    }
    if let Some(restrict) = restrict_revision
        && restrict != branch_base
    {
        return Ok(false);
    }
    let Some(upstream) = upstream else { return Ok(false) };
    let bases = merge_base(odb, repository, environment, directory, upstream, head)?;
    if bases.len() != 1 || bases[0] != onto {
        return Ok(false);
    }
    if !is_linear_history(odb, onto, head)? {
        return Ok(false);
    }
    Ok(true)
}

fn is_linear_history(odb: &crate::odb::Odb, from: Oid, mut to: Oid) -> Result<bool> {
    while to != from {
        let Some(commit) = odb.commit(&to).map_err(Error::from)? else { return Ok(false) };
        if commit.parents.is_empty() {
            return Ok(true);
        }
        if commit.parents.len() > 1 {
            return Ok(false);
        }
        to = commit.parents[0];
    }
    Ok(true)
}

fn fill_branch_base(
    odb: &crate::odb::Odb,
    repository: &Repository,
    environment: &crate::environment::Environment,
    directory: &Path,
    onto: Oid,
    orig_head: Oid,
    hash: crate::oid::HashKind,
) -> Result<Oid> {
    let bases = merge_base(odb, repository, environment, directory, onto, orig_head)?;
    if bases.len() == 1 {
        Ok(bases[0])
    } else {
        Ok(Oid::null(hash))
    }
}

struct RebaseRun<'a, 'w> {
    repository: &'a Repository,
    environment: &'a crate::environment::Environment,
    odb: &'a crate::odb::Odb,
    refs: &'a Refs,
    directory: &'a Path,
    out: &'w mut dyn Write,
    err: &'w mut dyn Write,
}

impl<'a, 'w> RebaseRun<'a, 'w> {
    fn flush_out(&mut self) {
        let _ = self.out.flush();
    }

    fn fail(&mut self, text: &[u8]) -> Error {
        self.flush_out();
        let _ = self.err.write_all(b"error: ");
        let _ = self.err.write_all(&crate::ctype::without_controls(text));
        let _ = self.err.write_all(b"\n");
        Error::Status(1)
    }

    fn out(&mut self, text: &[u8]) {
        let _ = self.out.write_all(text);
    }

    fn err(&mut self, text: &[u8]) {
        let _ = self.out.flush();
        let _ = self.err.write_all(text);
    }

    fn run_hook(&mut self, event: &str, arguments: &[std::ffi::OsString]) -> Result<i32> {
        use std::ffi::OsStr;
        let root = self
            .repository
            .work_tree
            .as_deref()
            .unwrap_or(self.repository.git_dir.as_path());
        let place = crate::hooks::Place {
            repository: Some(self.repository),
            directory: root,
            prefix: std::ffi::OsString::new(),
        };
        let notices = crate::odb::Notices::default();
        let advises = crate::hooks::advises(&self.repository.config)?;
        let hooks = crate::hooks::Hooks::load(
            place,
            &self.repository.config,
            self.environment,
            advises,
            &notices,
        )?;
        let options = crate::hooks::RunOptions {
            arguments,
            ..Default::default()
        };
        let status = hooks.run(OsStr::new(event), &options)?;
        let mut buffer = Vec::new();
        let _ = notices.write_to(&mut buffer);
        if !buffer.is_empty() {
            self.err(&buffer);
        }
        Ok(status)
    }
}

fn on_missing_default_upstream(
    refs: &Refs,
    run: &mut RebaseRun<'_, '_>,
) -> Error {
    let branch = match refs.read(b"HEAD") {
        Ok(Some(crate::refs::Target::Symbolic(name))) => name.strip_prefix(b"refs/heads/").map(<[u8]>::to_vec),
        _ => None,
    };
    let mut text: Vec<u8> = if branch.is_some() {
        b"There is no tracking information for the current branch.\nPlease specify which branch you want to rebase against.\nSee git-rebase(1) for details.\n\n    git rebase '<branch>'\n\n".to_vec()
    } else {
        b"You are not currently on a branch.\nPlease specify which branch you want to rebase against.\nSee git-rebase(1) for details.\n\n    git rebase '<branch>'\n\n".to_vec()
    };
    if let Some(branch) = &branch {
        // The remote name comes from the branch's configuration, defaulting to <remote>.
        let remote = run
            .repository
            .config
            .string(&format!("branch.{}.remote", String::from_utf8_lossy(branch)))
            .ok()
            .flatten()
            .map(<[u8]>::to_vec)
            .unwrap_or_else(|| b"<remote>".to_vec());
        text.extend_from_slice(b"If you wish to set tracking information for this branch you can do so with:\n\n    git branch --set-upstream-to=");
        text.extend_from_slice(&remote);
        text.extend_from_slice(b"/<branch> ");
        text.extend_from_slice(branch);
        text.extend_from_slice(b"\n\n");
    }
    run.out(&text);
    Error::Status(1)
}

fn current_branch_name(refs: &Refs) -> Result<Option<Vec<u8>>> {
    match refs.read(b"HEAD")? {
        Some(crate::refs::Target::Symbolic(name)) => {
            Ok(name.strip_prefix(b"refs/heads/").map(<[u8]>::to_vec))
        }
        _ => Ok(None),
    }
}

/// Upstream error message for a default upstream that cannot be found.
fn default_upstream(
    refs: &Refs,
    repository: &Repository,
    environment: &crate::environment::Environment,
    directory: &Path,
    odb: &crate::odb::Odb,
) -> Result<Option<Vec<u8>>> {
    let Some(branch) = current_branch_name(refs)? else {
        return Ok(None);
    };
    let remote = repository
        .config
        .string(&format!("branch.{}.remote", String::from_utf8_lossy(&branch)))?
        .map(<[u8]>::to_vec);
    let merge = repository
        .config
        .string(&format!("branch.{}.merge", String::from_utf8_lossy(&branch)))?
        .map(<[u8]>::to_vec);
    let (Some(remote), Some(merge)) = (remote, merge) else {
        return Ok(None);
    };
    if remote == b"." {
        let names = crate::object_name::ObjectNames::new(
            repository,
            environment,
            directory,
            refs,
            odb,
        );
        let matches = names.dwim_ref(&merge)?;
        return Ok(matches.first().map(|(name, _)| name.clone()));
    }
    let mut state = crate::remote::State::load(environment, repository, &mut std::io::sink())?;
    let hash = repository.format.hash;
    let remote_config = state.remote_get(environment, repository, hash, Some(&remote), &mut std::io::sink())?;
    let Some(remote_config) = remote_config else {
        return Ok(None);
    };
    Ok(remote_config.fetch.apply(&merge).ok().flatten())
}

fn rebase_flags(run: &RebaseRun<'_, '_>, options: &Options) -> Result<u32> {
    let abbreviate_commands = run
        .repository
        .config
        .flag("rebase.abbreviatecommands")?
        .unwrap_or(false);
    let mut flags = 0u32;
    if options.keep_empty {
        flags |= todo::KEEP_EMPTY;
    }
    if abbreviate_commands {
        flags |= todo::ABBREVIATE_CMDS;
    }
    if options.rebase_merges > 0 {
        flags |= todo::REBASE_MERGES;
    }
    if options.rebase_cousins > 0 {
        flags |= todo::REBASE_COUSINS;
    }
    if options.root_with_onto {
        flags |= todo::ROOT_WITH_ONTO;
    }
    if options.reapply_cherry_picks > 0 {
        flags |= todo::REAPPLY_CHERRY_PICKS;
    }
    if options.flags & options::NO_QUIET != 0 {
        flags |= todo::WARN_SKIPPED_CHERRY_PICKS;
    }
    Ok(flags)
}

#[allow(clippy::too_many_arguments)]
fn run_in_progress_action<'a, 'w>(
    run: &mut RebaseRun<'a, 'w>,
    options: &mut Options,
    strategies: &'w mut dyn sequencer::Strategies,
) -> Result<u8> {
    let repository = run.repository;
    let action = options.action;
    match action {
        Action::Quit => {
            let autostash = state::state_path(repository, "autostash");
            if autostash.exists() {
                let replay = state::replay_options(options, &repository.config)?;
                let mut none = NoStrategies;
                let mut session = sequencer::open(
                    repository,
                    run.environment,
                    run.odb,
                    run.refs,
                    run.directory,
                    replay,
                    &mut none,
                    run.out,
                    run.err,
                )?;
                let _ = state::save_autostash(&mut session, &autostash)
                    .map_err(Failure::into_error)?;
            }
            let _ = state::delete_rewritten_refs(repository, run.environment, run.odb, run.refs);
            if state::merge_dir(repository).exists() {
                let _ = fs::remove_dir_all(state::merge_dir(repository));
            }
            if state::apply_dir(repository).is_dir() {
                let _ = fs::remove_dir_all(state::apply_dir(repository));
            }
            Ok(0)
        }
        Action::Abort => {
            crate::rerere::rerere_clear(repository, &mut *run.err)?;
            state::read_basic_state(repository, options, run.err)?;
            let Some(orig) = options.orig_head else {
                return Err(die("could not read orig-head"));
            };
            let mut head_msg = options.reflog_action.clone();
            head_msg.extend_from_slice(b" (abort): returning to ");
            match &options.head_name {
                Some(name) => head_msg.extend_from_slice(name),
                None => head_msg.extend_from_slice(orig.to_string().as_bytes()),
            }
            let reset_options = crate::reset::WorkingTreeOptions {
                oid: Some(&orig),
                branch: options.head_name.as_deref(),
                head_msg: Some(&head_msg),
                flags: crate::reset::WorkingTreeFlags {
                    hard: true,
                    update_head: true,
                    ..Default::default()
                },
                ..Default::default()
            };
            if crate::reset::reset_working_tree(
                repository,
                run.environment,
                run.odb,
                run.refs,
                run.directory,
                &reset_options,
            )
            .is_err()
            {
                let mut text = b"could not move back to ".to_vec();
                text.extend_from_slice(orig.to_string().as_bytes());
                return Err(run.fail(&text));
            }
            let _ = crate::reset::remove_branch_state(
                repository,
                run.environment,
                run.odb,
                run.refs,
                crate::reset::BranchStateOptions::default(),
            );
            finish_rebase_state(run, options)?;
            Ok(0)
        }
        Action::Continue | Action::Skip => {
            if action == Action::Skip {
                crate::rerere::rerere_clear(repository, &mut *run.err)?;
                let reset_options = crate::reset::WorkingTreeOptions {
                    head_msg: Some(b"rebase: updating HEAD"),
                    flags: crate::reset::WorkingTreeFlags {
                        hard: true,
                        update_head: true,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                if crate::reset::reset_working_tree(
                    repository,
                    run.environment,
                    run.odb,
                    run.refs,
                    run.directory,
                    &reset_options,
                )
                .is_err()
                {
                    return Err(die("could not discard worktree changes"));
                }
                let _ = crate::reset::remove_branch_state(
                    repository,
                    run.environment,
                    run.odb,
                    run.refs,
                    crate::reset::BranchStateOptions::default(),
                );
            } else {
                let replay = state::replay_options(options, &repository.config)?;
                let mut none = NoStrategies;
                let mut session = sequencer::open(
                    repository,
                    run.environment,
                    run.odb,
                    run.refs,
                    run.directory,
                    replay,
                    &mut none,
                    run.out,
                    run.err,
                )?;
                if sequencer::state::resolve_head(&mut session)
                    .map_err(|_| Error::Status(1))?
                    .is_none()
                {
                    return Err(die("Cannot read HEAD"));
                }
                sequencer::state::read_and_refresh_cache(&mut session)
                    .map_err(Failure::into_error)?;
                if state::has_unstaged_changes(&mut session, true)
                    .map_err(Failure::into_error)?
                {
                    run.out(b"You must edit all merge conflicts and then\nmark them as resolved using git add\n");
                    return Err(Error::Status(1));
                }
            }
            state::read_basic_state(repository, options, run.err)?;
            let mut replay = state::replay_options(options, &repository.config)?;
            let status = run_continue_or_skip(run, &mut replay, strategies)?;
            if status != 0 {
                return Err(Error::Status(1));
            }
            Ok(0)
        }
        Action::EditTodo => {
            let flags = rebase_flags(run, options)?;
            let replay = state::replay_options(options, &repository.config)?;
            let mut none = NoStrategies;
            let mut session = sequencer::open(
                repository,
                run.environment,
                run.odb,
                run.refs,
                run.directory,
                replay,
                &mut none,
                run.out,
                run.err,
            )?;
            let todo_path = state::state_path(repository, "git-rebase-todo");
            let data = fs::read(&todo_path)
                .map_err(|error| Error::io("could not read", &todo_path, &error))?;
            let stripped = crate::stripspace::strip(&data, Some(&session.comment_line));
            let mut list = TodoList { buf: stripped, ..TodoList::default() };
            let outcome = todo::edit_todo_list(&mut session, &mut list, None, None, flags, true)
                .map_err(Failure::into_error)?;
            if outcome == todo::EditOutcome::Ok {
                todo::todo_list_write_to_file(
                    &mut session,
                    &list,
                    &todo_path,
                    None,
                    None,
                    -1,
                    flags & !todo::SHORTEN_IDS,
                )
                .map_err(Failure::into_error)?;
                Ok(0)
            } else {
                Err(Error::Status(1))
            }
        }
        _ => unreachable!("only in-progress actions reach here"),
    }
}

/// Upstream `run_sequencer_rebase` and its helpers.
#[allow(clippy::too_many_arguments)]
fn run_merge_rebase<'a, 'w>(
    run: &mut RebaseRun<'a, 'w>,
    options: &mut Options,
    strategies: &'w mut dyn sequencer::Strategies,
    branch_base: Oid,
    branch_name: &[u8],
) -> Result<i32> {
    let repository = run.repository;
    let environment = run.environment;
    let odb = run.odb;
    let refs = run.refs;
    let directory = run.directory;
    let flags = rebase_flags(run, options)?;
    let mut replay = state::replay_options(options, &repository.config)?;
    let mut session = sequencer::open(
        repository,
        environment,
        odb,
        refs,
        directory,
        replay.clone(),
        strategies,
        run.out,
        run.err,
    )?;
    let ret: i32;
    match options.action {
        Action::None => {
            let (Some(onto), Some(orig_head)) = (options.onto, options.orig_head) else {
                return Err(die("a base commit must be provided with --upstream or --onto"));
            };
            if options.flags & options::DIFFSTAT != 0 {
                let mut output = Vec::new();
                if options.flags & options::VERBOSE != 0 {
                    if branch_base.is_null() {
                        output.extend_from_slice(b"Changes to ");
                        output.extend_from_slice(onto.to_string().as_bytes());
                        output.extend_from_slice(b":\n");
                    } else {
                        output.extend_from_slice(b"Changes from ");
                        output.extend_from_slice(branch_base.to_string().as_bytes());
                        output.extend_from_slice(b" to ");
                        output.extend_from_slice(onto.to_string().as_bytes());
                        output.extend_from_slice(b":\n");
                    }
                }
                let old = (!branch_base.is_null()).then_some(&branch_base);
                let stat = pick::render_rebase_diffstat(&mut session, old, &onto)
                    .map_err(Failure::into_error)?;
                output.extend_from_slice(&stat);
                if !output.is_empty() {
                    session.write_out(&output).map_err(Failure::into_error)?;
                }
            }
            if options.backend == Backend::Apply && branch_base == orig_head {
                if options.flags & options::NO_QUIET != 0 {
                    session
                        .write_out(b"First, rewinding head to replay your work on top of it...\n")
                        .map_err(Failure::into_error)?;
                }
                let onto_name = options.onto_name.clone().unwrap_or_default();
                checkout_onto(&mut session, &replay, &onto_name, &onto, &orig_head)
                    .map_err(Failure::into_error)?;
                let mut text = b"Fast-forwarded ".to_vec();
                text.extend_from_slice(branch_name);
                text.extend_from_slice(b" to ");
                text.extend_from_slice(&onto_name);
                text.extend_from_slice(b".\n");
                session.write_out(&text).map_err(Failure::into_error)?;
                move_to_original_branch(&mut session, options, &onto)?;
                drop(session);
                finish_rebase_state(run, options)?;
                return Ok(0);
            }
            let base_rev = options.upstream.unwrap_or(onto);
            let mut revisions = base_rev.to_string().into_bytes();
            revisions.extend_from_slice(b"...");
            revisions.extend_from_slice(orig_head.to_string().as_bytes());
            let shorthead = session
                .names
                .abbreviate(&orig_head, None)?;
            let shortrevisions: Vec<u8> = if options.upstream.is_some() {
                let shortrev = session
                    .names
                    .abbreviate(&base_rev, None)?;
                let mut text = shortrev;
                text.extend_from_slice(b"..");
                text.extend_from_slice(&shorthead);
                text
            } else {
                shorthead.clone()
            };
            let onto_label = merge_base(odb, repository, environment, directory, base_rev, orig_head)?
                .first()
                .copied();
            let mut script = todo::make_script(
                &mut session,
                &revisions,
                options.restrict_revision,
                onto_label,
                flags,
            ).map_err(Failure::into_error)?;
            if script.is_empty() {
                script = b"".to_vec();
            }
            let head_name = options
                .head_name
                .clone()
                .unwrap_or_else(|| b"detached HEAD".to_vec());
            if options.backend == Backend::Apply {
                fs::create_dir_all(state::apply_dir(repository)).map_err(|error| {
                    Error::io("could not create", &state::apply_dir(repository), &error)
                })?;
            }
            let apply = options.backend == Backend::Apply;
            state::init_basic_state(
                &mut session,
                &replay,
                &head_name,
                &onto,
                &orig_head,
                options.backend,
            )
            .map_err(Failure::into_error)?;
            if apply {
                state::write_state(repository, "rebasing", b"")?;
            }
            if options.upstream.is_none()
                && let Some(squash_onto) = options.squash_onto
            {
                let data = format!("{squash_onto}\n");
                state::write_state(repository, "squash-onto", data.as_bytes())?;
            }
            let mut list = todo::parse_insn_buffer(&mut session, &script, true, false).map_err(Failure::into_error)?;
            if list.had_error {
                session.error_line(b"unusable instruction sheet").map_err(Failure::into_error)?;
                return Err(Error::Status(1));
            }
            let onto_short = session
                .names
                .abbreviate(&onto, None)?;
            let mut onto_oid = onto;
            let outcome = complete_action(
                &mut session,
                &mut replay,
                options,
                flags,
                &mut list,
                &mut onto_oid,
                &orig_head,
                &shortrevisions,
                Some(&onto_short),
                &options.onto_name.clone().unwrap_or_default(),
                options.autosquash == 1,
                options.update_refs > 0,
            )?;
            ret = outcome;
        }
        _ => unreachable!("in-progress actions are handled before the session opens"),
    }
    Ok(ret)
}

fn run_continue_or_skip(
    run: &mut RebaseRun<'_, '_>,
    replay: &mut sequencer::options::ReplayOptions,
    strategies: &mut dyn sequencer::Strategies,
) -> Result<i32> {
    let mut session = sequencer::open(
        run.repository,
        run.environment,
        run.odb,
        run.refs,
        run.directory,
        replay.clone(),
        strategies,
        run.out,
        run.err,
    )?;
    state::read_replay_opts(&mut session, replay).map_err(Failure::into_error)?;
    session.options = replay.clone();
    let mut ctx = ReplayCtx::default();
    load_ctx(&session, &mut ctx)?;
    match ops::continue_rebase(&mut session, &mut ctx) {
        Ok(status) => Ok(i32::from(status)),
        Err(Failure::Printed) => Ok(1),
        Err(Failure::Fatal(error)) => Err(error),
    }
}

fn load_ctx(session: &Session<'_, '_>, ctx: &mut ReplayCtx) -> Result<()> {
    let path = state::state_path(session.repository, "current-fixups");
    if let Ok(data) = fs::read(&path) {
        let trimmed = crate::ctype::trim(&data);
        ctx.current_fixups = trimmed.to_vec();
        ctx.current_fixup_count = 1;
        let mut rest = trimmed;
        while let Some(at) = rest.iter().position(|&byte| byte == b'\n') {
            if rest.get(at + 1).is_some_and(|&byte| byte != b'\n') {
                ctx.current_fixup_count += 1;
            }
            rest = &rest[at + 1..];
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn complete_action(
    session: &mut Session<'_, '_>,
    replay: &mut sequencer::options::ReplayOptions,
    options: &Options,
    flags: u32,
    list: &mut TodoList,
    onto: &mut Oid,
    orig_head: &Oid,
    shortrevisions: &[u8],
    shortonto: Option<&[u8]>,
    onto_name: &[u8],
    autosquash: bool,
    update_refs: bool,
) -> Result<i32> {
    let todo_file = state::state_path(session.repository, "git-rebase-todo");
    if list.buf.is_empty() {
        list.items.push(todo::TodoItem {
            command: TodoCommand::Noop,
            commit: None,
            flags: 0,
            offset: 0,
            arg_offset: 0,
            arg_len: 0,
        });
    }
    if update_refs {
        ops::add_update_ref_commands(session, list).map_err(Failure::into_error)?;
    }
    if autosquash {
        todo::rearrange_squash(session, list).map_err(Failure::into_error)?;
    }
    if !options.exec.is_empty() {
        todo::add_exec_commands(list, &options.exec);
    }
    if list.count_commands() == 0 {
        let path = state::state_path(session.repository, "autostash");
        if path.exists() {
            let _ = state::apply_autostash(session, &path).map_err(Failure::into_error)?;
        }
        state::remove_merge_state(session).map_err(Failure::into_error)?;
        return Err(Error::Failed { message: b"nothing to do".to_vec(), status: 1 });
    }
    let interactive = options.flags & options::INTERACTIVE_EXPLICIT != 0;
    let edit = todo::edit_todo_list(
        session,
        list,
        Some(shortrevisions),
        shortonto,
        flags,
        interactive,
    )
    .map_err(Failure::into_error);
    let edit = match edit {
        Ok(outcome) => outcome,
        Err(error) => {
            if matches!(&error, Error::Failed { message, .. } if message.is_empty()) {
                return Ok(1);
            }
            return Err(error);
        }
    };
    match edit {
        todo::EditOutcome::Ok => {}
        todo::EditOutcome::EditorFailed => {
            let path = state::state_path(session.repository, "autostash");
            if path.exists() {
                let _ = state::apply_autostash(session, &path);
            }
            state::remove_merge_state(session).map_err(Failure::into_error)?;
            return Ok(1);
        }
        todo::EditOutcome::NothingToDo => {
            let path = state::state_path(session.repository, "autostash");
            if path.exists() {
                let _ = state::apply_autostash(session, &path);
            }
            state::remove_merge_state(session).map_err(Failure::into_error)?;
            return Err(Error::Failed { message: b"nothing to do".to_vec(), status: 1 });
        }
        todo::EditOutcome::Incorrect => {
            let onto_oid = *onto;
            checkout_onto(session, replay, onto_name, &onto_oid, orig_head).map_err(Failure::into_error)?;
            return Ok(1);
        }
    }

    let mut buf2 = Vec::new();
    todo::todo_list_to_strbuf(session, list, &mut buf2, -1, 0).map_err(Failure::into_error)?;
    list.buf = buf2;
    list.total_nr = 0;
    let mut reparsed = todo::parse_insn_buffer(session, &list.buf, true, true)
        .map_err(Failure::into_error)?;
    if reparsed.had_error {
        session
            .error_line(b"invalid todo list after expanding IDs")
            .map_err(Failure::into_error)?;
        return Ok(1);
    }
    reparsed.done_nr = 0;
    if replay.allow_ff
        && replay.whitespace.is_none()
        && skip_unnecessary_picks(session, &mut reparsed, onto).map_err(Failure::into_error)?
    {
        return Err(die("could not skip unnecessary pick commands"));
    }
    todo::todo_list_write_to_file(
        session,
        &reparsed,
        &todo_file,
        None,
        None,
        -1,
        flags & !todo::SHORTEN_IDS,
    )
    .map_err(Failure::into_error)?;
    let onto_oid = *onto;
    let apply_mode = state::is_apply_backend(session.repository);
    if apply_mode && !session.options.quiet {
        session
            .write_out(b"First, rewinding head to replay your work on top of it...\n")
            .map_err(Failure::into_error)?;
    }
    checkout_onto(session, replay, onto_name, &onto_oid, orig_head).map_err(Failure::into_error)?;
    if state::worktree_dirty(session, b"rebase", None, true).map_err(Failure::into_error)? {
        return Ok(1);
    }
    let rebased_patches = if apply_mode {
        match open_rebased_patches(session.repository) {
            Ok(path) => Some(path),
            Err(error) => {
                // Upstream fails before `git am --rebasing` creates the state directory;
                // only a saved autostash keeps it.
                let dir = state::apply_dir(session.repository);
                if !dir.join("autostash").exists() {
                    let _ = fs::remove_dir_all(&dir);
                }
                return Err(error);
            }
        }
    } else {
        None
    };
    let data = format!("{}\n", reparsed.total_nr.max(reparsed.count_commands()));
    let total_file = if apply_mode { "last" } else { "end" };
    state::write_state(session.repository, total_file, data.as_bytes())?;
    let mut ctx = ReplayCtx::default();
    let picked = ops::pick_commits(session, &mut reparsed, &mut ctx).map_err(Failure::into_error);
    if let Some(path) = &rebased_patches {
        let _ = fs::remove_file(path);
    }
    match picked {
        Ok(status) => Ok(i32::from(status)),
        Err(_) => Ok(1),
    }
}

/// Upstream `run_am` opens `.git/rebased-patches` for writing before it prepares patches.
fn open_rebased_patches(repository: &Repository) -> Result<std::path::PathBuf> {
    let path = repository.git_dir.join("rebased-patches");
    let file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .map_err(|error| {
            let display = repository.setup.git_dir.join("rebased-patches");
            let mut message = b"could not open '".to_vec();
            message.extend_from_slice(display.as_os_str().as_bytes());
            message.extend_from_slice(b"' for writing: ");
            message.extend_from_slice(crate::error::errno_text(&error).as_bytes());
            Error::Failed { message, status: 1 }
        })?;
    drop(file);
    Ok(path)
}

fn skip_unnecessary_picks(
    session: &mut Session<'_, '_>,
    list: &mut TodoList,
    base_oid: &mut Oid,
) -> SResult<bool> {
    let mut picked = 0usize;
    while picked < list.items.len() {
        let item = &list.items[picked];
        if item.command.is_noop() {
            picked += 1;
            continue;
        }
        if item.command != TodoCommand::Pick {
            break;
        }
        let Some(oid) = item.commit else { break };
        let Some(commit) = session.odb.commit(&oid).map_err(Error::from).map_err(Failure::Fatal)? else {
            let mut text = b"could not parse commit '".to_vec();
            text.extend_from_slice(oid.to_string().as_bytes());
            text.push(b'\'');
            session.error_line(&text)?;
            return Err(Failure::Printed);
        };
        if commit.parents.len() != 1 {
            break;
        }
        if commit.parents[0] != *base_oid {
            break;
        }
        *base_oid = oid;
        picked += 1;
    }
    if picked > 0 {
        let done_path = state::state_path(session.repository, "done");
        todo::todo_list_write_to_file(session, list, &done_path, None, None, picked as i64, 0)?;
        list.items.drain(..picked);
        list.current = 0;
        list.done_nr += picked;
        if list.peek_command(0).is_some_and(|command| command.is_fixup()) {
            pick::record_in_rewritten(session, &*base_oid, list.peek_command(0));
        }
    }
    Ok(false)
}

fn checkout_onto(
    session: &mut Session<'_, '_>,
    replay: &sequencer::options::ReplayOptions,
    onto_name: &[u8],
    onto: &Oid,
    orig_head: &Oid,
) -> SResult<()> {
    let mut text = b"checkout ".to_vec();
    text.extend_from_slice(onto_name);
    let msg = pick::reflog_message(session, Some(b"start"), Some(&text));
    let action = pick::reflog_base(session);
    let options = crate::reset::WorkingTreeOptions {
        oid: Some(onto),
        orig_head: Some(orig_head),
        head_msg: Some(&msg),
        default_reflog_action: Some(&action),
        flags: crate::reset::WorkingTreeFlags {
            detach: true,
            update_head: true,
            update_orig_head: true,
            run_post_checkout_hook: true,
            ..Default::default()
        },
        ..Default::default()
    };
    if crate::reset::reset_working_tree(
        session.repository,
        session.environment,
        session.odb,
        session.refs,
        session.directory,
        &options,
    )
    .is_err()
    {
        let _ = ops::report_untracked_overwrite(session, onto);
        let path = state::state_path(session.repository, "autostash");
        if path.exists() {
            let _ = state::apply_autostash(session, &path);
        }
        let _ = state::remove_merge_state(session);
        let _ = replay;
        session.error_line(b"could not detach HEAD").map_err(|_| Failure::Printed)?;
        return Err(Failure::Printed);
    }
    Ok(())
}

fn finish_rebase_state(
    run: &mut RebaseRun<'_, '_>,
    options: &Options,
) -> Result<()> {
    let context = crate::refs::UpdateContext {
        repository: run.repository,
        environment: run.environment,
        odb: run.odb,
    };
    let _ = run.refs.delete_reflog(b"REBASE_HEAD", &context);
    let _ = crate::sequencer::state::delete_ref(
        run.repository,
        run.environment,
        run.odb,
        run.refs,
        b"REBASE_HEAD",
    );
    let _ = crate::sequencer::state::delete_ref(
        run.repository,
        run.environment,
        run.odb,
        run.refs,
        b"AUTO_MERGE",
    );
    let _ = state::delete_rewritten_refs(run.repository, run.environment, run.odb, run.refs);
    let autostash = state::state_path(run.repository, "autostash");
    if autostash.exists() {
        let mut strategies = NoStrategies;
        let mut replay = state::replay_options(options, &run.repository.config)?;
        let mut session = sequencer::open(
            run.repository,
            run.environment,
            run.odb,
            run.refs,
            run.directory,
            replay.clone(),
            &mut strategies,
            run.out,
            run.err,
        )?;
        let _ = state::apply_autostash(&mut session, &autostash).map_err(Failure::into_error)?;
        let _ = &mut replay;
    }
    if state::merge_dir(run.repository).exists() {
        let _ = fs::remove_dir_all(state::merge_dir(run.repository));
    }
    if state::apply_dir(run.repository).is_dir() {
        let _ = fs::remove_dir_all(state::apply_dir(run.repository));
    }
    let quiet = options.flags & (NO_QUIET | VERBOSE) == 0;
    // Upstream ignores auto maintenance failures; the child's diagnostics reach the user.
    let _ = crate::maintenance::run_auto_maintenance(
        run.repository,
        run.environment,
        run.directory,
        quiet,
        false,
    );
    Ok(())
}

struct NoStrategies;

impl sequencer::Strategies for NoStrategies {
    fn run(
        &mut self,
        strategy: &[u8],
        _arguments: &[Vec<u8>],
        _out: &mut dyn Write,
        _err: &mut dyn Write,
    ) -> Result<u8> {
        Err(Error::unsupported(format!(
            "merge strategy '{}'",
            String::from_utf8_lossy(strategy)
        )))
    }
}

/// The `git rebase` entry point after option parsing.
#[allow(clippy::too_many_arguments)]
pub fn run<'a, 'w>(
    repository: &'a Repository,
    environment: &'a crate::environment::Environment,
    odb: &'a crate::odb::Odb,
    refs: &'a Refs,
    directory: &'a Path,
    options: &mut Options,
    arguments: &[Vec<u8>],
    strategies: &'w mut dyn sequencer::Strategies,
    out: &'w mut dyn Write,
    err: &'w mut dyn Write,
) -> Result<u8> {
    let hash = repository.format.hash;
    let mut run = RebaseRun {
        repository,
        environment,
        odb,
        refs,
        directory,
        out,
        err,
    };
    options.reflog_action = match environment.get("GIT_REFLOG_ACTION") {
        Some(value) => value.as_bytes().to_vec(),
        None => b"rebase".to_vec(),
    };
    let applying = state::apply_dir(repository).join("applying");
    if applying.exists() {
        return Err(die("It looks like 'git am' is in progress. Cannot rebase."));
    }
    let mut in_progress = false;
    if state::apply_dir(repository).is_dir() {
        options.backend = Backend::Apply;
        options.state_dir_name = "rebase-apply".to_owned();
        in_progress = true;
    } else if state::merge_dir(repository).is_dir() {
        let rewritten = state::merge_dir(repository).join("rewritten");
        if options.action != Action::Abort && rewritten.is_dir() {
            return Err(die("`rebase --preserve-merges` (-p) is no longer supported.\nUse `git rebase --abort` to terminate current rebase.\nOr downgrade to v2.33, or earlier, to complete the rebase."));
        }
        options.backend = Backend::Merge;
        options.state_dir_name = "rebase-merge".to_owned();
        if state::merge_dir(repository).join("interactive").exists() {
            options.flags |= options::INTERACTIVE_EXPLICIT;
        }
        in_progress = true;
    }
    if options.preserve_merges {
        return Err(die("--preserve-merges was replaced by --rebase-merges\nNote: Your `pull.rebase` configuration may also be set to 'preserve',\nwhich is no longer supported; use 'merges' instead"));
    }
    if !options.trailer_args.is_empty() {
        let comment = crate::stripspace::comment_marker(&repository.config)?;
        if let Err(error) = crate::trailer::validate_trailer_args(
            &repository.config,
            environment,
            &comment,
            &options.trailer_args,
        ) {
            let message = match error {
                Error::Failed { message, .. } | Error::Fatal(message) => message,
                other => return Err(other),
            };
            let mut line = b"error: ".to_vec();
            line.extend_from_slice(&crate::ctype::without_controls(&message));
            line.push(b'\n');
            run.err(&line);
            return Err(Error::Status(128));
        }
        options.flags |= options::FORCE;
    }
    if options.keep_base && options.onto_name.is_some() {
        return Err(die("options '--keep-base' and '--onto' cannot be used together"));
    }
    if options.keep_base && options.root {
        return Err(die("options '--keep-base' and '--root' cannot be used together"));
    }
    if options.keep_base && options.fork_point < 0 {
        options.fork_point = 0;
    }
    if options.root && options.fork_point > 0 {
        return Err(die("options '--root' and '--fork-point' cannot be used together"));
    }
    if options.action != Action::None && !in_progress {
        return Err(die("no rebase in progress"));
    }
    if options.action == Action::EditTodo && !options.is_merge() {
        return Err(die("The --edit-todo action can only be used during interactive rebase."));
    }
    if options.action == Action::None && in_progress {
        let dir = repository.git_dir.join(&options.state_dir_name);
        let name = dir
            .file_name()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_else(|| "rebase-merge".to_owned());
        let mut text = format!(
            "It seems that there is already a {name} directory, and\nI wonder if you are in the middle of another rebase.  If that is the\ncase, please try\n\tgit rebase (--continue | --abort | --skip)\nIf that is not the case, please\n\trm -fr \"{}\"\nand run me again.  I am stopping in case you still have something\nvaluable there.\n",
            dir.display()
        )
        .into_bytes();
        let _ = &mut text;
        return Err(die(text));
    }
    if options.action != Action::None {
        return run_in_progress_action(&mut run, options, strategies);
    }
    let mut allow_preemptive_ff = true;
    if options.flags & options::INTERACTIVE_EXPLICIT != 0
        || options.action != Action::None
        || !options.exec.is_empty()
        || options.autosquash == 1
    {
        allow_preemptive_ff = false;
    }
    if options.committer_date_is_author_date || options.ignore_date {
        options.flags |= options::FORCE;
    }
    let mut am_index = 0usize;
    while am_index < options.git_am_opts.len() {
        let option = options.git_am_opts[am_index].clone();
        am_index += 1;
        if option == b"--whitespace=fix" || option == b"--whitespace=strip" {
            allow_preemptive_ff = false;
        } else if let Some(rest) = option.strip_prefix(b"-C") {
            if rest.is_empty() {
                if let Some(next) = options.git_am_opts.get(am_index)
                    && next.iter().all(u8::is_ascii_digit)
                {
                    am_index += 1;
                }
            } else if !rest.iter().all(u8::is_ascii_digit) {
                return Err(Error::Failed {
                    message: b"switch `C' expects a numerical value".to_vec(),
                    status: 129,
                });
            }
        } else if let Some(rest) = option.strip_prefix(b"--whitespace=") {
            if !rest.is_empty()
                && rest != b"warn"
                && rest != b"nowarn"
                && rest != b"error"
                && rest != b"error-all"
            {
                let mut text = b"Invalid whitespace option: '".to_vec();
                text.extend_from_slice(rest);
                text.push(b'\'');
                return Err(die(text));
            }
        }
    }
    for command in &options.exec {
        if let Err(error) = options::check_exec_cmd(command) {
            let text = match error {
                Error::Failed { message, .. } | Error::Fatal(message) => message,
                other => format!("{other:?}").into_bytes(),
            };
            let mut line = b"error: ".to_vec();
            line.extend_from_slice(&text);
            line.push(b'\n');
            run.err(&line);
            return Err(Error::Status(1));
        }
    }
    if options.flags & options::NO_QUIET == 0 {
        options.git_am_opts.push(b"-q".to_vec());
    }
    if options.empty != Empty::Unspecified {
        options.imply_merge("--empty")?;
    }
    if options.reapply_cherry_picks < 0 {
        options.reapply_cherry_picks = i32::from(options.keep_base);
    } else if !options.keep_base {
        let option = if options.reapply_cherry_picks > 0 {
            "--reapply-cherry-picks"
        } else {
            "--no-reapply-cherry-picks"
        };
        options.imply_merge(option)?;
    }
    if !options.exec.is_empty() {
        options.imply_merge("--exec")?;
    }
    if options.backend == Backend::Apply {
        if options.ignore_whitespace {
            options.git_am_opts.push(b"--ignore-whitespace".to_vec());
        }
        if options.committer_date_is_author_date {
            options
                .git_am_opts
                .push(b"--committer-date-is-author-date".to_vec());
        }
        if options.ignore_date {
            options.git_am_opts.push(b"--ignore-date".to_vec());
        }
    } else if options.ignore_whitespace {
        options.strategy_opts.push(b"ignore-space-change".to_vec());
    }
    if options.strategy.is_none() && !options.strategy_opts.is_empty() {
        options.strategy = Some(b"ort".to_vec());
    }
    if options.strategy.is_some() {
        options.imply_merge("--strategy")?;
    }
    if options.root && options.onto_name.is_none() {
        options.imply_merge("--root without --onto")?;
    }
    if !options.trailer_args.is_empty() {
        options.imply_merge("--trailer")?;
    }
    if !options.git_am_opts.is_empty() || options.backend == Backend::Apply {
        let has_non_q = options.git_am_opts.iter().any(|option| option != b"-q");
        if has_non_q || options.backend == Backend::Apply {
            if options.is_merge() {
                return Err(die("apply options and merge options cannot be used together"));
            } else if options.rebase_merges == -1 && options.config_rebase_merges == 1 {
                return Err(die("apply options are incompatible with rebase.rebaseMerges.  Consider adding --no-rebase-merges"));
            } else if options.update_refs == -1 && options.config_update_refs == 1 {
                return Err(die("apply options are incompatible with rebase.updateRefs.  Consider adding --no-update-refs"));
            } else {
                options.backend = Backend::Apply;
            }
        }
    }
    if options.update_refs == 1 {
        options.imply_merge("--update-refs")?;
    }
    options.update_refs = if options.update_refs >= 0 {
        options.update_refs
    } else if options.config_update_refs >= 0 {
        options.config_update_refs
    } else {
        0
    };
    if options.rebase_merges == 1 {
        options.imply_merge("--rebase-merges")?;
    }
    options.rebase_merges = if options.rebase_merges >= 0 {
        options.rebase_merges
    } else if options.config_rebase_merges >= 0 {
        options.config_rebase_merges
    } else {
        0
    };
    if options.autosquash == 1 {
        options.imply_merge("--autosquash")?;
    } else if options.autosquash == -1 {
        options.autosquash = i32::from(
            options.config_autosquash && options.flags & options::INTERACTIVE_EXPLICIT != 0,
        );
    }
    if options.backend == Backend::Unspecified {
        if options.default_backend == b"merge" {
            options.backend = Backend::Merge;
        } else if options.default_backend == b"apply" {
            options.backend = Backend::Apply;
        } else {
            let mut text = b"Unknown rebase backend: ".to_vec();
            text.extend_from_slice(&options.default_backend);
            return Err(die(text));
        }
    }
    options.state_dir_name = match options.backend {
        Backend::Merge => "rebase-merge".to_owned(),
        Backend::Apply => "rebase-apply".to_owned(),
        Backend::Unspecified => unreachable!(),
    };
    if options.empty == Empty::Unspecified {
        if options.flags & options::INTERACTIVE_EXPLICIT != 0 {
            options.empty = Empty::Stop;
        } else if !options.exec.is_empty() {
            options.empty = Empty::Keep;
        } else {
            options.empty = Empty::Drop;
        }
    }
    if options.reschedule_failed_exec > 0 && !options.is_merge() {
        return Err(die("--reschedule-failed-exec requires --exec or --interactive"));
    }
    if options.signoff {
        options.git_am_opts.push(b"--signoff".to_vec());
        options.flags |= options::FORCE;
    }

    let mut remaining: Vec<Vec<u8>> = arguments.to_vec();
    let names = crate::object_name::ObjectNames::new(repository, environment, directory, refs, odb);
    if !options.root {
        let mut upstream_name: Vec<u8>;
        if remaining.is_empty() {
            let Some(found) = default_upstream(refs, repository, environment, directory, odb)? else {
                return Err(on_missing_default_upstream(refs, &mut run));
            };
            upstream_name = found;
            if options.fork_point < 0 {
                options.fork_point = 1;
            }
        } else {
            upstream_name = remaining.remove(0);
            if upstream_name == b"-" {
                upstream_name = b"@{-1}".to_vec();
            }
        }
        let Some(upstream_oid) = resolve_commit(&names, odb, &upstream_name)? else {
            let mut text = b"invalid upstream '".to_vec();
            text.extend_from_slice(&upstream_name);
            text.push(b'\'');
            return Err(die(text));
        };
        options.upstream = Some(upstream_oid);
        options.upstream_name = Some(upstream_name.clone());
        options.upstream_arg = Some(upstream_name);
    } else {
        if options.onto_name.is_none() {
            let created = ops::create_fake_root_pub(repository, environment, odb, refs, directory)?;
            options.squash_onto = Some(created);
            options.onto_name = Some(created.to_string().into_bytes());
        } else {
            options.root_with_onto = true;
        }
        options.upstream_name = None;
        options.upstream = None;
        if remaining.len() > 1 {
            return Err(Error::Usage { text: b"".to_vec(), requested: false });
        }
        options.upstream_arg = Some(b"--root".to_vec());
    }

    let mut branch_arg: Option<Vec<u8>> = None;
    let branch_name: Vec<u8>;
    if remaining.len() == 1 {
        let name = remaining.remove(0);
        branch_arg = Some(name.clone());
        options.switch_to = Some(name.clone());
        let full = [b"refs/heads/".as_slice(), &name].concat();
        match refs.resolve(&full)? {
            Resolution::Found { oid, .. } => {
                if let Some(path) = branch_checked_out(repository, environment, directory, &full)? {
                    let mut text = b"'".to_vec();
                    text.extend_from_slice(name.strip_prefix(b"refs/heads/").unwrap_or(&name));
                    text.extend_from_slice(b"' is already used by worktree at '");
                    text.extend_from_slice(&path);
                    text.push(b'\'');
                    return Err(die(text));
                }
                options.head_name = Some(full);
                options.orig_head = odb
                    .read_peeled(&oid, ObjectKind::Commit)
                    .map_err(Error::from)?
                    .map(|(oid, _)| oid);
            }
            _ => {
                options.orig_head = resolve_commit(&names, odb, &name)?;
                options.head_name = None;
            }
        }
        if options.orig_head.is_none() {
            let mut text = b"no such branch/commit '".to_vec();
            text.extend_from_slice(&name);
            text.push(b'\'');
            return Err(die(text));
        }
        branch_name = name;
    } else {
        let symbolic = match refs.read(b"HEAD")? {
            Some(crate::refs::Target::Symbolic(name)) => Some(name),
            _ => None,
        };
        options.head_name = symbolic.clone();
        branch_name = match &symbolic {
            Some(name) => name.strip_prefix(b"refs/heads/").map(<[u8]>::to_vec).unwrap_or_else(|| name.clone()),
            None => b"HEAD".to_vec(),
        };
        let Some(orig) = resolve_commit(&names, odb, b"HEAD")? else {
            return Err(die("Could not resolve HEAD to a commit"));
        };
        options.orig_head = Some(orig);
    }

    let orig_head = options.orig_head.unwrap();
    if options.keep_base {
        let mut text = options.upstream_name.clone().unwrap_or_default();
        text.extend_from_slice(b"...");
        text.extend_from_slice(&branch_name);
        options.onto_name = Some(text);
    } else if options.onto_name.is_none() {
        options.onto_name = options.upstream_name.clone();
    }
    let onto_name = options.onto_name.clone().unwrap_or_default();
    let branch_base;
    let onto_oid;
    if let Some(dotdot) = find_dotdot(&onto_name) {
        let left = if dotdot == 0 { &b"HEAD"[..] } else { &onto_name[..dotdot] };
        let right = if dotdot + 3 == onto_name.len() {
            &b"HEAD"[..]
        } else {
            &onto_name[dotdot + 3..]
        };
        let left_oid = resolve_commit(&names, odb, left)?;
        let right_oid = resolve_commit(&names, odb, right)?;
        let bases = match (left_oid, right_oid) {
            (Some(one), Some(two)) => merge_base(odb, repository, environment, directory, one, two)?,
            _ => Vec::new(),
        };
        if bases.len() != 1 {
            let mut text = b"'".to_vec();
            text.extend_from_slice(if options.keep_base {
                options.upstream_name.as_deref().unwrap_or_default()
            } else {
                &onto_name
            });
            text.extend_from_slice(if options.keep_base {
                b"': need exactly one merge base with branch"
            } else {
                b"': need exactly one merge base"
            });
            return Err(die(text));
        }
        onto_oid = bases[0];
        branch_base = onto_oid;
        options.onto = Some(onto_oid);
    } else {
        let Some(onto) = resolve_commit(&names, odb, &onto_name)? else {
            let mut text = b"Does not point to a valid commit '".to_vec();
            text.extend_from_slice(&onto_name);
            text.push(b'\'');
            return Err(die(text));
        };
        onto_oid = onto;
        options.onto = Some(onto);
        branch_base = fill_branch_base(
            odb,
            repository,
            environment,
            directory,
            onto,
            orig_head,
            hash,
        )?;
    }
    if options.keep_base && options.reapply_cherry_picks != 0 {
        options.upstream = options.onto;
    }
    if options.fork_point > 0
        && let Some(upstream_name) = &options.upstream_name
    {
        let mut walk = Walk::new(odb, repository, environment, directory);
        let fork = walk.fork_point(&names, refs, upstream_name, Some(orig_head))?;
        if let Some(fork) = fork {
            options.restrict_revision = Some(fork);
        }
    }
    let state_dir = repository.git_dir.join(&options.state_dir_name);
    let autostash_path = state_dir.join("autostash");
    if options.autostash {
        let mut no_strategies = NoStrategies;
        let mut replay = state::replay_options(options, &repository.config)?;
        let mut session = sequencer::open(
            repository,
            environment,
            odb,
            refs,
            directory,
            replay.clone(),
            &mut no_strategies,
            run.out,
            run.err,
        )?;
        state::create_autostash(&mut session, &autostash_path).map_err(Failure::into_error)?;
        let _ = &mut replay;
    }
    // Clean worktree check after the autostash.
    {
        let mut no_strategies = NoStrategies;
        let replay = state::replay_options(options, &repository.config)?;
        let mut session = sequencer::open(
            repository,
            environment,
            odb,
            refs,
            directory,
            replay,
            &mut no_strategies,
            run.out,
            run.err,
        )?;
        if state::worktree_dirty(
            &mut session,
            b"rebase",
            Some(b"Please commit or stash them."),
            true,
        )
        .map_err(Failure::into_error)?
        {
            let _ = cleanup_autostash(&mut run, options);
            return Err(Error::Status(1));
        }
    }

    if allow_preemptive_ff
        && can_fast_forward(
            odb,
            repository,
            environment,
            directory,
            onto_oid,
            options.upstream,
            options.restrict_revision,
            orig_head,
            branch_base,
        )?
    {
        if options.flags & options::FORCE == 0 {
            if let Some(switch_to) = &options.switch_to {
                let mut msg = options.reflog_action.clone();
                msg.extend_from_slice(b": checkout ");
                msg.extend_from_slice(switch_to);
                let reset_options = crate::reset::WorkingTreeOptions {
                    oid: Some(&orig_head),
                    branch: options.head_name.as_deref(),
                    head_msg: Some(&msg),
                    flags: crate::reset::WorkingTreeFlags {
                        run_post_checkout_hook: true,
                        update_head: true,
                        detach: options.head_name.is_none(),
                        ..Default::default()
                    },
                    ..Default::default()
                };
                if crate::reset::reset_working_tree(
                    repository,
                    environment,
                    odb,
                    refs,
                    directory,
                    &reset_options,
                )
                .is_err()
                {
                    let mut text = b"could not switch to ".to_vec();
                    text.extend_from_slice(switch_to);
                    let _ = cleanup_autostash(&mut run, options);
                    return Err(run.fail(&text));
                }
            }
            if options.flags & options::NO_QUIET != 0 {
                if branch_name == b"HEAD" && refs.read(b"HEAD")?.is_some() {
                    run.out(b"HEAD is up to date.\n");
                } else {
                    let mut text = b"Current branch ".to_vec();
                    text.extend_from_slice(&branch_name);
                    text.extend_from_slice(b" is up to date.\n");
                    run.out(&text);
                }
            }
            finish_rebase_state(&mut run, options)?;
            return Ok(0);
        } else if options.flags & options::NO_QUIET != 0 {
            if branch_name == b"HEAD" && refs.read(b"HEAD")?.is_some() {
                run.out(b"HEAD is up to date, rebase forced.\n");
            } else {
                let mut text = b"Current branch ".to_vec();
                text.extend_from_slice(&branch_name);
                text.extend_from_slice(b" is up to date, rebase forced.\n");
                run.out(&text);
            }
        }
    }

    if !options.ok_to_skip_pre_rebase {
        let mut arguments = Vec::new();
        if let Some(arg) = &options.upstream_arg {
            arguments.push(std::ffi::OsString::from(std::ffi::OsStr::from_bytes(arg)));
        }
        if let Some(arg) = &branch_arg {
            arguments.push(std::ffi::OsString::from(std::ffi::OsStr::from_bytes(arg)));
        }
        if run.run_hook("pre-rebase", &arguments)? != 0 {
            let _ = cleanup_autostash(&mut run, options);
            return Err(run.fail(b"The pre-rebase hook refused to rebase."));
        }
    }

    let status = run_merge_rebase(
        &mut run,
        options,
        strategies,
        branch_base,
        &branch_name,
    )?;
    if status != 0 {
        return Err(Error::Status(1));
    }
    Ok(0)
}

/// Upstream `move_to_original_branch`: points the original branch at the new history.
fn move_to_original_branch(
    session: &mut Session<'_, '_>,
    options: &Options,
    onto: &Oid,
) -> Result<()> {
    let Some(head_name) = options.head_name.clone() else {
        return Ok(());
    };
    let mut branch_text = head_name.clone();
    branch_text.extend_from_slice(b" onto ");
    branch_text.extend_from_slice(onto.to_string().as_bytes());
    let branch_msg = pick::reflog_message(session, Some(b"finish"), Some(&branch_text));
    let mut return_text = b"returning to ".to_vec();
    return_text.extend_from_slice(&head_name);
    let head_msg = pick::reflog_message(session, Some(b"finish"), Some(&return_text));
    let action = pick::reflog_base(session);
    let reset_options = crate::reset::WorkingTreeOptions {
        branch: Some(&head_name),
        branch_msg: Some(&branch_msg),
        head_msg: Some(&head_msg),
        default_reflog_action: Some(&action),
        flags: crate::reset::WorkingTreeFlags {
            refs_only: true,
            update_head: true,
            ..Default::default()
        },
        ..Default::default()
    };
    crate::reset::reset_working_tree(
        session.repository,
        session.environment,
        session.odb,
        session.refs,
        session.directory,
        &reset_options,
    )?;
    Ok(())
}

fn find_dotdot(text: &[u8]) -> Option<usize> {
    text.windows(3).position(|window| window == b"...")
}

fn branch_checked_out(
    repository: &Repository,
    environment: &crate::environment::Environment,
    directory: &Path,
    full: &[u8],
) -> Result<Option<Vec<u8>>> {
    let workspace = crate::reffilter::Workspace::open(repository, environment, directory)?;
    crate::branch::checked_out_path_ignoring_current(&workspace, full)
}

fn cleanup_autostash(run: &mut RebaseRun<'_, '_>, options: &Options) -> Result<()> {
    let autostash = state::state_path(run.repository, "autostash");
    if autostash.exists() {
        let replay = state::replay_options(options, &run.repository.config)?;
        let mut none = NoStrategies;
        {
            let mut session = sequencer::open(
                run.repository,
                run.environment,
                run.odb,
                run.refs,
                run.directory,
                replay,
                &mut none,
                run.out,
                run.err,
            )?;
            let _ = state::apply_autostash(&mut session, &autostash)
                .map_err(Failure::into_error)?;
        }
    }
    if state::merge_dir(run.repository).exists() {
        let _ = fs::remove_dir_all(state::merge_dir(run.repository));
    }
    if state::apply_dir(run.repository).is_dir() {
        let _ = fs::remove_dir_all(state::apply_dir(run.repository));
    }
    Ok(())
}

pub use ops::create_fake_root_pub as create_fake_root;
