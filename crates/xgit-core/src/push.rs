//! `git push`: choosing remotes and refspecs, reporting updates, and updating local tracking.
//!
//! Ported from upstream `builtin/push.c`, `transport.c` (the push side), `remote.c` (push
//! defaults and compare-and-swap) and `builtin/send-pack.c`.

use std::ffi::{OsStr, OsString};
use std::io::{IsTerminal as _, Write};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::Path;

use crate::advice::{Advice, Topic};
use crate::color::{self, ColorBool};
use crate::config::Config;
use crate::environment::Environment;
use crate::error::message;
use crate::hooks::{self, Hooks, Place, RunOptions};
use crate::object_name::{self, ObjectNames};
use crate::odb::{Notices, Odb};
use crate::oid::{HashKind, Oid};
use crate::refname::{RefNameOptions, check_refname_format};
use crate::refs::{LogPolicy, NewValue, RefUpdate, Refs, Resolution, SymbolicPolicy, Target, UpdateContext};
use crate::refspec::{Refspec, RefspecItem};
use crate::remote::{self, Branch, Remote, RemoteOrigin, State};
use crate::repository::Repository;
use crate::send_pack::{self, CasEntry, CasOption, MatchFlags, PushCertificate, Ref, RefStatus, StatusColors};
use crate::tempfile;
use crate::trace2::{self, Region, RepositoryId};
use crate::{Error, Result};

/// How pushing treats submodules. Upstream `enum recurse_submodules`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecurseSubmodules {
    Default,
    Off,
    Check,
    OnDemand,
    Only,
}

/// Parses one push `--recurse-submodules` or `push.recurseSubmodules` value.
pub fn parse_recurse_submodules(opt: &str, value: &[u8]) -> Result<RecurseSubmodules> {
    if let Some(truth) = crate::config::parse_bool(value) {
        if truth {
            return Err(Error::fatal(message([
                &"bad " as _,
                &format!("{opt} argument: ") as _,
                &value as _,
            ])));
        }
        return Ok(RecurseSubmodules::Off);
    }
    match value {
        b"on-demand" => Ok(RecurseSubmodules::OnDemand),
        b"check" => Ok(RecurseSubmodules::Check),
        b"only" => Ok(RecurseSubmodules::Only),
        _ => Err(Error::fatal(message([
            &"bad " as _,
            &format!("{opt} argument: ") as _,
            &value as _,
        ]))),
    }
}

/// An address family option, which xgit does not yet pass to the transport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    Ipv4,
    Ipv6,
}

/// One `--force-with-lease` occurrence in command-line order.
#[derive(Clone, Debug)]
pub enum CasEvent {
    Clear,
    AllTracking,
    Entry(Vec<u8>),
}

