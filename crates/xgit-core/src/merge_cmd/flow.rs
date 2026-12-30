//! The order of operations of `git merge` after options are read.

use std::ffi::OsStr;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::PathBuf;

use crate::commit::{self, CleanupMode};
use crate::config::Config;
use crate::convert::CheckoutMetadata;
use crate::error::message;
use crate::help;
use crate::ident::{self, IdentFlags};
use crate::index::{FullIndex, Index, Stage, Worktree, WritePolicy};
use crate::lockfile::Lock;
use crate::object::ObjectKind;
use crate::oid::Oid;
use crate::refs::{LogPolicy, NewValue, RefUpdate, Resolution, SymbolicPolicy, UpdateContext};
use crate::revwalk::Walk;
use crate::stripspace;
use crate::unpack_trees::{Merge, UnpackOptions, unpack_trees_with_metadata};
use crate::{Error, Result};

use super::commit as merging;
use super::message as merge_message;
use super::state;
use super::strategy;
use super::{FastForward, Session};

fn resolve_head_commit(session: &Session<'_, '_>) -> Result<Option<Oid>> {
    match session.refs.resolve(b"HEAD")? {
        Resolution::Found { oid, .. } if !oid.is_null() => {
            let Some(object) = session.odb.read(&oid)? else {
                return Err(Error::fatal("could not read HEAD commit"));
            };
            if object.kind != ObjectKind::Commit {
                return Err(Error::fatal("could not parse HEAD commit"));
            }
            Ok(Some(oid))
        }
        _ => Ok(None),
    }
}

fn index_has_unmerged(session: &Session<'_, '_>) -> Result<bool> {
    let path = session.index_path.clone();
    if !path.exists() {
        return Ok(false);
    }
    let index = Index::read_with_sparsity(
        session.repository,
        session.environment,
        session.odb,
        &path,
        FullIndex::NotRequired,
    )?;
    Ok(index.entries().iter().any(|entry| entry.stage != Stage::Merged))
}

fn resolve_conflict_message(session: &Session<'_, '_>, action: &str, refname: &str) -> Vec<u8> {
    let mut text = b"You have not concluded your ".to_vec();
    text.extend_from_slice(action.as_bytes());
    text.extend_from_slice(b" (");
    text.extend_from_slice(refname.as_bytes());
    text.extend_from_slice(b" exists).");
    if session.advice_enabled(crate::advice::Topic::ResolveConflict) {
        text.extend_from_slice(b"\nPlease, commit your changes before you merge.");
    }
    text
}

fn die_resolve_conflict(session: &mut Session<'_, '_>) -> Result<u8> {
    let advice = crate::advice::Advice::load(session.environment, &session.repository.config)?;
    session.odb.notices().error("Merging is not possible because you have unmerged files.");
    if advice.is_enabled(crate::advice::Topic::ResolveConflict) {
        advice.advise(
            b"Fix them up in the work tree, and then use 'git add/rm <file>'\nas appropriate to mark resolution and make a commit.\n",
            session.odb.notices(),
        );
    }
    Err(Error::fatal("Exiting because of an unresolved conflict."))
}

fn config_strings(config: &Config, key: &[u8]) -> Result<Vec<Vec<u8>>> {
    let mut values = Vec::new();
    for entry in config.entries() {
        if entry.key == key {
            values.push(entry.string()?.to_vec());
        }
    }
    Ok(values)
}

fn config_string(config: &Config, key: &[u8]) -> Result<Option<Vec<u8>>> {
    let mut found = None;
    for entry in config.entries() {
        if entry.key == key {
            found = Some(entry.string()?.to_vec());
        }
    }
    Ok(found)
}

