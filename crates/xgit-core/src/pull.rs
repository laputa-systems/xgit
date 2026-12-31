//! `git pull`: fetch from a remote and integrate its history.
//!
//! Ported from upstream `builtin/pull.c`.

use std::ffi::OsStr;
use std::path::Path;

use crate::advice::{Advice, Topic};
use crate::attributes::{Attributes, Sources};
use crate::config::{Config, parse_bool};
use crate::diff::{self, DiffEnv, Options as DiffOptions};
use crate::diff_lib::{self, DiffFilesOptions, DiffIndexOptions};
use crate::environment::Environment;
use crate::error::message;
use crate::fetch::RecurseSubmodules;
use crate::index::{
    FullIndex, Index, RefreshOptions, Settings as IndexSettings, Stage, Worktree, WritePolicy,
};
use crate::lockfile::Lock;
use crate::object::ObjectKind;
use crate::object_name::{Hint, ObjectNames};
use crate::odb::{Notices, Odb};
use crate::oid::{HashKind, Oid};
use crate::refs::{LogPolicy, NewValue, RefUpdate, Refs, Resolution, SymbolicPolicy, UpdateContext};
use crate::remote::{Branch, State};
use crate::repository::Repository;
use crate::revwalk::Walk;
use crate::submodule::Gitmodules;
use crate::tree::{self, Mode};
use crate::unpack_trees::{Merge, UnpackOptions, unpack_trees};
use crate::{Error, Result};

/// Upstream `enum rebase_type`, without the invalid value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RebaseType {
    False,
    True,
    Merges,
    Interactive,
}

impl RebaseType {
    pub fn enabled(self) -> bool {
        self != Self::False
    }
}

/// What `rebase_parse_value` decides about a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RebaseParse {
    Value(RebaseType),
    Preserve,
    Invalid,
}

/// Upstream `rebase_parse_value`.
pub fn parse_rebase(value: Option<&[u8]>) -> RebaseParse {
    let Some(value) = value else { return RebaseParse::Value(RebaseType::True) };
    if let Some(flag) = parse_bool(value) {
        return RebaseParse::Value(if flag { RebaseType::True } else { RebaseType::False });
    }
    match value {
        b"merges" | b"m" => RebaseParse::Value(RebaseType::Merges),
        b"interactive" | b"i" => RebaseParse::Value(RebaseType::Interactive),
        b"preserve" | b"p" => RebaseParse::Preserve,
        _ => RebaseParse::Invalid,
    }
}

fn invalid_value(key: &[u8], value: &[u8]) -> Vec<u8> {
    message([
        &"invalid value for '" as _,
        &key as _,
        &"': '" as _,
        &value as _,
        &"'" as _,
    ])
}

fn preserve_line(value: &[u8]) -> Vec<u8> {
    message([&value as _, &": 'preserve' superseded by 'merges'" as _])
}

/// Upstream `parse_config_rebase` for a fatal configuration value.
pub fn parse_config_rebase(key: &[u8], value: Option<&[u8]>, fatal: bool) -> Result<RebaseType> {
    let invalid = invalid_value(key, value.unwrap_or_default());
    match parse_rebase(value) {
        RebaseParse::Value(rebase) => Ok(rebase),
        RebaseParse::Invalid => {
            if fatal {
                Err(Error::Fatal(invalid))
            } else {
                let mut text = b"error: ".to_vec();
                text.extend_from_slice(&invalid);
                text.push(b'\n');
                Err(Error::Usage { text, requested: false })
            }
        }
        RebaseParse::Preserve => {
            let line = preserve_line(value.unwrap_or_default());
            if fatal {
                let mut text = line;
                text.extend_from_slice(b"\nfatal: ");
                text.extend_from_slice(&invalid);
                Err(Error::Failed { message: text, status: 128 })
            } else {
                let mut text = b"error: ".to_vec();
                text.extend_from_slice(&line);
                text.extend_from_slice(b"\nerror: ");
                text.extend_from_slice(&invalid);
                text.push(b'\n');
                Err(Error::Usage { text, requested: false })
            }
        }
    }
}

/// Upstream `parse_opt_rebase` when `--rebase` has a value.
pub fn parse_opt_rebase_value(value: &[u8]) -> Result<RebaseType> {
    match parse_rebase(Some(value)) {
        RebaseParse::Value(rebase) => Ok(rebase),
        _ => Err(parse_config_rebase(b"--rebase", Some(value), false).unwrap_err()),
    }
}

/// The values `git_pull_config` reads, in the order the configuration gives them.
#[derive(Clone, Debug, Default)]
pub struct ConfigSettings {
    pub rebase_autostash: bool,
    pub pull_autostash: Option<bool>,
    pub submodule_recurse: Option<bool>,
    pub check_trust_level: bool,
}

/// Upstream `git_pull_config`.
pub fn read_config(config: &Config) -> Result<ConfigSettings> {
    let mut settings = ConfigSettings { check_trust_level: true, ..ConfigSettings::default() };
    for entry in config.entries() {
        match entry.key.as_slice() {
            b"rebase.autostash" => settings.rebase_autostash = entry.flag()?,
            b"pull.autostash" => settings.pull_autostash = Some(entry.flag()?),
            b"submodule.recurse" => settings.submodule_recurse = Some(entry.flag()?),
            b"gpg.mintrustlevel" => settings.check_trust_level = false,
            _ => {}
        }
    }
    Ok(settings)
}

/// Upstream `config_get_ff`.
pub fn config_ff(config: &Config) -> Result<Option<Vec<u8>>> {
    let Some(entry) = config.entries().iter().rev().find(|entry| entry.key == b"pull.ff") else {
        return Ok(None);
    };
    let value = entry.value.as_deref().unwrap_or_default();
    if let Some(flag) = parse_bool(value) {
        return Ok(Some(if flag { b"--ff".to_vec() } else { b"--no-ff".to_vec() }));
    }
    if value == b"only" {
        return Ok(Some(b"--ff-only".to_vec()));
    }
    Err(Error::Fatal(invalid_value(b"pull.ff", value)))
}

/// Upstream `config_get_rebase`, returning the value and whether it was unspecified.
pub fn config_rebase(config: &Config, branch: Option<&[u8]>) -> Result<(RebaseType, bool)> {
    if let Some(branch) = branch {
        let key = [b"branch.", branch, b".rebase"].concat();
        if let Some(entry) = config.entries().iter().rev().find(|entry| entry.key == key) {
            return parse_config_rebase(&key, entry.value.as_deref(), true)
                .map(|rebase| (rebase, false));
        }
    }
    if let Some(entry) = config.entries().iter().rev().find(|entry| entry.key == b"pull.rebase") {
        return parse_config_rebase(b"pull.rebase", entry.value.as_deref(), true)
            .map(|rebase| (rebase, false));
    }
    Ok((RebaseType::False, true))
}

/// Recreates a long option as upstream `recreate_opt` passes it to a child command.
pub fn passthru_long(long: &[u8], value: Option<&[u8]>, negated: bool) -> Vec<u8> {
    let mut out = b"--".to_vec();
    if negated {
        out.extend_from_slice(b"no-");
    }
    out.extend_from_slice(long);
    if let Some(value) = value
        && !negated
    {
        out.push(b'=');
        out.extend_from_slice(value);
    }
    out
}