/// The options `git push` takes, after parsing.
#[derive(Clone, Debug)]
pub struct Args {
    pub verbosity: i32,
    pub repo: Option<Vec<u8>>,
    pub all: bool,
    pub mirror: bool,
    pub delete: bool,
    pub tags: bool,
    pub dry_run: bool,
    pub porcelain: bool,
    pub force: bool,
    pub force_with_lease: Vec<CasEvent>,
    pub force_if_includes: Option<bool>,
    pub recurse_submodules: Option<RecurseSubmodules>,
    pub recurse_only_is_on_demand: bool,
    pub thin: bool,
    pub receivepack: Option<Vec<u8>>,
    pub set_upstream: bool,
    pub progress: Option<bool>,
    pub prune: bool,
    pub no_verify: bool,
    pub follow_tags: Option<bool>,
    pub push_cert: Option<PushCertificate>,
    pub atomic: bool,
    pub push_options: Vec<Vec<u8>>,
    pub family: Option<Family>,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            verbosity: 0,
            repo: None,
            all: false,
            mirror: false,
            delete: false,
            tags: false,
            dry_run: false,
            porcelain: false,
            force: false,
            force_with_lease: Vec::new(),
            force_if_includes: None,
            recurse_submodules: None,
            recurse_only_is_on_demand: false,
            thin: true,
            receivepack: None,
            set_upstream: false,
            progress: None,
            prune: false,
            no_verify: false,
            follow_tags: None,
            push_cert: None,
            atomic: false,
            push_options: Vec::new(),
            family: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PushDefault {
    Nothing,
    Matching,
    Simple,
    Upstream,
    Current,
    Unspecified,
}

#[derive(Clone, Debug)]
struct Settings {
    push_default: PushDefault,
    follow_tags: bool,
    auto_setup_remote: bool,
    push_cert: PushCertificate,
    recurse_submodules: RecurseSubmodules,
    push_options: Vec<Vec<u8>>,
    use_force_if_includes: bool,
    branch_track_simple: bool,
}

fn load_settings(config: &Config) -> Result<Settings> {
    let mut settings = Settings {
        push_default: PushDefault::Unspecified,
        follow_tags: false,
        auto_setup_remote: false,
        push_cert: PushCertificate::Never,
        recurse_submodules: RecurseSubmodules::Default,
        push_options: Vec::new(),
        use_force_if_includes: false,
        branch_track_simple: false,
    };
    for entry in config.entries() {
        let key = entry.key.as_slice();
        match key {
            b"push.default" => {
                let value = entry.string()?;
                settings.push_default = match value {
                    b"nothing" => PushDefault::Nothing,
                    b"matching" => PushDefault::Matching,
                    b"simple" => PushDefault::Simple,
                    b"upstream" | b"tracking" => PushDefault::Upstream,
                    b"current" => PushDefault::Current,
                    _ => {
                        return Err(Error::fatal(message([
                            &"malformed value for push.default: " as _,
                            &value as _,
                        ])));
                    }
                };
            }
            b"push.followtags" => settings.follow_tags = entry.flag()?,
            b"push.autosetupremote" => settings.auto_setup_remote = entry.flag()?,
            b"push.gpgsign" => {
                let parsed = match entry.value.as_deref() {
                    None => Some(true),
                    Some(value) => crate::config::parse_bool(value),
                };
                settings.push_cert = match parsed {
                    Some(true) => PushCertificate::Always,
                    Some(false) => PushCertificate::Never,
                    None => {
                        let value = entry.value.as_deref().unwrap_or_default();
                        if value.eq_ignore_ascii_case(b"if-asked") {
                            PushCertificate::IfAsked
                        } else {
                            return Err(Error::failed(b"invalid value for 'push.gpgsign'"));
                        }
                    }
                };
            }
            b"push.recursesubmodules" => {
                let value = entry.string()?;
                settings.recurse_submodules = parse_recurse_submodules("push.recurseSubmodules", value)?;
            }
            b"submodule.recurse" => {
                settings.recurse_submodules = if entry.flag()? {
                    RecurseSubmodules::OnDemand
                } else {
                    RecurseSubmodules::Off
                };
            }
            b"push.pushoption" => {
                let Some(value) = entry.value.as_deref() else {
                    return Err(Error::fatal("missing value for 'push.pushOption'"));
                };
                if value.is_empty() {
                    settings.push_options.clear();
                } else {
                    settings.push_options.push(value.to_vec());
                }
            }
            b"push.useforceifincludes" => settings.use_force_if_includes = entry.flag()?,
            b"branch.autosetupmerge" => {
                settings.branch_track_simple = match entry.value.as_deref() {
                    Some(b"simple") => true,
                    Some(b"always" | b"inherit") => false,
                    _ => false,
                };
            }
            _ => {}
        }
    }
    Ok(settings)
}

fn parse_cas(
    events: &[CasEvent],
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    refs: &Refs,
    odb: &Odb,
) -> Result<CasOption> {
    let mut cas = CasOption::default();
    for event in events {
        match event {
            CasEvent::Clear => cas = CasOption::default(),
            CasEvent::AllTracking => cas.use_tracking_for_rest = true,
            CasEvent::Entry(arg) => {
                let colon = arg.iter().position(|&byte| byte == b':');
                let refname = match colon {
                    Some(at) => &arg[..at],
                    None => arg.as_slice(),
                };
                if !check_refname_format(
                    refname,
                    RefNameOptions { allow_onelevel: true, refspec_pattern: false },
                ) {
                    return Err(Error::failed(message([
                        &"'" as _,
                        &refname as _,
                        &"' is not a valid refname" as _,
                    ])));
                }
                let mut entry =
                    CasEntry { refname: refname.to_vec(), use_tracking: colon.is_none(), expect: None };
                if let Some(at) = colon {
                    let value = &arg[at + 1..];
                    if !value.is_empty() {
                        let names =
                            ObjectNames::new(repository, environment, directory, refs, odb).without_id_warnings();
                        match names.resolve(value, &object_name::Options::default())? {
                            object_name::Answer::Found(named) => entry.expect = Some(named.oid),
                            _ => {
                                return Err(Error::failed(message([
                                    &"cannot parse expected object name '" as _,
                                    &value as _,
                                    &"'" as _,
                                ])));
                            }
                        }
                    }
                }
                cas.entries.push(entry);
            }
        }
    }
    Ok(cas)
}

fn die_incompatible(delete: bool, tags: bool, all: bool, mirror: bool) -> Result<()> {
    let mut present = Vec::new();
    if delete {
        present.push("--delete");
    }
    if tags {
        present.push("--tags");
    }
    if all {
        present.push("--all/--branches");
    }
    if mirror {
        present.push("--mirror");
    }
    let text = match present.as_slice() {
        [one, two] => format!("options '{one}' and '{two}' cannot be used together"),
        [one, two, three] => {
            format!("options '{one}', '{two}', and '{three}' cannot be used together")
        }
        [one, two, three, four] => {
            format!("options '{one}', '{two}', '{three}', and '{four}' cannot be used together")
        }
        _ => return Ok(()),
    };
    Err(Error::fatal(text))
}


const MESSAGE_DETACHED_HEAD: &str = "You are not currently on a branch.
To push the history leading to the current (detached HEAD)
state now, use

    git push %s HEAD:<name-of-remote-branch>
";

const NO_DESTINATION: &str = "No configured push destination.
Either specify the URL from the command-line or configure a remote repository using

    git remote add <name> <url>

and then push using the remote name

    git push <name>

To push to multiple remotes at once, configure a remote group using

    git config remotes.<groupname> \"<remote1> <remote2>\"

and then push using the group name