/// Maps `branch.<name>.merge` values through `remote.<remote>.fetch` to refs in this repo.
fn branch_upstream_refs(config: &Config, branch: &[u8]) -> Result<Option<Vec<Vec<u8>>>> {
    let mut remote_key = b"branch.".to_vec();
    remote_key.extend_from_slice(branch);
    remote_key.extend_from_slice(b".remote");
    let Some(remote) = config_string(config, &remote_key)? else { return Ok(None) };
    let mut merge_key = b"branch.".to_vec();
    merge_key.extend_from_slice(branch);
    merge_key.extend_from_slice(b".merge");
    let merge_values = config_strings(config, &merge_key)?;
    if merge_values.is_empty() {
        return Err(Error::fatal("No default upstream defined for the current branch."));
    }
    let mut refs_out = Vec::new();
    for src in merge_values {
        if remote == b"." {
            refs_out.push(src);
            continue;
        }
        let mut fetch_key = b"remote.".to_vec();
        fetch_key.extend_from_slice(&remote);
        fetch_key.extend_from_slice(b".fetch");
        let mut fetch_values = config_strings(config, &fetch_key)?;
        if fetch_values.is_empty() {
            fetch_key = fetch_key.clone();
        }
        let mut mapped = None;
        for spec in fetch_values.drain(..) {
            let spec = spec.strip_prefix(b"+").unwrap_or(&spec);
            let Some((from, to)) = split_once(&spec, b":") else { continue };
            if let Some(from_base) = from.strip_suffix(b"*")
                && let Some(src_rest) = src.strip_prefix(from_base)
                && let Some(to_base) = to.strip_suffix(b"*")
            {
                let mut dst = to_base.to_vec();
                dst.extend_from_slice(src_rest);
                mapped = Some(dst);
                break;
            }
            if from == src {
                mapped = Some(to.to_vec());
                break;
            }
        }
        match mapped {
            Some(dst) => refs_out.push(dst),
            None => {
                let text = message([
                    &"No remote-tracking branch for " as _,
                    &src as _,
                    &" from " as _,
                    &remote as _,
                ]);
                return Err(Error::Fatal(text));
            }
        }
    }
    Ok(Some(refs_out))
}

fn split_once<'a>(text: &'a [u8], sep: &[u8]) -> Option<(&'a [u8], &'a [u8])> {
    let at = text.windows(sep.len()).position(|window| window == sep)?;
    Some((&text[..at], &text[at + sep.len()..]))
}

fn setup_with_upstream(session: &Session<'_, '_>) -> Result<Vec<Vec<u8>>> {
    let branch = super::current_branch(session.refs)?
        .ok_or_else(|| Error::fatal("No current branch."))?;
    let refs = branch_upstream_refs(&session.repository.config, &branch)?
        .ok_or_else(|| Error::fatal("No remote for the current branch."))?;
    Ok(refs)
}

struct StrategyAttrs {
    no_fast_forward: bool,
    no_trivial: bool,
}

fn strategy_attrs(name: &[u8]) -> Option<StrategyAttrs> {
    match name {
        b"recursive" => Some(StrategyAttrs { no_fast_forward: false, no_trivial: true }),
        b"octopus" => Some(StrategyAttrs { no_fast_forward: false, no_trivial: false }),
        b"ort" => Some(StrategyAttrs { no_fast_forward: false, no_trivial: true }),
        b"resolve" => Some(StrategyAttrs { no_fast_forward: false, no_trivial: false }),
        b"ours" => Some(StrategyAttrs { no_fast_forward: true, no_trivial: true }),
        b"subtree" => Some(StrategyAttrs { no_fast_forward: true, no_trivial: true }),
        _ => None,
    }
}

/// Upstream `get_strategy`'s command list: `git-merge-*` in the exec path and on `$PATH`,
/// keeping only the compiled strategies in the main list.
fn strategy_commands(session: &Session<'_, '_>) -> Result<help::CommandNames> {
    let exec_path = match session.environment.get("GIT_EXEC_PATH").filter(|path| !path.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => {
            let path = help::installation_path("libexec/git-core")?;
            PathBuf::from(std::ffi::OsString::from_vec(path))
        }
    };
    let mut commands = help::load_command_list(session.environment, Some(&exec_path), b"git-merge-");
    commands.main.retain(|name| strategy_attrs(name).is_some());
    Ok(commands)
}

fn fail_unknown_strategy(
    session: &mut Session<'_, '_>,
    name: &[u8],
    commands: &help::CommandNames,
) -> Result<u8> {
    let mut text = b"Could not find merge strategy '".to_vec();
    text.extend_from_slice(name);
    text.extend_from_slice(b"'.\nAvailable strategies are:");
    for strategy in &commands.main {
        text.push(b' ');
        text.extend_from_slice(strategy);
    }
    text.extend_from_slice(b".\n");
    if !commands.other.is_empty() {
        text.extend_from_slice(b"Available custom strategies are:");
        for strategy in &commands.other {
            text.push(b' ');
            text.extend_from_slice(strategy);
        }
        text.extend_from_slice(b".\n");
    }
    session.write_err(&text)?;
    Ok(1)
}

