//! `git clone`: clone a repository into a new directory.
//!
//! Ported from upstream `builtin/clone.c`. Sibling modules hold the local copy, ref and
//! checkout steps.

mod checkout;
pub(crate) mod files;
mod refs;
mod setup;
mod urls;

pub(crate) mod uri;

/// Upstream `git_url_basename` in `dir.c`: the default directory name of a repository URL.
pub fn url_basename(repo: &[u8], is_bundle: bool, is_bare: bool) -> Result<Vec<u8>> {
    urls::git_url_basename(repo, is_bundle, is_bare)
}

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::fetch::Family;
use crate::fetch_pack::Filter;
use crate::odb::Odb;
use crate::refs::Refs;
use crate::remote::FetchRef;
use crate::repository::Repository;
use crate::sparse::{self, PatternList, SparseSettings};
use crate::transport::{LsRefsOptions, Transport};
use crate::{Error, Result};

const TAG_REFSPEC: &[u8] = b"refs/tags/*:refs/tags/*";

/// The options `git clone` takes, after parsing.
#[derive(Clone, Debug)]
pub struct Options {
    pub verbosity: i32,
    pub progress: Option<bool>,
    pub reject_shallow: Option<bool>,
    pub no_checkout: bool,
    pub bare: bool,
    pub mirror: bool,
    pub local: Option<bool>,
    pub no_hardlinks: bool,
    pub shared: bool,
    pub recurse_submodules: Vec<Vec<u8>>,
    pub max_jobs: Option<i64>,
    pub template: Option<OsString>,
    pub references: Vec<Vec<u8>>,
    pub reference_if_able: Vec<Vec<u8>>,
    pub dissociate: bool,
    pub origin: Option<Vec<u8>>,
    pub branch: Option<Vec<u8>>,
    pub revision: Option<Vec<u8>>,
    pub upload_pack: Vec<u8>,
    pub depth: Option<Vec<u8>>,
    pub shallow_since: Option<Vec<u8>>,
    pub shallow_exclude: Vec<Vec<u8>>,
    pub single_branch: Option<bool>,
    pub tags: bool,
    pub shallow_submodules: bool,
    pub separate_git_dir: Option<OsString>,
    pub ref_storage_format: Option<OsString>,
    pub object_storage_format: Option<OsString>,
    pub configs: Vec<Vec<u8>>,
    pub server_options: Vec<Vec<u8>>,
    pub family: Family,
    pub filter: Option<Vec<u8>>,
    pub no_filter: bool,
    pub also_filter_submodules: Option<bool>,
    pub remote_submodules: bool,
    pub sparse: bool,
    pub bundle_uri: Option<OsString>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            verbosity: 0,
            progress: None,
            reject_shallow: None,
            no_checkout: false,
            bare: false,
            mirror: false,
            local: None,
            no_hardlinks: false,
            shared: false,
            recurse_submodules: Vec::new(),
            max_jobs: None,
            template: None,
            references: Vec::new(),
            reference_if_able: Vec::new(),
            dissociate: false,
            origin: None,
            branch: None,
            revision: None,
            upload_pack: b"git-upload-pack".to_vec(),
            depth: None,
            shallow_since: None,
            shallow_exclude: Vec::new(),
            single_branch: None,
            tags: true,
            shallow_submodules: false,
            separate_git_dir: None,
            ref_storage_format: None,
            object_storage_format: None,
            configs: Vec::new(),
            server_options: Vec::new(),
            family: Family::Auto,
            filter: None,
            no_filter: false,
            also_filter_submodules: None,
            remote_submodules: false,
            sparse: false,
            bundle_uri: None,
        }
    }
}

fn start_late_trace2(environment: &Environment) {
    if crate::trace2::enabled() {
        return;
    }
    let mut trace_environment = environment.clone();
    let arguments: Vec<OsString> = std::env::args_os().collect();
    crate::trace2::start(&mut trace_environment, &arguments);
}

fn bytes_osstr(bytes: &[u8]) -> &OsStr {
    OsStr::from_bytes(bytes)
}

fn bytes_osstring(bytes: Vec<u8>) -> OsString {
    OsString::from_vec(bytes)
}

fn join_path(directory: &Path, bytes: &[u8]) -> PathBuf {
    if bytes.first() == Some(&b'/') {
        PathBuf::from(bytes_osstring(bytes.to_vec()))
    } else {
        directory.join(bytes_osstr(bytes))
    }
}

fn atoi(text: &[u8]) -> i64 {
    let mut at = 0;
    while at < text.len() && crate::ctype::is_space(text[at]) {
        at += 1;
    }
    let mut sign = 1i64;
    if at < text.len() && matches!(text[at], b'-' | b'+') {
        if text[at] == b'-' {
            sign = -1;
        }
        at += 1;
    }
    let mut value = 0i64;
    while at < text.len() && text[at].is_ascii_digit() {
        value = value.saturating_mul(10).saturating_add(i64::from(text[at] - b'0'));
        at += 1;
    }
    sign * value
}

fn split_parameter(raw: &[u8]) -> Option<(&[u8], Option<&[u8]>)> {
    let at = raw.iter().position(|&byte| byte == b'=');
    match at {
        Some(at) => Some((&raw[..at], Some(&raw[at + 1..]))),
        None => Some((raw, None)),
    }
}

fn configured_fetch_specs(config: &Config, remote: &[u8]) -> Vec<Vec<u8>> {
    let mut specs = Vec::new();
    for entry in config.entries() {
        let Some((Some(name), sub)) = crate::config::split_key(&entry.key, "remote") else { continue };
        if name == remote && sub == b"fetch" {
            if let Ok(value) = entry.string() {
                specs.push(value.to_vec());
            }
        }
    }
    specs
}

fn initial_branch_hint(
    advertisement: &crate::transport::RefsAdvertisement,
    unborn: Option<&[u8]>,
) -> Option<OsString> {
    if let Some(target) = unborn
        && let Some(name) = target.strip_prefix(b"refs/heads/")
    {
        return Some(bytes_osstring(name.to_vec()));
    }
    for reference in &advertisement.refs {
        if reference.name == b"HEAD"
            && let Some(target) = &reference.symref
            && let Some(name) = target.strip_prefix(b"refs/heads/")
        {
            return Some(bytes_osstring(name.to_vec()));
        }
    }
    None
}

