use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::advice::{Advice, Topic};
use crate::branch::{self, Settings as BranchSettings, Track};
use crate::config::split_key;
use crate::environment::Environment;
use crate::error::message;
use crate::hooks::{self, Hooks, Place, RunOptions};
use crate::object::ObjectKind;
use crate::object_name::branch_ref;
use crate::odb::Notices;
use crate::oid::{HashKind, Oid};
use crate::refs::{
    LogPolicy, NewValue, OldValue, RefUpdate, Refs, Resolution, SymbolicPolicy, Target, UpdateContext,
};
use crate::reffilter::Workspace;
use crate::refspec::{Refspec, RefspecItem};
use crate::repository::{Discovery, Repository};
use crate::{Error, Result};

use super::fs::{
    bytes, is_empty_dir, path_from, remove_recursively,
    sanitize_refname_component, worktree_basename,
};
use super::linking::write_worktree_linking_files;
use super::list::{get_worktrees, Worktree};

pub struct AddOptions {
    pub force: u32,
    pub detach: bool,
    pub quiet: bool,
    pub checkout: bool,
    pub orphan: bool,
    pub relative_paths: bool,
    pub cow: bool,
    pub keep_locked: Option<Vec<u8>>,
}

pub struct AddArgs {
    pub path: Vec<u8>,
    pub branch_arg: Option<Vec<u8>>,
    pub new_branch: Option<Vec<u8>>,
    pub new_branch_force: Option<Vec<u8>>,
    pub opt_track: Option<Vec<u8>>,
    pub guess_remote: bool,
    pub lock_flag: bool,
    pub lock_reason: Option<Vec<u8>>,
    pub options: AddOptions,
}

struct TrackingName {
    dst_ref: Option<Vec<u8>>,
    oid: Option<Oid>,
    matches: usize,
    remote_names: Vec<Vec<u8>>,
}

struct Remote {
    name: Vec<u8>,
    fetch: Refspec,
}

fn configured_remotes(config: &crate::config::Config, hash: HashKind) -> Result<Vec<Remote>> {
    let mut found: Vec<Remote> = Vec::new();
    for entry in config.entries() {
        let Some((Some(name), key)) = split_key(&entry.key, "remote") else { continue };
        if name.is_empty() || name.first() == Some(&b'/') {
            continue;
        }
        let index = match found.iter().position(|remote| remote.name == name) {
            Some(index) => index,
            None => {
                found.push(Remote { name: name.to_vec(), fetch: Refspec::new_fetch(hash) });
                found.len() - 1
            }
        };
        if key.eq_ignore_ascii_case(b"fetch") {
            found[index].fetch.append(entry.string()?)?;
        }
    }
    Ok(found)
}

fn unique_tracking_name(
    workspace: &Workspace<'_>,
    name: &[u8],
    dwim_remotes: bool,
) -> Result<TrackingName> {
    let config = &workspace.repository.config;
    let hash = workspace.repository.format.hash;
    let default_remote = config.string("checkout.defaultremote")?.map(<[u8]>::to_vec);
    let src_ref = [b"refs/heads/".as_slice(), name].concat();
    let mut result = TrackingName { dst_ref: None, oid: None, matches: 0, remote_names: Vec::new() };
    let mut default_dst: Option<(Vec<u8>, Oid)> = None;
    for remote in configured_remotes(config, hash)? {
        let mut query = RefspecItem::query(Some(src_ref.clone()), None);
        if !remote.fetch.find_match(&mut query)? {
            continue;
        }
        let Some(dst) = query.dst else { continue };
        let Resolution::Found { oid, .. } = workspace.refs().resolve(&dst)? else { continue };
        result.matches += 1;
        if dwim_remotes {
            result.remote_names.push(remote.name.clone());
        }
        if default_remote.as_deref() == Some(remote.name.as_slice()) {
            default_dst = Some((dst.clone(), oid));
        }
        if result.dst_ref.is_none() {
            result.dst_ref = Some(dst);
            result.oid = Some(oid);
        }
    }
    if result.matches == 1 {
        return Ok(result);
    }
    result.dst_ref = None;
    result.oid = None;
    if let Some((dst, oid)) = default_dst {
        result.dst_ref = Some(dst);
        result.oid = Some(oid);
    }
    Ok(result)
}

fn lookup_commit(workspace: &Workspace<'_>, name: &[u8]) -> Result<Option<(Oid, Oid)>> {
    let Some(oid) = workspace.resolve_oid(name)? else { return Ok(None) };
    let Some(commit) = workspace.peel_to_commit(oid, true)? else { return Ok(None) };
    let Some(parsed) = workspace.odb().commit(&commit)? else { return Ok(None) };
    Ok(Some((commit, parsed.tree)))
}

fn ref_exists(refs: &Refs, name: &[u8]) -> Result<bool> {
    Ok(matches!(refs.resolve(name)?, Resolution::Found { .. }))
}

fn die_if_checked_out(workspace: &Workspace<'_>, target: &[u8]) -> Result<()> {
    let entries = get_worktrees(workspace.repository, workspace.refs())?;
    for wt in &entries {
        if wt.is_bare {
            continue;
        }
        if is_shared_head(wt, workspace.repository, target) {
            let short = target.strip_prefix(b"refs/heads/").unwrap_or(target);
            return Err(Error::Fatal(message([
                &"'" as _,
                &short as _,
                &"' is already used by worktree at '" as _,
                &wt.path.as_slice() as _,
                &"'" as _,
            ])));
        }
    }
    Ok(())
}

