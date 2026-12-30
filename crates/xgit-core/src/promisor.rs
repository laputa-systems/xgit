//! Promisor remotes: the remotes that supply a partial clone's missing objects, and fetching
//! them on demand. Ported from upstream `promisor-remote.c` and `packfile.c`.

mod backfill;
mod capability;

pub use backfill::{BackfillOptions, backfill};
pub use capability::{mark_promisor_remotes_as_accepted, promisor_remote_construct_filter, promisor_remote_info, promisor_remote_reply};

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::{self, IsTerminal as _, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::config::{self, Config};
use crate::environment::Environment;
use crate::fetch_pack::{self, Filter, Sought};
use crate::object::ObjectKind;
use crate::odb::{Odb, ReadError, Tag};
use crate::oid::Oid;
use crate::repository::Repository;
use crate::trace2::{self, RepositoryId};
use crate::{Error, Result};

/// How deep lazy fetches may nest before a promisor remote that needs itself is suspected.
/// Upstream `MAX_LAZY_FETCH_DEPTH`.
pub const MAX_LAZY_FETCH_DEPTH: u64 = 5;

/// `GIT_INTERNAL_LAZY_FETCH_DEPTH`: how many lazy fetches led to this process.
pub const LAZY_FETCH_DEPTH: &str = "GIT_INTERNAL_LAZY_FETCH_DEPTH";

/// `GIT_NO_LAZY_FETCH`: no object is fetched on demand while it is set.
pub const NO_LAZY_FETCH: &str = "GIT_NO_LAZY_FETCH";

/// One remote that promised to supply missing objects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Remote {
    pub name: Vec<u8>,
    /// `remote.<name>.partialCloneFilter`, when configured.
    pub partial_clone_filter: Option<Vec<u8>>,
    /// The filter this session learned from the server advertisement, if any.
    pub advertised_filter: Option<Vec<u8>>,
    /// Whether this promisor remote was accepted from a server advertisement.
    pub accepted: bool,
}

type AcceptedMap = HashMap<Vec<u8>, (bool, Option<Vec<u8>>)>;

fn accepted_state() -> &'static Mutex<HashMap<PathBuf, AcceptedMap>> {
    static STATE: OnceLock<Mutex<HashMap<PathBuf, AcceptedMap>>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn state_key(repository: &Repository) -> PathBuf {
    crate::config::real_path(&repository.common_dir).unwrap_or_else(|_| repository.common_dir.clone())
}

pub(super) fn mark_accepted(
    repository: &Repository,
    name: &[u8],
    advertised_filter: Option<Vec<u8>>,
) {
    let Ok(mut state) = accepted_state().lock() else { return };
    state
        .entry(state_key(repository))
        .or_default()
        .insert(name.to_vec(), (true, advertised_filter));
}

