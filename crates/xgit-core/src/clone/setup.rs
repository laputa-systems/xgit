//! Configuration, refs, fetching and checkout for a clone.

use std::ffi::OsStr;
use std::io::{IsTerminal as _, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::config::{self, Change, Config, Pattern, WriteOptions};
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::fetch_pack::{self, Filter, Sought};
use crate::odb::Notices;
use crate::oid::HashKind;
use crate::refspec::parse_refspec;
use crate::remote::FetchRef;
use crate::repository::Repository;
use crate::{Error, Result};

pub fn reload(repository: &mut Repository, environment: &Environment) -> Result<()> {
    let config = Config::load(environment, Some(crate::repository::RepositoryView::from(&*repository)))?;
    repository.config = config;
    Ok(())
}

fn config_path(repository: &Repository) -> PathBuf {
    repository.common_dir.join("config")
}

fn write_config_value(
    environment: &Environment,
    repository: &Repository,
    key: &[u8],
    value: Option<&[u8]>,
    pattern: Pattern<'_>,
) -> Result<()> {
    let path = config_path(repository);
    let options = WriteOptions::new(environment, &repository.config)?;
    let notices = Notices::default();
    let change = Change { key, value, pattern, comment: None, replace_all: false };
    let result = config::set_multivar(&path, Path::new("config"), &change, options, &notices);
    let _ = notices.write_to(&mut std::io::stderr().lock());
    result
}

/// Upstream `repo_config_set_multivar_gently`: changes the file without reporting a setting.
pub fn set_config_gently(
    environment: &Environment,
    repository: &Repository,
    key: &[u8],
    value: &[u8],
) -> Result<()> {
    write_config_value(environment, repository, key, Some(value), Pattern::Any)
}

/// Upstream `repo_config_set`: writes the setting and reports it to trace2 as a parameter.
pub fn set_config(
    environment: &Environment,
    repository: &Repository,
    key: &[u8],
    value: &[u8],
) -> Result<()> {
    set_config_gently(environment, repository, key, value)?;
    crate::trace2::setting_written(key, Some(value));
    Ok(())
}


#[derive(Default)]
pub struct CloneConfig {
    pub default_remote_name: Option<Vec<u8>>,
    pub reject_shallow: Option<bool>,
    pub filter_submodules: Option<bool>,
    pub sticky_recursive_clone: bool,
}

pub fn read_clone_config(config: &Config) -> Result<CloneConfig> {
    let mut values = CloneConfig::default();
    for entry in config.entries() {
        match entry.key.as_slice() {
            b"clone.defaultremotename" => {
                let Some(value) = entry.value.as_deref() else {
                    return Err(Error::fatal("missing value for 'clone.defaultRemoteName'"));
                };
                values.default_remote_name = Some(value.to_vec());
            }
            b"clone.rejectshallow" => values.reject_shallow = Some(entry.flag()?),
            b"clone.filtersubmodules" => values.filter_submodules = Some(entry.flag()?),
            b"submodule.stickyrecursiveclone" => values.sticky_recursive_clone = entry.flag()?,
            _ => {}
        }
    }
    Ok(values)
}

/// Upstream `write_config`: `-c key=value` settings and the submodule settings of a
/// recursive clone end up in the new repository's configuration.
pub fn write_configs(
    environment: &Environment,
    repository: &Repository,
    entries: &[Vec<u8>],
) -> Result<()> {
    for raw in entries {
        let (key, value) = match raw.iter().position(|&byte| byte == b'=') {
            Some(at) => (&raw[..at], Some(&raw[at + 1..])),
            None => (&raw[..], None),
        };
        if key.is_empty() {
            return Err(Error::fatal("unable to write parameters to config file"));
        }
        let written = value.unwrap_or(b"true");
        if write_config_value(environment, repository, key, Some(written), Pattern::Never).is_err() {
            return Err(Error::fatal("unable to write parameters to config file"));
        }
    }
    Ok(())
}

/// The hash algorithm that parses raw object ids before the remote's format is known.
pub fn default_hash(environment: &Environment, config: &Config) -> Result<HashKind> {
    if let Some(name) = environment.get("GIT_DEFAULT_HASH") {
        let unknown = || Error::Fatal(message([&"unknown hash algorithm '" as _, &name.as_bytes() as _, &"'" as _]));
        return HashKind::from_name(name.as_bytes()).ok_or_else(unknown);
    }
    if let Some(value) = config.string("init.defaultobjectformat")?
        && let Some(kind) = HashKind::from_name(&value)
    {
        return Ok(kind);
    }
    Ok(if crate::BREAKING_CHANGES { HashKind::Sha256 } else { HashKind::Sha1 })
}

fn refspec_prefixes_from_specs(hash: HashKind, specs: &[Vec<u8>], branch: Option<&[u8]>) -> Vec<Vec<u8>> {
    let mut prefixes = Vec::new();
    for spec in specs {
        let Some(item) = parse_refspec(spec, hash, true) else { continue };
        if item.negative {
            continue;
        }
        let Some(src) = item.src.as_deref() else { continue };
        if item.exact_sha1 {
            continue;
        }
        if item.pattern {
            let star = src.iter().position(|&byte| byte == b'*').unwrap_or(src.len());
            prefixes.push(src[..star].to_vec());
        } else {
            expand_ref_prefix(&mut prefixes, src);
        }
    }
    if let Some(branch) = branch {
        expand_ref_prefix(&mut prefixes, branch);
    }
    prefixes
}

pub fn expand_ref_prefix(prefixes: &mut Vec<Vec<u8>>, prefix: &[u8]) {
    const RULES: [(&[u8], &[u8]); 6] = [
        (b"", b""),
        (b"refs/", b""),
        (b"refs/tags/", b""),
        (b"refs/heads/", b""),
        (b"refs/remotes/", b""),
        (b"refs/remotes/", b"/HEAD"),
    ];
    for (before, after) in RULES {
        let mut expanded = before.to_vec();
        expanded.extend_from_slice(prefix);
        expanded.extend_from_slice(after);
        prefixes.push(expanded);
    }
}

pub fn prefix_list(
    hash: crate::oid::HashKind,
    configured_specs: &[Vec<u8>],
    default_spec: Option<Vec<u8>>,
    revision: Option<&[u8]>,
    include_tags: bool,
    tag_spec: &[u8],
    branch: Option<&[u8]>,
    wants_head: bool,
) -> Vec<Vec<u8>> {
    let mut specs = configured_specs.to_vec();
    if let Some(spec) = default_spec {
        specs.push(spec);
    }
    if let Some(revision) = revision {
        specs.push(revision.to_vec());
    }
    if include_tags {
        specs.push(tag_spec.to_vec());
    }
    let mut prefixes = refspec_prefixes_from_specs(hash, &specs, branch);
    if wants_head || prefixes.is_empty() {
        prefixes.push(b"HEAD".to_vec());
    }
    prefixes
}

fn validate_remote_name(name: &[u8]) -> bool {
    let mut spec = b"refs/heads/test:refs/remotes/".to_vec();
    spec.extend_from_slice(name);
    spec.extend_from_slice(b"/test");
    parse_refspec(&spec, crate::oid::HashKind::Sha1, true).is_some()
}

pub fn check_remote_name(name: &[u8]) -> Result<()> {
    if validate_remote_name(name) {
        return Ok(());
    }
    Err(Error::fatal(message([
        &"'" as _,
        &name as _,
        &"' is not a valid remote name" as _,
    ])))
}

/// Upstream `write_refspec_config`.
#[allow(clippy::too_many_arguments)]
pub fn write_refspec_config(
    environment: &Environment,
    repository: &Repository,
    remote_name: &[u8],
    mirror: bool,
    bare: bool,
    single_branch: bool,
    option_branch: Option<&[u8]>,
    source_ref_prefix: &[u8],
    branch_top: &[u8],
    our_head_points_at: Option<&FetchRef>,
    remote_head_points_at: Option<&FetchRef>,
) -> Result<()> {
    if !mirror && bare {
        return Ok(());
    }
    let mut value: Option<Vec<u8>> = None;
    if single_branch && !mirror {
        if let Some(branch) = option_branch {
            let our = our_head_points_at.ok_or_else(|| Error::fatal("BUG: missing selected head"))?;
            if our.name.starts_with(b"refs/tags/") {
                let mut text = b"+".to_vec();
                text.extend_from_slice(&our.name);
                text.push(b':');
                text.extend_from_slice(&our.name);
                value = Some(text);
            } else {
                let mut text = b"+".to_vec();
                text.extend_from_slice(&our.name);
                text.push(b':');
                text.extend_from_slice(branch_top);
                text.extend_from_slice(branch);
                value = Some(text);
            }
        } else if let Some(head) = remote_head_points_at {
            let rest = head
                .name
                .strip_prefix(b"refs/heads/")
                .ok_or_else(|| Error::fatal("BUG: remote HEAD points at non-head?"))?;
            let mut text = b"+".to_vec();
            text.extend_from_slice(&head.name);
            text.push(b':');
            text.extend_from_slice(branch_top);
            text.extend_from_slice(rest);
            value = Some(text);
        }
    } else {
        let mut text = b"+".to_vec();
        text.extend_from_slice(source_ref_prefix);
        text.push(b'*');
        text.push(b':');
        text.extend_from_slice(branch_top);
        text.push(b'*');
        value = Some(text);
    }
    if let Some(value) = value {
        let mut key = b"remote.".to_vec();
        key.extend_from_slice(remote_name);
        key.extend_from_slice(b".fetch");
        if write_config_value(environment, repository, &key, Some(&value), Pattern::Regex(b"^$")).is_err() {
            return Err(Error::fatal("unable to write parameters to config file"));
        }
        if mirror {
            let mut key = b"remote.".to_vec();
            key.extend_from_slice(remote_name);
            key.extend_from_slice(b".mirror");
            set_config(environment, repository, &key, b"true")?;
        }
    }
    Ok(())
}

pub fn partial_clone_register(
    environment: &Environment,
    repository: &mut Repository,
    remote_name: &[u8],
    filter: &Filter,
) -> Result<()> {
    let mut promisor = false;
    let mut existing_spec = None;
    let remote_prefix = [b"remote.".as_slice(), remote_name, b".".as_slice()].concat();
    for entry in repository.config.entries() {
        let Some(sub) = entry.key.strip_prefix(remote_prefix.as_slice()) else { continue };
        if sub == b"promisor" {
            promisor = entry.flag()?;
        } else if sub == b"partialclonefilter" {
            existing_spec = entry.value.clone();
        }
    }
    if existing_spec.is_some() {
        return Ok(());
    }
    if !promisor {
        let version = repository.config.integer("core.repositoryformatversion")?.unwrap_or(0);
        if version < 1 {
            set_config(environment, repository, b"core.repositoryformatversion", b"1")?;
        }
        let mut key = b"remote.".to_vec();
        key.extend_from_slice(remote_name);
        key.extend_from_slice(b".promisor");
        set_config(environment, repository, &key, b"true")?;
    }
    let spec = filter.spec().unwrap_or_else(|| b"blob:none".to_vec());
    let mut key = b"remote.".to_vec();
    key.extend_from_slice(remote_name);
    key.extend_from_slice(b".partialCloneFilter");
    set_config(environment, repository, &key, &spec)?;
    reload(repository, environment)?;
    Ok(())
}

pub struct FetchSettings<'a> {
    pub upload_pack: &'a [u8],
    pub family: crate::connect::Family,
    pub verbosity: i32,
    pub progress: bool,
    pub include_tag: bool,
    pub depth: i64,
    pub deepen_since: Option<&'a [u8]>,
    pub deepen_not: &'a [Vec<u8>],
    pub reject_shallow: bool,
    pub filter: Filter,
    pub check_self_contained: bool,
}