fn state_branch(git_dir: &Path, relative: &str) -> Option<Vec<u8>> {
    let text = fs::read(git_dir.join(relative)).ok()?;
    let mut value = super::fs::trim_newlines(&text);
    while value.ends_with(b"\n") {
        value = &value[..value.len() - 1];
    }
    if value.is_empty() {
        return None;
    }
    if let Some(branch) = value.strip_prefix(b"refs/heads/") {
        return Some(branch.to_vec());
    }
    if value.starts_with(b"refs/") {
        return Some(value.to_vec());
    }
    if value == b"detached HEAD" {
        return None;
    }
    Some(value.to_vec())
}

fn being_rebased(wt: &Worktree, repository: &Repository) -> Option<Vec<u8>> {
    let dir = wt.git_dir(repository);
    if dir.join("rebase-apply").exists() {
        if dir.join("rebase-apply/applying").exists() {
            return None;
        }
        return state_branch(&dir, "rebase-apply/head-name");
    }
    if dir.join("rebase-merge").exists() {
        return state_branch(&dir, "rebase-merge/head-name");
    }
    None
}

fn being_bisected(wt: &Worktree, repository: &Repository) -> Option<Vec<u8>> {
    let dir = wt.git_dir(repository);
    if !dir.join("BISECT_LOG").exists() {
        return None;
    }
    state_branch(&dir, "BISECT_START")
}

fn is_shared_head(wt: &Worktree, repository: &Repository, target: &[u8]) -> bool {
    if wt.is_bare {
        return false;
    }
    if wt.is_detached {
        if let Some(branch) = being_rebased(wt, repository) {
            let full = [b"refs/heads/".as_slice(), &branch].concat();
            if full == target {
                return true;
            }
        }
        if let Some(branch) = being_bisected(wt, repository) {
            let full = [b"refs/heads/".as_slice(), &branch].concat();
            if full == target {
                return true;
            }
        }
        return false;
    }
    wt.head_ref.as_deref() == Some(target)
}

fn can_use_local_refs(workspace: &Workspace<'_>, quiet: bool, err: &mut dyn std::io::Write) -> Result<bool> {
    let head_ok = match workspace.refs().resolve(b"HEAD")? {
        Resolution::Found { oid, .. } => !oid.is_null(),
        _ => false,
    };
    if head_ok {
        return Ok(true);
    }
    if !workspace.refs().list(b"refs/heads/")?.is_empty() {
        if !quiet {
            let _ = err.write_all(b"warning: HEAD points to an invalid (or orphaned) reference.\n\n");
        }
        return Ok(true);
    }
    Ok(false)
}

fn can_use_remote_refs(
    workspace: &Workspace<'_>,
    options: &AddOptions,
    guess_remote: bool,
    err: &mut dyn std::io::Write,
) -> Result<bool> {
    if !guess_remote {
        return Ok(false);
    }
    if !workspace.refs().list(b"refs/remotes/")?.is_empty() {
        return Ok(true);
    }
    if options.force == 0 {
        let config = &workspace.repository.config;
        let hash = workspace.repository.format.hash;
        let remotes = configured_remotes(config, hash)?;
        let has_url = |remote: &Remote| {
            config.entries().iter().any(|entry| {
                let Some((Some(name), key)) = split_key(&entry.key, "remote") else { return false };
                name == remote.name.as_slice()
                    && key.eq_ignore_ascii_case(b"url")
                    && entry.value.as_deref().is_some_and(|value| !value.is_empty())
            })
        };
        let current = current_branch(workspace)?;
        let mut chosen: Option<Vec<u8>> = None;
        if let Some(branch) = &current {
            let key = [b"branch.".as_slice(), branch, b".remote"].concat();
            if let Some(entry) = config.entries().iter().rev().find(|entry| entry.key == key) {
                chosen = Some(entry.string()?.to_vec());
            }
        }
        if chosen.is_none() && remotes.len() == 1 {
            chosen = Some(remotes[0].name.clone());
        }
        if chosen.is_none() {
            chosen = Some(b"origin".to_vec());
        }
        if let Some(name) = chosen {
            if remotes.iter().any(|remote| remote.name == name && has_url(remote)) {
                return Err(Error::fatal(
                    "No local or remote refs exist despite at least one remote\npresent, stopping; use 'add -f' to override or fetch a remote first",
                ));
            }
        }
    }
    let _ = err;
    Ok(false)
}

fn current_branch(workspace: &Workspace<'_>) -> Result<Option<Vec<u8>>> {
    match workspace.refs().read(b"HEAD")? {
        Some(Target::Symbolic(name)) => Ok(name.strip_prefix(b"refs/heads/").map(<[u8]>::to_vec)),
        _ => Ok(None),
    }
}

fn advice_if_enabled(
    workspace: &Workspace<'_>,
    topic: Topic,
    text: &[u8],
    err: &mut dyn std::io::Write,
) -> Result<()> {
    let advice = Advice::load(workspace.environment, &workspace.repository.config)?;
    if !advice.is_enabled(topic) {
        return Ok(());
    }
    let notices = Notices::default();
    advice.give(topic, text, &notices);
    let _ = notices.write_to(err);
    Ok(())
}