/// Parses `--recurse-submodules=<value>` as pull does.
pub fn parse_fetch_recurse(value: &[u8]) -> Result<RecurseSubmodules> {
    if let Some(flag) = parse_bool(value) {
        return Ok(if flag { RecurseSubmodules::On } else { RecurseSubmodules::Off });
    }
    if value == b"on-demand" {
        return Ok(RecurseSubmodules::OnDemand);
    }
    Err(Error::Fatal(message([
        &"bad " as _,
        &"recurse-submodules" as _,
        &" argument: " as _,
        &value as _,
    ])))
}

/// The options of `git pull` after parsing, as upstream's static variables.
#[derive(Clone, Debug)]
pub struct Options {
    pub verbosity: i32,
    pub progress: Option<Vec<u8>>,
    pub recurse_submodules: RecurseSubmodules,
    pub recurse_submodules_cli: RecurseSubmodules,
    pub rebase: Option<RebaseType>,
    pub diffstat: Option<Vec<u8>>,
    pub log: Option<Vec<u8>>,
    pub signoff: Option<Vec<u8>>,
    pub squash: Option<Vec<u8>>,
    pub commit: Option<Vec<u8>>,
    pub edit: Option<Vec<u8>>,
    pub cleanup_arg: Option<Vec<u8>>,
    pub ff: Option<Vec<u8>>,
    pub verify: Option<Vec<u8>>,
    pub verify_signatures: Option<Vec<u8>>,
    /// `-1` unspecified, `0` off, `1` on.
    pub autostash: i32,
    pub strategies: Vec<Vec<u8>>,
    pub strategy_opts: Vec<Vec<u8>>,
    pub gpg_sign: Option<Vec<u8>>,
    pub allow_unrelated: i32,
    pub all: Option<Vec<u8>>,
    pub append: Option<Vec<u8>>,
    pub upload_pack: Option<Vec<u8>>,
    pub force: i32,
    pub tags: Option<Vec<u8>>,
    pub prune: Option<Vec<u8>>,
    pub max_children: Option<Vec<u8>>,
    pub dry_run: bool,
    pub keep: Option<Vec<u8>>,
    pub depth: Option<Vec<u8>>,
    pub unshallow: Option<Vec<u8>>,
    pub update_shallow: Option<Vec<u8>>,
    pub refmap: Option<Vec<u8>>,
    pub ipv4: Option<Vec<u8>>,
    pub ipv6: Option<Vec<u8>>,
    /// `-1` unset, otherwise upstream's `opt_show_forced_updates`.
    pub show_forced_updates: i32,
    pub set_upstream: Option<Vec<u8>>,
    pub opt_fetch: Vec<Vec<u8>>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            verbosity: 0,
            progress: None,
            recurse_submodules: RecurseSubmodules::Default,
            recurse_submodules_cli: RecurseSubmodules::Default,
            rebase: None,
            diffstat: None,
            log: None,
            signoff: None,
            squash: None,
            commit: None,
            edit: None,
            cleanup_arg: None,
            ff: None,
            verify: None,
            verify_signatures: None,
            autostash: -1,
            strategies: Vec::new(),
            strategy_opts: Vec::new(),
            gpg_sign: None,
            allow_unrelated: 0,
            all: None,
            append: None,
            upload_pack: None,
            force: 0,
            tags: None,
            prune: None,
            max_children: None,
            dry_run: false,
            keep: None,
            depth: None,
            unshallow: None,
            update_shallow: None,
            refmap: None,
            ipv4: None,
            ipv6: None,
            show_forced_updates: -1,
            set_upstream: None,
            opt_fetch: Vec::new(),
        }
    }
}

fn push_verbosity(args: &mut Vec<Vec<u8>>, verbosity: i32) {
    for _ in 1..=verbosity.max(0) {
        args.push(b"-v".to_vec());
    }
    for _ in 1..=(-verbosity).max(0) {
        args.push(b"-q".to_vec());
    }
}

/// Upstream `run_fetch`'s argument list, without the command name.
pub fn fetch_arguments(options: &Options, repo: Option<&[u8]>, refspecs: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut args = vec![b"--update-head-ok".to_vec()];
    push_verbosity(&mut args, options.verbosity);
    if let Some(progress) = &options.progress {
        args.push(progress.clone());
    }
    let push = |args: &mut Vec<Vec<u8>>, value: &Option<Vec<u8>>| {
        if let Some(value) = value {
            args.push(value.clone());
        }
    };
    push(&mut args, &options.all);
    push(&mut args, &options.append);
    push(&mut args, &options.upload_pack);
    for _ in 0..options.force {
        args.push(b"-f".to_vec());
    }
    push(&mut args, &options.tags);
    push(&mut args, &options.prune);
    match options.recurse_submodules_cli {
        RecurseSubmodules::On => args.push(b"--recurse-submodules=on".to_vec()),
        RecurseSubmodules::Off => args.push(b"--recurse-submodules=no".to_vec()),
        RecurseSubmodules::OnDemand => args.push(b"--recurse-submodules=on-demand".to_vec()),
        _ => {}
    }
    push(&mut args, &options.max_children);
    if options.dry_run {
        args.push(b"--dry-run".to_vec());
    }
    push(&mut args, &options.keep);
    push(&mut args, &options.depth);
    push(&mut args, &options.unshallow);
    push(&mut args, &options.update_shallow);
    push(&mut args, &options.refmap);
    push(&mut args, &options.ipv4);
    push(&mut args, &options.ipv6);
    if options.show_forced_updates > 0 {
        args.push(b"--show-forced-updates".to_vec());
    } else if options.show_forced_updates == 0 {
        args.push(b"--no-show-forced-updates".to_vec());
    }
    push(&mut args, &options.set_upstream);
    args.extend(options.opt_fetch.iter().cloned());
    if let Some(repo) = repo {
        args.push(repo.to_vec());
        args.extend(refspecs.iter().cloned());
    }
    args
}

/// Upstream `run_merge`'s argument list, without the command name.
pub fn merge_arguments(options: &Options) -> Vec<Vec<u8>> {
    let mut args = Vec::new();
    push_verbosity(&mut args, options.verbosity);
    if let Some(progress) = &options.progress {
        args.push(progress.clone());
    }
    for value in [
        &options.diffstat,
        &options.log,
        &options.signoff,
        &options.squash,
        &options.commit,
        &options.edit,
    ] {
        if let Some(value) = value {
            args.push(value.clone());
        }
    }
    if let Some(cleanup) = &options.cleanup_arg {
        args.push([b"--cleanup=".as_slice(), cleanup].concat());
    }
    for value in [&options.ff, &options.verify, &options.verify_signatures] {
        if let Some(value) = value {
            args.push(value.clone());
        }
    }
    args.extend(options.strategies.iter().cloned());
    args.extend(options.strategy_opts.iter().cloned());
    if let Some(gpg_sign) = &options.gpg_sign {
        args.push(gpg_sign.clone());
    }
    match options.autostash {
        0 => args.push(b"--no-autostash".to_vec()),
        1 => args.push(b"--autostash".to_vec()),
        _ => {}
    }
    if options.allow_unrelated > 0 {
        args.push(b"--allow-unrelated-histories".to_vec());
    }
    args.push(b"FETCH_HEAD".to_vec());
    args
}

