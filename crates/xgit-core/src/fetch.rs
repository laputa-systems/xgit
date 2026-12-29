//! `git fetch`: getting objects and refs from another repository and updating local refs.
//!
//! Ported from upstream `builtin/fetch.c`, `transport.c` (the fetch side), `remote.c` and
//! `submodule.c` (the recursive fetch).

pub mod display;
pub mod fetch_head;
pub mod connectivity;

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io::{IsTerminal as _, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::advice::{Advice, Topic};
use crate::config::{Config, Pattern, split_key};
use crate::environment::Environment;
use crate::error::message;
use crate::fetch_pack::{self, Filter};
use crate::oid::{HashKind, Oid};
use crate::odb::Odb;
use crate::refs::{AddFailure, LogPolicy, NewValue, OldValue, RefUpdate, Refs, SymbolicPolicy, Transaction, UpdateContext};
use crate::remote::{self, FetchHeadStatus, FetchRef, RefList, RefStatus};
use crate::repository::Repository;
use crate::trace2::{self, Region, RepositoryId};
use crate::transport::{LsRefsOptions, Remote as TransportRemote, Transport};
use crate::worktree::{get_worktrees, worktree_refs};
use crate::{Error, Result};

use display::{DisplayFormat, DisplayInfo, DisplayState};
use fetch_head::FetchHead;

/// Upstream `INFINITE_DEPTH`.
const INFINITE_DEPTH: i64 = 0x7fff_ffff;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TagSetting {
    Unset,
    Default,
    Set,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecurseSubmodules {
    Default,
    Off,
    OnDemand,
    On,
    Check,
    Only,
    Error,
}

impl RecurseSubmodules {
    pub fn parse(opt: &str, value: &[u8]) -> Result<Self> {
        if let Some(truth) = crate::config::parse_bool(value) {
            return Ok(if truth { Self::On } else { Self::Off });
        }
        if value == b"on-demand" {
            return Ok(Self::OnDemand);
        }
        if value == b"check" {
            return Ok(Self::Check);
        }
        if value == b"only" {
            return Ok(Self::Only);
        }
        Err(Error::fatal(message([
            &"bad " as _,
            &format!("{opt} argument: ") as _,
            &value as _,
        ])))
    }
}

/// The options `git fetch` takes, after parsing.
#[derive(Clone, Debug)]
pub struct Args {
    pub verbosity: i32,
    pub all: Option<bool>,
    pub set_upstream: bool,
    pub append: bool,
    pub atomic: bool,
    pub upload_pack: Option<Vec<u8>>,
    pub force: bool,
    pub multiple: bool,
    pub tags: TagSetting,
    pub max_jobs: Option<i64>,
    pub prefetch: bool,
    pub prune: Option<bool>,
    pub prune_tags: Option<bool>,
    pub recurse_submodules: RecurseSubmodules,
    pub dry_run: bool,
    pub porcelain: bool,
    pub write_fetch_head: bool,
    pub keep: bool,
    pub update_head_ok: bool,
    pub progress: Option<bool>,
    pub depth: Option<Vec<u8>>,
    pub deepen_since: Option<Vec<u8>>,
    pub deepen_not: Vec<Vec<u8>>,
    pub deepen: Option<i64>,
    pub unshallow: bool,
    pub refetch: bool,
    pub submodule_prefix: Vec<u8>,
    pub recurse_submodules_default: RecurseSubmodules,
    pub update_shallow: bool,
    pub refmap: Vec<Vec<u8>>,
    pub server_options: Vec<Vec<u8>>,
    pub family: Family,
    pub negotiation_restrict: Vec<Vec<u8>>,
    pub negotiation_include: Vec<Vec<u8>>,
    pub negotiate_only: bool,
    pub filter: Vec<Vec<u8>>,
    pub no_filter: bool,
    pub enable_auto_gc: bool,
    pub show_forced_updates: Option<bool>,
    pub write_commit_graph: Option<bool>,
    pub stdin_refspecs: bool,
}

pub use crate::connect::Family;

impl Default for Args {
    fn default() -> Self {
        Self {
            verbosity: 0,
            all: None,
            set_upstream: false,
            append: false,
            atomic: false,
            upload_pack: None,
            force: false,
            multiple: false,
            tags: TagSetting::Default,
            max_jobs: None,
            prefetch: false,
            prune: None,
            prune_tags: None,
            recurse_submodules: RecurseSubmodules::Default,
            dry_run: false,
            porcelain: false,
            write_fetch_head: true,
            keep: false,
            update_head_ok: false,
            progress: None,
            depth: None,
            deepen_since: None,
            deepen_not: Vec::new(),
            deepen: None,
            unshallow: false,
            refetch: false,
            submodule_prefix: Vec::new(),
            recurse_submodules_default: RecurseSubmodules::OnDemand,
            update_shallow: false,
            refmap: Vec::new(),
            server_options: Vec::new(),
            family: Family::Auto,
            negotiation_restrict: Vec::new(),
            negotiation_include: Vec::new(),
            negotiate_only: false,
            filter: Vec::new(),
            no_filter: false,
            enable_auto_gc: true,
            show_forced_updates: None,
            write_commit_graph: None,
            stdin_refspecs: false,
        }
    }
}

#[derive(Clone)]
struct Settings {
    display_format: DisplayFormat,
    follow_remote_head_raw: Option<Vec<u8>>,
    follow_remote_head_seen: bool,
    all: bool,
    prune: Option<bool>,
    prune_tags: Option<bool>,
    show_forced_updates: bool,
    recurse_submodules: RecurseSubmodules,
    parallel: i64,
    submodule_fetch_jobs: i64,
}

fn online_cpus() -> i64 {
    std::thread::available_parallelism().map_or(1, |count| count.get() as i64)
}

fn parse_fetch_recurse_submodules_arg(opt: &str, value: &[u8]) -> Result<RecurseSubmodules> {
    match RecurseSubmodules::parse(opt, value)? {
        RecurseSubmodules::On | RecurseSubmodules::Off | RecurseSubmodules::OnDemand => {
            Ok(RecurseSubmodules::parse(opt, value)?)
        }
        _ => Ok(RecurseSubmodules::Error),
    }
}

fn load_settings(config: &Config) -> Result<Settings> {
    let mut settings = Settings {
        display_format: DisplayFormat::Full,
        follow_remote_head_raw: None,
        follow_remote_head_seen: false,
        all: false,
        prune: None,
        prune_tags: None,
        show_forced_updates: true,
        recurse_submodules: RecurseSubmodules::Default,
        parallel: 1,
        submodule_fetch_jobs: -1,
    };
    for entry in config.entries() {
        let key = entry.key.as_slice();
        match key {
            b"fetch.all" => settings.all = entry.flag()?,
            b"fetch.prune" => settings.prune = Some(entry.flag()?),
            b"fetch.prunetags" => settings.prune_tags = Some(entry.flag()?),
            b"fetch.showforcedupdates" => settings.show_forced_updates = entry.flag()?,
            b"submodule.recurse" => {
                settings.recurse_submodules =
                    if entry.flag()? { RecurseSubmodules::On } else { RecurseSubmodules::Off };
            }
            b"submodule.fetchjobs" => {
                let jobs = entry.integer()?;
                if jobs < 0 {
                    return Err(Error::fatal("negative values not allowed for submodule.fetchJobs"));
                }
                settings.submodule_fetch_jobs = if jobs == 0 { online_cpus() } else { jobs };
            }
            b"fetch.recursesubmodules" => {
                let value = entry.string()?.to_vec();
                settings.recurse_submodules = parse_fetch_recurse_submodules_arg("fetch.recurseSubmodules", &value)?;
            }
            b"fetch.parallel" => {
                let parallel = entry.integer()?;
                if parallel < 0 {
                    return Err(Error::fatal("fetch.parallel cannot be negative"));
                }
                settings.parallel = if parallel == 0 { online_cpus() } else { parallel };
            }
            b"fetch.output" => {
                let value = entry.string()?.to_vec();
                settings.display_format = match value.to_ascii_lowercase().as_slice() {
                    b"full" => DisplayFormat::Full,
                    b"compact" => DisplayFormat::Compact,
                    _ => {
                        return Err(Error::fatal(message([
                            &"invalid value for '" as _,
                            &"fetch.output" as _,
                            &"': '" as _,
                            &value as _,
                            &"'" as _,
                        ])));
                    }
                };
            }
            b"fetch.followremotehead" => {
                settings.follow_remote_head_raw = entry.value.clone();
                settings.follow_remote_head_seen = true;
            }
            _ => {}
        }
    }
    crate::negotiator::algorithm(config)?;
    Ok(settings)
}

fn get_follow_remote_head(setting: Option<&[u8]>, err: &mut dyn Write) -> Result<remote::FollowRemoteHead> {
    let Some(setting) = setting else {
        return Err(Error::fatal("missing value for 'fetch.followRemoteHEAD'"));
    };
    Ok(match setting {
        b"never" => remote::FollowRemoteHead::Never,
        b"create" => remote::FollowRemoteHead::Create,
        b"warn" => remote::FollowRemoteHead::Warn,
        b"always" => remote::FollowRemoteHead::Always,
        other => {
            let _ = err.write_all(
                &message([
                    &"warning: unrecognized fetch.followRemoteHEAD value '" as _,
                    &other as _,
                    &"' ignored\n" as _,
                ]),
            );
            remote::FollowRemoteHead::Create
        }
    })
}

pub fn reflog_action(arguments: &[OsString]) -> Vec<u8> {
    let mut action = b"fetch".to_vec();
    for argument in arguments {
        action.push(b' ');
        action.extend_from_slice(&display::anonymize_url(argument.as_encoded_bytes()));
    }
    action
}

fn has_glob_special(text: &[u8]) -> bool {
    text.iter().any(|byte| matches!(byte, b'*' | b'?' | b'[' | b'\\'))
}

fn pattern_matches(pattern: &[u8], name: &[u8]) -> bool {
    crate::wildmatch::matches(pattern, name, crate::wildmatch::Flags::default())
}

/// Upstream `add_negotiation_tips`.
#[allow(clippy::too_many_arguments)]
fn add_negotiation_tips(
    environment: &Environment,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    directory: &Path,
    list: &[Vec<u8>],
    argname: &str,
    err: &mut dyn Write,
) -> Result<Vec<Oid>> {
    let mut oids: Vec<Oid> = Vec::new();
    for spec in list {
        if !has_glob_special(spec) {
            let names = crate::object_name::ObjectNames::new(repository, environment, directory, refs, odb);
            let options = crate::object_name::Options::default();
            let answer = names.resolve(spec, &options)?;
            let oid = match answer {
                crate::object_name::Answer::Found(named) => named.oid,
                crate::object_name::Answer::Missing | crate::object_name::Answer::Ambiguous => continue,
                _ => continue,
            };
            if !odb.exists(&oid).map_err(Error::from)? {
                return Err(Error::fatal(message([
                    &"the object " as _,
                    &spec.as_slice() as _,
                    &" does not exist" as _,
                ])));
            }
            oids.push(oid);
            continue;
        }
        let before = oids.len();
        for reference in refs.list(b"refs/")? {
            if pattern_matches(spec, &reference.name) {
                oids.push(reference.oid);
            }
        }
        if oids.len() == before {
            let _ = err.write_all(&message([
                &"warning: ignoring " as _,
                &argname as _,
                &"=" as _,
                &spec.as_slice() as _,
                &" because it does not match any refs\n" as _,
            ]));
        }
    }
    Ok(oids)
}

fn is_shallow_repository(environment: &Environment, repository: &Repository) -> bool {
    let path = match environment.get("GIT_SHALLOW_FILE") {
        Some(path) if path.is_empty() => return false,
        Some(path) => Path::new(path).to_path_buf(),
        None => repository.common_dir.join("shallow"),
    };
    std::fs::metadata(&path).is_ok_and(|metadata| metadata.len() > 0)
}

fn atoi(text: &[u8]) -> i64 {
    let mut at = 0;
    while at < text.len() && crate::ctype::is_space(text[at]) {
        at += 1;
    }
    let mut sign = 1i64;
    if at < text.len() && (text[at] == b'-' || text[at] == b'+') {
        if text[at] == b'-' {
            sign = -1;
        }
        at += 1;
    }
    let mut value: i64 = 0;
    while at < text.len() && text[at].is_ascii_digit() {
        value = value.saturating_mul(10).saturating_add(i64::from(text[at] - b'0'));
        at += 1;
    }
    sign * value
}

fn parse_depth(depth: &[u8]) -> Result<i64> {
    let value = atoi(depth);
    if value < 0 {
        return Err(Error::fatal(message([&"depth " as _, &depth as _, &" is not a positive number" as _])));
    }
    Ok(value)
}

fn add_remote_or_group(
    state: &mut remote::State,
    environment: &Environment,
    repository: &Repository,
    hash: HashKind,
    name: &[u8],
    list: &mut Vec<Vec<u8>>,
    err: &mut dyn Write,
) -> Result<bool> {
    let before = list.len();
    let prefix = b"remotes.";
    for entry in repository.config.entries() {
        let Some(group) = entry.key.strip_prefix(prefix) else { continue };
        if group != name {
            continue;
        }
        let value = entry.string()?;
        for word in value.split(|byte| matches!(byte, b' ' | b'\t' | b'\n')) {
            if !word.is_empty() {
                list.push(word.to_vec());
            }
        }
    }
    if list.len() == before {
        let Some(remote) = state.remote_get(environment, repository, hash, Some(name), err)? else {
            return Ok(false);
        };
        if !remote.configured {
            return Ok(false);
        }
        list.push(remote.name);
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
pub fn run(
    environment: &Environment,
    repository: &Repository,
    directory: &Path,
    args: &Args,
    argv: &[OsString],
    positionals: &[OsString],
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8> {
    use std::os::unix::ffi::OsStrExt as _;
    let config = repository.config.clone();
    let settings = load_settings(&config)?;
    let rla = reflog_action(argv);
    let mut args = args.clone();
    let hash = repository.format.hash;
    let mut refmap = RefList::new(hash);
    for spec in &args.refmap {
        refmap.append(spec)?;
    }
    let refs = Refs::open(repository)?;
    let odb = Odb::open(repository, environment, directory, &refs)?;

    let mut display_format = settings.display_format;
    if args.recurse_submodules != RecurseSubmodules::Default {
        // Applied below through a mutable copy of the settings.
    }
    let mut settings = settings;
    if args.recurse_submodules != RecurseSubmodules::Default {
        settings.recurse_submodules = args.recurse_submodules;
    }
    if args.negotiate_only {
        match args.recurse_submodules {
            RecurseSubmodules::Off | RecurseSubmodules::Default => {
                settings.recurse_submodules = RecurseSubmodules::Off;
            }
            _ => {
                return Err(Error::fatal(
                    "options '--negotiate-only' and '--recurse-submodules' cannot be used together",
                ));
            }
        }
    }
    if args.porcelain {
        match args.recurse_submodules {
            RecurseSubmodules::Off | RecurseSubmodules::Default => {
                settings.recurse_submodules = RecurseSubmodules::Off;
            }
            _ => {
                return Err(Error::fatal(
                    "options '--porcelain' and '--recurse-submodules' cannot be used together",
                ));
            }
        }
        display_format = DisplayFormat::Porcelain;
    }

    if let Some(deepen) = args.deepen {
        if deepen < 0 {
            return Err(Error::fatal("negative depth in --deepen is not supported"));
        }
        if args.depth.is_some() {
            return Err(Error::fatal("options '--deepen' and '--depth' cannot be used together"));
        }
        args.depth = Some(deepen.to_string().into_bytes());
    }
    if args.unshallow {
        if args.depth.is_some() {
            return Err(Error::fatal("options '--depth' and '--unshallow' cannot be used together"));
        } else if !is_shallow_repository(environment, repository) {
            return Err(Error::fatal("--unshallow on a complete repository does not make sense"));
        } else {
            args.depth = Some(INFINITE_DEPTH.to_string().into_bytes());
        }
    }
    let depth_value = match &args.depth {
        Some(depth) => {
            let value = parse_depth(depth)?;
            if value < 1 {
                return Err(Error::fatal(message([&"depth " as _, &depth.as_slice() as _, &" is not a positive number" as _])));
            }
            value
        }
        None => 0,
    };
    let deepen = args.depth.is_some() || args.deepen_since.is_some() || !args.deepen_not.is_empty();
    if args.dry_run {
        args.write_fetch_head = false;
    }
    if args.max_jobs == Some(0) {
        args.max_jobs = Some(online_cpus());
    }
    let max_jobs = args.max_jobs.unwrap_or(-1);

    if let Some(uri) = config.get("fetch.bundleuri").and_then(|entry| entry.value.as_deref())
        && !uri.is_empty()
    {
        let mut has_heuristic = false;
        let status = crate::clone::uri::fetch_bundle_uri(
            environment,
            repository,
            directory,
            uri,
            &mut has_heuristic,
            err,
        )?;
        if status != 0 {
            let _ = err.write_all(b"warning: failed to fetch bundles from '");
            let _ = err.write_all(uri);
            let _ = err.write_all(b"'\n");
        }
    }

    let write_commit_graph = args.write_commit_graph.unwrap_or(false)
        || (args.write_commit_graph.is_none()
            && config.get("fetch.writecommitgraph").map(crate::config::Entry::flag).transpose()?.unwrap_or(false));

    let mut filter = Filter::parse_all_allow_auto(&args.filter)?;
    if args.no_filter {
        filter = Filter::None;
    }

    let mut state = remote::State::load(environment, repository, err)?;
    let mut list: Vec<Vec<u8>> = Vec::new();
    let mut remote: Option<remote::Remote> = None;
    let mut refspec_args: Vec<Vec<u8>> = Vec::new();
    let mut prune_tags_ok = true;
    let argc = positionals.len();
    let mut all = args.all;
    if all.is_none() {
        all = Some(if argc == 0 { settings.all } else { false });
    }
    if all == Some(true) {
        if argc == 1 {
            return Err(Error::fatal("fetch --all does not take a repository argument"));
        } else if argc > 1 {
            return Err(Error::fatal("fetch --all does not make sense with refspecs"));
        }
        for name in state.remotes.clone() {
            if let Some(candidate) = state.remote_get(environment, repository, hash, Some(&name), err)?
                && !candidate.skip_default_update
            {
                list.push(candidate.name);
            }
        }
        if list.len() == 1 {
            remote = state.remote_get(environment, repository, hash, Some(&list[0]), err)?;
        }
    } else if argc == 0 {
        remote = state.remote_get(environment, repository, hash, None, err)?;
    } else if args.multiple {
        for word in positionals {
            if !add_remote_or_group(&mut state, environment, repository, hash, word.as_bytes(), &mut list, err)? {
                return Err(Error::fatal(message([&"no such remote or remote group: " as _, &word.as_os_str() as _])));
            }
        }
    } else {
        let first = positionals[0].as_bytes().to_vec();
        let _ = add_remote_or_group(&mut state, environment, repository, hash, &first, &mut list, err)?;
        if list.len() > 1 {
            if argc > 1 {
                return Err(Error::fatal("fetching a group and specifying refspecs does not make sense"));
            }
        } else {
            remote = state.remote_get(environment, repository, hash, Some(&first), err)?;
            prune_tags_ok = argc == 1;
            refspec_args = positionals[1..].iter().map(|word| word.as_bytes().to_vec()).collect();
        }
    }
    list.sort();
    list.dedup();

    if args.negotiate_only {
        let Some(selected) = remote.as_ref() else {
            return Err(Error::fatal("must supply remote when using --negotiate-only"));
        };
        let (restrict_raw, restrict_name) = if !args.negotiation_restrict.is_empty() {
            (args.negotiation_restrict.clone(), "--negotiation-restrict".to_string())
        } else {
            (
                selected.negotiation_restrict.clone(),
                format!(
                    "remote.{}.negotiationRestrict",
                    String::from_utf8_lossy(&selected.name)
                ),
            )
        };
        if restrict_raw.is_empty() {
            return Err(Error::fatal(
                "--negotiate-only needs one or more --negotiation-restrict=*",
            ));
        }
        let restrict_tips = add_negotiation_tips(
            environment,
            repository,
            &refs,
            &odb,
            directory,
            &restrict_raw,
            &restrict_name,
            err,
        )?;
        let include_raw = if !args.negotiation_include.is_empty() {
            args.negotiation_include.clone()
        } else {
            selected.negotiation_include.clone()
        };
        let include_name = if !args.negotiation_include.is_empty() {
            "--negotiation-include".to_string()
        } else {
            format!(
                "remote.{}.negotiationInclude",
                String::from_utf8_lossy(&selected.name)
            )
        };
        let include_tips = add_negotiation_tips(
            environment,
            repository,
            &refs,
            &odb,
            directory,
            &include_raw,
            &include_name,
            err,
        )?;
        let url = selected.url.first().cloned().unwrap_or_default();
        let program = args
            .upload_pack
            .clone()
            .or_else(|| selected.uploadpack.clone())
            .unwrap_or_else(|| b"git-upload-pack".to_vec());
        let program = fetch_pack::local_upload_program(&program, &url)?;
        let output = &mut *out;
        let mut emit = |bytes: &[u8]| -> Result<()> {
            output.write_all(bytes).map_err(display::write_error)
        };
        let status = fetch_pack::negotiate_only(
            environment,
            repository,
            directory,
            &url,
            &program,
            &restrict_tips,
            &include_tips,
            &mut emit,
            &mut *err,
        )?;
        return Ok(status);
    }

    let result: i32;
    let mut updated_tips: HashSet<Oid> = HashSet::new();
    let mut graph_write_mode = GraphWriteMode::Reachable;
    let recurse_after = settings.recurse_submodules != RecurseSubmodules::Off;
    if let Some(mut selected) = remote {
        let filter = fetch_one_setup_partial(environment, repository, &selected, &filter, args.no_filter)?;
        trace2::region_enter(&Region::new(
            "fetch",
            "fetch-one",
            Some(RepositoryId::of(repository)),
        ));
        let outcome = fetch_one(FetchOneArgs {
            environment,
            repository,
            directory,
            hash,
            settings: &settings,
            args: &args,
            state: &mut state,
            refs: &refs,
            odb: &odb,
            remote: &mut selected,
            refspecs: refspec_args,
            prune_tags_ok,
            depth: depth_value,
            deepen,
            display_format,
            filter: &filter,
            rla: &rla,
            updated_tips: &mut updated_tips,
            refmap: &refmap,
            out: &mut *out,
            err: &mut *err,
        });
        trace2::region_leave(&Region::new(
            "fetch",
            "fetch-one",
            Some(RepositoryId::of(repository)),
        ));
        result = outcome? as i32;
        let mut object_dirs = vec![odb.directory().0.to_owned()];
        object_dirs.extend(odb.alternates());
        if crate::commit_graph::prepare_commit_graph(repository, environment, &refs, refs.notices(), &object_dirs)?
            .is_some()
        {
            graph_write_mode = if updated_tips.is_empty() {
                GraphWriteMode::Skip
            } else {
                GraphWriteMode::Tips
            };
        }
        let _ = recurse_after;
    } else {
        if filter != Filter::None {
            return Err(Error::fatal(
                "--filter can only be used with the remote configured in extensions.partialclone",
            ));
        }
        if args.atomic {
            return Err(Error::fatal("--atomic can only be used when fetching from one remote"));
        }
        if args.stdin_refspecs {
            return Err(Error::fatal("--stdin can only be used when fetching from one remote"));
        }
        let max_children = if max_jobs >= 0 { max_jobs } else { settings.parallel };
        trace2::region_enter(&Region::new(
            "fetch",
            "fetch-multiple",
            Some(RepositoryId::of(repository)),
        ));
        let outcome = fetch_multiple(
            environment,
            repository,
            directory,
            hash,
            &settings,
            &args,
            &mut state,
            &list,
            max_children,
            depth_value,
            deepen,
            display_format,
            &filter,
            &rla,
            &mut updated_tips,
            &refmap,
            &mut *out,
            &mut *err,
        );
        trace2::region_leave(&Region::new(
            "fetch",
            "fetch-multiple",
            Some(RepositoryId::of(repository)),
        ));
        result = outcome? as i32;
    }
    if write_commit_graph && graph_write_mode != GraphWriteMode::Skip {
        write_commit_graph_after_fetch(
            environment,
            repository,
            directory,
            &refs,
            &odb,
            graph_write_mode,
            &updated_tips,
            err,
        )?;
    }
    if args.enable_auto_gc {
        let mut maint_env = environment.clone();
        if args.refetch {
            let pack_limit = match config.get("gc.autopacklimit") {
                Some(entry) => entry.small_integer()?,
                None => -1,
            };
            if pack_limit != 0 {
                maint_env.push_config(b"gc.autoPackLimit", Some(b"1"));
            }
            let auto = match config.get("maintenance.incremental-repack.auto") {
                Some(entry) => entry.small_integer()?,
                None => -1,
            };
            if auto != 0 {
                maint_env.push_config(b"maintenance.incremental-repack.auto", Some(b"-1"));
            }
        }
        let _ = crate::maintenance::run_auto_maintenance(
            repository,
            &maint_env,
            directory,
            args.verbosity < 0,
            false,
        )?;
    }
    Ok(result as u8)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GraphWriteMode {
    Reachable,
    Tips,
    Skip,
}

#[allow(clippy::too_many_arguments)]
fn write_commit_graph_after_fetch(
    environment: &Environment,
    repository: &Repository,
    directory: &Path,
    refs: &Refs,
    odb: &Odb,
    mode: GraphWriteMode,
    updated_tips: &HashSet<Oid>,
    err: &mut dyn Write,
) -> Result<()> {
    let mut object_dirs = vec![odb.directory().0.to_owned()];
    object_dirs.extend(odb.alternates());
    let Some(dir) = crate::commit_graph::find_object_dir(&object_dirs, None, directory) else {
        return Ok(());
    };
    let mut options = crate::commit_graph::WriteOptions {
        split: true,
        ..crate::commit_graph::WriteOptions::default()
    };
    let mut input: Vec<u8> = Vec::new();
    match mode {
        GraphWriteMode::Tips => {
            options.stdin_commits = true;
            for oid in updated_tips {
                input.extend_from_slice(oid.to_string().as_bytes());
                input.push(b'\n');
            }
        }
        _ => options.reachable = true,
    }
    trace2::region_enter(&Region::new(
        "fetch",
        "write-commit-graph",
        Some(RepositoryId::of(repository)),
    ));
    let result = crate::commit_graph::write(
        repository,
        environment,
        refs,
        odb,
        refs.notices(),
        &object_dirs,
        &dir,
        &options,
        &input,
        err,
    );
    trace2::region_leave(&Region::new(
        "fetch",
        "write-commit-graph",
        Some(RepositoryId::of(repository)),
    ));
    let _ = result?;
    Ok(())
}

fn transport_remote(remote: &remote::Remote) -> Result<TransportRemote> {
    Ok(TransportRemote {
        name: remote.name.clone(),
        url: remote.url.clone(),
        pushurl: remote.pushurl.clone(),
        uploadpack: remote.uploadpack.clone(),
        server_options: remote.server_options.clone(),
        fetch: remote.fetch.to_refspec()?,
        push: remote.push.to_refspec()?,
        foreign_vcs: remote.foreign_vcs.clone(),
    })
}

fn prepare_transport(
    environment: &Environment,
    config: &Config,
    remote: &remote::Remote,
    args: &Args,
) -> Result<Transport> {
    let mut base = transport_remote(remote)?;
    let program = args.upload_pack.clone().or_else(|| base.uploadpack.clone());
    if let Some(program) = program {
        let url = base.url.first().cloned().unwrap_or_default();
        base.uploadpack = Some(fetch_pack::local_upload_program(&program, &url)?);
    }
    let server_options = if args.server_options.is_empty() {
        None
    } else {
        Some(args.server_options.clone())
    };
    let mut transport = Transport::get(environment, config, &base, None, server_options)?;
    transport.set_family(args.family);
    Ok(transport)
}

#[derive(Clone)]
struct TransferOptions {
    uploadpack: Vec<u8>,
    family: Family,
    ref_prefixes: Vec<Vec<u8>>,
    include_tag: bool,
    from_promisor: bool,
    depth: i64,
    deepen_since: Option<Vec<u8>>,
    deepen_not: Vec<Vec<u8>>,
    deepen_relative: bool,
    update_shallow: bool,
    refetch: bool,
    filter: Filter,
    keep: bool,
    quiet: bool,
    verbose: bool,
    no_progress: bool,
    negotiation_restrict_tips: Vec<Oid>,
    negotiation_include_tips: Vec<Oid>,
    bundle: bool,
}

struct Fetching<'a> {
    environment: &'a Environment,
    repository: &'a Repository,
    directory: &'a Path,
    config: &'a Config,
    refs: &'a Refs,
    odb: &'a Odb,
    hash: HashKind,
    args: &'a Args,
    verbosity: i32,
    display_format: DisplayFormat,
    show_forced_updates: bool,
    forced_updates_ms: u64,
    rla: &'a [u8],
    out: &'a mut dyn Write,
    err: &'a mut dyn Write,
    prune: bool,
    tags: TagSetting,
    deepen: bool,
    depth: i64,
    prefetch: bool,
    rla_from_env: Option<Vec<u8>>,
    refmap: &'a RefList,
    follow_raw: Option<Vec<u8>>,
    follow_seen: bool,
    progress: bool,
    pending_error: Option<Vec<u8>>,
    queued_tags: HashMap<Vec<u8>, Oid>,
    rejected_refs: HashSet<Vec<u8>>,
}

struct FetchOneArgs<'a> {
    environment: &'a Environment,
    repository: &'a Repository,
    directory: &'a Path,
    hash: HashKind,
    settings: &'a Settings,
    args: &'a Args,
    state: &'a mut remote::State,
    refs: &'a Refs,
    odb: &'a Odb,
    remote: &'a mut remote::Remote,
    refspecs: Vec<Vec<u8>>,
    prune_tags_ok: bool,
    depth: i64,
    deepen: bool,
    display_format: DisplayFormat,
    filter: &'a Filter,
    rla: &'a [u8],
    updated_tips: &'a mut HashSet<Oid>,
    refmap: &'a RefList,
    out: &'a mut dyn Write,
    err: &'a mut dyn Write,
}

fn collect_gitlinks(
    odb: &Odb,
    tree: &Oid,
    prefix: &mut Vec<u8>,
    out: &mut std::collections::BTreeMap<Vec<u8>, Oid>,
) -> Result<()> {
    let Some(object) = odb.read(tree).map_err(Error::from)? else { return Ok(()) };
    if object.kind != crate::object::ObjectKind::Tree {
        return Ok(());
    }
    for entry in crate::tree::entries(&object.data, tree.kind()) {
        let entry = entry?;
        let base_len = prefix.len();
        prefix.extend_from_slice(entry.name);
        match entry.mode {
            crate::tree::Mode::GITLINK => {
                out.insert(prefix.clone(), entry.oid);
            }
            crate::tree::Mode::DIRECTORY => {
                prefix.push(b'/');
                collect_gitlinks(odb, &entry.oid, prefix, out)?;
            }
            _ => {}
        }
        prefix.truncate(base_len);
    }
    Ok(())
}

pub(crate) fn gitlinks_of_commit(odb: &Odb, commit: &Oid) -> Result<std::collections::BTreeMap<Vec<u8>, Oid>> {
    let mut out = std::collections::BTreeMap::new();
    let Some(headers) = odb.commit(commit).map_err(Error::from)? else { return Ok(out) };
    let mut prefix = Vec::new();
    collect_gitlinks(odb, &headers.tree, &mut prefix, &mut out)?;
    Ok(out)
}

struct ChangedSubmodule {
    name: Vec<u8>,
    path: Vec<u8>,
    super_oid: Oid,
    new_commits: Vec<Oid>,
}

fn default_name_or_path(work_tree: &Path, path_or_name: &[u8]) -> Option<Vec<u8>> {
    if crate::submodule::is_submodule_populated(work_tree, path_or_name) {
        Some(path_or_name.to_vec())
    } else {
        None
    }
}

fn commit_gitmodules<'a>(
    odb: &Odb,
    cache: &'a mut HashMap<Oid, Option<crate::submodule::Gitmodules>>,
    commit: &Oid,
) -> Result<Option<&'a crate::submodule::Gitmodules>> {
    if !cache.contains_key(commit) {
        let modules = crate::submodule::Gitmodules::load_commit(odb, commit)?;
        cache.insert(*commit, modules);
    }
    Ok(cache.get(commit).and_then(|modules| modules.as_ref()))
}

#[allow(clippy::too_many_arguments)]
fn add_changed_submodule(
    odb: &Odb,
    work_tree: &Path,
    modules: Option<&crate::submodule::Gitmodules>,
    super_oid: Oid,
    path: &[u8],
    new_oid: Oid,
    entries: &mut Vec<ChangedSubmodule>,
) -> Result<()> {
    let name = match modules.and_then(|modules| modules.by_path(path)) {
        Some(module) => module.name.clone(),
        None => {
            let Some(name) = default_name_or_path(work_tree, path) else { return Ok(()) };
            if modules.and_then(|modules| modules.by_name(&name)).is_some() {
                let text = message([
                    &"Submodule in commit " as _,
                    &super_oid.to_string() as _,
                    &" at path: '" as _,
                    &path as _,
                    &"' collides with a submodule named the same. Skipping it." as _,
                ]);
                odb.notices().warning(text);
                return Ok(());
            }
            name
        }
    };
    if let Some(entry) = entries.iter_mut().find(|entry| entry.name == name) {
        if !entry.new_commits.contains(&new_oid) {
            entry.new_commits.push(new_oid);
        }
        return Ok(());
    }
    entries.push(ChangedSubmodule {
        name,
        path: path.to_vec(),
        super_oid,
        new_commits: vec![new_oid],
    });
    Ok(())
}

fn collected_changed_submodules(
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    before_tips: &HashSet<Oid>,
    updated_tips: &HashSet<Oid>,
) -> Result<Vec<ChangedSubmodule>> {
    if updated_tips.is_empty() {
        return Ok(Vec::new());
    }
    let Some(work_tree) = repository.work_tree.as_deref() else { return Ok(Vec::new()) };
    let mut known: HashSet<Oid> = HashSet::new();
    let mut stack: Vec<Oid> = before_tips.iter().copied().collect();
    if let crate::refs::Resolution::Found { oid, .. } = refs.resolve(b"HEAD")? {
        stack.push(oid);
    }
    while let Some(oid) = stack.pop() {
        if !known.insert(oid) {
            continue;
        }
        if let Some(headers) = odb.commit(&oid).map_err(Error::from)? {
            stack.extend(headers.parents);
        }
    }
    let mut entries: Vec<ChangedSubmodule> = Vec::new();
    let mut modules_cache: HashMap<Oid, Option<crate::submodule::Gitmodules>> = HashMap::new();
    let mut visited: HashSet<Oid> = HashSet::new();
    let mut queue: Vec<Oid> = updated_tips.iter().copied().collect();
    while let Some(oid) = queue.pop() {
        if known.contains(&oid) || !visited.insert(oid) {
            continue;
        }
        let Some(headers) = odb.commit(&oid).map_err(Error::from)? else { continue };
        let current = gitlinks_of_commit(odb, &oid)?;
        let modules = commit_gitmodules(odb, &mut modules_cache, &oid)?;
        if headers.parents.is_empty() {
            for (path, new_oid) in &current {
                add_changed_submodule(odb, work_tree, modules, oid, path, *new_oid, &mut entries)?;
            }
        } else {
            for parent in &headers.parents {
                let parent_links = gitlinks_of_commit(odb, parent)?;
                for (path, new_oid) in &current {
                    if parent_links.get(path) != Some(new_oid) {
                        add_changed_submodule(odb, work_tree, modules, oid, path, *new_oid, &mut entries)?;
                    }
                }
            }
        }
        queue.extend(headers.parents);
    }
    Ok(entries)
}

fn open_submodule_for_fetch(
    environment: &Environment,
    repository: &Repository,
    module: Option<&crate::submodule::Submodule>,
    path: &[u8],
) -> Result<Option<Repository>> {
    let Some(work_tree) = repository.work_tree.as_deref() else { return Ok(None) };
    if crate::submodule::is_submodule_populated(work_tree, path)
        && let Some(sub) = crate::submodule::open_submodule_at(environment, work_tree, path)?
    {
        return Ok(Some(sub));
    }
    let name = match module {
        Some(module) => module.name.clone(),
        None => {
            if !crate::submodule::is_submodule_populated(work_tree, path) {
                return Ok(None);
            }
            path.to_vec()
        }
    };
    let Ok(gitdir) = crate::submodule::submodule_name_to_gitdir(repository, &name) else { return Ok(None) };
    if !crate::submodule::is_git_directory_path(&gitdir) {
        return Ok(None);
    }
    let mut env = crate::submodule::submodule_env(environment);
    env.set("GIT_DIR", gitdir.as_os_str());
    match Repository::discover(&env, &gitdir)? {
        crate::repository::Discovery::Found(sub) => Ok(Some(sub)),
        crate::repository::Discovery::NotFound(_) => Ok(None),
    }
}

fn open_changed_submodule_for_fetch(
    environment: &Environment,
    repository: &Repository,
    module: Option<&crate::submodule::Submodule>,
    path: &[u8],
) -> Result<Option<Repository>> {
    let Some(work_tree) = repository.work_tree.as_deref() else { return Ok(None) };
    if crate::submodule::is_submodule_populated(work_tree, path)
        && let Some(mut sub) = crate::submodule::open_submodule_at(environment, work_tree, path)?
    {
        sub.work_tree = Some(sub.git_dir.clone());
        return Ok(Some(sub));
    }
    let Some(module) = module else { return Ok(None) };
    let Ok(gitdir) = crate::submodule::submodule_name_to_gitdir(repository, &module.name) else { return Ok(None) };
    if !crate::submodule::is_git_directory_path(&gitdir) {
        return Ok(None);
    }
    let mut env = crate::submodule::submodule_env(environment);
    env.set("GIT_DIR", gitdir.as_os_str());
    match Repository::discover(&env, &gitdir)? {
        crate::repository::Discovery::Found(mut sub) => {
            sub.work_tree = Some(sub.git_dir.clone());
            Ok(Some(sub))
        }
        crate::repository::Discovery::NotFound(_) => Ok(None),
    }
}

fn submodule_has_commits(environment: &Environment, repository: &Repository, path: &[u8], commits: &[Oid]) -> Result<bool> {
    if commits.is_empty() {
        return Ok(true);
    }
    let Some(work_tree) = repository.work_tree.as_deref() else { return Ok(false) };
    let Some(sub_repository) = crate::submodule::open_submodule_at(environment, work_tree, path)? else {
        return Ok(false);
    };
    let sub_env = crate::submodule::submodule_env(environment);
    let sub_directory = sub_repository.work_tree.clone().unwrap_or_else(|| sub_repository.git_dir.clone());
    let refs = Refs::open(&sub_repository)?;
    let odb = Odb::open(&sub_repository, &sub_env, &sub_directory, &refs)?;
    let mut reachable: HashSet<Oid> = HashSet::new();
    let mut stack: Vec<Oid> = Vec::new();
    for reference in refs.list(b"refs/")? {
        stack.push(reference.oid);
    }
    if let crate::refs::Resolution::Found { oid, .. } = refs.resolve(b"HEAD")? {
        stack.push(oid);
    }
    while let Some(oid) = stack.pop() {
        if !reachable.insert(oid) {
            continue;
        }
        if let Some(headers) = odb.commit(&oid).map_err(Error::from)? {
            stack.extend(headers.parents);
        }
    }
    for commit in commits {
        if !odb.exists(commit).map_err(Error::from)? || !reachable.contains(commit) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn fetch_recurse_mode(
    command_line: RecurseSubmodules,
    default_option: RecurseSubmodules,
    module: Option<&crate::submodule::Submodule>,
    name: &[u8],
    config: &Config,
) -> Result<RecurseSubmodules> {
    if command_line != RecurseSubmodules::Default {
        return Ok(command_line);
    }
    let mut fetch_recurse = module.map(|module| match module.fetch_recurse {
        crate::submodule::FetchRecurse::On => RecurseSubmodules::On,
        crate::submodule::FetchRecurse::Off => RecurseSubmodules::Off,
        crate::submodule::FetchRecurse::OnDemand => RecurseSubmodules::OnDemand,
        crate::submodule::FetchRecurse::Error => RecurseSubmodules::Error,
        crate::submodule::FetchRecurse::None => RecurseSubmodules::Default,
    });
    if let Some(value) = crate::submodule::config_value(config, name, b"fetchRecurseSubmodules") {
        fetch_recurse = Some(parse_fetch_recurse_submodules_arg(
            "submodule.fetchRecurseSubmodules",
            value,
        )?);
    }
    Ok(match fetch_recurse {
        Some(mode) if mode != RecurseSubmodules::Default => mode,
        _ => default_option,
    })
}

fn child_fetch_args(
    parent: &Args,
    settings: &Settings,
    prefix: &[u8],
    default_argv: &[u8],
    prune: bool,
    prune_tags: bool,
) -> Result<Args> {
    let mut args = Args::default();
    args.verbosity = parent.verbosity;
    args.dry_run = parent.dry_run;
    args.prune = Some(prune);
    args.prune_tags = Some(prune_tags);
    args.update_head_ok = parent.update_head_ok;
    args.force = parent.force;
    args.keep = parent.keep;
    args.tags = parent.tags;
    args.family = parent.family;
    args.porcelain = parent.porcelain;
    args.write_fetch_head = parent.write_fetch_head;
    args.recurse_submodules = match settings.recurse_submodules {
        RecurseSubmodules::Off => RecurseSubmodules::Off,
        RecurseSubmodules::On => RecurseSubmodules::On,
        RecurseSubmodules::OnDemand => RecurseSubmodules::OnDemand,
        _ => RecurseSubmodules::Default,
    };
    args.recurse_submodules_default =
        parse_fetch_recurse_submodules_arg("--recurse-submodules-default", default_argv)?;
    args.submodule_prefix = prefix.to_vec();
    Ok(args)
}

fn child_option_words(args: &Args) -> Vec<Vec<u8>> {
    let mut words: Vec<Vec<u8>> = Vec::new();
    if args.dry_run {
        words.push(b"--dry-run".to_vec());
    }
    if let Some(prune) = args.prune {
        words.push(if prune { b"--prune".to_vec() } else { b"--no-prune".to_vec() });
    }
    if let Some(prune) = args.prune_tags {
        words.push(if prune { b"--prune-tags".to_vec() } else { b"--no-prune-tags".to_vec() });
    }
    if args.update_head_ok {
        words.push(b"--update-head-ok".to_vec());
    }
    if args.force {
        words.push(b"--force".to_vec());
    }
    if args.keep {
        words.push(b"--keep".to_vec());
    }
    match args.recurse_submodules {
        RecurseSubmodules::On => words.push(b"--recurse-submodules".to_vec()),
        RecurseSubmodules::Off => words.push(b"--no-recurse-submodules".to_vec()),
        RecurseSubmodules::OnDemand => words.push(b"--recurse-submodules=on-demand".to_vec()),
        _ => {}
    }
    match args.tags {
        TagSetting::Set => words.push(b"--tags".to_vec()),
        TagSetting::Unset => words.push(b"--no-tags".to_vec()),
        TagSetting::Default => {}
    }
    if args.verbosity >= 2 {
        words.push(b"-v".to_vec());
    }
    if args.verbosity >= 1 {
        words.push(b"-v".to_vec());
    } else if args.verbosity < 0 {
        words.push(b"-q".to_vec());
    }
    match args.family {
        Family::Ipv4 => words.push(b"--ipv4".to_vec()),
        Family::Ipv6 => words.push(b"--ipv6".to_vec()),
        Family::Auto => {}
    }
    if !args.write_fetch_head {
        words.push(b"--no-write-fetch-head".to_vec());
    }
    if args.porcelain {
        words.push(b"--porcelain".to_vec());
    }
    words
}

fn trace_child_fetch(args: &Args, prefix: &[u8], default_argv: &[u8], positionals: &[OsString]) {
    let mut words: Vec<Vec<u8>> = vec![b"fetch".to_vec()];
    words.extend(child_option_words(args));
    words.push(b"--recurse-submodules-default".to_vec());
    words.push(default_argv.to_vec());
    let mut prefix_word = b"--submodule-prefix=".to_vec();
    prefix_word.extend_from_slice(prefix);
    words.push(prefix_word);
    for word in positionals {
        words.push(word.as_bytes().to_vec());
    }
    let borrowed: Vec<&[u8]> = words.iter().map(Vec::as_slice).collect();
    crate::trace::builtin_argv(&borrowed);
}

fn write_fetch_error(error: &Error, err: &mut dyn Write) {
    let text = match error {
        Error::Fatal(text) => [&b"fatal: "[..], text.as_slice()].concat(),
        Error::Failed { message, .. } => [&b"error: "[..], message.as_slice()].concat(),
        Error::Unsupported(what) => [&b"xgit: unsupported: "[..], what.as_slice()].concat(),
        Error::Usage { text, .. } => text.clone(),
        _ => Vec::new(),
    };
    if !text.is_empty() {
        let _ = err.write_all(&text);
        let _ = err.write_all(b"\n");
    }
}

fn short_oid(odb: &Odb, oid: &Oid) -> Vec<u8> {
    let digits = odb.unique_digits(oid, 7).unwrap_or_else(|_| oid.kind().hex_len());
    let text = oid.to_string();
    text.as_bytes()[..digits.min(text.len())].to_vec()
}

#[allow(clippy::too_many_arguments)]
fn fetch_in_submodule(
    environment: &Environment,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    index: &crate::index::Index,
    path: &[u8],
    sub_repository: &Repository,
    args: &Args,
    settings: &Settings,
    prefix: &[u8],
    default_argv: &[u8],
    prune: bool,
    prune_tags: bool,
    changed_commits: Option<&[Oid]>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> bool {
    let sub_env = crate::submodule::submodule_env(environment);
    let sub_directory = sub_repository
        .work_tree
        .clone()
        .unwrap_or_else(|| sub_repository.git_dir.clone());
    let sub_args = match child_fetch_args(args, settings, prefix, default_argv, prune, prune_tags) {
        Ok(sub_args) => sub_args,
        Err(error) => {
            write_fetch_error(&error, err);
            return true;
        }
    };
    let _chdir = match crate::submodule::WorkingDirectory::enter(&sub_directory) {
        Ok(chdir) => chdir,
        Err(error) => {
            write_fetch_error(&error, err);
            return true;
        }
    };
    trace_child_fetch(&sub_args, prefix, default_argv, &[]);
    let mut failed = match run(
        &sub_env,
        sub_repository,
        &sub_directory,
        &sub_args,
        &[],
        &[],
        out,
        err,
    ) {
        Ok(0) => false,
        Ok(_) => true,
        Err(error) => {
            write_fetch_error(&error, err);
            true
        }
    };
    let Some(commits) = changed_commits else { return failed };
    let sub_refs = match Refs::open(sub_repository) {
        Ok(sub_refs) => sub_refs,
        Err(error) => {
            write_fetch_error(&error, err);
            return true;
        }
    };
    let sub_odb = match Odb::open(sub_repository, &sub_env, &sub_directory, &sub_refs) {
        Ok(sub_odb) => sub_odb,
        Err(error) => {
            write_fetch_error(&error, err);
            return true;
        }
    };
    let mut missing: Vec<Oid> = Vec::new();
    for commit in commits {
        match sub_odb.exists(commit) {
            Ok(true) => {}
            Ok(false) => missing.push(*commit),
            Err(error) => {
                write_fetch_error(&Error::from(error), err);
                return true;
            }
        }
    }
    if missing.is_empty() {
        return failed;
    }
    let work_tree = repository.work_tree.clone().unwrap_or_else(|| repository.git_dir.clone());
    let state = crate::submodule::RepoState {
        repository,
        environment,
        refs,
        odb,
        index,
        work_tree,
        prefix: args.submodule_prefix.clone(),
        super_prefix: None,
    };
    crate::trace::builtin_argv(&[b"submodule--helper", b"get-default-remote", path]);
    let remote = match crate::submodule::default_remote_for_submodule(&state, path, err) {
        Ok(remote) => remote,
        Err(_) => b"origin".to_vec(),
    };
    let oid_args = match child_fetch_args(args, settings, prefix, b"on-demand", prune, prune_tags) {
        Ok(oid_args) => oid_args,
        Err(error) => {
            write_fetch_error(&error, err);
            return true;
        }
    };
    let mut positionals: Vec<OsString> = vec![OsStr::from_bytes(&remote).to_os_string()];
    for oid in missing {
        positionals.push(OsString::from(oid.to_string()));
    }
    trace_child_fetch(&oid_args, prefix, b"on-demand", &positionals);
    match run(&sub_env, sub_repository, &sub_directory, &oid_args, &[], &positionals, out, err) {
        Ok(0) => {}
        Ok(_) => failed = true,
        Err(error) => {
            write_fetch_error(&error, err);
            failed = true;
        }
    }
    failed
}

#[allow(clippy::too_many_arguments)]
fn fetch_submodules(
    environment: &Environment,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    directory: &Path,
    settings: &Settings,
    args: &Args,
    before_tips: &HashSet<Oid>,
    updated_tips: &HashSet<Oid>,
    prune: bool,
    prune_tags: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8> {
    if settings.recurse_submodules == RecurseSubmodules::Off {
        return Ok(0);
    }
    let Some(work_tree) = repository.work_tree.clone() else { return Ok(0) };
    let index_path = crate::index::Index::path(repository, environment, directory);
    let index = crate::index::Index::read(&index_path, odb.hash(), odb.notices())?;
    let gitmodules = crate::submodule::Gitmodules::load(repository, odb, refs, &index)?;
    let has_absorbed = repository
        .git_dir
        .join("modules")
        .read_dir()
        .is_ok_and(|mut entries| entries.next().is_some());
    let collected = if gitmodules.modules.is_empty() && !has_absorbed {
        Vec::new()
    } else {
        collected_changed_submodules(repository, refs, odb, before_tips, updated_tips)?
    };
    let mut changed: Vec<ChangedSubmodule> = Vec::new();
    for entry in collected {
        let path = match gitmodules.by_name(&entry.name) {
            Some(module) => module.path.clone(),
            None => default_name_or_path(&work_tree, &entry.name),
        };
        if let Some(path) = path
            && submodule_has_commits(environment, repository, &path, &entry.new_commits)?
        {
            continue;
        }
        changed.push(entry);
    }
    changed.sort_by(|left, right| left.name.cmp(&right.name));
    let max_children = match args.max_jobs {
        Some(jobs) if jobs >= 0 => jobs,
        None if settings.submodule_fetch_jobs >= 0 => settings.submodule_fetch_jobs,
        _ => settings.parallel,
    };
    crate::trace::TRACE
        .printf(format!("run_processes_parallel: preparing to run up to {max_children} tasks").as_bytes());

    let quiet = args.verbosity < 0;
    let default_option = args.recurse_submodules_default;
    let mut result: u8 = 0;
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    let mut errors: Vec<Vec<u8>> = Vec::new();
    for entry in index.entries() {
        if entry.mode != crate::tree::Mode::GITLINK || entry.stage != crate::index::Stage::Merged {
            continue;
        }
        let path = entry.path.clone();
        let module = gitmodules.by_path(&path).cloned();
        if module.is_none() && !crate::submodule::is_submodule_populated(&work_tree, &path) {
            continue;
        }
        let name = module.as_ref().map(|module| module.name.clone()).unwrap_or_else(|| path.clone());
        if seen.contains(&name) {
            continue;
        }
        let mode = fetch_recurse_mode(
            settings.recurse_submodules,
            default_option,
            module.as_ref(),
            &name,
            &repository.config,
        )?;
        let changed_entry = changed.iter().find(|changed| changed.name == name);
        let default_argv: &[u8] = match mode {
            RecurseSubmodules::On => b"yes",
            RecurseSubmodules::Off => continue,
            _ => {
                if changed_entry.is_none() {
                    continue;
                }
                b"on-demand"
            }
        };
        let Some(sub_repository) = open_submodule_for_fetch(environment, repository, module.as_ref(), &path)? else {
            if !crate::submodule::is_empty_directory(&work_tree.join(OsStr::from_bytes(&path))) {
                result = 1;
                let line = message([
                    &"Could not access submodule '" as _,
                    &path as _,
                    &"'\n" as _,
                ]);
                let _ = err.write_all(&line);
            }
            continue;
        };
        if !quiet {
            let line = message([
                &"Fetching submodule " as _,
                &args.submodule_prefix as _,
                &path as _,
                &"\n" as _,
            ]);
            let _ = err.write_all(&line);
        }
        seen.insert(name.clone());
        let display_path = module
            .as_ref()
            .and_then(|module| module.path.clone())
            .unwrap_or_else(|| path.clone());
        let mut prefix = args.submodule_prefix.clone();
        prefix.extend_from_slice(&display_path);
        prefix.push(b'/');
        if fetch_in_submodule(
            environment,
            repository,
            refs,
            odb,
            &index,
            &display_path,
            &sub_repository,
            args,
            settings,
            &prefix,
            default_argv,
            prune,
            prune_tags,
            changed_entry.map(|changed| changed.new_commits.as_slice()),
            out,
            err,
        ) {
            result = 1;
            errors.push(name);
        }
    }

    let mut changed_modules: HashMap<Oid, Option<crate::submodule::Gitmodules>> = HashMap::new();
    for changed_entry in &changed {
        if seen.contains(&changed_entry.name) {
            continue;
        }
        let modules = commit_gitmodules(odb, &mut changed_modules, &changed_entry.super_oid)?;
        let Some(module) = modules.and_then(|modules| modules.by_path(&changed_entry.path).cloned()) else {
            continue;
        };
        if !crate::submodule::is_module_active(repository, environment, &module, &changed_entry.path)? {
            continue;
        }
        if seen.contains(&module.name) {
            continue;
        }
        let mode = fetch_recurse_mode(
            settings.recurse_submodules,
            default_option,
            Some(&module),
            &module.name,
            &repository.config,
        )?;
        let default_argv: &[u8] = match mode {
            RecurseSubmodules::On => b"yes",
            RecurseSubmodules::Off => continue,
            _ => b"on-demand",
        };
        let Some(sub_repository) =
            open_changed_submodule_for_fetch(environment, repository, Some(&module), &changed_entry.path)?
        else {
            let line = message([
                &"Could not access submodule '" as _,
                &changed_entry.path as _,
                &"' at commit " as _,
                &short_oid(odb, &changed_entry.super_oid) as _,
                &"\n" as _,
            ]);
            let _ = err.write_all(&line);
            continue;
        };
        let display_path = module.path.clone().unwrap_or_else(|| changed_entry.path.clone());
        let short = short_oid(odb, &changed_entry.super_oid);
        if !quiet {
            let line = message([
                &"Fetching submodule " as _,
                &args.submodule_prefix as _,
                &display_path as _,
                &" at commit " as _,
                &short as _,
                &"\n" as _,
            ]);
            let _ = err.write_all(&line);
        }
        seen.insert(module.name.clone());
        let mut prefix = args.submodule_prefix.clone();
        prefix.extend_from_slice(&display_path);
        prefix.push(b'/');
        if fetch_in_submodule(
            environment,
            repository,
            refs,
            odb,
            &index,
            &display_path,
            &sub_repository,
            args,
            settings,
            &prefix,
            default_argv,
            prune,
            prune_tags,
            Some(changed_entry.new_commits.as_slice()),
            out,
            err,
        ) {
            result = 1;
            errors.push(module.name.clone());
        }
    }
    if !errors.is_empty() {
        let mut text = b"Errors during submodule fetch:\n".to_vec();
        for name in &errors {
            text.push(b'\t');
            text.extend_from_slice(name);
            text.push(b'\n');
        }
        let _ = err.write_all(&text);
    }
    Ok(result)
}

fn fetch_one(one: FetchOneArgs<'_>) -> Result<u8> {
    let hash = one.hash;
    let remote_via_config = one.remote.configured;
    let mut transport = prepare_transport(one.environment, &one.repository.config, one.remote, one.args)?;
    transport.set_git_dir(one.repository.git_dir.clone());
    transport.set_client_repository(one.repository);
    let prune = match one.args.prune {
        Some(prune) => prune,
        None => match one.remote.prune {
            Some(prune) => prune,
            None => one.settings.prune.unwrap_or_default(),
        },
    };
    let prune_tags = match one.args.prune_tags {
        Some(prune) => prune,
        None => match one.remote.prune_tags {
            Some(prune) => prune,
            None => one.settings.prune_tags.unwrap_or_default(),
        },
    };
    let maybe_prune_tags = one.prune_tags_ok && prune_tags;
    if maybe_prune_tags && remote_via_config {
        one.remote.fetch.append(remote::TAG_REFSPEC)?;
    }
    let mut rs = RefList::new(hash);
    if maybe_prune_tags && (!one.refspecs.is_empty() || !remote_via_config) {
        rs.append(remote::TAG_REFSPEC)?;
    }
    let mut i = 0;
    while i < one.refspecs.len() {
        let spec = one.refspecs[i].clone();
        if spec == b"tag" {
            i += 1;
            if i >= one.refspecs.len() {
                return Err(Error::fatal("you need to specify a tag name"));
            }
            let name = &one.refspecs[i];
            let mut expanded = b"refs/tags/".to_vec();
            expanded.extend_from_slice(name);
            expanded.extend_from_slice(b":refs/tags/");
            expanded.extend_from_slice(name);
            rs.append(&expanded)?;
        } else {
            rs.append(&spec)?;
        }
        i += 1;
    }
    if one.args.stdin_refspecs {
        use std::io::Read as _;
        let mut input = Vec::new();
        std::io::stdin()
            .read_to_end(&mut input)
            .map_err(|error| Error::fatal(format!("could not read from stdin: {error}")))?;
        let mut at = 0;
        while at < input.len() {
            let end = input[at..].iter().position(|&byte| byte == b'\n').map_or(input.len(), |o| at + o);
            rs.append(&input[at..end])?;
            at = end + 1;
        }
    }

    let effective_show_forced = one.args.show_forced_updates.unwrap_or(one.settings.show_forced_updates);
    let progress = match one.args.progress {
        Some(progress) => progress,
        None => one.args.verbosity >= 0 && std::io::stderr().is_terminal(),
    };
    transport.set_verbosity(one.args.verbosity, progress);
    let rla_from_env = one.environment.get("GIT_REFLOG_ACTION").map(|value| value.as_bytes().to_vec());
    let out = one.out;
    let err = one.err;
    let mut fx = Fetching {
        environment: one.environment,
        repository: one.repository,
        directory: one.directory,
        config: &one.repository.config,
        refs: one.refs,
        odb: one.odb,
        hash,
        args: one.args,
        verbosity: one.args.verbosity,
        display_format: one.display_format,
        show_forced_updates: effective_show_forced,
        forced_updates_ms: 0,
        rla: one.rla,
        out: &mut *out,
        err: &mut *err,
        prune,
        tags: one.args.tags,
        deepen: one.deepen,
        depth: one.depth,
        prefetch: one.args.prefetch,
        rla_from_env,
        refmap: one.refmap,
        follow_raw: one.settings.follow_remote_head_raw.clone(),
        follow_seen: one.settings.follow_remote_head_seen,
        progress,
        pending_error: None,
        queued_tags: HashMap::new(),
        rejected_refs: HashSet::new(),
    };
    let before_tips: HashSet<Oid> = {
        let mut tips = HashSet::new();
        for reference in one.refs.list(b"refs/")? {
            tips.insert(reference.oid);
        }
        if let crate::refs::Resolution::Found { oid, .. } = one.refs.resolve(b"HEAD")? {
            tips.insert(oid);
        }
        tips
    };
    let code = do_fetch(
        &mut fx,
        &mut transport,
        one.state,
        one.remote,
        &mut rs,
        one.filter,
        &mut *one.updated_tips,
    )?;
    let _ = transport.disconnect();
    drop(fx);
    if code == 0
        && fetch_submodules(
            one.environment,
            one.repository,
            one.refs,
            one.odb,
            one.directory,
            one.settings,
            one.args,
            &before_tips,
            one.updated_tips,
            prune,
            prune_tags,
            out,
            err,
        )?
            != 0
    {
        return Ok(1);
    }
    Ok(code)
}

#[allow(clippy::too_many_arguments)]
fn fetch_multiple(
    environment: &Environment,
    repository: &Repository,
    directory: &Path,
    hash: HashKind,
    settings: &Settings,
    args: &Args,
    state: &mut remote::State,
    list: &[Vec<u8>],
    max_children: i64,
    depth: i64,
    deepen: bool,
    display_format: DisplayFormat,
    filter: &Filter,
    rla: &[u8],
    updated_tips: &mut HashSet<Oid>,
    refmap: &RefList,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8> {
    if !args.append && args.write_fetch_head {
        fetch_head::truncate_fetch_head(repository)?;
    }
    let parallel = max_children != 1 && list.len() != 1;
    if parallel {
        static TRACE: crate::trace::TraceKey = crate::trace::TraceKey::new("GIT_TRACE");
        TRACE.printf(format!("run_processes_parallel: preparing to run up to {max_children} tasks").as_bytes());
    }
    let mut result: i32 = 0;
    for name in list {
        if args.verbosity >= 0 && display_format != DisplayFormat::Porcelain {
            let mut line = b"Fetching ".to_vec();
            line.extend_from_slice(name);
            line.push(b'\n');
            out.write_all(&line).map_err(display::write_error)?;
            let _ = out.flush();
        }
        let mut child_args = args.clone();
        child_args.append = true;
        child_args.enable_auto_gc = false;
        child_args.write_commit_graph = Some(false);
        child_args.max_jobs = None;
        let mut child_settings = settings.clone();
        if child_args.recurse_submodules != RecurseSubmodules::Default {
            child_settings.recurse_submodules = child_args.recurse_submodules;
        }
        let mut remote = state.remote_get(environment, repository, hash, Some(name), err)?;
        let outcome = match remote.take() {
            None => Err(Error::fatal(message([
                &"no remote repository specified; please specify either a URL or a\n" as _,
                &"remote name from which new revisions should be fetched" as _,
            ]))),
            Some(mut remote) => {
                let child_refs = Refs::open(repository)?;
                let child_odb = Odb::open(repository, environment, directory, &child_refs)?;
                fetch_one(FetchOneArgs {
                    environment,
                    repository,
                    directory,
                    hash,
                    settings: &child_settings,
                    args: &child_args,
                    state,
                    refs: &child_refs,
                    odb: &child_odb,
                    remote: &mut remote,
                    refspecs: Vec::new(),
                    prune_tags_ok: true,
                    depth,
                    deepen,
                    display_format,
                    filter,
                    rla,
                    updated_tips,
                    refmap,
                    out: &mut *out,
                    err: &mut *err,
                })
            }
        };
        match outcome {
            Ok(0) => {}
            Ok(code) => {
                if parallel {
                    let _ = writeln!(err, "could not fetch '{}' (exit code: {})", String::from_utf8_lossy(name), code);
                    result = -1;
                } else {
                    let _ = writeln!(err, "error: could not fetch {}", String::from_utf8_lossy(name));
                    result = 1;
                }
            }
            Err(error) => {
                let message = match &error {
                    Error::Fatal(text) => [&b"fatal: "[..], text.as_slice()].concat(),
                    Error::Failed { message, .. } => [&b"error: "[..], message.as_slice()].concat(),
                    Error::Unsupported(what) => [&b"xgit: unsupported: "[..], what.as_slice()].concat(),
                    Error::Usage { text, .. } => text.clone(),
                    _ => Vec::new(),
                };
                if !message.is_empty() {
                    let _ = err.write_all(&message);
                    let _ = err.write_all(b"\n");
                }
                let status = error.status();
                if parallel {
                    let _ = writeln!(err, "could not fetch '{}' (exit code: {})", String::from_utf8_lossy(name), status);
                    result = -1;
                } else {
                    let _ = writeln!(err, "error: could not fetch {}", String::from_utf8_lossy(name));
                    result = 1;
                }
            }
        }
    }
    Ok(u8::from(result != 0))
}

fn add_merge_config(
    fx: &mut Fetching<'_>,
    ref_map: &mut Vec<FetchRef>,
    remote_refs: &[FetchRef],
    branch: &remote::Branch,
) -> Result<()> {
    for merge in &branch.merge {
        let Some(src) = merge.src.as_deref() else { continue };
        if let Some(existing) = ref_map
            .iter_mut()
            .find(|reference| remote::refname_match(src, &reference.name) != 0)
        {
            existing.fetch_head_status = FetchHeadStatus::Merge;
            continue;
        }
        let before = ref_map.len();
        let refspec = crate::refspec::RefspecItem { src: Some(src.to_vec()), ..Default::default() };
        remote::get_fetch_map(
            remote_refs,
            &refspec,
            ref_map,
            true,
            fx.refs,
            fx.hash,
            fx.err,
        )?;
        for reference in &mut ref_map[before..] {
            reference.fetch_head_status = FetchHeadStatus::Merge;
        }
    }
    Ok(())
}

fn find_non_local_tags(
    fx: &Fetching<'_>,
    remote_refs: &[FetchRef],
    queued_tags: &HashMap<Vec<u8>, Oid>,
    ref_map: &[FetchRef],
    out: &mut Vec<FetchRef>,
) -> Result<()> {
    let mut existing: HashMap<Vec<u8>, Oid> = HashMap::new();
    for reference in fx.refs.list(b"refs/")? {
        existing.insert(reference.name, reference.oid);
    }
    for (name, oid) in queued_tags {
        existing.insert(name.clone(), *oid);
    }
    let fetch_oids: HashSet<Oid> = ref_map.iter().map(|reference| reference.old_oid).collect();
    let mut remote_map: std::collections::BTreeMap<Vec<u8>, (Oid, bool)> = std::collections::BTreeMap::new();
    let mut item: Option<Vec<u8>> = None;
    let drop_item = |remote_map: &mut std::collections::BTreeMap<Vec<u8>, (Oid, bool)>, item: &Option<Vec<u8>>, expected: &Oid| {
        if let Some(name) = item
            && let Some(entry) = remote_map.get_mut(name)
        {
            let _ = expected;
            entry.1 = true;
        }
    };
    for reference in remote_refs {
        if !reference.name.starts_with(b"refs/tags/") {
            continue;
        }
        if reference.name.ends_with(b"^{}") {
            if let Some(name) = &item {
                let item_oid = remote_map.get(name).map_or(reference.old_oid, |entry| entry.0);
                let peeled_known = odb_has(fx.odb, &reference.old_oid)? || fetch_oids.contains(&reference.old_oid);
                let item_known = odb_has(fx.odb, &item_oid)? || fetch_oids.contains(&item_oid);
                if !peeled_known && !item_known {
                    drop_item(&mut remote_map, &item, &item_oid);
                }
            }
            item = None;
            continue;
        }
        if let Some(name) = &item {
            let item_oid = remote_map.get(name).map_or(reference.old_oid, |entry| entry.0);
            if !odb_has(fx.odb, &item_oid)? && !fetch_oids.contains(&item_oid) {
                drop_item(&mut remote_map, &item, &item_oid);
            }
        }
        item = None;
        if remote_map.contains_key(&reference.name) || existing.contains_key(&reference.name) {
            continue;
        }
        remote_map.insert(reference.name.clone(), (reference.old_oid, false));
        item = Some(reference.name.clone());
    }
    if let Some(name) = &item {
        let item_oid = remote_map.get(name).map_or_else(|| Oid::null(fx.hash), |entry| entry.0);
        if !odb_has(fx.odb, &item_oid)? && !fetch_oids.contains(&item_oid) {
            drop_item(&mut remote_map, &item, &item_oid);
        }
    }
    for (name, (oid, ignore)) in remote_map {
        if ignore {
            continue;
        }
        let mut reference = FetchRef::advertised(name.clone(), oid, None);
        reference.peer_ref =
            Some(remote::PeerRef { name, old_oid: Oid::null(fx.hash), force: false });
        out.push(reference);
    }
    let _ = fx;
    let _ = remote_refs;
    let _ = queued_tags;
    Ok(())
}

fn odb_has(odb: &Odb, oid: &Oid) -> Result<bool> {
    odb.exists(oid).map_err(Error::from)
}

#[allow(clippy::too_many_arguments)]
fn get_ref_map(
    fx: &mut Fetching<'_>,
    remote: &mut remote::Remote,
    remote_refs: &[FetchRef],
    rs: &mut RefList,
    tags: TagSetting,
    autotags: &mut bool,
    refmap: &RefList,
    branch: Option<&remote::Branch>,
) -> Result<Vec<FetchRef>> {
    let mut ref_map: Vec<FetchRef> = Vec::new();
    let mut orefs: Vec<FetchRef> = Vec::new();
    if fx.prefetch {
        rs.filter_prefetch();
        remote.fetch.filter_prefetch();
    }
    if !rs.is_empty() {
        for item in rs.items.clone() {
            remote::get_fetch_map(remote_refs, &item, &mut ref_map, false, fx.refs, fx.hash, fx.err)?;
            if item.dst.as_ref().is_some_and(|dst| !dst.is_empty()) {
                *autotags = true;
            }
        }
        for reference in &mut ref_map {
            reference.fetch_head_status = FetchHeadStatus::Merge;
        }
        let fetch_refspec = if !refmap.is_empty() { refmap.clone() } else { remote.fetch.clone() };
        for item in fetch_refspec.items {
            remote::get_fetch_map(&ref_map, &item, &mut orefs, true, fx.refs, fx.hash, fx.err)?;
        }
    } else if !refmap.is_empty() {
        return Err(Error::fatal("--refmap option is only meaningful with command-line refspec(s)"));
    } else {
        let has_merge = branch.is_some_and(|branch| branch.set_merge);
        let branch_remote_matches = branch.is_some_and(|branch| {
            branch.remote_name.as_deref() == Some(remote.name.as_slice())
        });
        if !remote.fetch.is_empty() || (has_merge && branch_remote_matches) {
            let fetch_items = remote.fetch.items.clone();
            for (i, item) in fetch_items.into_iter().enumerate() {
                remote::get_fetch_map(remote_refs, &item, &mut ref_map, false, fx.refs, fx.hash, fx.err)?;
                if item.dst.as_ref().is_some_and(|dst| !dst.is_empty()) {
                    *autotags = true;
                }
                if i == 0 && !has_merge && !ref_map.is_empty() && !item.pattern {
                    ref_map[0].fetch_head_status = FetchHeadStatus::Merge;
                }
            }
            if has_merge && branch_remote_matches {
                add_merge_config(fx, &mut ref_map, remote_refs, branch.ok_or_else(|| Error::fatal("BUG: branch"))?)?;
            }
        } else if !fx.prefetch {
            let mut reference = remote::get_remote_ref(remote_refs, b"HEAD")
                .ok_or_else(|| Error::fatal("couldn't find remote ref HEAD"))?;
            reference.fetch_head_status = FetchHeadStatus::Merge;
            ref_map.push(reference);
        }
    }
    if tags == TagSetting::Set {
        let item = crate::refspec::parse_refspec(remote::TAG_REFSPEC, fx.hash, true)
            .ok_or_else(|| Error::fatal("BUG: bad tag refspec"))?;
        remote::get_fetch_map(remote_refs, &item, &mut ref_map, false, fx.refs, fx.hash, fx.err)?;
    } else if tags == TagSetting::Default && *autotags {
        let mut tags_ref_map = Vec::new();
        find_non_local_tags(fx, remote_refs, &HashMap::new(), &ref_map, &mut tags_ref_map)?;
        ref_map.extend(tags_ref_map);
    }
    for mut reference in orefs {
        reference.fetch_head_status = FetchHeadStatus::Ignore;
        ref_map.push(reference);
    }
    let negative_source = if !rs.is_empty() { rs.clone() } else { remote.fetch.clone() };
    ref_map.retain(|reference| !negative_source.negative_matches(&reference.name));
    let mut ref_map = remote::ref_remove_duplicates(ref_map, fx.err)?;
    let mut local: Option<HashMap<Vec<u8>, Oid>> = None;
    for reference in &mut ref_map {
        if let Some(peer) = &mut reference.peer_ref {
            if local.is_none() {
                let mut map = HashMap::new();
                for entry in fx.refs.list(b"refs/")? {
                    map.insert(entry.name, entry.oid);
                }
                local = Some(map);
            }
            if let Some(oid) = local.as_ref().and_then(|map| map.get(&peer.name)) {
                peer.old_oid = *oid;
            }
        }
    }
    Ok(ref_map)
}

#[allow(clippy::too_many_arguments)]
fn do_fetch(
    fx: &mut Fetching<'_>,
    transport: &mut Transport,
    state: &mut remote::State,
    remote: &mut remote::Remote,
    rs: &mut RefList,
    filter: &Filter,
    updated_tips: &mut HashSet<Oid>,
) -> Result<u8> {
    let url = remote.url.first().cloned().unwrap_or_default();
    let mut tags = fx.tags;
    if tags == TagSetting::Default {
        if remote.fetch_tags == 2 {
            tags = TagSetting::Set;
        }
        if remote.fetch_tags == -1 {
            tags = TagSetting::Unset;
        }
    }
    let mut autotags = remote.fetch_tags == 1;

    if !fx.args.append && fx.args.write_fetch_head {
        fetch_head::truncate_fetch_head(fx.repository)?;
    }

    let branch = if rs.is_empty() {
        state.branch_get(
            None,
            fx.environment,
            fx.repository,
            fx.refs,
            fx.odb,
            fx.directory,
            fx.hash,
            fx.err,
        )?
    } else {
        None
    };
    let mut follow_remote_head = remote::FollowRemoteHead::Never;
    let mut ref_prefixes: Vec<Vec<u8>> = Vec::new();
    if !rs.is_empty() {
        ref_prefixes.extend(rs.ref_prefixes());
    } else {
        if !remote.fetch.is_empty() {
            ref_prefixes.extend(remote.fetch.ref_prefixes());
            follow_remote_head = if remote.follow_remote_head != remote::FollowRemoteHead::Unconfigured {
                remote.follow_remote_head
            } else if fx.follow_seen {
                get_follow_remote_head(fx.follow_raw.as_deref(), fx.err)?
            } else {
                remote::FollowRemoteHead::Create
            };
        }
        if let Some(branch) = &branch
            && branch.set_merge
            && branch.remote_name.as_deref() == Some(remote.name.as_slice())
        {
            for merge in &branch.merge {
                if let Some(src) = &merge.src {
                    ref_prefixes.push(src.clone());
                }
            }
        }
        if ref_prefixes.is_empty() {
            ref_prefixes.push(b"HEAD".to_vec());
        }
    }
    if matches!(tags, TagSetting::Set | TagSetting::Default) {
        ref_prefixes.push(b"refs/tags/".to_vec());
    }
    if follow_remote_head != remote::FollowRemoteHead::Never {
        ref_prefixes.push(b"HEAD".to_vec());
    }

    let remote_refs: Vec<FetchRef> = if ref_prefixes.is_empty() {
        Vec::new()
    } else {
        trace2::region_enter(&Region::new(
            "fetch",
            "remote_refs",
            Some(RepositoryId::of(fx.repository)),
        ));
        let options = LsRefsOptions { ref_prefixes: ref_prefixes.clone() };
        let advertisement = transport.get_remote_refs(&options);
        trace2::region_leave(&Region::new(
            "fetch",
            "remote_refs",
            Some(RepositoryId::of(fx.repository)),
        ));
        advertisement?
            .refs
            .into_iter()
            .map(|reference| FetchRef::advertised(reference.name, reference.oid, reference.symref))
            .collect()
    };

    let refmap = fx.refmap;
    let mut ref_map = get_ref_map(
        fx,
        remote,
        &remote_refs,
        rs,
        tags,
        &mut autotags,
        refmap,
        branch.as_ref(),
    )?;
    if !fx.args.update_head_ok {
        check_not_current_branch(fx, &ref_map)?;
    }

    let mut fh = FetchHead::open(fx.repository, fx.args.write_fetch_head, fx.args.atomic)?;
    let mut display = DisplayState::new(
        fx.display_format,
        fx.verbosity,
        Some(&url),
        &ref_map,
        fx.environment,
    );
    let context = UpdateContext { repository: fx.repository, environment: fx.environment, odb: fx.odb };
    let mut transaction: Option<Transaction<'_>> = if fx.args.atomic {
        Some(fx.refs.transaction(&context))
    } else {
        None
    };

    let (restrict_raw, restrict_name) = if !fx.args.negotiation_restrict.is_empty() {
        (fx.args.negotiation_restrict.clone(), "--negotiation-restrict".to_string())
    } else {
        (
            remote.negotiation_restrict.clone(),
            format!("remote.{}.negotiationRestrict", String::from_utf8_lossy(&remote.name)),
        )
    };
    let restrict_tips = add_negotiation_tips(
        fx.environment,
        fx.repository,
        fx.refs,
        fx.odb,
        fx.directory,
        &restrict_raw,
        &restrict_name,
        fx.err,
    )?;
    let (include_raw, include_name) = if !fx.args.negotiation_include.is_empty() {
        (fx.args.negotiation_include.clone(), "--negotiation-include".to_string())
    } else {
        (
            remote.negotiation_include.clone(),
            format!("remote.{}.negotiationInclude", String::from_utf8_lossy(&remote.name)),
        )
    };
    let include_tips = add_negotiation_tips(
        fx.environment,
        fx.repository,
        fx.refs,
        fx.odb,
        fx.directory,
        &include_raw,
        &include_name,
        fx.err,
    )?;
    let uploadpack = fx
        .args
        .upload_pack
        .clone()
        .or_else(|| remote.uploadpack.clone())
        .unwrap_or_else(|| b"git-upload-pack".to_vec());
    let transfer = TransferOptions {
        uploadpack,
        family: fx.args.family,
        ref_prefixes: ref_prefixes.clone(),
        include_tag: tags == TagSetting::Default && autotags,
        from_promisor: *filter != Filter::None,
        depth: fx.depth,
        deepen_since: if fx.deepen { fx.args.deepen_since.clone() } else { None },
        deepen_not: if fx.deepen { fx.args.deepen_not.clone() } else { Vec::new() },
        deepen_relative: fx.args.deepen.is_some(),
        update_shallow: fx.args.update_shallow,
        refetch: fx.args.refetch,
        filter: filter.clone(),
        keep: fx.args.keep,
        quiet: fx.verbosity < 0,
        verbose: fx.verbosity > 1,
        no_progress: !fx.progress,
        negotiation_restrict_tips: restrict_tips,
        negotiation_include_tips: include_tips,
        bundle: transport.is_bundle(),
    };

    let mut retcode: u8 = 0;
    if fx.prune {
        let prune_rs = if !rs.is_empty() { rs.clone() } else { remote.fetch.clone() };
        if prune_refs(fx, &mut display, &prune_rs, &ref_map, transaction.as_mut(), &context)? {
            retcode = 1;
        }
    }
    if transaction.is_none() {
        transaction = Some(fx.refs.batch_transaction(&context));
    }

    let mut display_array: Vec<DisplayInfo> = Vec::new();
    let mut summary_width = 0usize;
    let mut atomic_failed = false;
    if fetch_and_consume_refs(
        fx,
        transport,
        &mut display,
        &url,
        &mut ref_map,
        &mut fh,
        &mut display_array,
        &mut transaction,
        &transfer,
    )? {
        retcode = 1;
    }

    if retcode == 0 && tags == TagSetting::Default && autotags {
        let mut tags_ref_map = Vec::new();
        find_non_local_tags(fx, &remote_refs, &fx.queued_tags, &ref_map, &mut tags_ref_map)?;
        if !tags_ref_map.is_empty() {
            let mut backfill = transfer.clone();
            backfill.include_tag = false;
            backfill.depth = 0;
            backfill.deepen_since = None;
            backfill.deepen_not = Vec::new();
            backfill.deepen_relative = false;
            for reference in &ref_map {
                if !reference.old_oid.is_null()
                    && !backfill.negotiation_include_tips.contains(&reference.old_oid)
                {
                    backfill.negotiation_include_tips.push(reference.old_oid);
                }
            }
            if fetch_and_consume_refs(
                fx,
                transport,
                &mut display,
                &url,
                &mut tags_ref_map,
                &mut fh,
                &mut display_array,
                &mut transaction,
                &backfill,
            )? {
                retcode = 1;
            }
        }
    }

    if retcode == 0 {
        if fx.verbosity >= 0 {
            summary_width = display::summary_width(&ref_map, fx.odb);
        }
        if commit_ref_transaction(fx, &mut transaction, fx.args.atomic, &remote.name)? {
            retcode = 1;
            if fx.args.atomic {
                atomic_failed = true;
            }
        }
    }

    if retcode != 0 && fx.args.atomic {
        atomic_failed = true;
    }

    if !atomic_failed {
        fh.commit()?;
        collect_updated_tips(fx, &ref_map, updated_tips)?;
        if fx.args.set_upstream {
            set_upstream(fx, state, remote, &ref_map)?;
        }
        if follow_remote_head != remote::FollowRemoteHead::Never {
            let _ = set_head(fx, remote, &remote_refs, follow_remote_head);
        }
    }

    if retcode != 0 && !fx.args.atomic && transaction.is_some() {
        let _ = commit_ref_transaction(fx, &mut transaction, false, &remote.name)?;
    }

    for mut info in display_array {
        if !info.failed && fx.rejected_refs.contains(&info.refname) {
            info.failed = true;
        }
        info.display(&mut display, summary_width, fx.out, fx.err)?;
    }
    if retcode != 0
        && let Some(text) = fx.pending_error.take()
    {
        let _ = fx.err.write_all(&message([&"error: " as _, &text as _, &"\n" as _]));
    }
    fh.close();
    Ok(retcode)
}

/// Whether a remote is a promisor remote here, and the filter spec it records.
fn promisor_config(config: &Config, name: &[u8]) -> Result<(bool, Option<Vec<u8>>)> {
    let mut promisor = false;
    let mut filter = None;
    for entry in config.entries() {
        let Some((Some(section), sub)) = split_key(&entry.key, "remote") else { continue };
        if section != name {
            continue;
        }
        if sub == b"promisor" {
            promisor = entry.flag()?;
        } else if sub == b"partialclonefilter" {
            filter = entry.value.clone();
        }
    }
    Ok((promisor, filter))
}

/// Upstream `fetch_one_setup_partial`: registers a new partial clone for an explicit
/// filter, or inherits the filter a promisor remote records.
fn fetch_one_setup_partial(
    environment: &Environment,
    repository: &Repository,
    remote: &remote::Remote,
    requested: &Filter,
    no_filter: bool,
) -> Result<Filter> {
    if no_filter {
        return Ok(Filter::None);
    }
    if *requested != Filter::None {
        partial_clone_register(environment, repository, &remote.name, requested)?;
        return Ok(requested.clone());
    }
    let (promisor, spec) = promisor_config(&repository.config, &remote.name)?;
    if promisor
        && let Some(spec) = spec
        && let Ok(parsed) = Filter::parse_allow_auto(&spec)
    {
        return Ok(parsed);
    }
    Ok(Filter::None)
}

/// Upstream `partial_clone_register`: makes the remote a promisor remote and records the
/// filter spec as the default for later fetches.
pub(crate) fn partial_clone_register(
    environment: &Environment,
    repository: &Repository,
    remote_name: &[u8],
    filter: &Filter,
) -> Result<()> {
    let (promisor, existing) = promisor_config(&repository.config, remote_name)?;
    if existing.is_some() {
        return Ok(());
    }
    if !promisor {
        let version = repository.config.integer("core.repositoryformatversion")?.unwrap_or(-1);
        if version < 1 {
            if version == 0 && crate::repository::unknown_extension(&repository.config)?.is_some() {
                return Err(Error::fatal("unable to upgrade repository format to support partial clone"));
            }
            remote::set_config(
                environment,
                repository,
                b"core.repositoryformatversion",
                Some(b"1"),
                Pattern::Any,
            )?;
        }
        let key = [b"remote." as &[u8], remote_name, b".promisor"].concat();
        remote::set_config(environment, repository, &key, Some(b"true"), Pattern::Any)?;
    }
    let key = [b"remote." as &[u8], remote_name, b".partialCloneFilter"].concat();
    if let Some(spec) = filter.spec() {
        remote::set_config(environment, repository, &key, Some(&spec), Pattern::Any)?;
    }
    Ok(())
}

/// Registers the `--filter=blob:none` lazy fetch uses, as the `git fetch` it mirrors does.
pub(crate) fn register_lazy_promisor(
    environment: &Environment,
    repository: &Repository,
    remote_name: &[u8],
) -> Result<()> {
    partial_clone_register(environment, repository, remote_name, &Filter::BlobNone)
}

fn deref_commit(odb: &Odb, oid: &Oid) -> Result<Option<Oid>> {
    let mut current = *oid;
    for _ in 0..100 {
        let Some(object) = odb.read(&current).map_err(Error::from)? else { return Ok(None) };
        match object.kind {
            crate::object::ObjectKind::Tag => {
                let Some(tag) = crate::odb::Tag::parse(&current, &object.data)? else { return Ok(None) };
                current = tag.target;
            }
            crate::object::ObjectKind::Commit => {
                if odb.commit(&current).map_err(Error::from)?.is_none() {
                    return Ok(None);
                }
                return Ok(Some(current));
            }
            _ => return Ok(None),
        }
    }
    Ok(None)
}

fn fetch_head_note(name: &[u8]) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let (kind, what): (&[u8], &[u8]) = if name == b"HEAD" {
        (b"", b"")
    } else if let Some(rest) = name.strip_prefix(b"refs/heads/") {
        (b"branch", rest)
    } else if let Some(rest) = name.strip_prefix(b"refs/tags/") {
        (b"tag", rest)
    } else if let Some(rest) = name.strip_prefix(b"refs/remotes/") {
        (b"remote-tracking branch", rest)
    } else {
        (b"", name)
    };
    let mut note = Vec::new();
    if !what.is_empty() {
        if !kind.is_empty() {
            note.extend_from_slice(kind);
            note.push(b' ');
        }
        note.push(b'\'');
        note.extend_from_slice(what);
        note.extend_from_slice(b"' of ");
    }
    (kind.to_vec(), what.to_vec(), note)
}

fn warning(err: &mut dyn Write, text: &[u8]) {
    let _ = err.write_all(b"warning: ");
    let _ = err.write_all(text);
    let _ = err.write_all(b"\n");
}

#[allow(clippy::too_many_arguments)]
fn prune_refs(
    fx: &mut Fetching<'_>,
    display: &mut DisplayState,
    rs: &RefList,
    ref_map: &[FetchRef],
    transaction: Option<&mut Transaction<'_>>,
    context: &UpdateContext<'_>,
) -> Result<bool> {
    let stale = remote::get_stale_heads(rs, ref_map, fx.refs)?;
    if stale.is_empty() {
        return Ok(false);
    }
    let mut refnames: Vec<Vec<u8>> = stale.iter().map(|reference| reference.name.clone()).collect();
    let mut failed = false;
    if !fx.args.dry_run {
        if let Some(transaction) = transaction {
            for name in &refnames {
                let update = RefUpdate {
                    name: name.clone(),
                    new: Some(NewValue::Deleted),
                    old: None,
                    symbolic: SymbolicPolicy::Follow,
                    log: LogPolicy::Configured,
                    message: b"fetch: prune".to_vec(),
                };
                if let Err(failure) = transaction.add(update) {
                    match failure {
                        AddFailure::Error(error) => {
                            let text = match error {
                                Error::Fatal(text) | Error::Unsupported(text) => text,
                                Error::Failed { message, .. } => message,
                                Error::Usage { text, .. } => text,
                                _ => Vec::new(),
                            };
                            let _ = fx.err.write_all(&message([&"error: " as _, &text as _, &"\n" as _]));
                        }
                        AddFailure::Rejected(rejected) => {
                            let _ = fx
                                .err
                                .write_all(&message([&"error: " as _, &rejected.details as _, &"\n" as _]));
                        }
                    }
                    failed = true;
                }
            }
        } else {
            let mut updates = Vec::new();
            for name in &refnames {
                updates.push(RefUpdate {
                    name: name.clone(),
                    new: Some(NewValue::Deleted),
                    old: None,
                    symbolic: SymbolicPolicy::Follow,
                    log: LogPolicy::Configured,
                    message: b"fetch: prune".to_vec(),
                });
            }
            if let Err(error) = fx.refs.update(updates, context) {
                let text = match error {
                    Error::Fatal(text) | Error::Unsupported(text) => text,
                    Error::Failed { message, .. } => message,
                    _ => Vec::new(),
                };
                fx.pending_error = Some(text);
                failed = true;
            }
        }
    }
    if fx.verbosity >= 0 {
        let width = display::summary_width(&stale, fx.odb);
        let zero = Oid::null(fx.hash);
        for reference in &stale {
            let old_oid = reference.old_oid;
            display.display_ref_update(
                b'-',
                b"[deleted]",
                None,
                b"(none)",
                &reference.name,
                &old_oid,
                &zero,
                width,
                fx.out,
                fx.err,
            )?;
        }
        refnames.sort();
        let deleted: HashSet<Vec<u8>> = refnames.iter().cloned().collect();
        for reference in fx.refs.list(b"refs/")? {
            if !reference.is_symbolic {
                continue;
            }
            if let Some(crate::refs::Target::Symbolic(target)) = fx.refs.read(&reference.name)?
                && deleted.contains(&target)
            {
                let line = if fx.args.dry_run {
                    [&reference.name[..], b" will become dangling after ", &target[..], b" is deleted\n"].concat()
                } else {
                    [&reference.name[..], b" has become dangling after ", &target[..], b" was deleted\n"].concat()
                };
                let _ = fx.err.write_all(&[&b"   "[..], &line].concat());
            }
        }
    }
    Ok(failed)
}

fn check_not_current_branch(fx: &mut Fetching<'_>, ref_map: &[FetchRef]) -> Result<()> {
    for reference in ref_map {
        let Some(peer) = &reference.peer_ref else { continue };
        if !peer.name.starts_with(b"refs/heads/") {
            continue;
        }
        if let Some(path) = branch_checked_out(fx.repository, fx.environment, fx.odb, fx.refs, &peer.name)? {
            return Err(Error::fatal(message([
                &"refusing to fetch into branch '" as _,
                &peer.name as _,
                &"' checked out at '" as _,
                &path as _,
                &"'" as _,
            ])));
        }
    }
    Ok(())
}

fn next_line<'a>(rest: &mut &'a [u8]) -> Option<&'a [u8]> {
    let bytes: &'a [u8] = *rest;
    if bytes.is_empty() {
        return None;
    }
    let end = bytes.iter().position(|&byte| byte == b'\n').unwrap_or(bytes.len());
    *rest = if end < bytes.len() { &bytes[end + 1..] } else { &[] };
    let line = &bytes[..end];
    Some(line.strip_suffix(b"\r").unwrap_or(line))
}

fn update_refs(git_dir: &Path, hash: HashKind) -> Option<Vec<Vec<u8>>> {
    let Ok(text) = std::fs::read(git_dir.join("rebase-merge/update-refs")) else {
        return Some(Vec::new());
    };
    let mut rest = text.as_slice();
    let mut names = Vec::new();
    while let Some(name) = next_line(&mut rest) {
        let before = next_line(&mut rest)?;
        if Oid::from_hex(hash, before).is_none() {
            return None;
        }
        let after = next_line(&mut rest)?;
        if Oid::from_hex(hash, after).is_none() {
            return None;
        }
        names.push(name.to_vec());
    }
    Some(names)
}

/// Every branch checked out in this or another worktree, with the worktree's path.
pub fn checked_out_branches(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    refs: &Refs,
) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let hash = repository.format.hash;
    let mut checked: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for wt in get_worktrees(repository, refs)?.iter().filter(|wt| !wt.is_bare) {
        if let Some(head_ref) = &wt.head_ref {
            checked.push((head_ref.clone(), wt.path.clone()));
        }
        let git_dir = wt.git_dir(repository);
        let wt_refs = worktree_refs(repository, &git_dir)?;
        let wt_repository = Repository {
            git_dir: git_dir.clone(),
            common_dir: repository.common_dir.clone(),
            work_tree: Some(PathBuf::from(OsStr::from_bytes(&wt.path))),
            worktree_config_is_bogus: repository.worktree_config_is_bogus,
            format: repository.format.clone(),
            config: repository.config.clone(),
            setup: repository.setup.clone(),
        };
        let mut status = crate::wt_status::Status::new(&wt_repository, environment, odb, &wt_refs, b"")?;
        status.get_state(false, &crate::index::Index::empty(hash))?;
        let rebasing = status.state.rebase_in_progress || status.state.rebase_interactive_in_progress;
        if rebasing
            && let Some(branch) = &status.state.branch
        {
            checked.push(([b"refs/heads/".as_slice(), branch].concat(), wt.path.clone()));
        }
        if let Some(branch) = &status.state.bisecting_from {
            checked.push(([b"refs/heads/".as_slice(), branch].concat(), wt.path.clone()));
        }
        for name in update_refs(&git_dir, hash).unwrap_or_default() {
            checked.push((name, wt.path.clone()));
        }
    }
    Ok(checked)
}

fn branch_checked_out(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    refs: &Refs,
    refname: &[u8],
) -> Result<Option<Vec<u8>>> {
    Ok(checked_out_branches(repository, environment, odb, refs)?
        .into_iter()
        .find(|(branch, _)| branch == refname)
        .map(|(_, path)| path))
}



fn error_text(error: &Error) -> Vec<u8> {
    match error {
        Error::Fatal(text) | Error::Unsupported(text) => text.clone(),
        Error::Failed { message, .. } => message.clone(),
        Error::Usage { text, .. } => text.clone(),
        Error::Status(status) => format!("status {status}").into_bytes(),
        Error::ClosedOutput => b"closed output".to_vec(),
    }
}

fn commit_ref_transaction(
    fx: &mut Fetching<'_>,
    transaction: &mut Option<Transaction<'_>>,
    is_atomic: bool,
    remote_name: &[u8],
) -> Result<bool> {
    let Some(mut tx) = transaction.take() else { return Ok(false) };
    let result = tx.commit();
    let mut failed = false;
    if let Err(error) = result {
        let text = error_text(&error);
        if !text.is_empty() {
            fx.pending_error = Some(text);
        }
        failed = true;
    }
    if !is_atomic {
        let rejections: Vec<_> = tx.rejections().to_vec();
        let mut conflict_shown = false;
        let mut case_shown = false;
        for rejected in rejections {
            fx.rejected_refs.insert(rejected.name.clone());
            let explained = match rejected.reason {
                crate::refs::Refusal::NameConflict if !conflict_shown => {
                    conflict_shown = true;
                    let text = message([
                        &"some local refs could not be updated; try running\n 'git remote prune " as _,
                        &remote_name as _,
                        &"' to remove any old, conflicting branches" as _,
                    ]);
                    let _ = fx.err.write_all(&message([&"error: " as _, &text as _, &"\n" as _]));
                    true
                }
                crate::refs::Refusal::CaseConflict if !case_shown => {
                    case_shown = true;
                    let text: &[u8] = b"You're on a case-insensitive filesystem, and the remote you are\ntrying to fetch from has references that only differ in casing. It\nis impossible to store such references with the 'files' backend. You\ncan either accept this as-is, in which case you won't be able to\nstore all remote references on disk. Or you can alternatively\nmigrate your repository to use the 'reftable' backend with the\nfollowing command:\n\n    git refs migrate --ref-storage-format=reftable\n\nPlease keep in mind that not all implementations of Git support this\nnew format yet. So if you use tools other than Git to access this\nrepository it may not be an option to migrate to reftables.\n";
                    let _ = fx.err.write_all(&message([&"error: " as _, &text as _, &"\n" as _]));
                    true
                }
                _ => false,
            };
            if !explained {
                if !rejected.details.is_empty() {
                    let _ = fx.err.write_all(&message([
                        &"error: " as _,
                        &rejected.details as _,
                        &"\n" as _,
                    ]));
                } else {
                    let text = message([
                        &"fetching ref " as _,
                        &rejected.name as _,
                        &" failed: " as _,
                        &rejected.reason.message() as _,
                    ]);
                    let _ = fx.err.write_all(&message([&"error: " as _, &text as _, &"\n" as _]));
                }
            }
            failed = true;
        }
    }
    Ok(failed)
}

fn transfer_refs(
    fx: &mut Fetching<'_>,
    transport: &mut Transport,
    url: &[u8],
    ref_map: &mut [FetchRef],
    options: &TransferOptions,
) -> Result<(u8, Vec<Vec<u8>>)> {
    if options.bundle {
        let path = Path::new(OsStr::from_bytes(url));
        let mut sink = |_: &[u8]| -> Result<()> { Ok(()) };
        let status = crate::bundle::fetch_from_bundle(
            fx.repository,
            fx.environment,
            fx.directory,
            path,
            !options.no_progress,
            &mut sink,
            fx.err,
        )?;
        return Ok((status, Vec::new()));
    }
    let indices = crate::transport::fetch_heads(ref_map);
    if transport.is_helper() {
        if options.depth != 0
            || options.deepen_since.is_some()
            || !options.deepen_not.is_empty()
            || options.deepen_relative
            || options.update_shallow
            || options.refetch
            || !matches!(options.filter, Filter::None)
        {
            return Err(Error::unsupported(
                "shallow or filtered fetching with a remote helper",
            ));
        }
        let helper_options = crate::transport::helper::FetchOptions {
            followtags: options.include_tag,
            ..crate::transport::helper::FetchOptions::default()
        };
        let lockfiles = transport.helper_fetch_refs(
            fx.repository,
            fx.environment,
            fx.directory,
            ref_map,
            &indices,
            &helper_options,
        )?;
        fx.odb.look_for_new_packs().map_err(Error::from)?;
        return Ok((0, lockfiles));
    }
    let mut sought: Vec<fetch_pack::Sought> = Vec::new();
    let mut sought_index: Vec<usize> = Vec::new();
    for index in indices {
        let reference = &ref_map[index];
        sought.push(fetch_pack::Sought {
            name: reference.name.clone(),
            oid: reference.old_oid,
            status: fetch_pack::MatchStatus::NotMatched,
            exact_oid: reference.exact_oid,
        });
        sought_index.push(index);
    }
    let mut args = fetch_pack::Args { uploadpack: options.uploadpack.clone(), family: options.family, ..fetch_pack::Args::default() };
    args.quiet = options.quiet;
    args.lock_pack = true;
    args.pack_lockfiles = true;
    args.keep_pack = options.keep;
    args.use_thin_pack = true;
    args.include_tag = options.include_tag;
    args.verbose = options.verbose;
    args.depth = options.depth;
    args.deepen_since = options.deepen_since.clone();
    args.deepen_not = options.deepen_not.clone();
    args.deepen_relative = options.deepen_relative;
    args.no_progress = options.no_progress;
    args.update_shallow = options.update_shallow;
    args.refetch = options.refetch;
    args.filter = options.filter.clone();
    args.negotiation_restrict_tips = options.negotiation_restrict_tips.clone();
    args.negotiation_include_tips = options.negotiation_include_tips.clone();
    args.from_promisor = options.from_promisor;
    args.ref_prefixes = Some(options.ref_prefixes.clone());
    let environment = fx.environment;
    let repository = fx.repository;
    let directory = fx.directory;
    let err = &mut *fx.err;
    let mut captured: Vec<Vec<u8>> = Vec::new();
    let mut out = |bytes: &[u8]| -> Result<()> {
        captured.push(bytes.to_vec());
        Ok(())
    };
    let status =
        fetch_pack::run_sought(&args, environment, repository, directory, url, &mut sought, &mut out, err)?;
    // The fetch client updates a sought ref's oid with the server's resolved id from a
    // `wanted-refs` section, and sorts and deduplicates sought in place, so map the result
    // back by name.
    for entry in &sought {
        for &index in &sought_index {
            let reference = &mut ref_map[index];
            if reference.name != entry.name {
                continue;
            }
            reference.old_oid = entry.oid;
            if entry.status == fetch_pack::MatchStatus::RejectedShallow {
                reference.status = RefStatus::RejectShallow;
            }
        }
    }
    let all: Vec<u8> = captured.concat();
    let mut lockfiles = Vec::new();
    for line in all.split(|&byte| byte == b'\n') {
        if let Some(path) = line.strip_prefix(b"lock ") {
            lockfiles.push(path.to_vec());
        }
    }
    Ok((status, lockfiles))
}

fn unlock_pack_files(lockfiles: &[Vec<u8>], err: &mut dyn Write) {
    for path in lockfiles {
        let path = Path::new(OsStr::from_bytes(path));
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                let _ = err.write_all(
                    message([
                        &"warning: unable to unlink '" as _,
                        &path as _,
                        &"': " as _,
                        &crate::error::errno_text(&error) as _,
                        &"\n" as _,
                    ])
                    .as_slice(),
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn fetch_and_consume_refs(
    fx: &mut Fetching<'_>,
    transport: &mut Transport,
    display: &mut DisplayState,
    url: &[u8],
    ref_map: &mut [FetchRef],
    fetch_head: &mut FetchHead,
    display_array: &mut Vec<DisplayInfo>,
    transaction: &mut Option<Transaction<'_>>,
    transfer: &TransferOptions,
) -> Result<bool> {
    let exists = connectivity::exists_and_connected(
        fx.odb,
        fx.repository,
        fx.environment,
        fx.directory,
        ref_map,
        fx.deepen,
        transfer.refetch,
    )?;
    let mut lockfiles = Vec::new();
    if !exists {
        trace2::region_enter(&Region::new(
            "fetch",
            "fetch_refs",
            Some(RepositoryId::of(fx.repository)),
        ));
        let result = transfer_refs(fx, transport, url, ref_map, transfer);
        trace2::region_leave(&Region::new(
            "fetch",
            "fetch_refs",
            Some(RepositoryId::of(fx.repository)),
        ));
        let (status, files) = result?;
        lockfiles = files;
        if status != 0 {
            unlock_pack_files(&lockfiles, fx.err);
            return Ok(true);
        }
    }
    trace2::region_enter(&Region::new(
        "fetch",
        "consume_refs",
        Some(RepositoryId::of(fx.repository)),
    ));
    let result = store_updated_refs(
        fx,
        display,
        false,
        url,
        ref_map,
        fetch_head,
        display_array,
        transaction,
        transfer.from_promisor,
    );
    trace2::region_leave(&Region::new(
        "fetch",
        "consume_refs",
        Some(RepositoryId::of(fx.repository)),
    ));
    unlock_pack_files(&lockfiles, fx.err);
    result
}

#[allow(clippy::too_many_arguments)]
fn store_updated_refs(
    fx: &mut Fetching<'_>,
    display: &mut DisplayState,
    connectivity_checked: bool,
    url: &[u8],
    ref_map: &mut [FetchRef],
    fetch_head: &mut FetchHead,
    display_array: &mut Vec<DisplayInfo>,
    transaction: &mut Option<Transaction<'_>>,
    from_promisor: bool,
) -> Result<bool> {
    let mut rc = false;
    if !connectivity_checked {
        let roots = connectivity::head_oids(ref_map);
        let connected = connectivity::check_connected(
            fx.odb,
            fx.repository,
            fx.environment,
            fx.directory,
            &roots,
            &connectivity::Options {
                is_deepening_fetch: fx.deepen,
                allow_promisor: from_promisor,
                ..connectivity::Options::default()
            },
        )?;
        if !connected {
            let _ = fx
                .err
                .write_all(&message([&"error: " as _, &url as _, &" did not send all necessary objects\n" as _]));
            return Ok(true);
        }
    }
    if fetch_head.is_open() {
        for reference in ref_map.iter_mut() {
            if deref_commit(fx.odb, &reference.old_oid)?.is_none() {
                reference.fetch_head_status = FetchHeadStatus::NotForMerge;
            }
        }
    }
    for want in [FetchHeadStatus::Merge, FetchHeadStatus::NotForMerge, FetchHeadStatus::Ignore] {
        for reference in ref_map.iter().cloned() {
            if reference.status == RefStatus::RejectShallow {
                if want == FetchHeadStatus::Merge {
                    let name = reference
                        .peer_ref
                        .as_ref()
                        .map_or(reference.name.as_slice(), |peer| peer.name.as_slice());
                    warning(
                        fx.err,
                        &message([
                            &"rejected " as _,
                            &name as _,
                            &" because shallow roots are not allowed to be updated" as _,
                        ]),
                    );
                }
                continue;
            }
            if reference.fetch_head_status != want {
                continue;
            }
            let (kind, _what, note) = fetch_head_note(&reference.name);
            if let Some(peer) = reference.peer_ref.clone() {
                fetch_head.append(
                    &reference.old_oid,
                    want,
                    &note,
                    &display.url,
                    display.url_len,
                );
                let failed = update_local_ref(
                    fx,
                    display_array,
                    transaction,
                    &peer.name,
                    peer.old_oid,
                    reference.old_oid,
                    &reference,
                    peer.force,
                )?;
                if failed {
                    rc = true;
                }
            } else {
                fetch_head.append(
                    &reference.old_oid,
                    want,
                    &note,
                    &display.url,
                    display.url_len,
                );
                if fx.args.write_fetch_head || fx.args.dry_run {
                    let summary = if kind.is_empty() { b"branch".to_vec() } else { kind };
                    display_array.push(DisplayInfo::new(
                        b'*',
                        b'*',
                        &summary,
                        None,
                        None,
                        b"FETCH_HEAD",
                        &reference.name,
                        Oid::null(fx.hash),
                        reference.old_oid,
                    ));
                }
            }
        }
    }
    let advice = Advice::load(fx.environment, fx.config)?;
    if advice.is_enabled(Topic::FetchShowForcedUpdates) {
        if !fx.show_forced_updates {
            warning(
                fx.err,
                b"fetch normally indicates which branches had a forced update,\nbut that check has been disabled; to re-enable, use '--show-forced-updates'\nflag or run 'git config fetch.showForcedUpdates true'",
            );
        } else if fx.forced_updates_ms > 10_000 {
            let text = format!(
                "it took {:.2} seconds to check forced updates; you can use\n'--no-show-forced-updates' or run 'git config fetch.showForcedUpdates false'\nto avoid this check\n",
                fx.forced_updates_ms as f64 / 1000.0
            );
            let _ = fx.err.write_all(b"warning: ");
            let _ = fx.err.write_all(text.as_bytes());
        }
    }
    Ok(rc)
}

fn abbreviate(fx: &Fetching<'_>, oid: &Oid) -> Vec<u8> {
    let digits = fx.odb.unique_digits(oid, 7).unwrap_or_else(|_| oid.kind().hex_len());
    let text = oid.to_string();
    text.as_bytes()[..digits.min(text.len())].to_vec()
}

#[allow(clippy::too_many_arguments)]
fn update_local_ref(
    fx: &mut Fetching<'_>,
    display_array: &mut Vec<DisplayInfo>,
    transaction: &mut Option<Transaction<'_>>,
    local_name: &[u8],
    old_local: Oid,
    new_oid: Oid,
    remote_ref: &FetchRef,
    ref_force: bool,
) -> Result<bool> {
    if !odb_has(fx.odb, &new_oid)? && !fx.odb.has_promisor_remote() {
        return Err(Error::fatal(format!("object {new_oid} not found")));
    }
    if old_local == new_oid {
        if fx.verbosity > 0 {
            display_array.push(DisplayInfo::new(
                b'=',
                b'=',
                b"[up to date]",
                None,
                None,
                local_name,
                &remote_ref.name,
                old_local,
                new_oid,
            ));
        }
        return Ok(false);
    }
    if !fx.args.update_head_ok
        && !old_local.is_null()
        && branch_checked_out(fx.repository, fx.environment, fx.odb, fx.refs, local_name)?.is_some()
    {
        let mut info = DisplayInfo::new(
            b'!',
            b'!',
            b"[rejected]",
            None,
            Some(b"can't fetch into checked-out branch"),
            local_name,
            &remote_ref.name,
            old_local,
            new_oid,
        );
        info.failed = true;
        display_array.push(info);
        return Ok(true);
    }
    if !old_local.is_null() && local_name.starts_with(b"refs/tags/") {
        if fx.args.force || ref_force {
            let r = s_update_ref(fx, transaction, "updating tag", local_name, new_oid, None)?;
            let mut info = DisplayInfo::new(
                b't',
                b'!',
                b"[tag update]",
                None,
                Some(b"unable to update local ref"),
                local_name,
                &remote_ref.name,
                old_local,
                new_oid,
            );
            info.failed = r;
            display_array.push(info);
            return Ok(r);
        }
        let mut info = DisplayInfo::new(
            b'!',
            b'!',
            b"[rejected]",
            None,
            Some(b"would clobber existing tag"),
            local_name,
            &remote_ref.name,
            old_local,
            new_oid,
        );
        info.failed = true;
        display_array.push(info);
        return Ok(true);
    }
    let current = deref_commit(fx.odb, &old_local)?;
    let updated = deref_commit(fx.odb, &new_oid)?;
    let (Some(current), Some(updated)) = (current, updated) else {
        let (msg, what): (&str, &[u8]) = if remote_ref.name.starts_with(b"refs/tags/") {
            ("storing tag", b"[new tag]")
        } else if remote_ref.name.starts_with(b"refs/heads/") {
            ("storing head", b"[new branch]")
        } else {
            ("storing ref", b"[new ref]")
        };
        let r = s_update_ref(fx, transaction, msg, local_name, new_oid, None)?;
        let mut info = DisplayInfo::new(
            b'*',
            b'!',
            what,
            None,
            Some(b"unable to update local ref"),
            local_name,
            &remote_ref.name,
            old_local,
            new_oid,
        );
        info.failed = r;
        display_array.push(info);
        return Ok(r);
    };
    let fast_forward = if fx.show_forced_updates {
        let started = std::time::Instant::now();
        let mut walk = crate::revwalk::Walk::new(fx.odb, fx.repository, fx.environment, fx.directory);
        let result = walk.is_ancestor(current, updated)?;
        fx.forced_updates_ms += started.elapsed().as_millis() as u64;
        result
    } else {
        true
    };
    if fast_forward {
        let mut quickref = abbreviate(fx, &current);
        quickref.extend_from_slice(b"..");
        quickref.extend_from_slice(&abbreviate(fx, &new_oid));
        let r = s_update_ref(fx, transaction, "fast-forward", local_name, new_oid, Some(old_local))?;
        let mut info = DisplayInfo::new(
            b' ',
            b'!',
            &quickref,
            None,
            Some(b"unable to update local ref"),
            local_name,
            &remote_ref.name,
            old_local,
            new_oid,
        );
        info.failed = r;
        display_array.push(info);
        Ok(r)
    } else if fx.args.force || ref_force {
        let mut quickref = abbreviate(fx, &current);
        quickref.extend_from_slice(b"...");
        quickref.extend_from_slice(&abbreviate(fx, &new_oid));
        let r = s_update_ref(fx, transaction, "forced-update", local_name, new_oid, Some(old_local))?;
        let mut info = DisplayInfo::new(
            b'+',
            b'!',
            &quickref,
            Some(b"forced update"),
            Some(b"unable to update local ref"),
            local_name,
            &remote_ref.name,
            old_local,
            new_oid,
        );
        info.failed = r;
        display_array.push(info);
        Ok(r)
    } else {
        let mut info = DisplayInfo::new(
            b'!',
            b'!',
            b"[rejected]",
            None,
            Some(b"non-fast-forward"),
            local_name,
            &remote_ref.name,
            old_local,
            new_oid,
        );
        info.failed = true;
        display_array.push(info);
        Ok(true)
    }
}

fn s_update_ref(
    fx: &mut Fetching<'_>,
    transaction: &mut Option<Transaction<'_>>,
    action: &str,
    name: &[u8],
    new_oid: Oid,
    check_old: Option<Oid>,
) -> Result<bool> {
    if fx.args.dry_run {
        return Ok(false);
    }
    let rla = fx.rla_from_env.as_deref().unwrap_or(fx.rla);
    let reflog_message = [rla, b": ", action.as_bytes()].concat();
    let update = RefUpdate {
        name: name.to_vec(),
        new: Some(NewValue::Oid(new_oid)),
        old: check_old.map(OldValue::Oid),
        symbolic: SymbolicPolicy::Follow,
        log: LogPolicy::Configured,
        message: reflog_message,
    };
    let Some(tx) = transaction.as_mut() else {
        return Err(Error::fatal("BUG: no ref transaction"));
    };
    match tx.add(update) {
        Ok(()) => {
            if name.starts_with(b"refs/tags/") && !new_oid.is_null() {
                fx.queued_tags.insert(name.to_vec(), new_oid);
            }
            Ok(false)
        }
        Err(AddFailure::Error(error)) => {
            let text = error_text(&error);
            let _ = fx.err.write_all(&message([&"error: " as _, &text as _, &"\n" as _]));
            Ok(true)
        }
        Err(AddFailure::Rejected(rejected)) => {
            if !rejected.details.is_empty() {
                let _ = fx.err.write_all(&message([
                    &"error: " as _,
                    &rejected.details as _,
                    &"\n" as _,
                ]));
            }
            Ok(true)
        }
    }
}

fn collect_updated_tips(
    fx: &Fetching<'_>,
    ref_map: &[FetchRef],
    tips: &mut HashSet<Oid>,
) -> Result<()> {
    for reference in ref_map {
        if reference.status == RefStatus::RejectShallow || reference.old_oid.is_null() {
            continue;
        }
        if let Some(peer) = &reference.peer_ref
            && peer.old_oid == reference.old_oid
        {
            continue;
        }
        if let Some(commit) = deref_commit(fx.odb, &reference.old_oid)? {
            tips.insert(commit);
        }
    }
    Ok(())
}

fn set_upstream(
    fx: &mut Fetching<'_>,
    state: &mut remote::State,
    remote: &remote::Remote,
    ref_map: &[FetchRef],
) -> Result<()> {
    let branch = state.branch_get(
        Some(b"HEAD"),
        fx.environment,
        fx.repository,
        fx.refs,
        fx.odb,
        fx.directory,
        fx.hash,
        fx.err,
    )?;
    let mut source_ref: Option<&FetchRef> = None;
    for reference in ref_map {
        if reference.peer_ref.is_none() {
            if source_ref.is_some() {
                warning(fx.err, b"multiple branches detected, incompatible with --set-upstream");
                return Ok(());
            }
            source_ref = Some(reference);
        }
    }
    let Some(source_ref) = source_ref else {
        warning(
            fx.err,
            b"no source branch found;\nyou need to specify exactly one branch with the --set-upstream option",
        );
        return Ok(());
    };
    let Some(branch) = branch else {
        let shortname = source_ref.name.strip_prefix(b"refs/heads/").unwrap_or(&source_ref.name);
        warning(
            fx.err,
            &message([
                &"could not set upstream of HEAD to '" as _,
                &shortname as _,
                &"' from '" as _,
                &remote.name as _,
                &"' when it does not point to any branch." as _,
            ]),
        );
        return Ok(());
    };
    if source_ref.name == b"HEAD" || source_ref.name.starts_with(b"refs/heads/") {
        if let Err(error) = remote::install_branch_config(
            fx.environment,
            fx.repository,
            &branch.name,
            Some(&remote.name),
            &source_ref.name,
        ) {
            let text = error_text(&error);
            let _ = fx.err.write_all(&message([&"error: " as _, &text as _, &"\n" as _]));
        }
    } else if source_ref.name.starts_with(b"refs/remotes/") {
        warning(fx.err, b"not setting upstream for a remote remote-tracking branch");
    } else if source_ref.name.starts_with(b"refs/tags/") {
        warning(fx.err, b"not setting upstream for a remote tag");
    } else {
        warning(fx.err, b"unknown branch type");
    }
    Ok(())
}

fn ref_exists(refs: &Refs, name: &[u8]) -> Result<bool> {
    Ok(matches!(
        refs.resolve(name)?,
        crate::refs::Resolution::Found { oid, .. } if !oid.is_null()
    ))
}

fn set_head_advice(fx: &mut Fetching<'_>, remote: &[u8], head_name: &[u8]) -> Result<()> {
    let advice = Advice::load(fx.environment, fx.config)?;
    if !advice.is_enabled(Topic::FetchSetHeadWarn) {
        return Ok(());
    }
    let remote_text = String::from_utf8_lossy(remote);
    let head_text = String::from_utf8_lossy(head_name);
    let text = format!(
        "Run 'git remote set-head {remote_text} {head_text}' to follow the change, or modify\neither of the 'remote.{remote_text}.followRemoteHEAD' or 'fetch.followRemoteHEAD'\nconfiguration variables to handle the situation differently.\n\nUsing this specific setting\n\n    git config set remote.{remote_text}.followRemoteHEAD warn-if-not-{head_text}\n\nwill suppress the warning until the remote changes HEAD to something else."
    );
    let notices = crate::odb::Notices::default();
    advice.give(Topic::FetchSetHeadWarn, text.as_bytes(), &notices);
    let _ = notices.write_to(fx.err);
    Ok(())
}

fn set_head(
    fx: &mut Fetching<'_>,
    remote: &remote::Remote,
    remote_refs: &[FetchRef],
    follow: remote::FollowRemoteHead,
) -> Result<()> {
    let refspec_item = crate::refspec::RefspecItem {
        force: false,
        negative: false,
        matching: false,
        pattern: true,
        exact_sha1: false,
        src: Some(b"refs/heads/*".to_vec()),
        dst: Some(b"refs/heads/*".to_vec()),
    };
    let mut fetch_map = Vec::new();
    remote::get_fetch_map(
        remote_refs,
        &refspec_item,
        &mut fetch_map,
        false,
        fx.refs,
        fx.hash,
        fx.err,
    )?;
    let head = remote::find_ref_by_name(remote_refs, b"HEAD");
    let matches = remote::guess_remote_head_all(head, &fetch_map);
    let heads: Vec<Vec<u8>> = matches
        .iter()
        .filter_map(|reference| reference.name.strip_prefix(b"refs/heads/").map(<[u8]>::to_vec))
        .collect();
    if heads.len() != 1 {
        return Ok(());
    }
    let head_name = heads[0].clone();
    let baremirror = fx.repository.is_bare() && remote.mirror;
    let create_only = follow != remote::FollowRemoteHead::Always && !baremirror;
    let (b_head, b_remote_head) = if baremirror {
        (b"HEAD".to_vec(), [b"refs/heads/" as &[u8], &head_name].concat())
    } else {
        (
            [b"refs/remotes/" as &[u8], &remote.name, b"/HEAD"].concat(),
            [b"refs/remotes/" as &[u8], &remote.name, b"/", &head_name].concat(),
        )
    };
    if !baremirror && !ref_exists(fx.refs, &b_remote_head)? {
        return Ok(());
    }
    let old = fx.refs.read(&b_head)?;
    let mut was_detached = false;
    let mut local_head = Vec::new();
    match &old {
        Some(crate::refs::Target::Symbolic(target)) => local_head = target.clone(),
        Some(crate::refs::Target::Oid(oid)) if !oid.is_null() => {
            local_head = oid.to_string().into_bytes();
            was_detached = true;
        }
        _ => {}
    }
    let context = UpdateContext {
        repository: fx.repository,
        environment: fx.environment,
        odb: fx.odb,
    };
    let mut should_write = true;
    if create_only && old.is_some() {
        should_write = false;
    }
    if should_write {
        let update = RefUpdate {
            name: b_head.clone(),
            new: Some(NewValue::Symbolic(b_remote_head.clone())),
            old: if create_only { Some(OldValue::Missing) } else { None },
            symbolic: SymbolicPolicy::Replace,
            log: LogPolicy::Configured,
            message: b"fetch".to_vec(),
        };
        let mut transaction = fx.refs.transaction(&context);
        if transaction.add(update).is_ok() {
            let _ = transaction.commit();
        }
    }
    if fx.verbosity >= 0
        && follow == remote::FollowRemoteHead::Warn
        && remote.no_warn_branch.as_deref() != Some(head_name.as_slice())
    {
        let prefix = [b"refs/remotes/" as &[u8], &remote.name, b"/"].concat();
        let prev_short = local_head.strip_prefix(prefix.as_slice());
        let mut printed = false;
        if let Some(prev_short) = prev_short
            && prev_short != head_name.as_slice()
        {
            let mut line = b"'HEAD' at '".to_vec();
            line.extend_from_slice(&remote.name);
            line.extend_from_slice(b"' is '");
            line.extend_from_slice(&head_name);
            line.extend_from_slice(b"', but we have '");
            line.extend_from_slice(prev_short);
            line.extend_from_slice(b"' locally.\n");
            let _ = fx.out.write_all(&line);
            printed = true;
        } else if was_detached && !local_head.is_empty() {
            let mut line = b"'HEAD' at '".to_vec();
            line.extend_from_slice(&remote.name);
            line.extend_from_slice(b"' is '");
            line.extend_from_slice(&head_name);
            line.extend_from_slice(b"', but we have a detached HEAD pointing to '");
            line.extend_from_slice(&local_head);
            line.extend_from_slice(b"' locally.\n");
            let _ = fx.out.write_all(&line);
            printed = true;
        }
        if printed {
            set_head_advice(fx, &remote.name, &head_name)?;
        }
    }
    Ok(())
}

// APPEND