fn advise_disambiguating_remotes(
    workspace: &Workspace<'_>,
    path: &[u8],
    branch: &[u8],
    remote_names: &[Vec<u8>],
    err: &mut dyn std::io::Write,
) -> Result<()> {
    let mut text = b"Branch name '".to_vec();
    text.extend_from_slice(branch);
    text.extend_from_slice(b"' appears in multiple remotes:\n");
    for name in remote_names {
        text.extend_from_slice(b"  ");
        text.extend_from_slice(name);
        text.push(b'\n');
    }
    text.extend_from_slice(b"If you meant to create a worktree from a remote tracking branch on\n<remote>, you can do so by:\n\n    git worktree add -b ");
    text.extend_from_slice(branch);
    text.push(b' ');
    text.extend_from_slice(path);
    text.extend_from_slice(b" <remote>/");
    text.extend_from_slice(branch);
    text.extend_from_slice(
        b"\n\nIf you'd like to always prefer some remote, e.g. 'origin',\nconsider setting checkout.defaultRemote=origin in your config.",
    );
    advice_if_enabled(workspace, Topic::CheckoutAmbiguousRemoteBranchName, &text, err)
}

fn dwim_orphan(
    workspace: &Workspace<'_>,
    options: &AddOptions,
    opt_track: bool,
    remote: bool,
    guess_remote: bool,
    err: &mut dyn std::io::Write,
) -> Result<bool> {
    if can_use_local_refs(workspace, options.quiet, err)? {
        return Ok(false);
    }
    if remote && can_use_remote_refs(workspace, options, guess_remote, err)? {
        return Ok(false);
    }
    if !options.quiet {
        let _ = err.write_all(b"No possible source branch, inferring '--orphan'\n");
    }
    if opt_track {
        return Err(Error::fatal("options '--orphan' and '--track' cannot be used together"));
    }
    if !options.checkout {
        return Err(Error::fatal("options '--orphan' and '--no-checkout' cannot be used together"));
    }
    Ok(true)
}

fn dwim_branch(
    workspace: &Workspace<'_>,
    path: &[u8],
    guess_remote: bool,
    quiet: bool,
    err: &mut dyn std::io::Write,
) -> Result<(Option<Vec<u8>>, Option<Vec<u8>>)> {
    let branchname = worktree_basename(path);
    let checked = branch_ref(Some(workspace.refs()), &branchname)?;
    let exists = checked.is_valid && ref_exists(workspace.refs(), &checked.name)?;
    if exists {
        return Ok((Some(branchname), None));
    }
    if guess_remote {
        let tracking = unique_tracking_name(workspace, &branchname, true)?;
        if tracking.dst_ref.is_none() && tracking.matches > 1 {
            if !quiet {
                advise_disambiguating_remotes(workspace, path, &branchname, &tracking.remote_names, err)?;
            }
            return Err(Error::Fatal(message([
                &"'" as _,
                &branchname as _,
                &format!("' matched multiple ({}) remote tracking branches", tracking.matches) as _,
            ])));
        }
        return Ok((tracking.dst_ref, Some(branchname)));
    }
    Ok((None, Some(branchname)))
}

fn print_preparing_worktree_line(
    workspace: &Workspace<'_>,
    detach: bool,
    branch: &[u8],
    new_branch: Option<&[u8]>,
    force_new_branch: bool,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    let mut line = Vec::new();
    if force_new_branch {
        let name = new_branch.unwrap_or_default();
        match lookup_commit(workspace, name)? {
            None => {
                line.extend_from_slice(b"Preparing worktree (new branch '");
                line.extend_from_slice(name);
                line.extend_from_slice(b"')\n");
            }
            Some((commit, _)) => {
                line.extend_from_slice(b"Preparing worktree (resetting branch '");
                line.extend_from_slice(name);
                line.extend_from_slice(b"'; was at ");
                line.extend_from_slice(&workspace.names().abbreviate(&commit, None)?);
                line.extend_from_slice(b")\n");
            }
        }
    } else if let Some(name) = new_branch {
        line.extend_from_slice(b"Preparing worktree (new branch '");
        line.extend_from_slice(name);
        line.extend_from_slice(b"')\n");
    } else {
        let checked = branch_ref(Some(workspace.refs()), branch)?;
        if !detach && checked.is_valid && ref_exists(workspace.refs(), &checked.name)? {
            line.extend_from_slice(b"Preparing worktree (checking out '");
            line.extend_from_slice(branch);
            line.extend_from_slice(b"')\n");
        } else {
            let Some((commit, _)) = lookup_commit(workspace, branch)? else {
                return Err(Error::fatal("invalid reference"));
            };
            line.extend_from_slice(b"Preparing worktree (detached HEAD ");
            line.extend_from_slice(&workspace.names().abbreviate(&commit, None)?);
            line.extend_from_slice(b")\n");
        }
    }
    let _ = err.write_all(&line);
    Ok(())
}

fn parse_opt_track(opt_track: &[u8], default: Track) -> Result<Track> {
    match opt_track {
        b"--no-track" => Ok(Track::Never),
        b"--track" | b"--track=direct" => Ok(Track::Explicit),
        b"--track=inherit" => Ok(Track::Inherit),
        _ => {
            let mut text = b"option `--track' expects \"direct\" or \"inherit\"".to_vec();
            text.push(b'\n');
            Err(Error::Failed { message: text, status: 129 })
        }
    }
    .or_else(|error| {
        let _ = default;
        Err(error)
    })
}

fn prefix_path(prefix: &[u8], argument: &[u8]) -> Vec<u8> {
    if prefix.is_empty() || argument.first() == Some(&b'/') {
        return argument.to_vec();
    }
    [prefix, argument].concat()
}