fn add_strategies(
    configured: Option<&Vec<u8>>,
    multiple: bool,
    strategies: &mut Vec<Vec<u8>>,
) -> Result<()> {
    if let Some(list) = configured {
        let mut parts = list.split(|&byte| byte == b' ').filter(|part| !part.is_empty());
        if let Some(first) = parts.next() {
            strategies.push(first.to_vec());
        }
        for part in parts {
            strategies.push(part.to_vec());
        }
        return Ok(());
    }
    if multiple {
        strategies.push(b"octopus".to_vec());
    } else {
        strategies.push(b"ort".to_vec());
    }
    Ok(())
}

fn print_up_to_date(session: &mut Session<'_, '_>) -> Result<u8> {
    if session.options.verbosity >= 0 {
        if session.options.squash {
            session.write_out(b"Already up to date. (nothing to squash)\n")?;
        } else {
            session.write_out(b"Already up to date.\n")?;
        }
    }
    state::remove_merge_branch_state(session, true)?;
    Ok(0)
}

fn update_orig_head(session: &mut Session<'_, '_>, head: Oid) -> Result<()> {
    let update = RefUpdate {
        name: b"ORIG_HEAD".to_vec(),
        new: Some(NewValue::Oid(head)),
        old: None,
        symbolic: SymbolicPolicy::Replace,
        log: LogPolicy::Configured,
        message: b"updating ORIG_HEAD".to_vec(),
    };
    let context = UpdateContext {
        repository: session.repository,
        environment: session.environment,
        odb: session.odb,
    };
    session.refs.update(vec![update], &context)?;
    Ok(())
}

/// Upstream `read_tree_trivial`: a three-way merge of the index that only accepts trivial
/// resolutions.
fn read_tree_trivial(
    session: &mut Session<'_, '_>,
    base: Oid,
    head: Oid,
    remote: Oid,
) -> Result<bool> {
    let base_tree = session.tree_of_commit(&base)?;
    let head_tree = session.tree_of_commit(&head)?;
    let remote_tree = session.tree_of_commit(&remote)?;
    let settings = crate::index::Settings::from_config(&session.repository.config)?;
    let mut index = Index::read_with_sparsity(
        session.repository,
        session.environment,
        session.odb,
        &session.index_path,
        FullIndex::NotRequired,
    )?;
    let policy = WritePolicy::load(
        session.repository,
        session.environment,
        OsStr::from_bytes(b""),
        session.odb.notices(),
    )?;
    let lock = Lock::acquire(&session.index_path, policy.lock_options())?;
    policy.prepare(&mut index)?;
    let options = UnpackOptions {
        merge: true,
        update: true,
        preserve_ignored: false,
        trivial_merges_only: true,
        verbose_update: false,
        head_idx: 2,
        kind: Merge::ThreeWay,
        ..UnpackOptions::default()
    };
    let metadata = CheckoutMetadata { ref_name: None, treeish: Some(remote), blob: None };
    let directory = session.repository.work_tree.as_deref().unwrap_or(session.directory);
    let shadow = crate::checkout::without_submodule_recurse(session.repository, session.environment, directory)?;
    let repository = shadow.as_ref().unwrap_or(session.repository);
    if unpack_trees_with_metadata(
        repository,
        session.environment,
        session.odb,
        &mut index,
        &[base_tree, head_tree, remote_tree],
        &options,
        &settings,
        metadata,
    )
    .is_err()
    {
        // A failed trivial attempt only declines the shortcut; the strategies follow.
        drop(lock);
        return Ok(false);
    }
    policy.mark_worktree_updated();
    let worktree = Worktree::open(session.repository, session.environment, session.odb)?;
    index.write(lock, &policy, &worktree, session.odb.notices(), || {
        Error::fatal("unable to write new index file")
    })?;
    Ok(true)
}