fn config_keys_for_clone(configs: &[Vec<u8>]) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut parsed = Vec::new();
    for raw in configs {
        if let Some((key, value)) = split_parameter(raw)
            && !key.is_empty()
        {
            parsed.push((key.to_vec(), value.unwrap_or(b"true").to_vec()));
        }
    }
    parsed
}

/// Upstream `git_sparse_checkout_init`: runs `sparse-checkout set` with no patterns before the
/// first checkout, so only files at the root are checked out.
fn sparse_checkout_init(repository: &mut Repository, environment: &Environment, odb: &Odb) -> Result<()> {
    let Some(work_tree) = repository.work_tree.clone() else {
        return Err(Error::fatal("this operation must be run in a work tree"));
    };
    let notices = odb.notices();
    let mut settings = SparseSettings::from_config(repository, environment)?;
    let had_worktree_config = repository.format.worktree_config;
    let record_mode = !settings.apply_sparse_checkout;
    sparse::update_modes(repository, environment, notices, None, None, &mut settings)?;
    if record_mode && !had_worktree_config {
        repository.format.worktree_config = true;
    }
    let patterns = if settings.core_sparse_checkout_cone {
        PatternList::new(true)
    } else {
        let mut patterns = PatternList::new(false);
        patterns.add_plain_line(b"/*", notices);
        patterns.add_plain_line(b"!/*/", notices);
        patterns
    };
    let index_path = crate::index::Index::path(repository, environment, &work_tree);
    sparse::write_patterns_and_update(
        repository,
        environment,
        odb,
        &index_path,
        OsStr::new(""),
        &patterns,
        settings,
    )?;
    Ok(())
}

struct Early {
    options: Options,
    repo_name: Vec<u8>,
    filter: Option<Filter>,
    deepen: bool,
    is_bundle: bool,
    repo_url: Vec<u8>,
    config_tags: bool,
    real_git_bytes: Option<Vec<u8>>,
    depth_value: i64,
    reflog_msg: Vec<u8>,
    work_tree_path: Option<PathBuf>,
    git_dir_path: PathBuf,
    base_clone_config: setup::CloneConfig,
    preview_remote: Vec<u8>,
    source_unborn: Option<Vec<u8>>,
    mirror: bool,
    bare: bool,
    revision: Option<Vec<u8>>,
    branch: Option<Vec<u8>>,
    final_tags: bool,
    single_branch_explicit: bool,
    source_ref_prefix_for_early: Vec<u8>,
    early_branch_top: Vec<u8>,
    junk: files::Junk,
}

struct Mid {
    early_url: Vec<u8>,
    source_path: Option<PathBuf>,
    is_bundle: bool,
    repository: Repository,
    remote_bundles: Option<crate::clone::uri::BundleList>,
    reject_shallow: bool,
    remote_name: Vec<u8>,
    branch_single: bool,
    branch_top: Vec<u8>,
    advertised: Vec<FetchRef>,
    refs: Refs,
    mapped_option: Option<Vec<FetchRef>>,
    remote_head: Option<FetchRef>,
    remote_head_points_at: Option<FetchRef>,
    no_checkout: bool,
    unborn_target: Option<Vec<u8>>,
    our_head_points_at: Option<FetchRef>,
    helper_transport: Option<Transport>,
    helper_fetched_early: bool,
    helper_lockfiles: Vec<Vec<u8>>,
}

/// The placeholder repository a remote helper sees as `GIT_DIR` while the clone lists refs.
fn create_helper_git_dir(git_dir: &Path) -> Result<()> {
    let objects = git_dir.join("objects");
    let refs = git_dir.join("refs");
    std::fs::create_dir_all(&objects).map_err(|error| Error::io("could not create directory", &objects, &error))?;
    std::fs::create_dir_all(&refs).map_err(|error| Error::io("could not create directory", &refs, &error))?;
    let temporary = git_dir.join("HEAD.lock");
    let mut file = std::fs::File::create(&temporary).map_err(|error| Error::io("could not create", &temporary, &error))?;
    file.write_all(b"ref: refs/heads/.invalid\n").map_err(|error| Error::io("could not write to", &temporary, &error))?;
    drop(file);
    let head = git_dir.join("HEAD");
    std::fs::rename(&temporary, &head).map_err(|error| Error::io("could not rename to", &head, &error))?;
    Ok(())
}

/// Takes the placeholder `HEAD` away so `repo::create` initializes the repository normally.
fn remove_helper_stub(git_dir: &Path) -> Result<()> {
    let head = git_dir.join("HEAD");
    match std::fs::remove_file(&head) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(Error::io("could not remove", &head, &error)),
    }
}