pub fn add(
    workspace: &Workspace<'_>,
    prefix: &[u8],
    mut args: AddArgs,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    let refs = workspace.refs();
    let mut options = args.options;
    if u32::from(options.detach) + u32::from(args.new_branch.is_some()) + u32::from(args.new_branch_force.is_some()) > 1 {
        return Err(Error::fatal("options '-b', '-B', and '--detach' cannot be used together"));
    }
    if options.detach && options.orphan {
        return Err(Error::fatal("options '--orphan' and '--detach' cannot be used together"));
    }
    if options.orphan && args.opt_track.is_some() {
        return Err(Error::fatal("options '--orphan' and '--track' cannot be used together"));
    }
    if options.orphan && !options.checkout {
        return Err(Error::fatal("options '--orphan' and '--no-checkout' cannot be used together"));
    }
    if options.orphan && args.branch_arg.is_some() {
        return Err(Error::fatal("option '--orphan' and commit-ish cannot be used together"));
    }
    if args.lock_reason.is_some() && !args.lock_flag {
        return Err(Error::fatal("the option '--reason' requires '--lock'"));
    }
    if let Some(reason) = args.lock_reason.take() {
        options.keep_locked = Some(reason);
    } else if args.lock_flag {
        options.keep_locked = Some(b"added with --lock".to_vec());
    }
    let path = prefix_path(prefix, &args.path);
    let ac = 1 + usize::from(args.branch_arg.is_some());
    let mut branch = args.branch_arg.clone().unwrap_or_else(|| b"HEAD".to_vec());
    let used_new_branch_options = args.new_branch.is_some() || args.new_branch_force.is_some();
    let force_new_branch = args.new_branch_force.is_some();
    if branch == b"-" {
        branch = b"@{-1}".to_vec();
    }
    let mut new_branch = args.new_branch.clone();
    if let Some(force) = args.new_branch_force.clone() {
        new_branch = Some(force.clone());
        if options.force == 0 {
            let checked = branch_ref(Some(refs), &force)?;
            if checked.is_valid && ref_exists(refs, &checked.name)? {
                die_if_checked_out(workspace, &checked.name)?;
            }
        }
    }
    if options.orphan && new_branch.is_none() {
        new_branch = Some(worktree_basename(&path));
    } else if options.orphan {
    } else if options.detach {
        if branch == b"HEAD" {
            can_use_local_refs(workspace, options.quiet, err)?;
        }
    } else if ac < 2 && new_branch.is_some() {
        options.orphan = dwim_orphan(workspace, &options, args.opt_track.is_some(), false, args.guess_remote, err)?;
    } else if ac < 2 {
        let (existing, created) = dwim_branch(workspace, &path, args.guess_remote, options.quiet, err)?;
        if let Some(name) = &existing {
            branch = name.clone();
        }
        new_branch = created;
        options.orphan = existing.is_none()
            && dwim_orphan(workspace, &options, args.opt_track.is_some(), true, args.guess_remote, err)?;
    } else if ac == 2 && new_branch.is_some() {
        if branch == b"HEAD" {
            can_use_local_refs(workspace, options.quiet, err)?;
        }
    } else if ac == 2 {
        if lookup_commit(workspace, &branch)?.is_none() {
            let tracking = unique_tracking_name(workspace, &branch, false)?;
            if let Some(dst) = tracking.dst_ref {
                new_branch = Some(branch.clone());
                branch = dst;
            } else if tracking.matches > 1 {
                if !options.quiet {
                    advise_disambiguating_remotes(workspace, &path, &branch, &tracking.remote_names, err)?;
                }
                return Err(Error::Fatal(message([
                    &"'" as _,
                    &branch as _,
                    &format!("' matched multiple ({}) remote tracking branches", tracking.matches) as _,
                ])));
            }
        }
        if branch == b"HEAD" {
            can_use_local_refs(workspace, options.quiet, err)?;
        }
    }
    if !options.orphan && lookup_commit(workspace, &branch)?.is_none() {
        let attempt_hint = !options.quiet && ac < 2;
        if attempt_hint && used_new_branch_options {
            let name = new_branch.clone().unwrap_or_default();
            let mut text = b"If you meant to create a worktree containing a new unborn branch\n(branch with no commits) for this repository, you can do so\nusing the --orphan flag:\n\n    git worktree add --orphan -b ".to_vec();
            text.extend_from_slice(&name);
            text.push(b' ');
            text.extend_from_slice(&path);
            text.push(b'\n');
            advice_if_enabled(workspace, Topic::WorktreeAddOrphan, &text, err)?;
        } else if attempt_hint {
            let mut text = b"If you meant to create a worktree containing a new unborn branch\n(branch with no commits) for this repository, you can do so\nusing the --orphan flag:\n\n    git worktree add --orphan ".to_vec();
            text.extend_from_slice(&path);
            text.push(b'\n');
            advice_if_enabled(workspace, Topic::WorktreeAddOrphan, &text, err)?;
        }
        return Err(Error::Fatal(message([&"invalid reference: " as _, &branch as _])));
    }
    if !options.quiet {
        print_preparing_worktree_line(workspace, options.detach, &branch, new_branch.as_deref(), force_new_branch, err)?;
    }
    if options.orphan {
        branch = new_branch.clone().unwrap_or_default();
    } else if let Some(created) = new_branch.clone() {
        let settings = BranchSettings::load(&workspace.repository.config)?;
        let track = match args.opt_track.as_deref() {
            Some(raw) => parse_opt_track(raw, settings.track)?,
            None => settings.track,
        };
        let status = branch::create_branch(
            workspace,
            &created,
            &branch,
            force_new_branch,
            false,
            options.quiet,
            track,
            settings.auto_rebase,
            false,
            out,
            err,
        )?;
        if status != 0 {
            return Err(Error::Status(1));
        }
        branch = created;
    } else if args.opt_track.is_some() {
        return Err(Error::fatal("--[no-]track can only be used if a new branch is created"));
    }
    add_worktree(workspace, &path, &branch, &options, out, err)
}

struct Junk {
    git_dir: Option<PathBuf>,
    work_tree: Option<PathBuf>,
    active: bool,
}