/// Upstream `run_rebase`'s argument list, without the command name.
pub fn rebase_arguments(options: &Options, newbase: &Oid, upstream: &Oid) -> Vec<Vec<u8>> {
    let mut args = Vec::new();
    push_verbosity(&mut args, options.verbosity);
    match options.rebase {
        Some(RebaseType::Merges) => args.push(b"--rebase-merges".to_vec()),
        Some(RebaseType::Interactive) => args.push(b"--interactive".to_vec()),
        _ => {}
    }
    if let Some(diffstat) = &options.diffstat {
        args.push(diffstat.clone());
    }
    args.extend(options.strategies.iter().cloned());
    args.extend(options.strategy_opts.iter().cloned());
    if let Some(gpg_sign) = &options.gpg_sign {
        args.push(gpg_sign.clone());
    }
    if let Some(signoff) = &options.signoff {
        args.push(signoff.clone());
    }
    match options.autostash {
        0 => args.push(b"--no-autostash".to_vec()),
        1 => args.push(b"--autostash".to_vec()),
        _ => {}
    }
    args.push(b"--onto".to_vec());
    args.push(newbase.to_string().into_bytes());
    args.push(upstream.to_string().into_bytes());
    args
}

/// Upstream `rebase_submodules` and `update_submodules`.
pub fn submodule_arguments(rebase: bool, verbosity: i32) -> Vec<Vec<u8>> {
    let mut args = vec![
        b"update".to_vec(),
        b"--recursive".to_vec(),
        if rebase { b"--rebase".to_vec() } else { b"--checkout".to_vec() },
    ];
    push_verbosity(&mut args, verbosity);
    args
}

/// The commands pull starts as child processes, in this process.
pub trait Driver {
    fn fetch(&mut self, arguments: &[Vec<u8>]) -> Result<u8>;
    fn merge(&mut self, arguments: &[Vec<u8>]) -> Result<u8>;
    fn rebase(&mut self, arguments: &[Vec<u8>]) -> Result<u8>;
    fn submodule(&mut self, arguments: &[Vec<u8>]) -> Result<u8>;
    fn stdout(&mut self, bytes: &[u8]) -> Result<()>;
    fn stderr(&mut self, bytes: &[u8]) -> Result<()>;
}

fn write_hints(
    driver: &mut dyn Driver,
    environment: &Environment,
    config: &Config,
    text: &[u8],
    topic: Option<Topic>,
    with_disable_hint: bool,
) -> Result<()> {
    let advice = Advice::load(environment, config)?;
    let notices = Notices::default();
    match topic {
        Some(topic) if with_disable_hint => advice.give(topic, text, &notices),
        Some(topic) if advice.is_enabled(topic) => advice.advise(text, &notices),
        Some(_) => {}
        None => advice.advise(text, &notices),
    }
    let mut buffer = Vec::new();
    let _ = notices.write_to(&mut buffer);
    if !buffer.is_empty() {
        driver.stderr(&buffer)?;
    }
    Ok(())
}

fn die_resolve_conflict(
    environment: &Environment,
    config: &Config,
    driver: &mut dyn Driver,
) -> Result<Error> {
    let advice = Advice::load(environment, config)?;
    let notices = Notices::default();
    if advice.is_enabled(Topic::ResolveConflict) {
        advice.advise(
            b"Fix them up in the work tree, and then use 'git add/rm <file>'\nas appropriate to mark resolution and make a commit.\n",
            &notices,
        );
    }
    let mut buffer = b"error: Pulling is not possible because you have unmerged files.\n".to_vec();
    let _ = notices.write_to(&mut buffer);
    driver.stderr(&buffer)?;
    Ok(Error::fatal("Exiting because of an unresolved conflict."))
}

fn die_conclude_merge(
    environment: &Environment,
    config: &Config,
    driver: &mut dyn Driver,
) -> Result<Error> {
    let advice = Advice::load(environment, config)?;
    let notices = Notices::default();
    if advice.is_enabled(Topic::ResolveConflict) {
        advice.advise(b"Please, commit your changes before merging.\n", &notices);
    }
    let mut buffer = b"error: You have not concluded your merge (MERGE_HEAD exists).\n".to_vec();
    let _ = notices.write_to(&mut buffer);
    driver.stderr(&buffer)?;
    Ok(Error::fatal("Exiting because of unfinished merge."))
}

const PULL_DIVERGENT_ADVICE: &[u8] = b"You have divergent branches and need to specify how to reconcile them.\nYou can do so by running one of the following commands sometime before\nyour next pull:\n\n  git config pull.rebase false  # merge\n  git config pull.rebase true   # rebase\n  git config pull.ff only       # fast-forward only\n\nYou can replace \"git config\" with \"git config --global\" to set a default\npreference for all repositories. You can also pass --rebase, --no-rebase,\nor --ff-only on the command line to override the configured default per\ninvocation.\n";

const DIVERGING_FF_IMPOSSIBLE_ADVICE: &[u8] = b"Diverging branches can't be fast-forwarded, you need to either:\n\n\tgit merge --no-ff\n\nor:\n\n\tgit rebase\n";

fn read_merge_heads(repository: &Repository, hash: HashKind) -> Result<Vec<Oid>> {
    let path = crate::fetch::fetch_head::fetch_head_path(repository);
    let data = std::fs::read(&path).map_err(|error| Error::io("cannot open", &path, &error))?;
    let hex_len = hash.hex_len();
    let mut heads = Vec::new();
    for line in data.split(|&byte| byte == b'\n') {
        if line.len() < hex_len {
            continue;
        }
        let Some(oid) = Oid::from_hex(hash, &line[..hex_len]) else { continue };
        if line[hex_len..].starts_with(b"\tnot-for-merge\t") {
            continue;
        }
        heads.push(oid);
    }
    Ok(heads)
}