    git push <groupname>
";

fn final_color_bool(config: &Config, key: &[u8]) -> Result<Option<ColorBool>> {
    let mut chosen = None;
    for entry in config.entries() {
        if entry.key == key {
            chosen = Some(ColorBool::from_entry(entry)?);
        }
    }
    Ok(chosen)
}

fn stderr_wants_color(environment: &Environment, config: &Config, key: &[u8]) -> Result<bool> {
    let when = match final_color_bool(config, key)? {
        Some(when) => when,
        None => match final_color_bool(config, b"color.ui")? {
            Some(when) => when,
            None => ColorBool::Auto,
        },
    };
    match when {
        ColorBool::Always => Ok(true),
        ColorBool::Never => Ok(false),
        ColorBool::Auto => when.wants_color(environment, std::io::stderr().is_terminal()),
    }
}

fn final_color(config: &Config, key: &[u8], default: &[u8]) -> Result<Vec<u8>> {
    let mut chosen: Option<Vec<u8>> = None;
    for entry in config.entries() {
        if entry.key == key {
            let value = entry.string()?;
            let parsed = color::parse(value).ok_or_else(|| {
                Error::failed(message([&"invalid color value: " as _, &value as _]))
            })?;
            chosen = Some(parsed);
        }
    }
    match chosen {
        Some(value) => Ok(value),
        None => Ok(color::parse(default).unwrap_or_default()),
    }
}

struct PushColors {
    error: Vec<u8>,
    reset: Vec<u8>,
    colored: bool,
}

fn load_push_colors(environment: &Environment, config: &Config) -> Result<PushColors> {
    let colored = stderr_wants_color(environment, config, b"color.push")?;
    let error = final_color(config, b"color.push.error", b"red")?;
    let reset = final_color(config, b"color.push.reset", b"reset")?;
    Ok(PushColors { error, reset, colored })
}

fn load_transport_colors(environment: &Environment, config: &Config) -> Result<StatusColors> {
    if !stderr_wants_color(environment, config, b"color.transport")? {
        return Ok(StatusColors::default());
    }
    Ok(StatusColors {
        rejected: final_color(config, b"color.transport.rejected", b"red")?,
        reset: final_color(config, b"color.transport.reset", b"reset")?,
    })
}

fn error_line(err: &mut dyn Write, text: &[u8]) -> Result<()> {
    send_pack::put(err, &message([&"error: " as _, &text as _, &"\n" as _]))
}

fn add_remote_or_group(
    config: &Config,
    state: &mut State,
    environment: &Environment,
    repository: &Repository,
    hash: HashKind,
    name: &[u8],
    list: &mut Vec<Vec<u8>>,
    err: &mut dyn Write,
) -> Result<bool> {
    let mut key = b"remotes.".to_vec();
    key.extend_from_slice(name);
    let before = list.len();
    for entry in config.entries() {
        if entry.key.eq_ignore_ascii_case(&key) {
            let value = entry.string()?;
            for word in value.split(|byte| matches!(byte, b' ' | b'\t' | b'\n')) {
                if !word.is_empty() {
                    list.push(word.to_vec());
                }
            }
        }
    }
    if list.len() == before {
        let Some(remote) = state.remote_get(environment, repository, hash, Some(name), err)? else {
            return Ok(false);
        };
        if remote.origin == RemoteOrigin::Unset {
            return Ok(false);
        }
        list.push(remote.name);
    }
    Ok(true)
}

fn die_if_repo_looks_like_ref(
    repo: &[u8],
    state: &mut State,
    environment: &Environment,
    repository: &Repository,
    hash: HashKind,
    advice: &Advice,
    err: &mut dyn Write,
) -> Result<()> {
    let Some(slash) = repo.iter().position(|&byte| byte == b'/') else { return Ok(()) };
    if slash + 1 >= repo.len() {
        return Ok(());
    }
    if Path::new(OsStr::from_bytes(repo)).exists() {
        return Ok(());
    }
    let name = &repo[..slash];
    let Some(remote) = state.remote_get(environment, repository, hash, Some(name), err)? else {
        return Ok(());
    };
    if remote.origin == RemoteOrigin::Unset {
        return Ok(());
    }
    send_pack::put(
        err,
        &message([&"fatal: '" as _, &repo as _, &"' is not a valid push target\n" as _]),
    )?;
    let notices = Notices::default();
    let branch = &repo[slash + 1..];
    let text = message([
        &"Did you mean to use: git push " as _,
        &name as _,
        &" " as _,
        &branch as _,
        &"?" as _,
    ]);
    advice.give(Topic::PushRepoLooksLikeRef, &text, &notices);
    notices
        .write_to(err)
        .map_err(|error| Error::fatal(format!("write failure: {}", crate::error::errno_text(&error))))?;
    Err(Error::Status(128))
}

fn render_error(error: &Error, err: &mut dyn Write) {
    let (prefix, text): (&[u8], &[u8]) = match error {
        Error::Fatal(text) => (b"fatal: ", text),
        Error::Failed { message, .. } => (b"error: ", message),
        Error::Unsupported(what) => (b"xgit: unsupported: ", what),
        _ => return,
    };
    let _ = send_pack::put(err, &[prefix, &crate::ctype::without_controls(text), b"\n"].concat());
}

/// Runs `git push` and returns its exit status. The caller renders errors.
#[allow(clippy::too_many_arguments)]
pub fn run(
    environment: &Environment,
    repository: &Repository,
    directory: &Path,
    args: &Args,
    positionals: &[Vec<u8>],
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8> {
    if args.family.is_some() {
        return Err(Error::unsupported("--ipv4/--ipv6"));
    }
    let mut settings = load_settings(&repository.config)?;
    let recurse = match args.recurse_submodules {
        Some(mode) => mode,
        None if args.recurse_only_is_on_demand => {
            if settings.recurse_submodules == RecurseSubmodules::Only {
                send_pack::warning_line(
                    err,
                    b"recursing into submodule with push.recurseSubmodules=only; using on-demand instead",
                )?;
                RecurseSubmodules::OnDemand
            } else {
                settings.recurse_submodules
            }
        }
        None => settings.recurse_submodules,
    };
    settings.recurse_submodules = recurse;
    let effective_push_options = if args.push_options.is_empty() {
        &settings.push_options
    } else {
        &args.push_options
    };
    for option in effective_push_options {
        if option.contains(&b'\n') {
            return Err(Error::fatal("push options must not have new line characters"));
        }
    }
    die_incompatible(args.delete, args.tags, args.all, args.mirror)?;
    if args.delete && positionals.len() < 2 {
        return Err(Error::fatal("--delete doesn't make sense without any refs"));
    }
    let hash = repository.format.hash;
    let refs = Refs::open(repository)?;
    let odb = Odb::open(repository, environment, directory, &refs)?;
    let advice = Advice::load(environment, &repository.config)?;
    let force_if_includes = args.force_if_includes.unwrap_or(settings.use_force_if_includes);
    let mut cas = parse_cas(&args.force_with_lease, repository, environment, directory, &refs, &odb)?;
    if !cas.is_empty() && force_if_includes {
        cas.use_force_if_includes = true;
    }
    let state_ref = &mut State::load(environment, repository, err)?;
    let (repo_arg, refspecs): (Option<Vec<u8>>, &[Vec<u8>]) = match positionals.split_first() {
        Some((first, rest)) => (Some(first.clone()), rest),
        None => (args.repo.clone(), &[]),
    };
    let mut remote_group: Vec<Vec<u8>> = Vec::new();
    if let Some(repo) = repo_arg.as_deref() {
        if !add_remote_or_group(
            &repository.config,
            state_ref,
            environment,
            repository,
            hash,
            repo,
            &mut remote_group,
            err,
        )? {
            if advice.is_enabled(Topic::PushRepoLooksLikeRef) {
                die_if_repo_looks_like_ref(
                    repo,
                    state_ref,
                    environment,
                    repository,
                    hash,
                    &advice,
                    err,
                )?;
            }
            let Some(remote) = state_ref.pushremote_get(
                environment,
                repository,
                hash,
                Some(repo),
                err,
            )?
            else {
                return Err(Error::fatal(message([&"bad repository '" as _, &repo as _, &"'" as _])));
            };
            remote_group.push(remote.name);
        }
    } else {
        let Some(remote) =
            state_ref.pushremote_get(environment, repository, hash, None, err)?
        else {
            return Err(Error::fatal(NO_DESTINATION));
        };
        remote_group.push(remote.name);
    }
    if remote_group.len() == 1 {
        return push_single(
            environment,
            repository,
            directory,
            args,
            &settings,
            &remote_group[0],
            refspecs,
            state_ref,
            &refs,
            &odb,
            &cas,
            &advice,
            out,
            err,
        );
    }
    if args.atomic {
        return Err(Error::fatal("--atomic can only be used when pushing to one remote"));
    }
    let mut failed = false;
    for name in &remote_group {
        if args.verbosity >= 0 {
            send_pack::put(out, &message([&"Pushing to " as _, name as _, &"\n" as _]))?;
        }
        let mut child_args = args.clone();
        child_args.repo = None;
        let mut child_positionals = Vec::with_capacity(refspecs.len() + 1);
        child_positionals.push(name.clone());
        child_positionals.extend(refspecs.iter().cloned());
        let result = run(
            environment,
            repository,
            directory,
            &child_args,
            &child_positionals,
            out,
            err,
        );
        match result {
            Ok(0) => {}
            Ok(_) => {
                error_line(err, &message([&"could not push to " as _, name as _]))?;
                failed = true;
            }
            Err(error) => {
                render_error(&error, err);
                error_line(err, &message([&"could not push to " as _, name as _]))?;
                failed = true;
            }
        }
    }
    Ok(u8::from(failed))
}

#[allow(clippy::too_many_arguments)]
fn push_single(
    environment: &Environment,
    repository: &Repository,
    directory: &Path,
    args: &Args,
    settings: &Settings,
    remote_name: &[u8],
    refspec_args: &[Vec<u8>],
    state: &mut State,
    refs: &Refs,
    odb: &Odb,
    cas: &CasOption,
    advice: &Advice,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8> {
    let hash = repository.format.hash;
    let Some(remote) =
        state.pushremote_get(environment, repository, hash, Some(remote_name), err)?
    else {
        return Err(Error::fatal(message([
            &"no such remote or remote group: " as _,
            &remote_name as _,
        ])));
    };
    let mirror_flag = args.mirror || remote.mirror;
    let force_flag = args.force || args.mirror || remote.mirror;
    let all_flag = args.all;
    if all_flag && !refspec_args.is_empty() {
        return Err(Error::fatal("--all can't be combined with refspecs"));
    }
    if mirror_flag && !refspec_args.is_empty() {
        return Err(Error::fatal("--mirror can't be combined with refspecs"));
    }
    let mut rs = Refspec::new_push(hash);
    if args.tags {
        rs.append(b"refs/tags/*")?;
    }
    let local_heads = send_pack::get_local_heads(refs)?;
    if !refspec_args.is_empty() {
        set_refspecs(
            &mut rs,
            refspec_args,
            args.delete,
            &remote,
            settings,
            state,
            environment,
            repository,
            directory,
            refs,
            odb,
            &local_heads,
            err,
        )?;
    }
    let mut set_upstream = args.set_upstream;
    if rs.is_empty() && !all_flag {
        if !remote.push.is_empty() {
            rs = remote.push.to_refspec()?;
        } else if !mirror_flag {
            setup_default_push_refspecs(
                &mut rs,
                &mut set_upstream,
                &remote,
                settings,
                state,
                environment,
                repository,
                directory,
                refs,
                odb,
                hash,
                err,
            )?;
        }
    }
    let urls = remote::push_url_of_remote(&remote).to_vec();
    let tracking_remote = tracking_remote_for(state, &remote);
    let mut errors = 0usize;
    for url in &urls {
        let region = Region::new("push", "transport_push", Some(RepositoryId::of(repository)));
        trace2::region_enter(&region);
        let outcome = push_url(
            environment,
            repository,
            directory,
            args,
            settings,
            &remote,
            &tracking_remote,
            url,
            &mut rs,
            &local_heads,
            refs,
            odb,
            cas,
            advice,
            all_flag,
            mirror_flag,
            force_flag,
            set_upstream,
            out,
            err,
        );
        trace2::region_leave(&region);
        if outcome? != 0 {
            errors += 1;
        }
    }
    Ok(u8::from(errors > 0))
}


#[allow(clippy::too_many_arguments)]
fn set_refspecs(
    rs: &mut Refspec,
    refs_args: &[Vec<u8>],
    delete: bool,
    remote: &Remote,
    settings: &Settings,
    state: &mut State,
    environment: &Environment,
    repository: &Repository,
    directory: &Path,
    refs: &Refs,
    odb: &Odb,
    local_heads: &[Ref],
    err: &mut dyn Write,
) -> Result<()> {
    let hash = repository.format.hash;
    let mut index = 0usize;
    while index < refs_args.len() {
        let reference = refs_args[index].clone();
        if reference == b"tag" {
            index += 1;
            if index >= refs_args.len() {
                return Err(Error::fatal("tag shorthand without <tag>"));
            }
            let tag = &refs_args[index];
            let mut spec = Vec::new();
            if delete {
                spec.extend_from_slice(b":refs/tags/");
            } else {
                spec.extend_from_slice(b"refs/tags/");
            }
            spec.extend_from_slice(tag);
            rs.append(&spec)?;
            index += 1;
            continue;
        }
        if delete {
            if reference.contains(&b':') || reference.is_empty() {
                return Err(Error::fatal("--delete only accepts plain target ref names"));
            }
            let mut spec = b":".to_vec();
            spec.extend_from_slice(&reference);
            rs.append(&spec)?;
            index += 1;
            continue;
        }
        if !reference.contains(&b':') {
            let (count, matched) = send_pack::count_refspec_match(&reference, local_heads);
            if count == 1
                && let Some(matched) = matched.map(|at| &local_heads[at])
            {
                let mut mapped = false;
                if !remote.push.is_empty() {
                    let mut query = RefspecItem::query(Some(matched.name.clone()), None);
                    if remote.push.find_match(&mut query)? && let Some(dst) = query.dst {
                        let mut spec = Vec::new();
                        if query.force {
                            spec.push(b'+');
                        }
                        spec.extend_from_slice(&matched.name);
                        spec.push(b':');
                        spec.extend_from_slice(&dst);
                        rs.append(&spec)?;
                        mapped = true;
                    }
                }
                if !mapped
                    && settings.push_default == PushDefault::Upstream
                    && let Some(branch_name) = matched.name.strip_prefix(b"refs/heads/")
                {
                    let branch = state.branch_get(
                        Some(branch_name),
                        environment,
                        repository,
                        refs,
                        odb,
                        directory,
                        hash,
                        err,
                    )?;
                    if let Some(branch) = branch
                        && branch.merge.len() == 1
                        && let Some(src) = branch.merge[0].src.as_ref()
                    {
                        let mut spec = reference.clone();
                        spec.push(b':');
                        spec.extend_from_slice(src);
                        rs.append(&spec)?;
                        mapped = true;
                    }
                }
                if mapped {
                    index += 1;
                    continue;
                }
            }
        }
        rs.append(&reference)?;
        index += 1;
    }
    Ok(())
}

fn branch_refname(branch: &Branch) -> Vec<u8> {
    [b"refs/heads/".as_slice(), &branch.name].concat()
}

fn die_push_simple(branch: &Branch, remote: &Remote, settings: &Settings) -> Error {
    let src = branch.merge.first().and_then(|item| item.src.as_ref()).cloned().unwrap_or_default();
    let short_upstream = src.strip_prefix(b"refs/heads/").unwrap_or(&src);
    let advice_pushdefault: &[u8] = if settings.push_default == PushDefault::Unspecified {
        b"\nTo choose either option permanently, see push.default in 'git help config'.\n"
    } else {
        b""
    };
    let advice_automergesimple: &[u8] = if !settings.branch_track_simple {
        b"\nTo avoid automatically configuring an upstream branch when its name\nwon't match the local branch, see option 'simple' of branch.autoSetupMerge\nin 'git help config'.\n"
    } else {
        b""
    };
    Error::fatal(message([
        &"The upstream branch of your current branch does not match\n\
          the name of your current branch.  To push to the upstream branch\n\
          on the remote, use\n\n    git push " as _,
        &remote.name as _,
        &" HEAD:" as _,
        &short_upstream as _,
        &"\n\nTo push to the branch of the same name on the remote, use\n\n    git push " as _,
        &remote.name as _,
        &" HEAD\n" as _,
        &advice_pushdefault as _,
        &advice_automergesimple as _,
    ]))
}

fn get_upstream_ref(
    auto_upstream: bool,
    branch: &Branch,
    remote_name: &[u8],
) -> Result<Vec<u8>> {
    if branch.merge.is_empty() && auto_upstream {
        return Ok(branch_refname(branch));
    }
    if branch.merge.is_empty() || branch.remote_name.is_none() {
        let advice: &[u8] = if !auto_upstream {
            b"\nTo have this happen automatically for branches without a tracking\nupstream, see 'push.autoSetupRemote' in 'git help config'.\n"
        } else {
            b""
        };
        return Err(Error::fatal(message([
            &"The current branch " as _,
            &branch.name as _,
            &" has no upstream branch.\nTo push the current branch and set the remote as upstream, use\n\n    git push --set-upstream " as _,
            &remote_name as _,
            &" " as _,
            &branch.name as _,
            &"\n" as _,
            &advice as _,
        ])));
    }
    if branch.merge.len() != 1 {
        return Err(Error::fatal(message([
            &"The current branch " as _,
            &branch.name as _,
            &" has multiple upstream branches, refusing to push." as _,
        ])));
    }
    Ok(branch.merge[0].src.clone().unwrap_or_default())
}

#[allow(clippy::too_many_arguments)]
fn setup_default_push_refspecs(
    rs: &mut Refspec,
    set_upstream: &mut bool,
    remote: &Remote,
    settings: &Settings,
    state: &mut State,
    environment: &Environment,
    repository: &Repository,
    directory: &Path,
    refs: &Refs,
    odb: &Odb,
    hash: HashKind,
    err: &mut dyn Write,
) -> Result<()> {
    match settings.push_default {
        PushDefault::Matching => {
            rs.append(b":")?;
            return Ok(());
        }
        PushDefault::Nothing => {
            return Err(Error::fatal(
                "You didn't specify any refspecs to push, and push.default is \"nothing\".",
            ));
        }
        _ => {}
    }
    let branch = state.branch_get(None, environment, repository, refs, odb, directory, hash, err)?;
    let Some(branch) = branch else {
        let (before, after) = MESSAGE_DETACHED_HEAD.split_once("%s").unwrap_or((MESSAGE_DETACHED_HEAD, ""));
        return Err(Error::fatal(message([
            &before as _,
            &remote.name as _,
            &after as _,
        ])));
    };
    let mut dst = branch_refname(&branch);
    let same_remote = remote.name == state.remote_for_branch_name(Some(&branch.name));
    match settings.push_default {
        PushDefault::Unspecified | PushDefault::Simple => {
            if same_remote
                && branch_refname(&branch) != get_upstream_ref(settings.auto_setup_remote, &branch, &remote.name)?
            {
                return Err(die_push_simple(&branch, remote, settings));
            }
        }
        PushDefault::Upstream => {
            if !same_remote {
                return Err(Error::fatal(message([
                    &"You are pushing to remote '" as _,
                    &remote.name as _,
                    &"', which is not the upstream of\nyour current branch '" as _,
                    &branch.name as _,
                    &"', without telling me what to push\nto update which remote branch." as _,
                ])));
            }
            dst = get_upstream_ref(settings.auto_setup_remote, &branch, &remote.name)?;
        }
        PushDefault::Current => {}
        PushDefault::Matching | PushDefault::Nothing => unreachable!(),
    }
    if settings.auto_setup_remote && branch.merge.is_empty() {
        *set_upstream = true;
    }
    let mut spec = branch_refname(&branch);
    spec.push(b':');
    spec.extend_from_slice(&dst);
    rs.append(&spec)?;
    Ok(())
}

fn tracking_remote_for(state: &State, remote: &Remote) -> Remote {
    if remote.origin != RemoteOrigin::Unset {
        return remote.clone();
    }
    let urls = remote::push_url_of_remote(remote);
    if urls.len() != 1 {
        return remote.clone();
    }
    let check_url = &urls[0];
    let mut found: Option<&Remote> = None;
    for candidate in state.configured_remotes() {
        if candidate.name == remote.name || candidate.origin == RemoteOrigin::Unset {
            continue;
        }
        let push_urls = remote::push_url_of_remote(candidate);
        if !push_urls.iter().any(|url| url == check_url) {
            continue;
        }
        if found.is_some() {
            return remote.clone();
        }
        found = Some(candidate);
    }
    found.cloned().unwrap_or_else(|| remote.clone())
}

const ADVICE_PULL_BEFORE_PUSH: &[u8] = b"Updates were rejected because the tip of your current branch is behind\nits remote counterpart. If you want to integrate the remote changes,\nuse 'git pull' before pushing again.\nSee the 'Note about fast-forwards' in 'git push --help' for details.";

const ADVICE_CHECKOUT_PULL_PUSH: &[u8] = b"Updates were rejected because a pushed branch tip is behind its remote\ncounterpart. If you want to integrate the remote changes, use 'git pull'\nbefore pushing again.\nSee the 'Note about fast-forwards' in 'git push --help' for details.";

const ADVICE_REF_FETCH_FIRST: &[u8] = b"Updates were rejected because the remote contains work that you do not\nhave locally. This is usually caused by another repository pushing to\nthe same ref. If you want to integrate the remote changes, use\n'git pull' before pushing again.\nSee the 'Note about fast-forwards' in 'git push --help' for details.";

const ADVICE_REF_ALREADY_EXISTS: &[u8] = b"Updates were rejected because the tag already exists in the remote.";

const ADVICE_REF_NEEDS_FORCE: &[u8] = b"You cannot update a remote ref that points at a non-commit object,\nor update a remote ref to make it point at a non-commit object,\nwithout using the '--force' option.\n";

const ADVICE_REF_NEEDS_UPDATE: &[u8] = b"Updates were rejected because the tip of the remote-tracking branch has\nbeen updated since the last checkout. If you want to integrate the\nremote changes, use 'git pull' before pushing again.\nSee the 'Note about fast-forwards' in 'git push --help' for details.";

fn emit_push_advice(reasons: u8, advice: &Advice, err: &mut dyn Write) -> Result<()> {
    let notices = Notices::default();
    let give = |topic: Topic, other: Topic, text: &[u8]| {
        if advice.is_enabled(topic) && advice.is_enabled(other) {
            advice.advise(text, &notices);
        }
    };
    if reasons & send_pack::REJECT_NON_FF_HEAD != 0 {
        give(Topic::PushNonFfCurrent, Topic::PushUpdateRejected, ADVICE_PULL_BEFORE_PUSH);
    } else if reasons & send_pack::REJECT_NON_FF_OTHER != 0 {
        give(Topic::PushNonFfMatching, Topic::PushUpdateRejected, ADVICE_CHECKOUT_PULL_PUSH);
    } else if reasons & send_pack::REJECT_ALREADY_EXISTS != 0 {
        give(Topic::PushAlreadyExists, Topic::PushUpdateRejected, ADVICE_REF_ALREADY_EXISTS);
    } else if reasons & send_pack::REJECT_FETCH_FIRST != 0 {
        give(Topic::PushFetchFirst, Topic::PushUpdateRejected, ADVICE_REF_FETCH_FIRST);
    } else if reasons & send_pack::REJECT_NEEDS_FORCE != 0 {
        give(Topic::PushNeedsForce, Topic::PushUpdateRejected, ADVICE_REF_NEEDS_FORCE);
    } else if reasons & send_pack::REJECT_REF_NEEDS_UPDATE != 0 {
        give(Topic::PushRefNeedsUpdate, Topic::PushUpdateRejected, ADVICE_REF_NEEDS_UPDATE);
    }
    notices
        .write_to(err)
        .map_err(|error| Error::fatal(format!("write failure: {}", crate::error::errno_text(&error))))
}

fn run_pre_push_hook(
    environment: &Environment,
    repository: &Repository,
    directory: &Path,
    remote_name: &[u8],
    url: &[u8],
    refs: &[Ref],
) -> Result<bool> {
    let arguments =
        vec![OsString::from_vec(remote_name.to_vec()), OsString::from_vec(url.to_vec())];
    let mut stdin_data = Vec::new();
    for reference in refs {
        match reference.status {
            RefStatus::RejectNonFastforward
            | RefStatus::RejectRemoteUpdated
            | RefStatus::RejectStale
            | RefStatus::UpToDate => continue,
            _ => {}
        }
        let Some(peer) = &reference.peer_ref else { continue };
        stdin_data.extend_from_slice(&peer.name);
        stdin_data.push(b' ');
        stdin_data.extend_from_slice(reference.new_oid.to_string().as_bytes());
        stdin_data.push(b' ');
        stdin_data.extend_from_slice(&reference.name);
        stdin_data.push(b' ');
        stdin_data.extend_from_slice(reference.old_oid.to_string().as_bytes());
        stdin_data.push(b'\n');
    }
    let mut prefix = repository.common_dir.as_os_str().as_bytes().to_vec();
    prefix.extend_from_slice(b"/xgit-prepush-");
    let (name, mut file) = tempfile::create(&prefix)
        .map_err(|error| Error::fatal(format!("cannot create temporary file: {}", crate::error::errno_text(&error))))?;
    let write_result = file.write_all(&stdin_data).and_then(|()| file.flush());
    drop(file);
    let path = Path::new(OsStr::from_bytes(&name));
    let outcome = (|| -> Result<bool> {
        write_result.map_err(|error| {
            Error::fatal(format!("write failure: {}", crate::error::errno_text(&error)))
        })?;
        let notices = Notices::default();
        let place = Place { repository: Some(repository), directory, prefix: OsString::new() };
        let loaded = Hooks::load(
            place,
            &repository.config,
            environment,
            hooks::advises(&repository.config)?,
            &notices,
        )?;
        let options = RunOptions {
            arguments: &arguments,
            stdin: Some(path),
            jobs: None,
            is_required: false,
        };
        let status = loaded.run(OsStr::new("pre-push"), &options)?;
        let _ = notices.write_to(&mut std::io::stderr().lock());
        Ok(status == 0)
    })();
    let _ = std::fs::remove_file(path);
    outcome
}

#[allow(clippy::too_many_arguments)]
fn set_upstreams(
    environment: &Environment,
    repository: &Repository,
    refs_handle: &Refs,
    remote_name: &[u8],
    results: &[Ref],
    pretend: bool,
    verbosity: i32,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    for reference in results {
        if !matches!(reference.status, RefStatus::Ok | RefStatus::UpToDate) {
            continue;
        }
        let Some(peer) = &reference.peer_ref else { continue };
        if reference.new_oid.is_null() {
            continue;
        }
        let mut localname = peer.name.clone();
        let remotename = reference.name.clone();
        if matches!(refs_handle.read(&localname)?, Some(Target::Symbolic(_)))
            && let Resolution::Found { name, .. } = refs_handle.resolve(&localname)?
            && name.starts_with(b"refs/heads/")
        {
            localname = name;
        }
        if !localname.starts_with(b"refs/heads/") || !remotename.starts_with(b"refs/heads/") {
            continue;
        }
        let local_short = &localname[11..];
        let remote_short = &remotename[11..];
        if !pretend {
            if let Err(error) =
                remote::install_branch_config(environment, repository, local_short, Some(remote_name), &remotename)
            {
                let text = match &error {
                    Error::Fatal(text) | Error::Failed { message: text, .. } | Error::Unsupported(text) => text,
                    _ => continue,
                };
                let _ = error_line(err, text);
            }
        } else if verbosity >= 0 {
            send_pack::put(
                out,
                &message([
                    &"Would set upstream of '" as _,
                    &local_short as _,
                    &"' to '" as _,
                    &remote_short as _,
                    &"' of '" as _,
                    &remote_name as _,
                    &"'\n" as _,
                ]),
            )?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn update_one_tracking_ref(
    environment: &Environment,
    repository: &Repository,
    refs_handle: &Refs,
    odb: &Odb,
    tracking_remote: &Remote,
    refname: &[u8],
    new_oid: &Oid,
    verbose: bool,
    err: &mut dyn Write,
) -> Result<()> {
    let mut query = RefspecItem::query(Some(refname.to_vec()), None);
    if !tracking_remote.fetch.find_match(&mut query)? {
        return Ok(());
    }
    let Some(dst) = query.dst else { return Ok(()) };
    if !new_oid.is_null()
        && let Resolution::Found { oid, .. } = refs_handle.resolve(&dst)?
        && oid == *new_oid
    {
        return Ok(());
    }
    if verbose {
        send_pack::put(
            err,
            &message([&"updating local tracking ref '" as _, &dst as _, &"'\n" as _]),
        )?;
    }
    let context = UpdateContext { repository, environment, odb };
    let new = if new_oid.is_null() {
        NewValue::Deleted
    } else {
        NewValue::Oid(*new_oid)
    };
    let update = RefUpdate {
        name: dst,
        new: Some(new),
        old: None,
        symbolic: SymbolicPolicy::Follow,
        log: LogPolicy::Configured,
        message: b"update by push".to_vec(),
    };
    let _ = refs_handle.update(vec![update], &context);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn update_tracking_refs(
    environment: &Environment,
    repository: &Repository,
    refs_handle: &Refs,
    odb: &Odb,
    tracking_remote: &Remote,
    results: &[Ref],
    verbose: bool,
    err: &mut dyn Write,
) -> Result<()> {
    for reference in results {
        if !matches!(reference.status, RefStatus::Ok | RefStatus::UpToDate) {
            continue;
        }
        if reference.report.is_empty() {
            update_one_tracking_ref(
                environment,
                repository,
                refs_handle,
                odb,
                tracking_remote,
                &reference.name,
                &reference.new_oid,
                verbose,
                err,
            )?;
        } else {
            for report in &reference.report {
                let name = report.ref_name.as_deref().unwrap_or(&reference.name);
                let new_oid = report.new_oid.unwrap_or(reference.new_oid);
                update_one_tracking_ref(
                    environment,
                    repository,
                    refs_handle,
                    odb,
                    tracking_remote,
                    name,
                    &new_oid,
                    verbose,
                    err,
                )?;
            }
        }
    }
    Ok(())
}

fn write_push_failed(
    environment: &Environment,
    config: &Config,
    anon_url: &[u8],
    err: &mut dyn Write,
) -> Result<()> {
    let colors = load_push_colors(environment, config)?;
    let mut line = Vec::new();
    if colors.colored {
        line.extend_from_slice(&colors.error);
    }
    line.extend_from_slice(b"error: failed to push some refs to '");
    line.extend_from_slice(anon_url);
    line.push(b'\'');
    if colors.colored {
        line.extend_from_slice(&colors.reset);
    }
    line.push(b'\n');
    send_pack::put(err, &line)
}


#[allow(clippy::too_many_arguments)]
fn push_url(
    environment: &Environment,
    repository: &Repository,
    directory: &Path,
    args: &Args,
    settings: &Settings,
    remote: &Remote,
    tracking_remote: &Remote,
    url: &[u8],
    refspec: &mut Refspec,
    local_heads: &[Ref],
    refs: &Refs,
    odb: &Odb,
    cas: &CasOption,
    advice: &Advice,
    all_flag: bool,
    mirror_flag: bool,
    force_flag: bool,
    set_upstream: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8> {
    let anon_url = send_pack::transport_anonymize_url(url);
    if args.verbosity > 0 {
        send_pack::put(err, &message([&"Pushing to " as _, &anon_url as _, &"\n" as _]))?;
    }
    let transport_remote = remote::transport_of(remote)?;
    let receivepack = args
        .receivepack
        .clone()
        .or_else(|| remote.receivepack.clone())
        .unwrap_or_else(|| b"git-receive-pack".to_vec());
    let progress = args
        .progress
        .unwrap_or_else(|| args.verbosity >= 0 && std::io::stderr().is_terminal());
    let push_options = if args.push_options.is_empty() {
        settings.push_options.clone()
    } else {
        args.push_options.clone()
    };
    let cert = args.push_cert.unwrap_or(settings.push_cert);
    let send_args = send_pack::Args {
        url: url.to_vec(),
        receivepack,
        send_all: all_flag,
        verbose: args.verbosity > 0,
        quiet: args.verbosity < 0,
        dry_run: args.dry_run,
        send_mirror: mirror_flag,
        force_update: force_flag,
        push_cert: cert,
        progress,
        use_thin_pack: args.thin,
        atomic: args.atomic,
        stateless_rpc: false,
        push_options,
        use_ofs_delta: false,
        disable_bitmaps: false,
        recurse_submodules: settings.recurse_submodules,
        remote_configured: remote.origin != crate::remote::RemoteOrigin::Unset,
        negotiation_include: remote.negotiation_include.clone(),
        negotiation_restrict: remote.negotiation_restrict.clone(),
    };
    let match_flags = MatchFlags {
        all: all_flag,
        mirror: mirror_flag,
        prune: args.prune,
        follow_tags: args.follow_tags.unwrap_or(settings.follow_tags),
    };
    if !send_pack::check_push_refs(
        local_heads,
        refspec,
        repository,
        environment,
        directory,
        refs,
        odb,
        err,
    )? {
        write_push_failed(environment, &repository.config, &anon_url, err)?;
        return Ok(1);
    }
    let no_verify = args.no_verify;
    let mut hook = |refs: &[Ref]| -> Result<bool> {
        if no_verify {
            return Ok(true);
        }
        run_pre_push_hook(environment, repository, directory, &remote.name, url, refs)
    };
    let before_send: Option<&mut dyn FnMut(&[Ref]) -> Result<bool>> =
        if no_verify { None } else { Some(&mut hook) };
    let sender = if cas.is_empty() { None } else { Some(cas) };
    let result = send_pack::exchange_refs(
        repository,
        environment,
        directory,
        url,
        refspec,
        &send_args,
        Some(&transport_remote),
        match_flags,
        sender,
        before_send,
        out,
        err,
    )?;
    if !result.matched || result.hook_failed {
        write_push_failed(environment, &repository.config, &anon_url, err)?;
        return Ok(1);
    }
    if result.empty_remote {
        send_pack::put(
            err,
            b"No refs in common and none specified; doing nothing.\nPerhaps you should specify a branch.\n",
        )?;
    }
    let mapped_exchange = if result.exchange_status == 1 { 0 } else { result.exchange_status };
    let push_ret = mapped_exchange | result.finish_status;
    let had_errors = send_pack::push_had_errors(&result.refs);
    let ret = push_ret | i32::from(had_errors);
    let quiet = args.verbosity < 0;
    let mut reasons = 0u8;
    if !quiet || had_errors {
        let colors = load_transport_colors(environment, &repository.config)?;
        let head = match refs.resolve(b"HEAD")? {
            Resolution::Found { name, .. } => Some(name),
            _ => None,
        };
        let verbose_status = args.verbosity > 0 || args.porcelain;
        if args.porcelain {
            send_pack::print_push_status(
                url,
                &result.refs,
                verbose_status,
                true,
                &colors,
                out,
            )?;
        } else {
            send_pack::print_push_status(
                url,
                &result.refs,
                verbose_status,
                false,
                &colors,
                err,
            )?;
        }
        reasons = send_pack::reject_reasons(&result.refs, head.as_deref());
    }
    if set_upstream {
        set_upstreams(
            environment,
            repository,
            refs,
            &remote.name,
            &result.refs,
            args.dry_run,
            args.verbosity,
            out,
            err,
        )?;
    }
    if !args.dry_run && settings.recurse_submodules != RecurseSubmodules::Only {
        update_tracking_refs(
            environment,
            repository,
            refs,
            odb,
            tracking_remote,
            &result.refs,
            args.verbosity > 0,
            err,
        )?;
    }
    if args.porcelain && push_ret == 0 {
        send_pack::put(out, b"Done\n")?;
    } else if !quiet && ret == 0 && !send_pack::refs_pushed(&result.refs) {
        send_pack::put(err, b"Everything up-to-date\n")?;
    }
    if ret != 0 {
        write_push_failed(environment, &repository.config, &anon_url, err)?;
        emit_push_advice(reasons, advice, err)?;
        return Ok(1);
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incompatible_options_name_every_one() {
        assert_eq!(
            die_incompatible(true, true, false, false).unwrap_err(),
            Error::Fatal(b"options '--delete' and '--tags' cannot be used together".to_vec())
        );
        assert_eq!(
            die_incompatible(false, false, true, false).unwrap(),
            ()
        );
        assert_eq!(
            die_incompatible(true, false, true, true).unwrap_err(),
            Error::Fatal(
                b"options '--delete', '--all/--branches', and '--mirror' cannot be used together"
                    .to_vec()
            )
        );
    }
}