impl Junk {
    fn new() -> Self {
        Self { git_dir: None, work_tree: None, active: false }
    }
}

impl Drop for Junk {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        if let Some(dir) = &self.git_dir {
            let _ = remove_recursively(dir);
        }
        if let Some(tree) = &self.work_tree {
            let _ = remove_recursively(tree);
        }
    }
}

fn check_candidate_path(
    workspace: &Workspace<'_>,
    path: &[u8],
    force: u32,
    cmd: &str,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    let path_obj = Path::new(OsStr::from_bytes(path));
    if super::fs::file_exists(path_obj) && !is_empty_dir(path_obj) {
        return Err(Error::Fatal(message([&"'" as _, &path as _, &"' already exists" as _])));
    }
    let entries = get_worktrees(workspace.repository, workspace.refs())?;
    let Some(wt) = super::list::find_by_path(&entries, path_obj) else { return Ok(()) };
    let locked = wt.lock_reason.is_some();
    if (!locked && force > 0) || (locked && force > 1) {
        let Some(id) = &wt.id else { return Ok(()) };
        if !super::ops::delete_git_dir(workspace.repository, id, err) {
            return Err(Error::Fatal(message([
                &"unusable worktree destination '" as _,
                &path as _,
                &"'" as _,
            ])));
        }
        return Ok(());
    }
    if locked {
        return Err(Error::Fatal(message([
            &"'" as _,
            &path as _,
            &"' is a missing but locked worktree;\nuse '" as _,
            &cmd as _,
            &" -f -f' to override, or 'unlock' and 'prune' or 'remove' to clear" as _,
        ])));
    }
    Err(Error::Fatal(message([
        &"'" as _,
        &path as _,
        &"' is a missing but already registered worktree;\nuse '" as _,
        &cmd as _,
        &" -f' to override, or 'prune' or 'remove' to clear" as _,
    ])))
}

fn create_leading(path: &Path, repository: &Repository) -> std::io::Result<()> {
    let sharing = crate::permissions::Sharing::from_config(&repository.config).unwrap_or(crate::permissions::Sharing::Umask);
    crate::repo::create_parents(path, sharing)
}

fn copy_sparse_checkout(workspace: &Workspace<'_>, wt_git_dir: &Path, err: &mut dyn std::io::Write) -> Result<()> {
    if workspace.repository.config.flag("core.sparsecheckout")? != Some(true) {
        return Ok(());
    }
    let from = workspace.repository.git_dir.join("info").join("sparse-checkout");
    if !from.exists() {
        return Ok(());
    }
    let to = wt_git_dir.join("info").join("sparse-checkout");
    if super::linking::copy_file_plain(&from, &to).is_err() {
        let text = message([
            &"failed to copy '" as _,
            &from.as_path() as _,
            &"' to '" as _,
            &to.as_path() as _,
            &"'; sparse-checkout may not work correctly" as _,
        ]);
        let _ = err.write_all(&[b"error: ".as_slice(), &text, b"\n"].concat());
    }
    Ok(())
}

fn copy_filtered_worktree_config(workspace: &Workspace<'_>, wt_git_dir: &Path, err: &mut dyn std::io::Write) -> Result<()> {
    if !workspace.repository.format.worktree_config {
        return Ok(());
    }
    let from = workspace.repository.git_dir.join("config.worktree");
    if !from.exists() {
        return Ok(());
    }
    let to = wt_git_dir.join("config.worktree");
    if super::linking::copy_file_plain(&from, &to).is_err() {
        let text = message([
            &"failed to copy worktree config from '" as _,
            &from.as_path() as _,
            &"' to '" as _,
            &to.as_path() as _,
            &"'" as _,
        ]);
        let _ = err.write_all(&[b"error: ".as_slice(), &text, b"\n"].concat());
        return Ok(());
    }
    let source = crate::config::Config::from_file(workspace.environment, &from, crate::config::Scope::Local)?;
    let notices = Notices::default();
    let options = crate::config::WriteOptions::new(workspace.environment, &workspace.repository.config)?;
    let name = Path::new("config.worktree");
    if source.flag("core.bare")? == Some(true) {
        let change = crate::config::Change {
            key: b"core.bare",
            value: None,
            pattern: crate::config::Pattern::Fixed(b"true"),
            comment: None,
            replace_all: true,
        };
        if crate::config::set_multivar(&to, name, &change, options, &notices).is_err() {
            let text = message([&"failed to unset 'core.bare' in '" as _, &to.as_path() as _, &"'" as _]);
            let _ = err.write_all(&[b"error: ".as_slice(), &text, b"\n"].concat());
        }
    }
    if source.get("core.worktree").is_some() {
        let change = crate::config::Change {
            key: b"core.worktree",
            value: None,
            pattern: crate::config::Pattern::Any,
            comment: None,
            replace_all: true,
        };
        if crate::config::set_multivar(&to, name, &change, options, &notices).is_err() {
            let text = message([&"failed to unset 'core.worktree' in '" as _, &to.as_path() as _, &"'" as _]);
            let _ = err.write_all(&[b"error: ".as_slice(), &text, b"\n"].concat());
        }
    }
    Ok(())
}