fn commit_reference(odb: &Odb, oid: &Oid) -> Result<Option<Oid>> {
    match odb.read_peeled(oid, ObjectKind::Commit) {
        Ok(Some((commit, _))) => Ok(Some(commit)),
        Ok(None) => Ok(None),
        Err(crate::odb::ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
        Err(error) => Err(error.into()),
    }
}

fn get_can_ff(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    odb: &Odb,
    orig_head: Oid,
    merge_heads: &[Oid],
) -> Result<bool> {
    if merge_heads.len() > 1 {
        return Ok(false);
    }
    let Some(head) = commit_reference(odb, &orig_head)? else { return Ok(false) };
    let Some(merge_head) = commit_reference(odb, &merge_heads[0])? else { return Ok(false) };
    let mut walk = Walk::new(odb, repository, environment, directory);
    walk.is_ancestor(head, merge_head)
}

fn already_up_to_date(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    odb: &Odb,
    orig_head: Oid,
    merge_heads: &[Oid],
) -> Result<bool> {
    let Some(ours) = commit_reference(odb, &orig_head)? else { return Ok(false) };
    let mut walk = Walk::new(odb, repository, environment, directory);
    for head in merge_heads {
        let Some(theirs) = commit_reference(odb, head)? else { return Ok(false) };
        if !walk.is_ancestor(theirs, ours)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn rebase_newbase_and_upstream(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    odb: &Odb,
    curr_head: Oid,
    merge_head: Oid,
    fork_point: Oid,
    hash: HashKind,
) -> Result<(Oid, Oid)> {
    let mut fork = fork_point;
    if !fork.is_null() {
        let mut walk = Walk::new(odb, repository, environment, directory);
        let commits = [fork, merge_head, curr_head];
        let bases = walk.octopus_merge_bases(&commits)?;
        let reduced = walk.reduce_heads(&bases)?;
        if reduced.first() == Some(&fork) {
            fork = Oid::null(hash);
        }
    }
    let upstream = if !fork.is_null() { fork } else { merge_head };
    Ok((merge_head, upstream))
}

fn get_tracking_branch(remote: &[u8], refspec: &[u8], hash: HashKind) -> Result<Option<Vec<u8>>> {
    let Some(item) = crate::refspec::parse_refspec(refspec, hash, true) else {
        return Err(Error::fatal(message([
            &"invalid refspec '" as _,
            &refspec as _,
            &"'" as _,
        ])));
    };
    let src = item.src.unwrap_or_default();
    let spec_src: Vec<u8> = if src.is_empty() || src == b"HEAD" {
        b"HEAD".to_vec()
    } else if let Some(rest) = src.strip_prefix(b"heads/") {
        rest.to_vec()
    } else if let Some(rest) = src.strip_prefix(b"refs/heads/") {
        rest.to_vec()
    } else if src.starts_with(b"refs/") || src.starts_with(b"tags/") || src.starts_with(b"remotes/") {
        Vec::new()
    } else {
        src
    };
    if spec_src.is_empty() {
        return Ok(None);
    }
    if remote == b"." {
        Ok(Some([b"refs/heads/".as_slice(), &spec_src].concat()))
    } else {
        Ok(Some([b"refs/remotes/".as_slice(), remote, b"/", &spec_src].concat()))
    }
}

fn upstream_branch_name(
    repo: Option<&[u8]>,
    repository: &Repository,
    environment: &Environment,
    refs: &Refs,
    odb: &Odb,
    directory: &Path,
    hash: HashKind,
    err: &mut Vec<u8>,
) -> Result<Option<Vec<u8>>> {
    let mut state = State::load(environment, repository, err)?;
    let Some(remote) = state.remote_get(environment, repository, hash, repo, err)? else {
        return Ok(None);
    };
    let Some(branch) = state.branch_get(None, environment, repository, refs, odb, directory, hash, err)? else {
        return Ok(None);
    };
    let curr_remote = state.remote_for_branch_name(Some(&branch.name));
    if curr_remote != remote.name {
        return Ok(None);
    }
    Ok(branch.merge.first().and_then(|item| item.dst.clone()))
}

#[allow(clippy::too_many_arguments)]
fn get_rebase_fork_point(
    repo: Option<&[u8]>,
    refspec: Option<&[u8]>,
    repository: &Repository,
    environment: &Environment,
    refs: &Refs,
    odb: &Odb,
    directory: &Path,
    hash: HashKind,
    driver: &mut dyn Driver,
) -> Result<Oid> {
    let null = Oid::null(hash);
    let Some(branch_name) = crate::merge_cmd::current_branch(refs)? else { return Ok(null) };
    let remote_branch = if let Some(refspec) = refspec {
        let remote = repo.unwrap_or_default();
        let Some(tracking) = get_tracking_branch(remote, refspec, hash)? else { return Ok(null) };
        tracking
    } else {
        let mut err = Vec::new();
        let name = upstream_branch_name(repo, repository, environment, refs, odb, directory, hash, &mut err)?;
        if !err.is_empty() {
            driver.stderr(&err)?;
        }
        let Some(name) = name else { return Ok(null) };
        name
    };
    let names = ObjectNames::new(repository, environment, directory, refs, odb);
    let commit = match names.resolve(
        &branch_name,
        &crate::object_name::Options { hint: Hint::Any, ..crate::object_name::Options::default() },
    ) {
        Ok(crate::object_name::Answer::Found(named)) => match odb.read_peeled(&named.oid, ObjectKind::Commit) {
            Ok(Some((commit, _))) => Some(commit),
            _ => None,
        },
        _ => None,
    };
    let Some(commit) = commit else { return Ok(null) };
    let mut walk = Walk::new(odb, repository, environment, directory);
    match walk.fork_point(&names, refs, &remote_branch, Some(commit)) {
        Ok(Some(oid)) => Ok(oid),
        _ => Ok(null),
    }
}

fn submodule_touches_in_range(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    refs: &Refs,
    index: &Index,
    directory: &Path,
    upstream: Oid,
    curr_head: Oid,
) -> Result<bool> {
    let modules = Gitmodules::load(repository, odb, refs, index)?;
    let paths: Vec<Vec<u8>> = modules.modules.iter().filter_map(|module| module.path.clone()).collect();
    if paths.is_empty() {
        return Ok(false);
    }
    let mut walk = Walk::new(odb, repository, environment, directory);
    let bases: std::collections::HashSet<Oid> = if upstream.is_null() {
        std::collections::HashSet::new()
    } else {
        walk.merge_bases(curr_head, upstream)?.into_iter().collect()
    };
    let mut visited = std::collections::HashSet::new();
    let mut stack = vec![curr_head];
    while let Some(oid) = stack.pop() {
        if oid.is_null() || bases.contains(&oid) || !visited.insert(oid) {
            continue;
        }
        let Some(commit) = odb.commit(&oid).map_err(Error::from)? else { continue };
        if !commit.parents.is_empty() {
            for path in &paths {
                let Some(current) = tree::find(odb, &commit.tree, path).ok().flatten() else { continue };
                if current.mode != Some(Mode::GITLINK) {
                    continue;
                }
                let mut changed_from_all = true;
                for parent in &commit.parents {
                    let Some(parent_commit) = odb.commit(parent).map_err(Error::from)? else { continue };
                    if let Some(previous) = tree::find(odb, &parent_commit.tree, path).ok().flatten()
                        && previous.mode == Some(Mode::GITLINK)
                        && previous.oid == current.oid
                    {
                        changed_from_all = false;
                        break;
                    }
                }
                if changed_from_all {
                    return Ok(true);
                }
            }
        }
        stack.extend(commit.parents);
    }
    Ok(false)
}

fn has_unstaged_changes(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &Index,
) -> Result<bool> {
    let attributes = Attributes::load(
        environment,
        &repository.config,
        repository.work_tree.as_deref(),
        Some(&repository.common_dir),
    )?;
    let quote_path = repository.config.flag("core.quotepath")?.unwrap_or(true);
    let diff_env = DiffEnv {
        odb,
        config: &repository.config,
        attributes: Some(&attributes),
        sources: Sources { repository: Some(repository), odb: Some(odb), index: Some(index) },
        quote_path,
        ellipsis: false,
    };
    let mut options = DiffOptions::new();
    options.output_format = diff::DIFF_FORMAT_RAW;
    diff::options::handle_ignore_submodules_arg(&mut options, b"all")?;
    options.override_submodule_config = true;
    options.finalize(repository.format.hash, &repository.config)?;
    let flags = DiffFilesOptions {
        unmerged_stage: 2,
        ita_invisible_in_index: false,
        combine_merges: false,
        dense_combined: false,
        combined_all_paths: false,
    };
    let mut out = Vec::new();
    diff_lib::run_diff_files(
        repository,
        environment,
        odb,
        index,
        &flags,
        &mut options,
        &diff_env,
        &mut out,
    )?;
    Ok(!out.is_empty())
}

fn has_uncommitted_changes(
    repository: &Repository,
    environment: &Environment,
    refs: &Refs,
    odb: &Odb,
    index: &Index,
) -> Result<bool> {
    if index.entries().is_empty() && index.version() == 0 {
        return Ok(false);
    }
    let tree = match refs.resolve(b"HEAD")? {
        Resolution::Found { oid, .. } => odb.commit(&oid).map_err(Error::from)?.map(|commit| commit.tree),
        _ => None,
    };
    let Some(tree) = tree else { return Ok(!index.entries().is_empty()) };
    let attributes = Attributes::load(
        environment,
        &repository.config,
        repository.work_tree.as_deref(),
        Some(&repository.common_dir),
    )?;
    let quote_path = repository.config.flag("core.quotepath")?.unwrap_or(true);
    let diff_env = DiffEnv {
        odb,
        config: &repository.config,
        attributes: Some(&attributes),
        sources: Sources { repository: Some(repository), odb: Some(odb), index: Some(index) },
        quote_path,
        ellipsis: false,
    };
    let mut options = DiffOptions::new();
    options.output_format = diff::DIFF_FORMAT_RAW;
    diff::options::handle_ignore_submodules_arg(&mut options, b"all")?;
    options.finalize(repository.format.hash, &repository.config)?;
    let flags = DiffIndexOptions {
        cached: true,
        match_missing: false,
        ita_invisible_in_index: false,
        combine_merges: false,
    };
    let mut out = Vec::new();
    diff_lib::run_diff_index(
        repository,
        environment,
        odb,
        index,
        &tree,
        b"HEAD",
        &flags,
        &mut options,
        &diff_env,
        &mut out,
    )?;
    Ok(!out.is_empty())
}

#[allow(clippy::too_many_arguments)]
fn require_clean_work_tree(
    repository: &Repository,
    environment: &Environment,
    refs: &Refs,
    odb: &Odb,
    index: &Index,
    action: &[u8],
    hint: Option<&[u8]>,
    driver: &mut dyn Driver,
) -> Result<bool> {
    let unstaged = has_unstaged_changes(repository, environment, odb, index)?;
    let uncommitted = has_uncommitted_changes(repository, environment, refs, odb, index)?;
    if !unstaged && !uncommitted {
        return Ok(false);
    }
    let mut text = Vec::new();
    if unstaged {
        text.extend_from_slice(b"error: cannot ");
        text.extend_from_slice(action);
        text.extend_from_slice(b": You have unstaged changes.\n");
    }
    if uncommitted {
        if unstaged {
            text.extend_from_slice(b"error: additionally, your index contains uncommitted changes.\n");
        } else {
            text.extend_from_slice(b"error: cannot ");
            text.extend_from_slice(action);
            text.extend_from_slice(b": Your index contains uncommitted changes.\n");
        }
    }
    if let Some(hint) = hint {
        text.extend_from_slice(b"error: ");
        text.extend_from_slice(hint);
        text.push(b'\n');
    }
    driver.stderr(&text)?;
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn checkout_fast_forward_body(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index_path: &Path,
    directory: &Path,
    head: Oid,
    remote: Oid,
    overwrite_ignore: bool,
) -> Result<bool> {
    let Some((head_tree, _)) = odb.read_peeled(&head, ObjectKind::Tree).map_err(Error::from)? else {
        return Ok(false);
    };
    let Some((remote_tree, _)) = odb.read_peeled(&remote, ObjectKind::Tree).map_err(Error::from)? else {
        return Ok(false);
    };
    let settings = IndexSettings::from_config(&repository.config)?;
    let mut index = Index::read_with_sparsity(
        repository,
        environment,
        odb,
        index_path,
        FullIndex::NotRequired,
    )?;
    let worktree = Worktree::open(repository, environment, odb)?;
    let _ = index.refresh(&worktree, RefreshOptions { ignore_missing: true, ..RefreshOptions::default() })?;
    let policy = WritePolicy::load(repository, environment, OsStr::new(""), odb.notices())?;
    let lock = Lock::acquire(index_path, policy.lock_options())?;
    policy.prepare(&mut index)?;
    let options = UnpackOptions {
        merge: true,
        update: true,
        preserve_ignored: !overwrite_ignore,
        head_idx: 1,
        kind: Merge::TwoWay,
        ..UnpackOptions::default()
    };
    let working = repository.work_tree.as_deref().unwrap_or(directory);
    let shadow = crate::checkout::without_submodule_recurse(repository, environment, working)?;
    let target = shadow.as_ref().unwrap_or(repository);
    if let Err(error) = unpack_trees(
        target,
        environment,
        odb,
        &mut index,
        &[head_tree, remote_tree],
        &options,
        &settings,
    ) {
        drop(lock);
        return match error {
            Error::Unsupported(what) => Err(Error::Unsupported(what)),
            Error::ClosedOutput => Err(Error::ClosedOutput),
            _ => Ok(false),
        };
    }
    policy.mark_worktree_updated();
    let worktree = Worktree::open(repository, environment, odb)?;
    index.write(lock, &policy, &worktree, odb.notices(), || {
        Error::fatal("unable to write new index file")
    })?;
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn checkout_fast_forward_step(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index_path: &Path,
    directory: &Path,
    head: Oid,
    remote: Oid,
    overwrite_ignore: bool,
    driver: &mut dyn Driver,
) -> Result<bool> {
    let result = checkout_fast_forward_body(
        repository,
        environment,
        odb,
        index_path,
        directory,
        head,
        remote,
        overwrite_ignore,
    );
    let mut buffer = Vec::new();
    let _ = odb.notices().write_to(&mut buffer);
    if !buffer.is_empty() {
        driver.stderr(&buffer)?;
    }
    match result {
        Ok(ok) => Ok(ok),
        Err(error @ (Error::Unsupported(_) | Error::ClosedOutput)) => Err(error),
        Err(error) => Err(error),
    }
}

fn ensure_empty_tree(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    hash: HashKind,
) -> Result<Oid> {
    let empty = crate::object::hash_object(hash, ObjectKind::Tree, b"")?;
    if odb.read(&empty)?.is_none() {
        let writer = crate::loose::Writer::open(odb, &repository.config, environment)?;
        writer.write(ObjectKind::Tree, b"", || Error::fatal("failed to write empty tree"))?;
    }
    Ok(empty)
}

#[allow(clippy::too_many_arguments)]
fn pull_into_void(
    repository: &Repository,
    environment: &Environment,
    refs: &Refs,
    odb: &Odb,
    directory: &Path,
    hash: HashKind,
    merge_head: Oid,
    driver: &mut dyn Driver,
) -> Result<bool> {
    let empty = ensure_empty_tree(repository, environment, odb, hash)?;
    let index_path = Index::path(repository, environment, directory);
    if !checkout_fast_forward_step(
        repository,
        environment,
        odb,
        &index_path,
        directory,
        empty,
        merge_head,
        false,
        driver,
    )? {
        return Ok(false);
    }
    let update = RefUpdate {
        name: b"HEAD".to_vec(),
        new: Some(NewValue::Oid(merge_head)),
        old: None,
        symbolic: SymbolicPolicy::Follow,
        log: LogPolicy::Configured,
        message: b"initial pull".to_vec(),
    };
    let context = UpdateContext { repository, environment, odb };
    refs.update(vec![update], &context)?;
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn verify_merge_signature(
    repository: &Repository,
    environment: &Environment,
    refs: &Refs,
    odb: &Odb,
    directory: &Path,
    hash: HashKind,
    merge_head: Oid,
    verbosity: i32,
    check_trust_level: bool,
    driver: &mut dyn Driver,
) -> Result<()> {
    let Some((commit_oid, object)) = odb.read_peeled(&merge_head, ObjectKind::Commit).map_err(Error::from)? else {
        return Err(Error::fatal(message([
            &"unable to access commit " as _,
            &merge_head.to_string() as _,
        ])));
    };
    let notices = Notices::default();
    let sigc = crate::gpg::check_commit_signature(
        &object.data,
        hash,
        &repository.config,
        environment,
        &notices,
    )?;
    let mut buffer = Vec::new();
    let _ = notices.write_to(&mut buffer);
    if !buffer.is_empty() {
        driver.stderr(&buffer)?;
    }
    let names = ObjectNames::new(repository, environment, directory, refs, odb);
    let abbreviated = names.abbreviate(&commit_oid, Some(diff::DEFAULT_ABBREV))?;
    let signer = sigc.signer.clone().unwrap_or_default();
    let settings = crate::gpg::Settings::from_config(&repository.config, environment)?;
    let below_config = sigc.trust_level < settings.min_trust_level();
    match sigc.result {
        b'G' => {
            let untrusted = below_config
                || (check_trust_level && sigc.trust_level < crate::gpg::TrustLevel::Marginal);
            if untrusted {
                return Err(Error::fatal(message([
                    &"Commit " as _,
                    &abbreviated as _,
                    &" has an untrusted GPG signature, allegedly by " as _,
                    &signer as _,
                    &"." as _,
                ])));
            }
        }
        b'B' => {
            return Err(Error::fatal(message([
                &"Commit " as _,
                &abbreviated as _,
                &" has a bad GPG signature allegedly by " as _,
                &signer as _,
                &"." as _,
            ])));
        }
        _ => {
            return Err(Error::fatal(message([
                &"Commit " as _,
                &abbreviated as _,
                &" does not have a GPG signature." as _,
            ])));
        }
    }
    if verbosity >= 0 {
        let mut line = b"Commit ".to_vec();
        line.extend_from_slice(&abbreviated);
        line.extend_from_slice(b" has a good GPG signature by ");
        line.extend_from_slice(&signer);
        line.push(b'\n');
        driver.stdout(&line)?;
    }
    Ok(())
}

pub fn no_merge_candidates_message(
    repo: Option<&[u8]>,
    refspecs: &[Vec<u8>],
    rebase: bool,
    branch: Option<&Branch>,
    only_remote: Option<&[u8]>,
) -> Vec<u8> {
    let specify = |out: &mut Vec<u8>| {
        if rebase {
            out.extend_from_slice(b"Please specify which branch you want to rebase against.\n");
        } else {
            out.extend_from_slice(b"Please specify which branch you want to merge with.\n");
        }
    };
    let mut out = Vec::new();
    if !refspecs.is_empty() {
        if rebase {
            out.extend_from_slice(b"There is no candidate for rebasing against among the refs that you just fetched.\n");
        } else {
            out.extend_from_slice(b"There are no candidates for merging among the refs that you just fetched.\n");
        }
        out.extend_from_slice(b"Generally this means that you provided a wildcard refspec which had no\nmatches on the remote end.\n");
    } else if let (Some(repo), Some(branch)) = (repo, branch)
        && branch.remote_name.as_deref() != Some(repo)
    {
        out.extend_from_slice(&message([
            &"You asked to pull from the remote '" as _,
            &repo as _,
            &"', but did not specify\na branch. Because this is not the default configured remote\nfor your current branch, you must specify a branch on the command line.\n" as _,
        ]));
    } else if branch.is_none() {
        out.extend_from_slice(b"You are not currently on a branch.\n");
        specify(&mut out);
        out.extend_from_slice(b"See git-pull(1) for details.\n\n    git pull <remote> <branch>\n\n");
    } else {
        let branch = branch.unwrap();
        if branch.merge.is_empty() {
            out.extend_from_slice(b"There is no tracking information for the current branch.\n");
            specify(&mut out);
            out.extend_from_slice(b"See git-pull(1) for details.\n\n    git pull <remote> <branch>\n\n");
            out.extend_from_slice(b"If you wish to set tracking information for this branch you can do so with:\n\n    git branch --set-upstream-to=");
            out.extend_from_slice(only_remote.unwrap_or(b"<remote>"));
            out.extend_from_slice(b"/<branch> ");
            out.extend_from_slice(&branch.name);
            out.push(b'\n');
        } else {
            let source = branch.merge[0].src.clone().unwrap_or_default();
            out.extend_from_slice(&message([
                &"Your configuration specifies to merge with the ref '" as _,
                &source as _,
                &"'\nfrom the remote, but no such ref was fetched.\n" as _,
            ]));
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub fn run(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    mut options: Options,
    settings: &ConfigSettings,
    arguments: &[Vec<u8>],
    driver: &mut dyn Driver,
) -> Result<u8> {
    let refs = Refs::open(repository)?;
    let odb = Odb::open(repository, environment, directory, &refs)?;
    let hash = repository.format.hash;
    let config = &repository.config;

    if options.autostash == -1 {
        options.autostash = match settings.pull_autostash {
            Some(true) => 1,
            Some(false) => 0,
            None => -1,
        };
    }
    if options.recurse_submodules_cli != RecurseSubmodules::Default {
        options.recurse_submodules = options.recurse_submodules_cli;
    } else if let Some(flag) = settings.submodule_recurse {
        options.recurse_submodules = if flag { RecurseSubmodules::On } else { RecurseSubmodules::Off };
    }
    if let Some(cleanup) = &options.cleanup_arg {
        crate::commit::cleanup_mode(Some(cleanup), false)?;
    }

    let repo = arguments.first().map(Vec::as_slice);
    let refspecs: &[Vec<u8>] = if arguments.len() > 1 { &arguments[1..] } else { &[] };

    if options.ff.is_none() {
        options.ff = config_ff(config)?;
        if options.rebase.is_some() && options.ff.as_deref() == Some(b"--ff-only".as_slice()) {
            options.ff = Some(b"--ff".to_vec());
        }
    }
    let head_branch = crate::merge_cmd::current_branch(&refs)?;
    let mut rebase_unspecified = false;
    if options.rebase.is_none() {
        let (rebase, unspecified) = config_rebase(config, head_branch.as_deref())?;
        options.rebase = Some(rebase);
        rebase_unspecified = unspecified;
    }

    let index_path = Index::path(repository, environment, directory);
    let index = Index::read_with_sparsity(
        repository,
        environment,
        &odb,
        &index_path,
        FullIndex::NotRequired,
    )?;
    if index.entries().iter().any(|entry| entry.stage != Stage::Merged) {
        return Err(die_resolve_conflict(environment, config, driver)?);
    }
    if repository.git_dir.join("MERGE_HEAD").exists() {
        return Err(die_conclude_merge(environment, config, driver)?);
    }

    let orig_head = match refs.resolve(b"HEAD")? {
        Resolution::Found { oid, .. } => oid,
        _ => Oid::null(hash),
    };
    let mut rebase_fork_point = Oid::null(hash);
    if options.rebase.is_some_and(RebaseType::enabled) {
        if options.autostash == -1 {
            options.autostash = i32::from(settings.rebase_autostash);
        }
        let index_unborn = index.entries().is_empty() && index.version() == 0;
        if orig_head.is_null() && !index_unborn {
            return Err(Error::fatal("Updating an unborn branch with changes added to the index."));
        }
        if options.autostash == 0
            && require_clean_work_tree(
                repository,
                environment,
                &refs,
                &odb,
                &index,
                b"pull with rebase",
                Some(b"Please commit or stash them."),
                driver,
            )?
        {
            return Err(Error::Status(128));
        }
        rebase_fork_point = get_rebase_fork_point(
            repo,
            refspecs.first().map(Vec::as_slice),
            repository,
            environment,
            &refs,
            &odb,
            directory,
            hash,
            driver,
        )?;
    }

    let fetch_args = fetch_arguments(&options, repo, refspecs);
    if driver.fetch(&fetch_args)? != 0 {
        return Ok(1);
    }
    if options.dry_run {
        return Ok(0);
    }

    let refs = Refs::open(repository)?;
    let odb = Odb::open(repository, environment, directory, &refs)?;
    let curr_head = match refs.resolve(b"HEAD")? {
        Resolution::Found { oid, .. } => oid,
        _ => Oid::null(hash),
    };
    if !orig_head.is_null() && !curr_head.is_null() && orig_head != curr_head {
        let orig_hex = orig_head.to_string();
        let warning = message([
            &"warning: fetch updated the current branch head.\nfast-forwarding your working tree from\ncommit " as _,
            &orig_hex as _,
            &".\n" as _,
        ]);
        driver.stderr(&warning)?;
        if !checkout_fast_forward_step(
            repository,
            environment,
            &odb,
            &index_path,
            directory,
            orig_head,
            curr_head,
            false,
            driver,
        )? {
            return Err(Error::fatal(message([
                &"Cannot fast-forward your working tree.\nAfter making sure that you saved anything precious from\n$ git diff " as _,
                &orig_hex as _,
                &"\noutput, run\n$ git reset --hard\nto recover." as _,
            ])));
        }
    }

    let merge_heads = read_merge_heads(repository, hash)?;
    if merge_heads.is_empty() {
        let mut state_err = Vec::new();
        let mut state = State::load(environment, repository, &mut state_err)?;
        let branch = state.branch_get(
            None,
            environment,
            repository,
            &refs,
            &odb,
            directory,
            hash,
            &mut state_err,
        )?;
        if !state_err.is_empty() {
            driver.stderr(&state_err)?;
        }
        let only_remote = if state.configured_remotes().len() == 1 {
            Some(state.configured_remotes()[0].name.as_slice())
        } else {
            None
        };
        let text = no_merge_candidates_message(
            repo,
            refspecs,
            options.rebase.is_some_and(RebaseType::enabled),
            branch.as_ref(),
            only_remote,
        );
        driver.stderr(&text)?;
        return Ok(1);
    }

    if orig_head.is_null() {
        if merge_heads.len() > 1 {
            return Err(Error::fatal("Cannot merge multiple branches into empty head."));
        }
        let merge_head = merge_heads[0];
        if options.verify_signatures.is_some() {
            verify_merge_signature(
                repository,
                environment,
                &refs,
                &odb,
                directory,
                hash,
                merge_head,
                options.verbosity,
                settings.check_trust_level,
                driver,
            )?;
        }
        if !pull_into_void(
            repository,
            environment,
            &refs,
            &odb,
            directory,
            hash,
            merge_head,
            driver,
        )? {
            return Ok(1);
        }
        return Ok(0);
    }

    if merge_heads.len() > 1 {
        if options.rebase.is_some_and(RebaseType::enabled) {
            return Err(Error::fatal("Cannot rebase onto multiple branches."));
        }
        if options.ff.as_deref() == Some(b"--ff-only".as_slice()) {
            return Err(Error::fatal("Cannot fast-forward to multiple branches."));
        }
    }

    let can_ff = get_can_ff(repository, environment, directory, &odb, orig_head, &merge_heads)?;
    let divergent = !can_ff
        && !already_up_to_date(repository, environment, directory, &odb, orig_head, &merge_heads)?;

    if options.ff.as_deref() == Some(b"--ff-only".as_slice()) {
        if divergent {
            write_hints(
                driver,
                environment,
                config,
                DIVERGING_FF_IMPOSSIBLE_ADVICE,
                Some(Topic::Diverging),
                true,
            )?;
            return Err(Error::fatal("Not possible to fast-forward, aborting."));
        }
        options.rebase = Some(RebaseType::False);
    }
    if options.ff.is_none() && rebase_unspecified && divergent {
        write_hints(driver, environment, config, PULL_DIVERGENT_ADVICE, None, false)?;
        return Err(Error::fatal("Need to specify how to reconcile divergent branches."));
    }

    if options.rebase.is_some_and(RebaseType::enabled) {
        let merge_head = merge_heads[0];
        let (newbase, upstream) = rebase_newbase_and_upstream(
            repository,
            environment,
            directory,
            &odb,
            curr_head,
            merge_head,
            rebase_fork_point,
            hash,
        )?;
        if matches!(options.recurse_submodules, RecurseSubmodules::On | RecurseSubmodules::OnDemand)
            && submodule_touches_in_range(
                repository,
                environment,
                &odb,
                &refs,
                &index,
                directory,
                upstream,
                curr_head,
            )?
        {
            return Err(Error::fatal("cannot rebase with locally recorded submodule modifications"));
        }
        let mut ret = if can_ff {
            options.ff = Some(b"--ff-only".to_vec());
            driver.merge(&merge_arguments(&options))?
        } else {
            if options.verify_signatures.as_deref() == Some(b"--verify-signatures".as_slice()) {
                driver.stderr(b"warning: ignoring --verify-signatures for rebase\n")?;
            }
            driver.rebase(&rebase_arguments(&options, &newbase, &upstream))?
        };
        if ret == 0
            && matches!(options.recurse_submodules, RecurseSubmodules::On | RecurseSubmodules::OnDemand)
        {
            ret = driver.submodule(&submodule_arguments(true, options.verbosity))?;
        }
        return Ok(ret);
    }

    let mut ret = driver.merge(&merge_arguments(&options))?;
    if ret == 0
        && matches!(options.recurse_submodules, RecurseSubmodules::On | RecurseSubmodules::OnDemand)
    {
        ret = driver.submodule(&submodule_arguments(false, options.verbosity))?;
    }
    Ok(ret)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::refspec::RefspecItem;

    fn config(settings: &[(&str, &str)]) -> Config {
        let mut environment = Environment::default();
        environment.set("GIT_CONFIG_NOSYSTEM", "1");
        for (key, value) in settings {
            environment.push_config(key.as_bytes(), Some(value.as_bytes()));
        }
        Config::load(&environment, None).unwrap()
    }

    #[test]
    fn rebase_values_follow_upstream() {
        assert_eq!(parse_rebase(None), RebaseParse::Value(RebaseType::True));
        assert_eq!(parse_rebase(Some(b"false")), RebaseParse::Value(RebaseType::False));
        assert_eq!(parse_rebase(Some(b"1")), RebaseParse::Value(RebaseType::True));
        assert_eq!(parse_rebase(Some(b"m")), RebaseParse::Value(RebaseType::Merges));
        assert_eq!(parse_rebase(Some(b"i")), RebaseParse::Value(RebaseType::Interactive));
        assert_eq!(parse_rebase(Some(b"p")), RebaseParse::Preserve);
        assert_eq!(parse_rebase(Some(b"what")), RebaseParse::Invalid);
    }

    #[test]
    fn ff_and_rebase_config_reads_upstream_keys() {
        assert_eq!(config_ff(&config(&[])).unwrap(), None);
        assert_eq!(config_ff(&config(&[("pull.ff", "yes")])).unwrap(), Some(b"--ff".to_vec()));
        assert_eq!(config_ff(&config(&[("pull.ff", "off")])).unwrap(), Some(b"--no-ff".to_vec()));
        assert_eq!(config_ff(&config(&[("pull.ff", "only")])).unwrap(), Some(b"--ff-only".to_vec()));
        assert!(config_ff(&config(&[("pull.ff", "always")])).is_err());

        let settings = config(&[
            ("pull.rebase", "true"),
            ("branch.main.rebase", "false"),
        ]);
        assert_eq!(config_rebase(&settings, Some(b"main")).unwrap(), (RebaseType::False, false));
        assert_eq!(config_rebase(&settings, Some(b"other")).unwrap(), (RebaseType::True, false));
        assert_eq!(config_rebase(&settings, None).unwrap(), (RebaseType::True, false));
        assert_eq!(
            config_rebase(&config(&[]), Some(b"main")).unwrap(),
            (RebaseType::False, true)
        );
        let invalid = config(&[("pull.rebase", "sometimes")]);
        assert_eq!(
            config_rebase(&invalid, Some(b"main")),
            Err(Error::Fatal(b"invalid value for 'pull.rebase': 'sometimes'".to_vec()))
        );
        let preserve = config(&[("pull.rebase", "preserve")]);
        assert_eq!(
            config_rebase(&preserve, Some(b"main")),
            Err(Error::Failed {
                message: b"preserve: 'preserve' superseded by 'merges'\nfatal: invalid value for 'pull.rebase': 'preserve'".to_vec(),
                status: 128,
            })
        );
    }

    #[test]
    fn config_defaults_follow_pull_keys() {
        let settings = read_config(&config(&[
            ("rebase.autostash", "true"),
            ("pull.autostash", "false"),
            ("submodule.recurse", "true"),
            ("gpg.minTrustLevel", "marginal"),
        ]))
        .unwrap();
        assert!(settings.rebase_autostash);
        assert_eq!(settings.pull_autostash, Some(false));
        assert_eq!(settings.submodule_recurse, Some(true));
        assert!(!settings.check_trust_level);
        assert!(read_config(&config(&[("pull.autostash", "perhaps")])).is_err());
    }

    #[test]
    fn passthrough_recreates_the_spelling() {
        assert_eq!(passthru_long(b"log", None, false), b"--log".to_vec());
        assert_eq!(passthru_long(b"log", Some(b"3"), false), b"--log=3".to_vec());
        assert_eq!(passthru_long(b"log", Some(b"3"), true), b"--no-log".to_vec());
    }

    #[test]
    fn child_argument_lists_match_upstream_order() {
        let mut options = Options {
            verbosity: -2,
            progress: Some(b"--progress".to_vec()),
            force: 2,
            ..Options::default()
        };
        options.tags = Some(b"--tags".to_vec());
        options.opt_fetch.push(b"--shallow-since=1".to_vec());
        assert_eq!(
            fetch_arguments(&options, Some(b"origin"), &[b"main".to_vec()]),
            vec![
                b"--update-head-ok".to_vec(),
                b"-q".to_vec(),
                b"-q".to_vec(),
                b"--progress".to_vec(),
                b"-f".to_vec(),
                b"-f".to_vec(),
                b"--tags".to_vec(),
                b"--shallow-since=1".to_vec(),
                b"origin".to_vec(),
                b"main".to_vec(),
            ]
        );

        let merge = Options {
            verbosity: 1,
            diffstat: Some(b"--stat".to_vec()),
            cleanup_arg: Some(b"strip".to_vec()),
            ff: Some(b"--no-ff".to_vec()),
            strategies: vec![b"--strategy=ort".to_vec()],
            strategy_opts: vec![b"--strategy-option=theirs".to_vec()],
            gpg_sign: Some(b"--gpg-sign".to_vec()),
            autostash: 1,
            allow_unrelated: 1,
            ..Options::default()
        };
        assert_eq!(
            merge_arguments(&merge),
            vec![
                b"-v".to_vec(),
                b"--stat".to_vec(),
                b"--cleanup=strip".to_vec(),
                b"--no-ff".to_vec(),
                b"--strategy=ort".to_vec(),
                b"--strategy-option=theirs".to_vec(),
                b"--gpg-sign".to_vec(),
                b"--autostash".to_vec(),
                b"--allow-unrelated-histories".to_vec(),
                b"FETCH_HEAD".to_vec(),
            ]
        );

        let hash = HashKind::Sha1;
        let newbase = Oid::from_hex(hash, b"1111111111111111111111111111111111111111").unwrap();
        let upstream = Oid::from_hex(hash, b"2222222222222222222222222222222222222222").unwrap();
        let rebase = Options {
            rebase: Some(RebaseType::Merges),
            diffstat: Some(b"-n".to_vec()),
            signoff: Some(b"--signoff".to_vec()),
            autostash: 0,
            ..Options::default()
        };
        assert_eq!(
            rebase_arguments(&rebase, &newbase, &upstream),
            vec![
                b"--rebase-merges".to_vec(),
                b"-n".to_vec(),
                b"--signoff".to_vec(),
                b"--no-autostash".to_vec(),
                b"--onto".to_vec(),
                b"1111111111111111111111111111111111111111".to_vec(),
                b"2222222222222222222222222222222222222222".to_vec(),
            ]
        );
        assert_eq!(
            submodule_arguments(true, -1),
            vec![b"update".to_vec(), b"--recursive".to_vec(), b"--rebase".to_vec(), b"-q".to_vec()]
        );
    }

    #[test]
    fn no_candidate_messages_follow_upstream() {
        let branch = Branch {
            name: b"main".to_vec(),
            remote_name: Some(b"origin".to_vec()),
            pushremote_name: None,
            merge: vec![RefspecItem { src: Some(b"refs/heads/main".to_vec()), ..RefspecItem::default() }],
            set_merge: false,
        };
        let text = no_merge_candidates_message(None, &[b"refs/x/*".to_vec()], false, Some(&branch), None);
        assert!(text.starts_with(b"There are no candidates for merging"));
        let text = no_merge_candidates_message(Some(b"other"), &[], false, Some(&branch), None);
        assert!(String::from_utf8_lossy(&text).contains("You asked to pull from the remote 'other'"));
        let untracked = Branch { merge: Vec::new(), ..branch.clone() };
        let text = no_merge_candidates_message(None, &[], false, Some(&untracked), Some(b"origin"));
        assert!(String::from_utf8_lossy(&text).contains("git branch --set-upstream-to=origin/<branch> main"));
        let text = no_merge_candidates_message(None, &[], false, None, None);
        assert!(text.starts_with(b"You are not currently on a branch.\n"));
        let text = no_merge_candidates_message(Some(b"origin"), &[], false, Some(&branch), None);
        assert!(text.starts_with(b"Your configuration specifies to merge with the ref 'refs/heads/main'"));
    }
}