/// Upstream `transport_fetch_refs` on the smart transport, recording the pack lock files
/// that clone removes again after the refs are updated.
pub fn fetch_mapped_refs(
    environment: &Environment,
    repository: &Repository,
    directory: &Path,
    url: &[u8],
    mapped: &[FetchRef],
    settings: &FetchSettings<'_>,
    err: &mut dyn Write,
) -> Result<Vec<Vec<u8>>> {
    let (mut sought, args) = (|| -> Result<_> {
        let mut sought: Vec<Sought> = Vec::new();
        for reference in mapped {
            if reference
                .peer_ref
                .as_ref()
                .is_some_and(|peer| !reference.old_oid.is_null() && peer.old_oid == reference.old_oid)
            {
                continue;
            }
            sought.push(Sought {
                name: reference.name.clone(),
                oid: reference.old_oid,
                status: fetch_pack::MatchStatus::NotMatched,
                exact_oid: reference.exact_oid,
            });
        }
        if sought.is_empty() {
            for reference in mapped {
                sought.push(Sought {
                    name: reference.name.clone(),
                    oid: reference.old_oid,
                    status: fetch_pack::MatchStatus::NotMatched,
                    exact_oid: reference.exact_oid,
                });
            }
        }
        if sought.is_empty() {
            return Ok((sought, Box::new(fetch_pack::Args::default())));
        }
        let mut args = fetch_pack::Args {
            uploadpack: settings.upload_pack.to_vec(),
            family: settings.family,
            ..fetch_pack::Args::default()
        };
        args.quiet = settings.verbosity < 0;
        args.lock_pack = true;
        args.pack_lockfiles = true;
        args.keep_pack = true;
        args.use_thin_pack = true;
        args.include_tag = settings.include_tag;
        args.verbose = settings.verbosity > 1;
        args.depth = settings.depth;
        args.deepen_since = settings.deepen_since.map(|value| value.to_vec());
        args.deepen_not = settings.deepen_not.to_vec();
        args.no_progress = !settings.progress;
        args.check_self_contained_and_connected = settings.check_self_contained;
        args.cloning = true;
        args.from_promisor = settings.filter != Filter::None;
        args.reject_shallow_remote = settings.reject_shallow;
        args.filter = settings.filter.clone();
        args.ref_prefixes = None;
        Ok((sought, Box::new(args)))
    })()?;
    if sought.is_empty() {
        return Ok(Vec::new());
    }
    let mut captured: Vec<u8> = Vec::new();
    let mut out = |bytes: &[u8]| -> Result<()> {
        captured.extend_from_slice(bytes);
        Ok(())
    };
    let status = fetch_pack::run_sought(&args, environment, repository, directory, url, &mut sought, &mut out, err)?;
    if status != 0 {
        let _ = err.write_all(b"fatal: remote transport reported error\n");
        return Err(Error::Status(128));
    }
    let mut lockfiles = Vec::new();
    for line in captured.split(|&byte| byte == b'\n') {
        if let Some(path) = line.strip_prefix(b"lock ") {
            lockfiles.push(path.to_vec());
        }
    }
    Ok(lockfiles)
}