fn make_ref_storage(workspace: &Workspace<'_>, wt_git_dir: &Path) -> Result<()> {
    let repository = workspace.repository;
    let sharing = crate::permissions::Sharing::from_config(&repository.config)?;
    let notices = Notices::default();
    if let Some(location) = &repository.format.ref_location {
        let (_, shared) = repository.ref_directories()?;
        let id = wt_git_dir.file_name().ok_or_else(|| Error::fatal("BUG: worktree path has no name"))?;
        let alternate = shared.join("worktrees");
        crate::repo::create_directory(&alternate, sharing, &notices)?;
        let alternate = alternate.join(id);
        crate::repo::create_directory(&alternate, sharing, &notices)?;
        let store = match repository.format.refs {
            crate::repository::RefFormat::Files => alternate.join("refs"),
            crate::repository::RefFormat::Reftable => alternate.join("reftable"),
        };
        crate::repo::create_directory(&store, sharing, &notices)?;
        crate::repo::create_directory(&wt_git_dir.join("refs"), sharing, &notices)?;
        super::ops::write_locked_file(repository, &wt_git_dir.join("HEAD"), b"ref: refs/heads/.invalid\n")?;
        let mut notice = b"this worktree stores references in ".to_vec();
        notice.extend_from_slice(location.as_os_str().as_bytes());
        notice.extend_from_slice(b"/worktrees/");
        notice.extend_from_slice(id.as_bytes());
        notice.push(b'\n');
        super::ops::write_locked_file(repository, &wt_git_dir.join("refs/heads"), &notice)?;
        return Ok(());
    }
    match repository.format.refs {
        crate::repository::RefFormat::Files => {
            crate::repo::create_directory(&wt_git_dir.join("refs"), sharing, &notices)?;
        }
        crate::repository::RefFormat::Reftable => {
            crate::repo::create_directory(&wt_git_dir.join("reftable"), sharing, &notices)?;
            super::ops::write_locked_file(repository, &wt_git_dir.join("HEAD"), b"ref: refs/heads/.invalid\n")?;
            crate::repo::create_directory(&wt_git_dir.join("refs"), sharing, &notices)?;
            super::ops::write_locked_file(
                repository,
                &wt_git_dir.join("refs/heads"),
                b"this repository uses the reftable format\n",
            )?;
        }
    }
    Ok(())
}

fn worktree_view(repository: &Repository, git_dir: PathBuf, work_tree: PathBuf) -> Repository {
    Repository {
        git_dir,
        common_dir: repository.common_dir.clone(),
        work_tree: Some(work_tree),
        worktree_config_is_bogus: false,
        format: repository.format.clone(),
        config: repository.config.clone(),
        setup: repository.setup.clone(),
    }
}

fn unlink_lock(path: &Path) {
    if let Err(error) = fs::remove_file(path) {
        let _ = error;
    }
}

fn commit_subject(data: &[u8]) -> Vec<u8> {
    let message = data.windows(2).position(|window| window == b"\n\n").map_or(&[][..], |at| &data[at + 2..]);
    let mut lines: Vec<Vec<u8>> = Vec::new();
    for line in message.split(|&byte| byte == b'\n') {
        let text = crate::ctype::trim(line);
        if text.is_empty() {
            if lines.is_empty() {
                continue;
            }
            break;
        }
        lines.push(text.to_vec());
    }
    let mut out = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            out.push(b' ');
        }
        out.extend_from_slice(line);
    }
    out
}