#[allow(clippy::too_many_lines)]
pub fn run(
    environment: &Environment,
    directory: &Path,
    mut options: Options,
    arguments: &[OsString],
    _out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8> {
    let mut early = (|| -> Result<Box<Early>> {
    let repo_name = arguments.first().map(|word| word.as_bytes().to_vec()).unwrap_or_default();

    let filter = match &options.filter {
        Some(raw) if !options.no_filter => Some(setup::parse_filter(raw)?),
        _ => None,
    };

    let deepen = options.depth.is_some() || options.shallow_since.is_some() || !options.shallow_exclude.is_empty();
    let single_branch = if options.revision.is_some() {
        false
    } else {
        options.single_branch.unwrap_or(deepen)
    };
    if let Some(format) = &options.ref_storage_format
        && crate::repository::ref_storage(format.as_bytes()).is_none()
    {
        return Err(Error::fatal(message([
            &"unknown ref storage format '" as _,
            &format.as_bytes() as _,
            &"'" as _,
        ])));
    }
    if let Some(format) = &options.object_storage_format
        && crate::repository::object_storage(format.as_bytes()).is_none()
    {
        return Err(Error::fatal(message([
            &"unknown object storage format '" as _,
            &format.as_bytes() as _,
            &"'" as _,
        ])));
    }
    if options.mirror {
        options.bare = true;
        options.tags = false;
    }
    if options.bare {
        if options.separate_git_dir.is_some() {
            return Err(Error::fatal("options '--bare' and '--separate-git-dir' cannot be used together"));
        }
        options.no_checkout = true;
    }
    if options.bundle_uri.is_some() && deepen {
        return Err(Error::fatal(
            "options '--bundle-uri' and '--depth/--shallow-since/--shallow-exclude' cannot be used together",
        ));
    }
    if options.revision.is_some() && options.branch.is_some() {
        return Err(Error::fatal("options '--revision' and '--branch' cannot be used together"));
    }
    if options.revision.is_some() && options.mirror {
        return Err(Error::fatal("options '--revision' and '--mirror' cannot be used together"));
    }
    if options.also_filter_submodules == Some(true) {
        if filter.is_none() {
            return Err(Error::fatal("the option '--also-filter-submodules' requires '--filter'"));
        }
        if options.recurse_submodules.is_empty() {
            return Err(Error::fatal(
                "the option '--also-filter-submodules' requires '--recurse-submodules'",
            ));
        }
    }

    let source = urls::get_repo_path(environment, &repo_name)?;
    let (source_path, is_bundle, repo_url, display_repo) = match source {
        Some((path, bundle)) => {
            let absolute = urls::absolute_pathdup(environment, &repo_name)?;
            (Some(path), bundle, absolute, None)
        }
        None if repo_name.contains(&b':') => {
            let display = urls::anonymize_url(&repo_name);
            (None, false, repo_name.clone(), Some(display))
        }
        None => {
            return Err(Error::fatal(message([
                &"repository '" as _,
                &repo_name as _,
                &"' does not exist" as _,
            ])));
        }
    };
    options.upload_pack = crate::fetch_pack::local_upload_program(&options.upload_pack, &repo_url)?;

    if let Some(depth) = &options.depth
        && atoi(depth) < 1
    {
        return Err(Error::fatal(message([&"depth " as _, &depth.as_slice() as _, &" is not a positive number" as _])));
    }
    let depth_value = options.depth.as_deref().map(atoi).unwrap_or(0);

    let mut dir = if arguments.len() == 2 {
        arguments[1].as_bytes().to_vec()
    } else {
        urls::git_url_basename(&repo_name, is_bundle, options.bare)?
    };
    urls::trim_trailing_slashes(&mut dir);
    let dest_path = join_path(directory, &dir);
    let dest_exists = urls::path_exists(&dest_path);
    if dest_exists && !urls::is_empty_dir(&dest_path) {
        return Err(Error::fatal(message([
            &"destination path '" as _,
            &dir.as_slice() as _,
            &"' already exists and is not an empty directory." as _,
        ])));
    }
    let real_git_bytes = options.separate_git_dir.as_ref().map(|path| path.as_bytes().to_vec());
    let mut real_dest_exists = false;
    if let Some(raw) = &real_git_bytes {
        let path = join_path(directory, raw.as_slice());
        real_dest_exists = urls::path_exists(&path);
        if real_dest_exists && !urls::is_empty_dir(&path) {
            return Err(Error::fatal(message([
                &"repository path '" as _,
                &raw.as_slice() as _,
                &"' already exists and is not an empty directory." as _,
            ])));
        }
    }

    let mut reflog_msg = b"clone: from ".to_vec();
    reflog_msg.extend_from_slice(display_repo.as_deref().unwrap_or(&repo_url));

    let work_tree_bytes = if options.bare {
        None
    } else {
        let from_env = environment.get("GIT_WORK_TREE").map(|value| value.as_bytes().to_vec());
        if let Some(raw) = &from_env {
            let path = join_path(directory, raw.as_slice());
            if urls::path_exists(&path) {
                return Err(Error::fatal(message([
                    &"working tree '" as _,
                    &raw.as_slice() as _,
                    &"' already exists." as _,
                ])));
            }
        }
        Some(from_env)
    };
    let (work_tree_path, git_dir_path) = if options.bare {
        (None, dest_path.clone())
    } else if let Some(Some(raw)) = &work_tree_bytes {
        (Some(join_path(directory, raw)), dest_path.clone())
    } else {
        (Some(dest_path.clone()), dest_path.join(".git"))
    };
    if let Some(raw) = &real_git_bytes {
        let path = join_path(directory, raw.as_slice());
        if let Some(parent) = path.parent() && !parent.as_os_str().is_empty() {
            crate::repo::create_parents(parent, crate::permissions::Sharing::Umask).map_err(|error| {
                Error::fatal(message([
                    &"could not create leading directories of '" as _,
                    &path.as_path() as _,
                    &"': " as _,
                    &errno_text(&error) as _,
                ]))
            })?;
        }
    }

    if !options.recurse_submodules.is_empty() {
        if !options.references.is_empty() && !options.reference_if_able.is_empty() {
            return Err(Error::fatal(
                "clone --recursive is not compatible with both --reference and --reference-if-able",
            ));
        }
        let _ = source_path;
    }

    let base_config = Config::load(environment, None)?;
    let base_clone_config = setup::read_clone_config(&base_config)?;
    let mut preview_remote = base_clone_config
        .default_remote_name
        .clone()
        .unwrap_or_else(|| b"origin".to_vec());
    for raw in &options.configs {
        if let Some((key, value)) = split_parameter(raw)
            && key.eq_ignore_ascii_case(b"clone.defaultremotename")
        {
            let Some(value) = value else {
                return Err(Error::fatal("missing value for 'clone.defaultRemoteName'"));
            };
            preview_remote = value.to_vec();
        }
    }
    if let Some(origin) = &options.origin {
        preview_remote = origin.clone();
    }
    setup::check_remote_name(&preview_remote)?;

    let source_unborn = urls::source_unborn_head(
        environment,
        &repo_name,
        source_path.as_deref(),
        is_bundle,
    )?;

    let mirror = options.mirror;
    let bare = options.bare;
    let revision = options.revision.clone();
    let branch = options.branch.clone();
    let config_tags = options.tags;
    let final_tags = config_tags && revision.is_none();
    let single_branch_explicit = single_branch;
    let source_ref_prefix_for_early: Vec<u8> =
        if mirror { b"refs/".to_vec() } else { b"refs/heads/".to_vec() };
    let mut early_branch_top = Vec::new();
    if bare {
        early_branch_top.extend_from_slice(&source_ref_prefix_for_early);
    } else if revision.is_none() {
        early_branch_top.extend_from_slice(b"refs/remotes/");
        early_branch_top.extend_from_slice(&preview_remote);
        early_branch_top.push(b'/');
    }

    let mut junk = files::Junk::new();
    if !bare {
        let work_tree = work_tree_path.as_ref().unwrap();
        let shown: &[u8] = work_tree_bytes.as_ref().and_then(|value| value.as_deref()).unwrap_or(dir.as_slice());
        crate::repo::create_parents(work_tree, crate::permissions::Sharing::Umask).map_err(|error| {
            Error::fatal(message([
                &"could not create leading directories of '" as _,
                &shown as _,
                &"': " as _,
                &errno_text(&error) as _,
            ]))
        })?;
        if dest_exists {
            junk.work_tree = Some((work_tree.clone(), true));
        } else {
            std::fs::create_dir(work_tree).map_err(|error| {
                Error::fatal(message([
                    &"could not create work tree dir '" as _,
                    &shown as _,
                    &"': " as _,
                    &errno_text(&error) as _,
                ]))
            })?;
            junk.work_tree = Some((work_tree.clone(), false));
        }
    }
    if let Some(raw) = &real_git_bytes {
        let path = join_path(directory, raw.as_slice());
        junk.git_dir = Some((path, real_dest_exists));
    } else {
        junk.git_dir = Some((git_dir_path.clone(), dest_exists));
    }
    crate::repo::create_parents(&git_dir_path, crate::permissions::Sharing::Umask).map_err(|error| {
        Error::fatal(message([
            &"could not create leading directories of '" as _,
            &git_dir_path.as_path() as _,
            &"': " as _,
            &errno_text(&error) as _,
        ]))
    })?;
    let repository_dir = match &real_git_bytes {
        Some(raw) => join_path(directory, raw.as_slice()),
        None => git_dir_path.clone(),
    };
    // Upstream creates the repository before its second lookup of the remote URL.
    files::mkdir_if_missing(&repository_dir)?;
    start_late_trace2(environment);

    if options.verbosity >= 0 {
        let mut line = Vec::new();
        if bare {
            line.extend_from_slice(b"Cloning into bare repository '");
        } else {
            line.extend_from_slice(b"Cloning into '");
        }
        line.extend_from_slice(&dir);
        line.extend_from_slice(b"'...\n");
        let _ = err.write_all(&line);
        let _ = err.flush();
    }

        Ok(Box::new(Early {
            options,
            repo_name,
            filter,
            deepen,
            is_bundle,
            repo_url,
            config_tags,
            real_git_bytes,
            depth_value,
            reflog_msg,
            work_tree_path,
            git_dir_path,
            base_clone_config,
            preview_remote,
            source_unborn,
            mirror,
            bare,
            revision,
            branch,
            final_tags,
            single_branch_explicit,
            source_ref_prefix_for_early,
            early_branch_top,
            junk,
        }))
    })()?;

    let mut mid = (|| -> Result<Box<Mid>> {
        let Early { options, repo_name, filter, repo_url, config_tags, real_git_bytes, work_tree_path, git_dir_path, base_clone_config, preview_remote, source_unborn, mirror, bare, revision, branch, final_tags, single_branch_explicit, source_ref_prefix_for_early, early_branch_top, deepen, depth_value, .. } = &*early;
        let deepen = *deepen;
        let depth_value = *depth_value;
        let config_tags = *config_tags;
        let mirror = *mirror;
        let bare = *bare;
        let final_tags = *final_tags;
        let single_branch_explicit = *single_branch_explicit;
    let submodule_entries = {
        let mut entries = options.configs.clone();
        if !options.recurse_submodules.is_empty() {
            let mut pathspecs = options.recurse_submodules.clone();
            pathspecs.sort();
            pathspecs.dedup();
            for spec in &pathspecs {
                let mut entry = b"submodule.active=".to_vec();
                entry.extend_from_slice(spec);
                entries.push(entry);
            }
            if base_clone_config.sticky_recursive_clone {
                entries.push(b"submodule.recurse=true".to_vec());
            }
            if !options.references.is_empty() {
                entries.push(b"submodule.alternateLocation=superproject".to_vec());
                entries.push(b"submodule.alternateErrorStrategy=die".to_vec());
            } else if !options.reference_if_able.is_empty() {
                entries.push(b"submodule.alternateLocation=superproject".to_vec());
                entries.push(b"submodule.alternateErrorStrategy=info".to_vec());
            }
        }
        entries
    };

    let mut early_env = environment.clone();
    for (key, value) in config_keys_for_clone(&options.configs) {
        early_env.push_config(&key, Some(&value));
    }
    let mut remote_url_key = b"remote.".to_vec();
    remote_url_key.extend_from_slice(&preview_remote);
    remote_url_key.extend_from_slice(b".url");
    early_env.push_config(&remote_url_key, Some(&repo_url));
    let early_config = Config::load(&early_env, None)?;
    let default_hash = setup::default_hash(&early_env, &early_config)?;
    let early_remote = crate::transport::remote_get(
        &early_env,
        &early_config,
        None,
        default_hash,
        Some(&preview_remote),
    )?
    .ok_or_else(|| Error::fatal(message([&"bad repository '" as _, repo_name as _, &"'" as _])))?;
    let early_url = early_remote.url.first().cloned().unwrap_or_else(|| repo_url.clone());
    // Upstream looks the remote URL up again and hands the path it finds to the transport.
    let lookup = urls::get_repo_path(environment, &early_url)?;
    let (source_path, is_bundle) = match lookup {
        Some((path, bundle)) => (Some(path), bundle),
        None => (None, early.is_bundle),
    };
    let transport_url = source_path.as_ref().map_or_else(
        || early_url.clone(),
        |path| path.as_os_str().as_bytes().to_vec(),
    );
    let configured_specs_early = configured_fetch_specs(&early_config, &preview_remote);
    let default_spec_early = if revision.is_none() {
        let mut spec = b"+".to_vec();
        spec.extend_from_slice(&source_ref_prefix_for_early);
        spec.push(b'*');
        spec.push(b':');
        spec.extend_from_slice(&early_branch_top);
        spec.push(b'*');
        Some(spec)
    } else {
        None
    };
    let wants_head = revision.is_none() && !(single_branch_explicit && branch.is_some());
    let include_tags = final_tags || branch.is_some();
    let prefixes = setup::prefix_list(
        default_hash,
        &configured_specs_early,
        default_spec_early,
        revision.as_deref(),
        include_tags,
        TAG_REFSPEC,
        branch.as_deref(),
        wants_head,
    );
    let server_options = if options.server_options.is_empty() {
        None
    } else {
        Some(options.server_options.clone())
    };
    let helper_name = crate::transport::helper_for_url(&transport_url, early_remote.foreign_vcs.as_deref());
    let ext_scheme = helper_name.as_deref() == Some(b"ext".as_slice())
        && crate::transport::helper_scheme(&transport_url).is_some();
    let helper_clone = helper_name.is_some() && !ext_scheme;
    if helper_clone && (deepen || depth_value != 0 || filter.is_some()) {
        return Err(Error::unsupported(
            "shallow or filtered cloning from a remote helper",
        ));
    }
    let stub_git_dir = if git_dir_path.is_absolute() {
        git_dir_path.clone()
    } else {
        directory.join(&git_dir_path)
    };
    let mut transport_remote = early_remote.clone();
    transport_remote.url = vec![transport_url];
    let mut transport = Transport::get(
        &early_env,
        &early_config,
        &transport_remote,
        Some(&options.upload_pack),
        server_options,
    )?;
    transport.set_family(options.family);
    if helper_clone {
        create_helper_git_dir(&stub_git_dir)?;
        transport.set_git_dir(stub_git_dir.clone());
        let progress = setup::progress_enabled(environment, options.progress, options.verbosity);
        transport.set_verbosity(options.verbosity, progress);
    }
    let advertisement = transport.get_remote_refs(&LsRefsOptions { ref_prefixes: prefixes })?;
    let remote_bundles = if options.bundle_uri.is_none() {
        transport.get_remote_bundle_uri()
    } else {
        None
    };
    if helper_clone {
        remove_helper_stub(&stub_git_dir)?;
    }
    let mut helper_transport = if helper_clone {
        Some(transport)
    } else {
        let _ = transport.disconnect();
        None
    };
    let hash = advertisement.hash;

    let initial_branch = initial_branch_hint(
        &advertisement,
        advertisement.unborn_head.as_deref().or(source_unborn.as_deref()),
    );
    let request = crate::repo::Request {
        directory,
        git_dir: &git_dir_path,
        separate_git_dir: real_git_bytes.as_deref().map(|raw| Path::new(bytes_osstr(raw))),
        work_tree: work_tree_path.as_deref(),
        template: options.template.as_deref(),
        hash: Some(hash),
        refs: options.ref_storage_format.as_deref(),
        objects: options.object_storage_format.as_deref(),
        sharing: None,
        initial_branch: initial_branch.as_deref(),
        quiet: true,
    };
    let notices = crate::odb::Notices::default();
    let created = crate::repo::create(&request, environment, &notices)?;
    start_late_trace2(environment);
    let _ = notices.write_to(&mut *err);
    let worktree_abs = match &work_tree_path {
        Some(path) => Some(crate::config::real_path(path)?),
        None => None,
    };
    let mut repository = files::open_created_repository(
        environment,
        directory,
        created.git_dir,
        worktree_abs,
    )?;

    setup::write_configs(environment, &repository, &submodule_entries)?;
    setup::reload(&mut repository, environment)?;
    if is_bundle
        && let Some(path) = &source_path
        && let Ok((header, _file)) = crate::bundle::read_bundle_header(path)
        && header.filter.is_some()
    {
        return Err(Error::fatal("cannot clone from filtered bundle"));
    }
    if repository.config.flag("extensions.submodulepathconfig")?.unwrap_or(false) {
        repository.format.submodule_path_config = true;
        if repository.format.version < 1 {
            setup::set_config(environment, &repository, b"core.repositoryformatversion", b"1")?;
            setup::reload(&mut repository, environment)?;
            repository.format.version = 1;
        }
    }
    let clone_config = setup::read_clone_config(&repository.config)?;
    let reject_shallow = options
        .reject_shallow
        .or(clone_config.reject_shallow)
        .unwrap_or(false);
    let filter_submodules = options
        .also_filter_submodules
        .or(clone_config.filter_submodules)
        .unwrap_or(false);
    let _ = filter_submodules;
    let remote_name = if let Some(origin) = &options.origin {
        origin.clone()
    } else if let Some(name) = &clone_config.default_remote_name {
        name.clone()
    } else {
        b"origin".to_vec()
    };
    setup::check_remote_name(&remote_name)?;
    let branch_single = single_branch_explicit || false;

    let (source_ref_prefix, branch_top) = refs::branch_top(bare, mirror, revision.as_deref(), &remote_name);

    let mut url_key = b"remote.".to_vec();
    url_key.extend_from_slice(&remote_name);
    url_key.extend_from_slice(b".url");
    setup::set_config(environment, &repository, &url_key, &repo_url)?;
    if !config_tags {
        let mut key = b"remote.".to_vec();
        key.extend_from_slice(&remote_name);
        key.extend_from_slice(b".tagOpt");
        setup::set_config(environment, &repository, &key, b"--no-tags")?;
    }
    setup::reload(&mut repository, environment)?;

    let mut fetch_list = crate::remote::RefList::new(hash);
    for spec in configured_fetch_specs(&repository.config, &remote_name) {
        fetch_list.append(&spec)?;
    }
    if revision.is_none() {
        let mut spec = b"+".to_vec();
        spec.extend_from_slice(&source_ref_prefix);
        spec.push(b'*');
        spec.push(b':');
        spec.extend_from_slice(&branch_top);
        spec.push(b'*');
        fetch_list.append(&spec)?;
    }
    if let Some(rev) = &revision {
        fetch_list.append(rev)?;
    }
    if final_tags || branch.is_some() {
        fetch_list.append(TAG_REFSPEC)?;
    }

    let advertised: Vec<FetchRef> = advertisement
        .refs
        .iter()
        .map(|reference| FetchRef::advertised(reference.name.clone(), reference.oid, reference.symref.clone()))
        .collect();
    let advertised_option = if advertisement.refs.is_empty() { None } else { Some(advertised.clone()) };
    let refs = Refs::open(&repository)?;
    let clone_head_options = refs::CloneHeadOptions {
        wants_head,
        single_branch: branch_single,
        option_branch: branch.clone(),
    };
    let mut mapped_option = refs::wanted_peer_refs(
        environment,
        &repository,
        &refs,
        hash,
        advertised_option.as_deref(),
        &fetch_list,
        &clone_head_options,
        err,
    )?;
    let mut helper_fetched_early = false;
    let mut helper_lockfiles: Vec<Vec<u8>> = Vec::new();
    if helper_transport.is_some() && advertisement.refs.iter().any(|reference| reference.oid.is_null()) {
        if let Some(transport) = helper_transport.as_mut()
            && let Some(mapped_vec) = mapped_option.as_mut()
        {
            let heads = crate::transport::fetch_heads(mapped_vec);
            if !heads.is_empty() {
                let fetch_options = crate::transport::helper::FetchOptions {
                    cloning: true,
                    followtags: branch_single,
                    check_connectivity: true,
                    ..crate::transport::helper::FetchOptions::default()
                };
                helper_lockfiles = transport.helper_fetch_refs(
                    &repository,
                    environment,
                    directory,
                    mapped_vec,
                    &heads,
                    &fetch_options,
                )?;
            }
        }
        helper_fetched_early = true;
    }
    let mapped_empty: Vec<FetchRef> = Vec::new();
    let mapped: &[FetchRef] = mapped_option.as_deref().unwrap_or(&mapped_empty);

    let remote_head = advertised_option
        .as_deref()
        .and_then(|refs| refs.iter().find(|reference| reference.name == b"HEAD"))
        .cloned();
    let remote_head_points_at = refs::guess_remote_head_single(
        environment,
        &repository,
        remote_head.as_ref(),
        mapped,
    )?;

    let mut no_checkout = options.no_checkout;
    let mut unborn_target: Option<Vec<u8>> = None;
    let our_head_points_at: Option<FetchRef> = if let Some(branch_name) = &branch {
        match refs::find_remote_branch(mapped, branch_name) {
            Some(found) => Some(found.clone()),
            None => {
                return Err(Error::fatal(message([
                    &"Remote branch " as _,
                    &branch_name.as_slice() as _,
                    &" not found in upstream " as _,
                    &remote_name as _,
                ])));
            }
        }
    } else if revision.is_some() {
        match mapped.first() {
            Some(found) => Some(found.clone()),
            None => {
                return Err(Error::fatal(message([
                    &"Remote revision " as _,
                    &revision.as_deref().unwrap_or_default() as _,
                    &" not found in upstream " as _,
                    &remote_name as _,
                ])));
            }
        }
    } else if let Some(head) = &remote_head_points_at {
        Some(head.clone())
    } else if remote_head.is_some() {
        None
    } else {
        if mapped_option.is_none() {
            let _ = err.write_all(b"warning: You appear to have cloned an empty repository.\n");
            no_checkout = true;
        }
        let source_unborn = advertisement.unborn_head.as_ref().or(source_unborn.as_ref());
        let (unborn, default_name) = if let Some(target) = source_unborn
            && target.starts_with(b"refs/heads/")
            && crate::refname::check_refname_format(target, crate::refname::RefNameOptions::default())
        {
            let name = target.strip_prefix(b"refs/heads/").unwrap_or_default().to_vec();
            (target.clone(), name)
        } else {
            let name = crate::refname::default_branch(environment, &repository.config)?;
            let mut target = b"refs/heads/".to_vec();
            target.extend_from_slice(&name);
            (target, name)
        };
        unborn_target = Some(unborn);
        refs::find_remote_branch(mapped, &default_name).cloned()
    };

    if revision.is_none() {
        setup::write_refspec_config(
            environment,
            &repository,
            &remote_name,
            mirror,
            bare,
            branch_single,
            branch.as_deref(),
            &source_ref_prefix,
            &branch_top,
            our_head_points_at.as_ref(),
            remote_head_points_at.as_ref(),
        )?;
    }
    if let Some(filter) = &filter {
        setup::partial_clone_register(environment, &mut repository, &remote_name, filter)?;
    }

        Ok(Box::new(Mid {
            early_url,
            source_path,
            is_bundle,
            repository,
            remote_bundles,
            reject_shallow,
            remote_name,
            branch_single,
            branch_top,
            advertised,
            refs,
            mapped_option,
            remote_head,
            remote_head_points_at,
            no_checkout,
            unborn_target,
            our_head_points_at,
            helper_transport,
            helper_fetched_early,
            helper_lockfiles,
        }))
    })()?;

    let (is_local, progress) = (|| -> Result<_> {
        let Early { options, filter, .. } = &*early;
        let Mid { repository, reject_shallow, source_path, is_bundle, .. } = &*mid;
        let is_bundle = *is_bundle;
        let reject_shallow = *reject_shallow;
    let mut is_local = options.local != Some(false) && source_path.is_some() && !is_bundle;
    if is_local {
        if options.depth.is_some() {
            let _ = err.write_all(b"warning: --depth is ignored in local clones; use file:// instead.\n");
        }
        if options.shallow_since.is_some() {
            let _ = err.write_all(b"warning: --shallow-since is ignored in local clones; use file:// instead.\n");
        }
        if !options.shallow_exclude.is_empty() {
            let _ = err.write_all(b"warning: --shallow-exclude is ignored in local clones; use file:// instead.\n");
        }
        if filter.is_some() {
            let _ = err.write_all(b"warning: --filter is ignored in local clones; use file:// instead.\n");
        }
        let source = source_path.as_ref().unwrap();
        if source.join("shallow").exists() {
            if reject_shallow {
                return Err(Error::fatal("source repository is shallow, reject to clone."));
            }
            if options.local == Some(true) {
                let _ = err.write_all(b"warning: source repository is shallow, ignoring --local\n");
            }
            is_local = false;
        }
    }
    if is_local {
        let source = source_path.as_ref().unwrap();
        let source_default = files::is_using_default_object_storage_format(environment, source)?;
        let dest_default = repository.format.object_location.is_none();
        if !source_default || !dest_default {
            if options.local == Some(true) {
                return Err(Error::fatal("cannot perform local clone with non-default object storage format"));
            }
            let _ = err.write_all(b"warning: falling back to non-local clone because of non-default object storage format\n");
            is_local = false;
        }
    }
    if options.local == Some(true) && !is_local {
        let _ = err.write_all(b"warning: --local is ignored\n");
    }

    let alternates = files::collect_alternates(
        environment,
        err,
        &options.references,
        &options.reference_if_able,
        options.shared,
        if is_local { source_path.as_deref() } else { None },
    )?;
    files::write_alternates(&repository, &alternates)?;

        let progress = setup::progress_enabled(environment, options.progress, options.verbosity);
        Ok((is_local, progress))
    })()?;
    let lockfiles = (|| -> Result<Vec<Vec<u8>>> {
        let Early { options, filter, deepen, depth_value, .. } = &*early;
        let Mid { early_url, source_path, is_bundle, repository, remote_bundles, reject_shallow, branch_single, mapped_option, helper_transport, helper_fetched_early, helper_lockfiles, .. } = &mut *mid;
        let deepen = *deepen;
        let depth_value = *depth_value;
        let is_bundle = *is_bundle;
        let reject_shallow = *reject_shallow;
        let branch_single = *branch_single;
        let mut lockfiles = std::mem::take(helper_lockfiles);
    let bundle_directory = repository.work_tree.clone().unwrap_or_else(|| repository.git_dir.clone());
    if let Some(uri) = &options.bundle_uri {
        let bytes = uri.as_bytes();
        let mut has_heuristic = false;
        let status = crate::clone::uri::fetch_bundle_uri(
            environment,
            repository,
            &bundle_directory,
            bytes,
            &mut has_heuristic,
            err,
        )?;
        if status != 0 {
            let _ = err.write_all(b"warning: failed to fetch objects from bundle URI '");
            let _ = err.write_all(bytes);
            let _ = err.write_all(b"'\n");
        } else if has_heuristic {
            let _ = setup::set_config_gently(environment, repository, b"fetch.bundleuri", bytes);
        }
    } else if let Some(mut bundles) = remote_bundles.clone() {
        if !bundles.bundles.is_empty() {
            let status = crate::clone::uri::fetch_bundle_list(
                environment,
                repository,
                &bundle_directory,
                &mut bundles,
                err,
            )?;
            if status != 0 {
                let _ = err.write_all(b"warning: failed to fetch advertised bundles\n");
            }
        }
    }
    if is_local {
        if !options.shared {
            let source = source_path.as_ref().unwrap();
            let source_common = crate::repository::common_dir(environment, source)?;
            let src_objects = source_common.join("objects");
            let dest_objects = files::object_directory(repository);
            let mut no_hardlinks = options.no_hardlinks;
            files::copy_or_link_directory(
                environment,
                source,
                &src_objects,
                &dest_objects,
                &mut no_hardlinks,
                options.local,
                crate::permissions::Sharing::from_config(&repository.config)?,
            )?;
        }
        if options.verbosity >= 0 {
            let _ = err.write_all(b"done.\n");
        }
    } else if helper_transport.is_some() {
        if !*helper_fetched_early
            && let Some(mapped_vec) = mapped_option.as_mut()
        {
            let heads = crate::transport::fetch_heads(mapped_vec);
            if !heads.is_empty() {
                let fetch_options = crate::transport::helper::FetchOptions {
                    cloning: true,
                    followtags: branch_single,
                    check_connectivity: true,
                    ..crate::transport::helper::FetchOptions::default()
                };
                let transport = helper_transport
                    .as_mut()
                    .ok_or_else(|| Error::fatal("BUG: missing remote helper transport"))?;
                lockfiles.extend(transport.helper_fetch_refs(
                    repository,
                    environment,
                    directory,
                    mapped_vec,
                    &heads,
                    &fetch_options,
                )?);
            }
        }
    } else if let Some(mapped_refs) = &mapped_option {
        if !mapped_refs.is_empty() {
            if let Some(path) = source_path.as_ref().filter(|_| is_bundle) {
                let mut sink = |_: &[u8]| -> Result<()> { Ok(()) };
                let status = crate::bundle::fetch_from_bundle(
                    repository,
                    environment,
                    directory,
                    path,
                    progress,
                    &mut sink,
                    err,
                )?;
                if status != 0 {
                    let _ = err.write_all(b"fatal: remote transport reported error\n");
                    return Err(Error::Status(128));
                }
            } else {
                let fetch_url = match source_path.as_ref() {
                    Some(path) => path.as_os_str().as_bytes().to_vec(),
                    None => early_url.clone(),
                };
                let filter_for_fetch = filter.clone().unwrap_or(Filter::None);
                let settings = setup::FetchSettings {
                    upload_pack: &options.upload_pack,
                    family: options.family,
                    verbosity: options.verbosity,
                    progress,
                    include_tag: branch_single,
                    depth: depth_value,
                    deepen_since: options.shallow_since.as_deref(),
                    deepen_not: &options.shallow_exclude,
                    reject_shallow,
                    filter: filter_for_fetch,
                    check_self_contained: !deepen && filter.is_none(),
                };
                lockfiles = setup::fetch_mapped_refs(
                    environment,
                    repository,
                    directory,
                    &fetch_url,
                    mapped_refs,
                    &settings,
                    err,
                )?;
            }
        }
    }

        if let Some(mut transport) = helper_transport.take() {
            let _ = transport.disconnect();
        }
        Ok(lockfiles)
    })()?;


    let mut junk = std::mem::replace(&mut early.junk, files::Junk::new());
    let status = finish_clone_worktree(
        environment,
        directory,
        &early,
        mid,
        &lockfiles,
        is_local,
        progress,
        err,
        &mut junk,
    )?;
    if status != 0 {
        return Ok(status);
    }
    junk.keep();
    Ok(0)
}

fn finish_clone_worktree(
    environment: &Environment,
    directory: &Path,
    early: &Early,
    mut mid: Box<Mid>,
    lockfiles: &[Vec<u8>],
    is_local: bool,
    progress: bool,
    err: &mut dyn Write,
    junk: &mut files::Junk,
) -> Result<u8> {
    update_cloned_refs(environment, directory, early, &mut mid, lockfiles, is_local, progress, err)?;
    junk.keep();
    let status = checkout_initial_worktree(
        environment,
        &mid.repository,
        &early.options,
        mid.no_checkout,
        err,
    )?;
    if status == 0
        && !mid.no_checkout
        && !early.bare
        && !early.options.recurse_submodules.is_empty()
        && let Some(work_tree) = mid.repository.work_tree.clone()
    {
        if !update_cloned_submodules(environment, &mid.repository, &early.options, work_tree, err)? {
            return Ok(1);
        }
    }
    Ok(status)
}

fn update_cloned_refs(
    environment: &Environment,
    directory: &Path,
    early: &Early,
    mid: &mut Mid,
    lockfiles: &[Vec<u8>],
    is_local: bool,
    progress: bool,
    err: &mut dyn Write,
) -> Result<()> {
    let Early { options, reflog_msg, bare, revision, final_tags, .. } = early;
    let bare = *bare;
    let final_tags = *final_tags;
    let mapped_empty: Vec<FetchRef> = Vec::new();
    let mapped: &[FetchRef] = mid.mapped_option.as_deref().unwrap_or(&mapped_empty);
    let odb = Odb::open(&mid.repository, environment, directory, &mid.refs)?;
    odb.look_for_new_packs().map_err(Error::from)?;
    refs::update_remote_refs(
        environment,
        &mid.repository,
        &mid.refs,
        &odb,
        &mid.advertised,
        mapped,
        mid.remote_head_points_at.as_ref(),
        &mid.branch_top,
        reflog_msg,
        !is_local,
        progress,
        mid.branch_single,
        final_tags,
        bare,
    )?;
    refs::update_head(
        environment,
        &mid.repository,
        &mid.refs,
        &odb,
        mid.our_head_points_at.as_ref(),
        mid.remote_head.as_ref(),
        mid.unborn_target.as_deref(),
        reflog_msg,
        revision.is_some(),
        bare,
        &mid.remote_name,
        err,
    )?;
    setup::unlock_pack(lockfiles);

    if options.sparse {
        sparse_checkout_init(&mut mid.repository, environment, &odb)?;
    }
    setup::reload(&mut mid.repository, environment)?;
    drop(odb);
    if options.dissociate {
        dissociate_from_references(&mid.repository, environment, err)?;
    }
    Ok(())
}

fn checkout_initial_worktree(
    environment: &Environment,
    repository: &Repository,
    options: &Options,
    no_checkout: bool,
    err: &mut dyn Write,
) -> Result<u8> {
    let checkout_options = checkout::CheckoutOptions {
        verbosity: options.verbosity,
        no_checkout,
        recurse_submodules: &[],
    };
    checkout::checkout(environment, repository, err, &checkout_options)
}

fn update_cloned_submodules(
    environment: &Environment,
    repository: &Repository,
    options: &Options,
    work_tree: PathBuf,
    err: &mut dyn Write,
) -> Result<bool> {
    let update_refs = Refs::open(repository)?;
    let update_odb = Odb::open(repository, environment, &work_tree, &update_refs)?;
    let index_path = crate::index::Index::path(repository, environment, &work_tree);
    let index = crate::index::Index::read_with_sparsity(
        repository,
        environment,
        &update_odb,
        &index_path,
        crate::index::FullIndex::NotRequired,
    )?;
    let state = crate::submodule::RepoState {
        repository,
        environment,
        refs: &update_refs,
        odb: &update_odb,
        index: &index,
        work_tree,
        prefix: Vec::new(),
        super_prefix: None,
    };
    let filter_submodules = options
        .also_filter_submodules
        .or(setup::read_clone_config(&repository.config)?.filter_submodules)
        .unwrap_or(false);
    let update_options = crate::submodule::UpdateOptions {
        require_init: true,
        init: true,
        recursive: true,
        depth: if options.shallow_submodules { 1 } else { 0 },
        max_jobs: options.max_jobs,
        progress: options.progress.unwrap_or(false),
        quiet: options.verbosity < 0,
        remote: options.remote_submodules,
        nofetch: options.remote_submodules,
        filter: if filter_submodules { options.filter.clone() } else { None },
        single_branch: match options.single_branch {
            Some(true) => 1,
            Some(false) => 0,
            None => -1,
        },
        ref_storage_format: options.ref_storage_format.as_ref().map(|value| value.as_bytes().to_vec()),
        object_storage_format: options
            .object_storage_format
            .as_deref()
            .and_then(|value| crate::repository::object_storage_format_name(value.as_bytes()))
            .map(<[u8]>::to_vec),
        ..crate::submodule::UpdateOptions::default()
    };
    let mut update_out = Vec::new();
    let mut update_err = Vec::new();
    let outcome = crate::submodule::module_update(&state, &update_options, &mut update_out, &mut update_err);
    let _ = update_odb.notices().write_to(&mut *err);
    let _ = err.write_all(&update_err);
    Ok(outcome? == 0)
}

/// Upstream `dissociate_from_references`: move the objects a clone borrows into its own
/// packs and remove the alternates file.
fn dissociate_from_references(
    repository: &Repository,
    environment: &Environment,
    err: &mut dyn Write,
) -> Result<()> {
    let alternates = files::object_directory(repository).join("info/alternates");
    if std::fs::symlink_metadata(&alternates).is_err() {
        return Ok(());
    }
    let options = crate::repack::Options {
        all: true,
        delete_redundant: true,
        ..crate::repack::Options::default()
    };
    let work_tree = repository
        .work_tree
        .as_deref()
        .unwrap_or(&repository.git_dir);
    let mut discard = |_bytes: &[u8]| -> Result<()> { Ok(()) };
    let status = crate::repack::run(repository, environment, work_tree, &options, &mut discard, err)?;
    if status != 0 {
        return Err(Error::fatal("cannot repack to clean up"));
    }
    match std::fs::remove_file(&alternates) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(Error::fatal(format!("cannot unlink temporary alternates file: {error}"))),
    }
}