pub fn unlock_pack(lockfiles: &[Vec<u8>]) {
    for path in lockfiles {
        let path = Path::new(OsStr::from_bytes(path));
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "warning: unable to unlink '{}': {}",
                    path.display(),
                    errno_text(&error)
                );
            }
        }
    }
}

pub fn parse_filter(raw: &[u8]) -> Result<Filter> {
    fetch_pack::Filter::parse_allow_auto(raw)
}

pub fn progress_enabled(environment: &Environment, option: Option<bool>, verbosity: i32) -> bool {
    let _ = environment;
    match option {
        Some(value) => value,
        None => verbosity >= 0 && std::io::stderr().is_terminal(),
    }
}



pub fn detached_advice_text(new_name: &[u8]) -> Vec<u8> {
    let mut text = b"Note: switching to '".to_vec();
    text.extend_from_slice(new_name);
    text.extend_from_slice(
        b"'.\n\nYou are in 'detached HEAD' state. You can look around, make experimental\nchanges and commit them, and you can discard any commits you make in this\nstate without impacting any branches by switching back to a branch.\n\nIf you want to create a new branch to retain commits you create, you may\ndo so (now or later) by using -c with the switch command. Example:\n\n  git switch -c <new-branch-name>\n\nOr undo this operation with:\n\n  git switch -\n\nTurn off this advice by setting config variable advice.detachedHead to false\n\n",
    );
    text
}