fn checkout_reset_hard(
    workspace: &Workspace<'_>,
    path: &[u8],
    out: &mut dyn std::io::Write,
    quiet: bool,
    cow: bool,
) -> Result<()> {
    let path_obj = Path::new(OsStr::from_bytes(path));
    let path_abs = super::fs::real_path_die(path_obj, false)?;
    let dotgit_abs = path_abs.join(".git");
    let mut shadow_env: Environment = workspace.environment.clone();
    shadow_env.push_config(b"submodule.recurse", Some(b"false"));
    shadow_env.set("GIT_DIR", std::ffi::OsString::from(OsStr::from_bytes(bytes(&dotgit_abs))));
    shadow_env.set("GIT_WORK_TREE", std::ffi::OsString::from(OsStr::from_bytes(bytes(&path_abs))));
    let repository = workspace.repository;
    let wt_repo = match Repository::discover(&shadow_env, &path_abs)? {
        Discovery::Found(found) => found,
        Discovery::NotFound(error) => return Err(error),
    };
    let wt_refs = Refs::open(&wt_repo)?;
    let index_path = crate::index::Index::path(&wt_repo, &shadow_env, &path_abs);
    let odb = workspace.odb();
    let notices = odb.notices();
    let policy = crate::index::WritePolicy::load(&wt_repo, &shadow_env, OsStr::new(""), notices)?;
    let lock = crate::lockfile::Lock::acquire(&index_path, policy.lock_options())?;
    let mut index = crate::index::Index::read_with_sparsity(
        &wt_repo,
        &shadow_env,
        odb,
        &index_path,
        crate::index::FullIndex::NotRequired,
    )?;
    policy.prepare(&mut index)?;
    let head = match wt_refs.resolve(b"HEAD")? {
        Resolution::Found { oid, .. } => Some(oid),
        _ => None,
    };
    let commit = match head {
        Some(oid) => workspace.peel_to_commit(oid, true)?,
        None => None,
    };
    let tree = match commit {
        Some(commit) => match odb.commit(&commit)? {
            Some(parsed) => parsed.tree,
            None => crate::object::hash_object(repository.format.hash, ObjectKind::Tree, b"")?,
        },
        None => crate::object::hash_object(repository.format.hash, ObjectKind::Tree, b"")?,
    };
    let saved_dir = std::env::current_dir()
        .map_err(|error| Error::io("cannot determine current directory", &path_abs, &error))?;
    std::env::set_current_dir(&path_abs).map_err(|error| Error::io("cannot change to", &path_abs, &error))?;
    let worktree_cow_commit = if cow && commit.is_some() && index.entries().is_empty() { commit } else { None };
    let outcome = (|| -> Result<()> {
        let settings = crate::index::Settings::from_config(&wt_repo.config)?;
        let unpack_options = crate::unpack_trees::UnpackOptions {
            merge: true,
            update: true,
            preserve_ignored: false,
            reset: crate::unpack_trees::Reset::OverwriteUntracked,
            verbose_update: !quiet,
            quiet,
            kind: crate::unpack_trees::Merge::OneWay,
            head_idx: 1,
            recurse_submodules: false,
            worktree_cow_commit,
            ..crate::unpack_trees::UnpackOptions::default()
        };
        crate::unpack_trees::unpack_trees(&wt_repo, &shadow_env, odb, &mut index, &[tree], &unpack_options, &settings)?;
        let index_worktree = crate::index::Worktree::open(&wt_repo, &shadow_env, odb)?;
        index.write(lock, &policy, &index_worktree, notices, || Error::fatal("Could not write new index file."))?;
        if let Some(commit) = commit {
            let context = UpdateContext { repository: &wt_repo, environment: &shadow_env, odb };
            let orig = wt_refs.resolve(b"HEAD")?;
            let orig = match orig {
                Resolution::Found { oid, .. } => Some(oid),
                _ => None,
            };
            if let Some(orig) = orig {
                let update = RefUpdate {
                    name: b"ORIG_HEAD".to_vec(),
                    new: Some(NewValue::Oid(orig)),
                    old: None,
                    symbolic: SymbolicPolicy::Follow,
                    log: LogPolicy::Configured,
                    message: b"updating ORIG_HEAD".to_vec(),
                };
                let _ = wt_refs.update(vec![update], &context);
            } else if matches!(wt_refs.resolve(b"ORIG_HEAD")?, Resolution::Found { .. }) {
                let update = RefUpdate {
                    name: b"ORIG_HEAD".to_vec(),
                    new: Some(NewValue::Deleted),
                    old: None,
                    symbolic: SymbolicPolicy::Follow,
                    log: LogPolicy::Configured,
                    message: b"updating ORIG_HEAD".to_vec(),
                };
                let _ = wt_refs.update(vec![update], &context);
            }
            let update = RefUpdate {
                name: b"HEAD".to_vec(),
                new: Some(NewValue::Oid(commit)),
                old: orig.map(OldValue::Oid),
                symbolic: SymbolicPolicy::Follow,
                log: LogPolicy::Configured,
                message: b"reset: moving to HEAD".to_vec(),
            };
            wt_refs.update(vec![update], &context)?;
            if !quiet {
                let mut line = b"HEAD is now at ".to_vec();
                line.extend_from_slice(&workspace.names().abbreviate(&commit, None)?);
                if let Some(object) = odb.read(&commit).map_err(Error::from)? {
                    let subject = commit_subject(&object.data);
                    if !subject.is_empty() {
                        line.push(b' ');
                        line.extend_from_slice(&subject);
                    }
                }
                line.push(b'\n');
                let _ = out.write_all(&line);
            }
        }
        Ok(())
    })();
    let _ = std::env::set_current_dir(&saved_dir);
    outcome
}

fn post_checkout_hook(
    workspace: &Workspace<'_>,
    wt_git_dir: &Path,
    path_abs: &Path,
    commit: Oid,
) -> Result<i32> {
    let repository = workspace.repository;
    let hook_repo = Repository {
        git_dir: wt_git_dir.to_owned(),
        common_dir: repository.common_dir.clone(),
        work_tree: Some(path_abs.to_owned()),
        worktree_config_is_bogus: false,
        format: repository.format.clone(),
        config: repository.config.clone(),
        setup: crate::repository::SetupPaths {
            directory: path_abs.to_owned(),
            git_dir: PathBuf::from(".git"),
            common_dir: repository.common_dir.clone(),
        },
    };
    let mut environment = workspace.environment.clone();
    environment.remove("GIT_DIR");
    environment.remove("GIT_WORK_TREE");
    environment.remove("GIT_COMMON_DIR");
    environment.remove("GIT_INDEX_FILE");
    environment.remove("GIT_PREFIX");
    let place = Place { repository: Some(&hook_repo), directory: path_abs, prefix: std::ffi::OsString::new() };
    let advisories = hooks::advises(&hook_repo.config)?;
    let hooks = Hooks::load(place, &hook_repo.config, &environment, advisories, workspace.odb().notices())?;
    let zero = Oid::null(repository.format.hash);
    let arguments = vec![
        std::ffi::OsString::from(zero.to_string()),
        std::ffi::OsString::from(commit.to_string()),
        std::ffi::OsString::from("1"),
    ];
    let jobs = std::num::NonZeroU32::new(1);
    let options = RunOptions { arguments: &arguments, stdin: None, jobs, is_required: false };
    hooks.run(OsStr::new("post-checkout"), &options)
}