pub(super) fn accepted_entries(repository: &Repository) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
    let Ok(state) = accepted_state().lock() else { return Vec::new() };
    state
        .get(&state_key(repository))
        .map(|entries| {
            entries
                .iter()
                .filter(|(_, (accepted, _))| *accepted)
                .map(|(name, (_, filter))| (name.clone(), filter.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// Whether the client accepted at least one promisor remote in this repository's session.
pub fn has_accepted_remote(repository: &Repository) -> bool {
    !accepted_entries(repository).is_empty()
}

/// The promisor remotes, in the order lazy fetching asks them: the remotes configured with
/// `remote.<name>.promisor` or `remote.<name>.partialCloneFilter`, in configuration order,
/// then `extensions.partialClone` last. Upstream `promisor_remote_init`.
pub fn remotes(repository: &Repository) -> Result<Vec<Remote>> {
    let mut list = remotes_from(&repository.config, repository.format.partial_clone.as_deref())?;
    let accepted = accepted_entries(repository);
    for remote in list.iter_mut() {
        if let Some((_, filter)) = accepted.iter().find(|(name, _)| name == &remote.name) {
            remote.accepted = true;
            remote.advertised_filter = filter.clone();
        }
    }
    Ok(list)
}

pub(super) fn remotes_from(
    config: &Config,
    partial_clone: Option<&[u8]>,
) -> Result<Vec<Remote>> {
    let mut list: Vec<Remote> = Vec::new();
    for entry in config.entries() {
        let Some((Some(name), subkey)) = config::split_key(&entry.key, "remote") else { continue };
        if subkey == b"promisor" {
            if !entry.flag()? || list.iter().any(|remote| remote.name.as_slice() == name) {
                continue;
            }
            let _ = new_remote(&mut list, name);
        } else if subkey == b"partialclonefilter" {
            let remote = match list.iter().position(|remote| remote.name.as_slice() == name) {
                Some(at) => Some(&mut list[at]),
                None => new_remote(&mut list, name),
            };
            if let Some(remote) = remote {
                remote.partial_clone_filter = Some(entry.value.clone().unwrap_or_default());
            }
        }
    }
    if let Some(name) = partial_clone {
        match list.iter().position(|remote| remote.name.as_slice() == name) {
            Some(at) => {
                let moved = list.remove(at);
                list.push(moved);
            }
            None => {
                let _ = new_remote(&mut list, name);
            }
        }
    }
    Ok(list)
}

/// Adds a promisor remote unless its name is one upstream refuses. Upstream `promisor_remote_new`.
fn new_remote<'a>(list: &'a mut Vec<Remote>, name: &[u8]) -> Option<&'a mut Remote> {
    if name.first() == Some(&b'/') {
        warn(format!("promisor remote name cannot begin with '/': {}", String::from_utf8_lossy(name)));
        return None;
    }
    list.push(Remote {
        name: name.to_vec(),
        partial_clone_filter: None,
        advertised_filter: None,
        accepted: false,
    });
    list.last_mut()
}

/// Whether any remote promised to supply missing objects. Upstream `repo_has_promisor_remote`.
pub fn has_remote(repository: &Repository) -> Result<bool> {
    Ok(!remotes(repository)?.is_empty())
}

/// The sparse-checkout patterns a path walk restricts itself to.
pub struct SparsePatterns(crate::sparse::PatternList);

impl SparsePatterns {
    pub fn new(patterns: crate::sparse::PatternList) -> Self {
        Self(patterns)
    }

    /// Whether the walk leaves out a path of this kind. Cone mode prunes both trees and
    /// blobs outside the cone; the other mode keeps every tree and matches blobs only.
    /// Upstream `path_matches_pattern_list` as `path-walk.c` uses it.
    pub fn excluded(&self, path: &[u8], is_tree: bool) -> bool {
        let matched = self.0.path_in_sparse_checkout(path);
        if self.0.use_cone_patterns() {
            !matched
        } else {
            !is_tree && !matched
        }
    }
}

/// The objects the promisor remotes promised: every object held by a promisor pack, and
/// what the commits, trees and tags there name. Upstream `is_promisor_object`.
pub fn promisor_objects(odb: &Odb) -> Result<HashSet<Oid>> {
    let mut set = HashSet::new();
    for oid in odb.promisor_pack_objects().map_err(Error::from)? {
        set.insert(oid);
        let data = match odb.read(&oid) {
            Ok(Some(object)) => object,
            Ok(None) | Err(ReadError::Corrupt(_)) => continue,
            Err(ReadError::Failed(error)) => return Err(error),
        };
        match data.kind {
            ObjectKind::Tree => {
                for entry in crate::tree::entries(&data.data, odb.hash()).flatten() {
                    set.insert(entry.oid);
                }
            }
            ObjectKind::Commit => {
                if let Ok(headers) = crate::commit_object::Headers::parse(&oid, &data.data) {
                    set.insert(headers.tree);
                    set.extend(headers.parents);
                }
            }
            ObjectKind::Tag => {
                if let Ok(Some(tag)) = Tag::parse(&oid, &data.data) {
                    set.insert(tag.target);
                }
            }
            ObjectKind::Blob => {}
        }
    }
    Ok(set)
}

/// Whether a promisor remote promised `oid`, so that it may be absent on purpose.
pub fn is_promisor_object(odb: &Odb, oid: &Oid) -> Result<bool> {
    Ok(promisor_objects(odb)?.contains(oid))
}

/// What a lazy fetch needs: the repository as it was opened, the environment of the fetch
/// and how many lazy fetches led to it.
pub struct Promisor {
    environment: Environment,
    directory: PathBuf,
    repository: Repository,
    depth: u64,
}

impl Promisor {
    /// Captures the repository and environment for the lazy fetches of one object database.
    pub fn new(repository: &Repository, environment: &Environment, directory: &Path) -> Self {
        Self {
            environment: environment.clone(),
            directory: directory.to_owned(),
            repository: snapshot(repository),
            depth: depth_of(environment),
        }
    }
}

/// A copy of the parts of a repository that no call changes.
fn snapshot(repository: &Repository) -> Repository {
    Repository {
        git_dir: repository.git_dir.clone(),
        common_dir: repository.common_dir.clone(),
        work_tree: repository.work_tree.clone(),
        worktree_config_is_bogus: repository.worktree_config_is_bogus,
        format: repository.format.clone(),
        config: repository.config.clone(),
        setup: repository.setup.clone(),
    }
}

fn depth_of(environment: &Environment) -> u64 {
    environment
        .get(LAZY_FETCH_DEPTH)
        .and_then(|value| value.to_str())
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0)
}

/// How many times each lazy-fetch warning was shown, so each prints once per process.
static SHOWN_WARNINGS: [AtomicBool; 2] = [AtomicBool::new(false), AtomicBool::new(false)];

fn warn_once(index: usize, text: impl AsRef<[u8]>) {
    if !SHOWN_WARNINGS[index].swap(true, Ordering::Relaxed) {
        warn(text);
    }
}

fn warn(text: impl AsRef<[u8]>) {
    let Some(mut err) = crate::system::stderr_file() else { return };
    let _ = err.write_all(b"warning: ");
    let _ = err.write_all(text.as_ref());
    let _ = err.write_all(b"\n");
}

/// Fetches every object of `oids` from the promisor remotes, asking each remote in turn until
/// all are present, and fails for promised objects that no remote would give. Upstream
/// `promisor_remote_get_direct`. Callers leave out objects they already have.
pub fn fetch_direct(promisor: &Promisor, odb: &Odb, oids: &[Oid]) -> Result<()> {
    if oids.is_empty() {
        return Ok(());
    }
    let mut remaining: Vec<Oid> = oids.to_vec();
    if !lazy_fetch_objects(promisor, odb, &mut remaining)? {
        let promised = promisor_objects(odb)?;
        for oid in &remaining {
            if promised.contains(oid) {
                return Err(Error::fatal(format!("could not fetch {oid} from promisor remote").into_bytes()));
            }
        }
    }
    Ok(())
}

/// Upstream `lazy_fetch_objects`. Returns whether every object was fetched.
fn lazy_fetch_objects(promisor: &Promisor, odb: &Odb, remaining: &mut Vec<Oid>) -> Result<bool> {
    if promisor.environment.flag(NO_LAZY_FETCH, false)? {
        warn_once(0, "lazy fetching disabled; some objects may not be available");
        return Ok(false);
    }
    if promisor.depth >= MAX_LAZY_FETCH_DEPTH {
        let text = format!(
            "too many nested lazy fetches ({}); is a promisor remote pointing at the repository itself?",
            promisor.depth
        );
        warn_once(1, text);
        return Ok(false);
    }
    try_remotes(promisor, odb, remaining)
}

/// Offers the remaining objects to each promisor remote, each accepted remote before the
/// rest. A remote that fails leaves the objects it did deliver; the next remote is asked
/// only for the rest.
fn try_remotes(promisor: &Promisor, odb: &Odb, remaining: &mut Vec<Oid>) -> Result<bool> {
    let remotes = remotes(&promisor.repository)?;
    for accepted_only in [true, false] {
        for remote in remotes.iter().filter(|remote| remote.accepted == accepted_only) {
            if fetch_remote(promisor, odb, &remote.name, remaining)? {
                return Ok(true);
            }
            if remaining.len() == 1 {
                continue;
            }
            let mut kept = Vec::with_capacity(remaining.len());
            for oid in remaining.iter() {
                if !odb.exists(oid).map_err(Error::from)? {
                    kept.push(*oid);
                }
            }
            *remaining = kept;
            if remaining.is_empty() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// A relative local URL in a lazy fetch resolves from the directory its `git fetch`
/// subprocess would run in: `promisor.directory`, which is the git directory for an
/// in-process upload-pack and the caller's directory otherwise.
fn resolve_local_url(url: &[u8], directory: &Path) -> Vec<u8> {
    if crate::url::is_url(url) || !crate::url::url_is_local_not_ssh(url) {
        return url.to_vec();
    }
    let path = Path::new(OsStr::from_bytes(url));
    if path.is_absolute() || url.first() == Some(&b'~') {
        return url.to_vec();
    }
    directory.join(path).as_os_str().as_bytes().to_vec()
}

/// Fetches `oids` from one promisor remote the way upstream's lazy `git fetch` does: the
/// remote is resolved from configuration, the objects are wanted by id, the pack is
/// filtered to leave out blobs, and nothing is negotiated. Returns whether the fetch
/// succeeded.
fn fetch_remote(
    promisor: &Promisor,
    odb: &Odb,
    remote_name: &[u8],
    oids: &[Oid],
) -> Result<bool> {
    let quiet = promisor.repository.config.flag("promisor.quiet")?.unwrap_or(false);
    let environment = fetch_environment(promisor)?;
    let repository = fresh_repository(&promisor.repository, &environment)?;
    let mut err = match crate::system::stderr_file() {
        Some(file) => file,
        None => return Ok(false),
    };
    let mut state = crate::remote::State::load(&environment, &repository, &mut err)?;
    let Some(remote) = state.remote_get(
        &environment,
        &repository,
        repository.format.hash,
        Some(remote_name),
        &mut err,
    )? else {
        return Ok(false);
    };
    let Some(url) = remote.url.first() else { return Ok(false) };
    let url = resolve_local_url(url, &promisor.directory);
    let uploadpack = remote.uploadpack.clone().unwrap_or_else(|| b"git-upload-pack".to_vec());
    crate::fetch::register_lazy_promisor(&environment, &repository, remote_name)?;
    let mut sought: Vec<Sought> = Vec::with_capacity(oids.len());
    for oid in oids {
        fetch_pack::add_sought_entry(&mut sought, odb.hash(), oid.to_string().as_bytes());
    }
    let progress = !quiet && io::stderr().is_terminal();
    let args = fetch_pack::Args {
        uploadpack,
        quiet,
        use_thin_pack: true,
        from_promisor: true,
        filter: Filter::BlobNone,
        ref_prefixes: Some(Vec::new()),
        no_progress: !progress,
        promisor_remote_name: Some(remote_name.to_vec()),
        ..fetch_pack::Args::default()
    };
    let repo_id = RepositoryId::of(&repository);
    trace2::data_integer("promisor", Some(repo_id), "fetch_count", oids.len() as i64);
    crate::trace::packet_trace_identity("fetch");
    let mut out = |_bytes: &[u8]| -> Result<()> { Ok(()) };
    match fetch_pack::run(&args, &environment, &repository, &promisor.directory, &url, sought, &mut out, &mut err) {
        Ok(0) => Ok(true),
        Ok(_) => Ok(false),
        Err(error) => {
            report_error(&mut err, &error);
            Ok(false)
        }
    }
}

/// The environment of the fetch subprocess upstream spawns: `-c fetch.negotiationAlgorithm=noop`
/// and one more level of lazy-fetch depth.
fn fetch_environment(promisor: &Promisor) -> Result<Environment> {
    let mut environment = promisor.environment.clone();
    environment.push_config(b"fetch.negotiationAlgorithm", Some(b"noop"));
    environment.set(LAZY_FETCH_DEPTH, (promisor.depth + 1).to_string());
    Ok(environment)
}

fn fresh_repository(repository: &Repository, environment: &Environment) -> Result<Repository> {
    let mut fresh = snapshot(repository);
    fresh.config = Config::load(environment, Some((&fresh).into()))?;
    Ok(fresh)
}

fn report_error(err: &mut dyn Write, error: &Error) {
    match error {
        Error::Fatal(text) => {
            let _ = err.write_all(b"fatal: ");
            let _ = err.write_all(text);
            let _ = err.write_all(b"\n");
        }
        Error::Failed { message, .. } => {
            let _ = err.write_all(b"error: ");
            let _ = err.write_all(message);
            let _ = err.write_all(b"\n");
        }
        Error::Unsupported(what) => {
            let _ = err.write_all(b"xgit: unsupported: ");
            let _ = err.write_all(what);
            let _ = err.write_all(b"\n");
        }
        Error::Usage { text, .. } => {
            let _ = err.write_all(text);
        }
        Error::Status(_) | Error::ClosedOutput => {}
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, Scope};
    use crate::odb::tests::Fixture;
    use crate::oid::HashKind;

    fn configure(fixture: &mut Fixture, text: &str) {
        let path = fixture.repository.common_dir.join("config");
        std::fs::write(&path, text).unwrap();
        fixture.repository.config = Config::from_file(&fixture.environment, &path, Scope::Local).unwrap();
    }

    #[test]
    fn the_partial_clone_extension_remote_is_asked_last() {
        let mut fixture = Fixture::new("promisor-order", HashKind::Sha1);
        configure(
            &mut fixture,
            "[remote \"origin\"]\n\tpromisor = true\n[remote \"large\"]\n\tpromisor = true\n",
        );
        fixture.repository.format.partial_clone = Some(b"origin".to_vec());
        let remotes = remotes(&fixture.repository).unwrap();
        let names: Vec<&[u8]> = remotes.iter().map(|remote| remote.name.as_slice()).collect();
        assert_eq!(names, [b"large".as_slice(), b"origin".as_slice()]);
    }

    #[test]
    fn a_filter_without_a_promisor_flag_still_names_a_remote() {
        let mut fixture = Fixture::new("promisor-filter", HashKind::Sha1);
        configure(&mut fixture, "[remote \"origin\"]\n\tpartialCloneFilter = blob:none\n");
        let remotes = remotes(&fixture.repository).unwrap();
        assert_eq!(remotes.len(), 1);
        assert_eq!(remotes[0].partial_clone_filter.as_deref(), Some(b"blob:none".as_slice()));
        assert!(has_remote(&fixture.repository).unwrap());
    }

    #[test]
    fn a_remote_named_like_a_path_is_refused() {
        let mut fixture = Fixture::new("promisor-slash", HashKind::Sha1);
        configure(&mut fixture, "[remote \"/absolute\"]\n\tpromisor = true\n");
        assert!(remotes(&fixture.repository).unwrap().is_empty());
        assert!(!has_remote(&fixture.repository).unwrap());
    }

    #[test]
    fn only_objects_of_promisor_packs_are_promised() {
        let fixture = Fixture::new("promisor-objects", HashKind::Sha1);
        let blob = fixture.put(crate::object::ObjectKind::Blob, b"present");
        let odb = fixture.odb();
        let promised = promisor_objects(&odb).unwrap();
        assert!(!promised.contains(&blob));
        assert!(!is_promisor_object(&odb, &blob).unwrap());
    }
}