fn suggest_conflicts(session: &mut Session<'_, '_>) -> Result<u8> {
    let cleanup = commit::cleanup_mode(session.options.cleanup_arg.as_deref(), true)?;
    let comment_line = session.comment_line.clone();
    let path = session.repository.git_dir.join("MERGE_MSG");
    // A missing MERGE_MSG is an empty starting file, as upstream's append mode creates it.
    let existing = std::fs::read(&path).unwrap_or_default();
    let mut hint = Vec::new();
    if cleanup == CleanupMode::Scissors {
        hint.push(b'\n');
        commit::append_cut_line(&mut hint, &comment_line);
        hint.extend_from_slice(&comment_line);
    }
    hint.push(b'\n');
    hint.extend_from_slice(&stripspace::comment(b"Conflicts:\n", &comment_line));
    let index = Index::read_with_sparsity(
        session.repository,
        session.environment,
        session.odb,
        &session.index_path,
        FullIndex::NotRequired,
    )?;
    let mut seen: Option<&[u8]> = None;
    for entry in index.entries() {
        if entry.stage == Stage::Merged {
            continue;
        }
        if seen == Some(entry.path.as_slice()) {
            continue;
        }
        seen = Some(entry.path.as_slice());
        let mut line = b"\t".to_vec();
        line.extend_from_slice(&entry.path);
        line.push(b'\n');
        hint.extend_from_slice(&stripspace::comment(&line, &comment_line));
    }
    let mut combined = existing;
    combined.extend_from_slice(&hint);
    state::write_file(&path, &combined)?;

    let flags = crate::rerere::Flags {
        autoupdate: session.options.allow_rerere_auto,
        ..crate::rerere::Flags::default()
    };
    let mut rerere_index = Index::read_with_sparsity(
        session.repository,
        session.environment,
        session.odb,
        &session.index_path,
        FullIndex::NotRequired,
    )?;
    let repository = session.repository;
    let environment = session.environment;
    let odb = session.odb;
    let directory = session.directory;
    let result = crate::rerere::repo_rerere(
        repository,
        environment,
        odb,
        &mut rerere_index,
        directory,
        flags,
        session.err,
    );
    result?;
    session.write_out(b"Automatic merge failed; fix conflicts and then commit the result.\n")?;
    Ok(1)
}