fn add_worktree(
    workspace: &Workspace<'_>,
    path: &[u8],
    refname: &[u8],
    options: &AddOptions,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    let repository = workspace.repository;
    check_candidate_path(workspace, path, options.force, "add", err)?;
    let refs = workspace.refs();
    let symref = branch_ref(Some(refs), refname)?;
    let is_branch = !options.detach && symref.is_valid && ref_exists(refs, &symref.name)?;
    if is_branch && options.force == 0 {
        die_if_checked_out(workspace, &symref.name)?;
    }
    let commit = lookup_commit(workspace, refname)?.map(|(commit, _)| commit);
    if commit.is_none() && !options.orphan {
        return Err(Error::Fatal(message([&"invalid reference: " as _, &refname as _])));
    }
    if options.orphan {
        if !symref.is_valid {
            return Err(Error::Fatal(message([
                &"'" as _,
                &refname as _,
                &"' is not a valid branch name" as _,
            ])));
        }
        if ref_exists(refs, &symref.name)? {
            let short = symref.name.strip_prefix(b"refs/heads/").unwrap_or(&symref.name);
            return Err(Error::Fatal(message([
                &"a branch named '" as _,
                &short as _,
                &"' already exists" as _,
            ])));
        }
    }
    let basename = worktree_basename(path);
    if basename.is_empty() {
        return Err(Error::Fatal(message([&"invalid path '" as _, &path as _, &"'" as _])));
    }
    let sanitized = sanitize_refname_component(&basename);
    if sanitized.is_empty() {
        return Err(Error::Fatal(message([&"invalid path '" as _, &path as _, &"'" as _])));
    }
    let mut counter = 0u32;
    let common_worktrees = repository.common_dir.join("worktrees");
    let (wt_git_dir, _id) = loop {
        let mut id = sanitized.clone();
        if counter > 0 {
            id.extend_from_slice(counter.to_string().as_bytes());
        }
        let dir = common_worktrees.join(OsStr::from_bytes(&id));
        if let Err(error) = create_leading(&dir, repository) {
            return Err(Error::io("could not create leading directories of", &dir, &error));
        }
        match fs::create_dir(&dir) {
            Ok(()) => break (dir, id),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                counter = counter.checked_add(1).ok_or_else(|| {
                    Error::io("could not create directory of", &dir, &error)
                })?;
            }
            Err(error) => {
                return Err(Error::io("could not create directory of", &dir, &error));
            }
        }
    };
    let mut junk = Junk::new();
    junk.git_dir = Some(wt_git_dir.clone());
    junk.active = true;
    let locked_path = wt_git_dir.join("locked");
    let locked_contents = match &options.keep_locked {
        Some(reason) => reason.clone(),
        None => b"initializing".to_vec(),
    };
    let locked_content = if locked_contents.is_empty() {
        Vec::new()
    } else {
        [&locked_contents[..], b"\n"].concat()
    };
    super::ops::write_locked_file(repository, &locked_path, &locked_content)?;

    if options.cow {
        let path_obj = Path::new(OsStr::from_bytes(path));
        if let Err(error) = create_leading(path_obj, repository) {
            return Err(Error::io("could not create new CoW worktree destination", path_obj, &error));
        }
        if let Err(error) = fs::create_dir(path_obj) {
            return Err(Error::io("could not create new CoW worktree destination", path_obj, &error));
        }
        junk.work_tree = Some(path_obj.to_path_buf());
    }

    let mut dotgit_bytes = path.to_vec();
    dotgit_bytes.extend_from_slice(b"/.git");
    let dotgit_path = path_from(&dotgit_bytes);
    if let Err(error) = create_leading(&dotgit_path, repository) {
        return Err(Error::io("could not create leading directories of", &dotgit_path, &error));
    }
    junk.work_tree = Some(PathBuf::from(OsStr::from_bytes(path)));
    let gitdir_path = wt_git_dir.join("gitdir");
    write_worktree_linking_files(
        workspace.environment,
        repository,
        &dotgit_path,
        &gitdir_path,
        options.relative_paths,
    )?;
    super::ops::write_locked_file(repository, &wt_git_dir.join("commondir"), b"../..\n")?;
    make_ref_storage(workspace, &wt_git_dir)?;

    let view = worktree_view(
        repository,
        wt_git_dir.clone(),
        PathBuf::from(OsStr::from_bytes(path)),
    );
    let wt_refs = Refs::open(&view)?;
    let context = UpdateContext { repository: &view, environment: workspace.environment, odb: workspace.odb() };
    let new_value = if !is_branch && commit.is_some() {
        NewValue::Oid(commit.unwrap_or_else(|| Oid::null(repository.format.hash)))
    } else {
        NewValue::Symbolic(symref.name.clone())
    };
    let update = RefUpdate {
        name: b"HEAD".to_vec(),
        new: Some(new_value),
        old: None,
        symbolic: SymbolicPolicy::Replace,
        log: LogPolicy::Configured,
        message: Vec::new(),
    };
    wt_refs.update(vec![update], &context)?;
    let _ = wt_refs.notices().write_to(err);

    copy_sparse_checkout(workspace, &wt_git_dir, err)?;
    copy_filtered_worktree_config(workspace, &wt_git_dir, err)?;

    if options.checkout {
        let mut cow = options.cow && !options.orphan;
        if cow
            && ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY", "GIT_COMMON_DIR"]
                .iter()
                .any(|name| workspace.environment.get(name).is_some())
        {
            if crate::trace2::enabled() {
                crate::trace2::data_integer(
                    "worktree-cow",
                    Some(crate::trace2::RepositoryId::of(repository)),
                    "compatibility_fallback",
                    1,
                );
            }
            cow = false;
        }
        checkout_reset_hard(workspace, path, out, options.quiet, cow)?;
    }
    junk.active = false;
    if options.keep_locked.is_none() {
        unlink_lock(&locked_path);
    }
    if options.checkout
        && !options.orphan
        && let Some(commit) = commit
    {
        let path_abs = super::fs::real_path_die(Path::new(OsStr::from_bytes(path)), false)?;
        let status = post_checkout_hook(workspace, &wt_git_dir, &path_abs, commit)?;
        if status != 0 {
            if options.keep_locked.is_some() {
                unlink_lock(&locked_path);
            }
            return Ok(u8::try_from(status & 0xff).unwrap_or(1));
        }
    }
    Ok(0)
}