pub(crate) fn run(session: &mut Session<'_, '_>, arguments: &[Vec<u8>]) -> Result<u8> {
    let head_commit = resolve_head_commit(session)?;
    if index_has_unmerged(session)? {
        return die_resolve_conflict(session);
    }
    if session.repository.git_dir.join("MERGE_HEAD").exists() {
        return Err(Error::Fatal(resolve_conflict_message(session, "merge", "MERGE_HEAD")));
    }
    if session.refs.read(b"CHERRY_PICK_HEAD")?.is_some() {
        return Err(Error::Fatal(resolve_conflict_message(session, "cherry-pick", "CHERRY_PICK_HEAD")));
    }

    let mut args: Vec<Vec<u8>> = arguments.to_vec();
    if args.is_empty() {
        if session.settings.default_to_upstream {
            args = setup_with_upstream(session)?;
        } else {
            return Err(Error::fatal(
                "No commit specified and merge.defaultToUpstream not set.",
            ));
        }
    } else if args.len() == 1 && args[0] == b"-" {
        args[0] = b"@{-1}".to_vec();
    }
    if args.is_empty() {
        return Err(Error::Status(129));
    }

    if head_commit.is_none() {
        if session.options.squash {
            return Err(Error::fatal("Squash commit into empty head not supported yet"));
        }
        if session.options.fast_forward == FastForward::No {
            return Err(Error::fatal(
                "Non-fast-forward commit does not make sense into an empty head",
            ));
        }
        let (remotes, _) = merge_message::collect_parents(session, None, &args, false)?;
        if remotes.is_empty() {
            let text = message([
                &args[0] as _,
                &" - not something we can merge" as _,
            ]);
            return Err(Error::Fatal(text));
        }
        if remotes.len() > 1 {
            return Err(Error::fatal("Can merge only exactly one commit into empty head"));
        }
        if session.options.verify_signatures {
            merge_message::verify_merge_signature(session, &remotes[0], session.settings.check_trust_level)?;
        }
        state::read_empty(session, &remotes[0].commit)?;
        let update = RefUpdate {
            name: b"HEAD".to_vec(),
            new: Some(NewValue::Oid(remotes[0].commit)),
            old: None,
            symbolic: SymbolicPolicy::Follow,
            log: LogPolicy::Configured,
            message: b"initial pull".to_vec(),
        };
        let context = UpdateContext {
            repository: session.repository,
            environment: session.environment,
            odb: session.odb,
        };
        session.refs.update(vec![update], &context)?;
        return Ok(0);
    }
    let head = head_commit.unwrap();

    let (remotes, head_subsumed) = merge_message::collect_parents(session, Some(head), &args, true)?;
    if session.options.verify_signatures {
        for remote in &remotes {
            merge_message::verify_merge_signature(session, remote, session.settings.check_trust_level)?;
        }
    }
    let mut reflog_action = b"merge".to_vec();
    for remote in &remotes {
        reflog_action.push(b' ');
        reflog_action.extend_from_slice(&remote.name);
    }
    if session.child_environment.get("GIT_REFLOG_ACTION").is_none() {
        session.child_environment.set(
            "GIT_REFLOG_ACTION",
            std::ffi::OsString::from_vec(reflog_action.clone()),
        );
    }
    for remote in &remotes {
        let mut key = b"GITHEAD_".to_vec();
        key.extend_from_slice(remote.commit.to_string().as_bytes());
        session.child_environment.set(
            std::str::from_utf8(&key).unwrap_or(""),
            std::ffi::OsString::from_vec(remote.name.clone()),
        );
    }

    let mut strategies: Vec<Vec<u8>> = Vec::new();
    if session.options.strategies.is_empty() {
        if !remotes.is_empty() {
            let configured = if remotes.len() == 1 {
                session.settings.pull_twohead.clone()
            } else {
                session.settings.pull_octopus.clone()
            };
            add_strategies(configured.as_ref(), remotes.len() > 1, &mut strategies)?;
        }
    } else {
        strategies = session.options.strategies.clone();
    }
    if strategies.iter().any(|name| strategy_attrs(name).is_none()) {
        let commands = strategy_commands(session)?;
        for name in &strategies {
            if strategy_attrs(name).is_some() {
                continue;
            }
            let known = commands.main.iter().any(|command| command == name)
                || commands.other.iter().any(|command| command == name);
            if !known {
                return fail_unknown_strategy(session, name, &commands);
            }
        }
    }
    let mut allow_trivial = true;
    for name in &strategies {
        let attrs = strategy_attrs(name).unwrap_or(StrategyAttrs {
            no_fast_forward: false,
            no_trivial: true,
        });
        if attrs.no_fast_forward {
            session.options.fast_forward = FastForward::No;
        }
        if attrs.no_trivial {
            allow_trivial = false;
        }
    }

    for remote in &remotes {
        if session.options.fast_forward != FastForward::Only
            && merge_message::merging_a_throwaway_tag(session, remote)?
        {
            session.options.fast_forward = FastForward::No;
        }
    }

    let mut common: Vec<Oid> = Vec::new();
    if remotes.len() == 1 {
        let mut walk = Walk::new(
            session.odb,
            session.repository,
            session.environment,
            session.directory,
        );
        common = walk.merge_bases(head, remotes[0].commit)?;
    } else if remotes.len() > 1 {
        let mut walk = Walk::new(
            session.odb,
            session.repository,
            session.environment,
            session.directory,
        );
        let mut commits = vec![head];
        for remote in &remotes {
            commits.push(remote.commit);
        }
        common = walk.octopus_merge_bases(&commits)?;
    }

    update_orig_head(session, head)?;

    if !remotes.is_empty() && common.is_empty() && !session.options.allow_unrelated {
        return Err(Error::fatal("refusing to merge unrelated histories"));
    }
    if remotes.is_empty()
        || (remotes.len() == 1 && common.len() == 1 && common[0] == remotes[0].commit)
    {
        return print_up_to_date(session);
    }

    let head_tree = session.tree_of_commit(&head)?;
    let head_abbrev = session
        .names
        .abbreviate(&head, Some(crate::diff::DEFAULT_ABBREV))?;

    if session.options.fast_forward != FastForward::No
        && remotes.len() == 1
        && common.len() == 1
        && common[0] == head
    {
        let msg: &[u8] = if session.options.have_message {
            b"Fast-forward (no commit created; -m option ignored)"
        } else {
            b"Fast-forward"
        };
        if session.options.verbosity >= 0 {
            let remote_abbrev = session
                .names
                .abbreviate(&remotes[0].commit, Some(crate::diff::DEFAULT_ABBREV))?;
            let mut line = b"Updating ".to_vec();
            line.extend_from_slice(&head_abbrev);
            line.extend_from_slice(b"..");
            line.extend_from_slice(&remote_abbrev);
            line.push(b'\n');
            session.write_out(&line)?;
        }
        if session.options.autostash {
            state::create_autostash_ref(session)?;
        }
        let commit = remotes[0].commit;
        if !strategy::checkout_fast_forward(session, head, commit)? {
            state::apply_autostash_ref(session)?;
            return Ok(1);
        }
        merging::finish(session, head, &remotes, Some(commit), Some(msg))?;
        state::remove_merge_branch_state(session, true)?;
        return Ok(0);
    }

    if remotes.len() == 1 && common.len() == 1 && session.options.option_commit != 0 {
        if allow_trivial && session.options.fast_forward != FastForward::Only {
            strategy::refresh_index_and_write(session)?;
            let changed = strategy::index_changes(session, &head_tree)?;
            if !changed.is_empty() {
                strategy::print_local_changes(session, &changed)?;
                return Ok(2);
            }
            let _ = ident::committer_info(session.environment, &session.ident_settings, IdentFlags::STRICT)
                .map_err(ident::report_failure)?;
            session.write_out(b"Trying really trivial in-index merge...\n")?;
            if read_tree_trivial(session, common[0], head, remotes[0].commit)? {
                return merging::merge_trivial(session, head, &remotes);
            }
            session.write_out(b"Nope.\n")?;
        }
    } else if remotes.len() > 1 {
        let mut walk = Walk::new(
            session.odb,
            session.repository,
            session.environment,
            session.directory,
        );
        let mut up_to_date = true;
        for remote in &remotes {
            if !walk.is_ancestor(remote.commit, head)? {
                up_to_date = false;
                break;
            }
        }
        if up_to_date {
            return print_up_to_date(session);
        }
    }

    if session.options.fast_forward == FastForward::Only {
        return Err(Error::fatal("Not possible to fast-forward, aborting."));
    }
    if session.options.autostash {
        state::create_autostash_ref(session)?;
    }
    let _ = ident::committer_info(session.environment, &session.ident_settings, IdentFlags::STRICT)
        .map_err(ident::report_failure)?;
    let stash = state::save_state(session)?;

    let mut merge_was_ok = false;
    let mut best: Option<(usize, usize, Vec<u8>)> = None;
    let mut wt_strategy: Option<Vec<u8>> = None;
    let mut last_index = 0usize;
    for (index, name) in strategies.iter().enumerate() {
        last_index = index;
        if index > 0 {
            session.write_out(b"Rewinding the tree to pristine...\n")?;
            state::restore_state(session, &head, stash.as_ref())?;
        }
        if strategies.len() != 1 {
            let mut line = b"Trying merge strategy ".to_vec();
            line.extend_from_slice(name);
            line.extend_from_slice(b"...\n");
            session.write_out(&line)?;
        }
        wt_strategy = Some(name.clone());
        let result = strategy::run(session, name, &common, head, head_tree, &remotes)?;
        let ret = result.code();
        if ret < 2 {
            if ret == 0 {
                merge_was_ok = true;
                best = Some((0, index, name.clone()));
                break;
            }
            let measure = if strategies.len() > 1 {
                result.measure().unwrap_or(0)
            } else {
                0
            };
            if best.as_ref().is_none_or(|(best_measure, _, _)| measure <= *best_measure) {
                best = Some((measure, index, name.clone()));
            }
        }
    }

    if merge_was_ok && session.options.option_commit != 0 {
        let wt = wt_strategy.unwrap_or_default();
        let status = merging::finish_automerge(session, head, head_subsumed, &remotes, &wt)?;
        state::clear_saved_state(session);
        return Ok(status);
    }

    let Some((_, best_index, best_name)) = best else {
        state::restore_state(session, &head, stash.as_ref())?;
        if strategies.len() > 1 {
            session.write_err(b"No merge strategy handled the merge.\n")?;
        } else {
            let mut line = b"Merge with strategy ".to_vec();
            line.extend_from_slice(strategies.first().map(Vec::as_slice).unwrap_or(b""));
            line.extend_from_slice(b" failed.\n");
            session.write_err(&line)?;
        }
        state::apply_autostash_ref(session)?;
        state::clear_saved_state(session);
        return Ok(2);
    };
    if best_index != last_index {
        session.write_out(b"Rewinding the tree to pristine...\n")?;
        state::restore_state(session, &head, stash.as_ref())?;
        let mut line = b"Using the ".to_vec();
        line.extend_from_slice(&best_name);
        line.extend_from_slice(b" strategy to prepare resolving by hand.\n");
        session.write_out(&line)?;
        strategy::run(session, &best_name, &common, head, head_tree, &remotes)?;
    }

    if session.options.squash {
        merging::finish(session, head, &remotes, None, None)?;
    } else {
        state::write_merge_state(session, &remotes)?;
    }
    if merge_was_ok {
        session.write_err(b"Automatic merge went well; stopped before committing as requested\n")?;
    } else {
        suggest_conflicts(session)?;
    }
    if session.options.autostash {
        session.write_out(b"When finished, apply stashed changes with `git stash pop`\n")?;
    }
    state::clear_saved_state(session);
    Ok(if merge_was_ok { 0 } else { 1 })
}
