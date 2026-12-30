//! Commit-graph files: reading, verifying and writing.
//!
//! Ported from upstream Git `commit-graph.c` and `chunk-format.c`.

mod file;
mod verify;
mod write;

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::oid::{HashKind, Oid};

pub use file::{
    Compatibility, CommitGraph, CommitGraphInfo, FillFailure, GraphCommit, ReaderSettings,
    get_changed_paths_version, load_chain, load_one, open_for_verify, read_chain_from_dir,
    read_graph_one, read_table_of_contents,
};
pub use verify::{VerifyFlags, verify};
pub use write::{SplitFlags, WriteOptions, write};

pub const GRAPH_SIGNATURE: u32 = 0x4347_5048;
pub const GRAPH_VERSION: u8 = 1;
pub const GRAPH_HEADER_SIZE: usize = 8;
pub const GRAPH_FANOUT_SIZE: usize = 4 * 256;
pub const CHUNK_TOC_ENTRY_SIZE: usize = 4 + 8;

pub const CHUNK_OID_FANOUT: u32 = 0x4f49_4446;
pub const CHUNK_OID_LOOKUP: u32 = 0x4f49_444c;
pub const CHUNK_COMMIT_DATA: u32 = 0x4344_4154;
pub const CHUNK_GENERATION_DATA: u32 = 0x4744_4132;
pub const CHUNK_GENERATION_DATA_OVERFLOW: u32 = 0x4744_4f32;
pub const CHUNK_EXTRA_EDGES: u32 = 0x4544_4745;
pub const CHUNK_BLOOM_INDEXES: u32 = 0x4249_4458;
pub const CHUNK_BLOOM_DATA: u32 = 0x4244_4154;
pub const CHUNK_BASE: u32 = 0x4241_5345;

pub const GRAPH_PARENT_NONE: u32 = 0x7000_0000;
pub const GRAPH_EXTRA_EDGES_NEEDED: u32 = 0x8000_0000;
pub const GRAPH_EDGE_LAST_MASK: u32 = 0x7fff_ffff;
pub const GRAPH_LAST_EDGE: u32 = 0x8000_0000;
pub const GRAPH_EDGE_LAST_MASK_U64: u32 = 0x7fff_ffff;

pub const COMMIT_NOT_FROM_GRAPH: u32 = 0xffff_ffff;
pub const GENERATION_NUMBER_INFINITY: u64 = (1_u64 << 63) - 1;
pub const GENERATION_NUMBER_ZERO: u64 = 0;
pub const GENERATION_NUMBER_V1_MAX: u64 = 0x3fff_ffff;
pub const GENERATION_NUMBER_V2_OFFSET_MAX: u64 = (1_u64 << 31) - 1;
pub const CORRECTED_COMMIT_DATE_OFFSET_OVERFLOW: u64 = 1_u64 << 31;

pub const GIT_TEST_COMMIT_GRAPH: &str = "GIT_TEST_COMMIT_GRAPH";
pub const GIT_TEST_COMMIT_GRAPH_DIE_ON_PARSE: &str = "GIT_TEST_COMMIT_GRAPH_DIE_ON_PARSE";
pub const GIT_TEST_COMMIT_GRAPH_CHANGED_PATHS: &str = "GIT_TEST_COMMIT_GRAPH_CHANGED_PATHS";
pub const GIT_COMMIT_GRAPH_PARANOIA: &str = "GIT_COMMIT_GRAPH_PARANOIA";

pub fn commit_graph_filename(dir: &Path) -> PathBuf {
    dir.join("info").join("commit-graph")
}

pub fn commit_graph_chain_filename(dir: &Path) -> PathBuf {
    dir.join("info").join("commit-graphs").join("commit-graph-chain")
}

pub fn split_graph_dir(dir: &Path) -> PathBuf {
    dir.join("info").join("commit-graphs")
}

pub fn split_graph_filename(dir: &Path, hex: &[u8]) -> PathBuf {
    let mut name = b"graph-".to_vec();
    name.extend_from_slice(hex);
    name.extend_from_slice(b".graph");
    dir.join("info").join("commit-graphs").join(OsStr::from_bytes(&name))
}

pub fn oid_version(hash: HashKind) -> u8 {
    match hash {
        HashKind::Sha1 => 1,
        HashKind::Sha256 => 2,
    }
}

pub fn graph_min_size(hash: HashKind) -> usize {
    GRAPH_HEADER_SIZE + 4 * CHUNK_TOC_ENTRY_SIZE + GRAPH_FANOUT_SIZE + hash.raw_len()
}

pub fn graph_data_width(hash: HashKind) -> usize {
    hash.raw_len() + 16
}

pub fn hash_bytes(hash: HashKind, data: &[u8]) -> Option<Oid> {
    let mut hasher = hash.hasher();
    hasher.update(data);
    hasher.finish().ok()
}

pub fn find_object_dir(object_dirs: &[PathBuf], given: Option<&Path>, cwd: &Path) -> Option<PathBuf> {
    let Some(given) = given else { return object_dirs.first().cloned() };
    let joined = if given.is_absolute() { given.to_owned() } else { cwd.join(given) };
    let given = fs::canonicalize(&joined).ok()?;
    object_dirs.iter().find(|dir| fs::canonicalize(dir).ok().as_ref() == Some(&given)).cloned()
}

pub fn replace_refs_present(
    environment: &crate::environment::Environment,
    refs: &crate::refs::Refs,
    config: &crate::config::Config,
) -> bool {
    if !config.flag("core.usereplacerefs").ok().flatten().unwrap_or(true) {
        return false;
    }
    if environment.get("GIT_NO_REPLACE_OBJECTS").is_some() {
        return false;
    }
    let base = environment
        .get("GIT_REPLACE_REF_BASE")
        .map_or(&b"refs/replace/"[..], |base| base.as_encoded_bytes());
    refs.list(base).is_ok_and(|refs| !refs.is_empty())
}

/// Upstream `prepare_commit_graph`, for a walker or name resolver that wants the graph.
pub fn prepare_commit_graph(
    repository: &crate::repository::Repository,
    environment: &crate::environment::Environment,
    refs: &crate::refs::Refs,
    notices: &crate::odb::Notices,
    object_dirs: &[PathBuf],
) -> crate::Result<Option<CommitGraph>> {
    let core_enabled = repository.config.flag("core.commitgraph")?.unwrap_or(true);
    let test_enabled = environment.flag(GIT_TEST_COMMIT_GRAPH, false)?;
    if !test_enabled && !core_enabled {
        return Ok(None);
    }
    if file::compatibility(repository, environment, true, Some(refs)) != Compatibility::Compatible {
        return Ok(None);
    }
    let settings = ReaderSettings::from_config(&repository.config)?;
    let hash = repository.format.hash;
    for dir in object_dirs {
        if let Some(graph) = read_graph_one(dir, object_dirs, hash, &settings, notices) {
            return Ok(Some(graph));
        }
    }
    Ok(None)
}

/// The configured commitGraph.generationVersion, defaulting to 2. Upstream
/// `get_configured_generation_version`.
pub(crate) fn configured_generation_version(config: &crate::config::Config) -> i64 {
    config.integer("commitgraph.generationversion").ok().flatten().unwrap_or(2)
}

/// The generation a commit gets from its parents' maximum, for version 1 topological levels or
/// version 2 corrected commit dates. Upstream `compute_generation_from_max`.
pub(crate) fn compute_generation_from_max(date: i64, max_gen: u64, version: i64) -> u64 {
    match version {
        1 => {
            let capped = if max_gen > GENERATION_NUMBER_V1_MAX - 1 {
                GENERATION_NUMBER_V1_MAX - 1
            } else {
                max_gen
            };
            capped + 1
        }
        _ => {
            let mut maximum = max_gen;
            if date != 0 && date as u64 > maximum {
                maximum = date as u64 - 1;
            }
            maximum + 1
        }
    }
}

/// The commit data a walk provides while missing generation numbers are filled in.
pub(crate) trait GenerationSource {
    /// The stored generation, with 0 meaning it has not been computed yet.
    fn raw_generation(&mut self, oid: Oid) -> crate::Result<u64>;
    fn set_generation(&mut self, oid: Oid, generation: u64) -> crate::Result<()>;
    fn generation_date(&mut self, oid: Oid) -> crate::Result<i64>;
    fn generation_parents(&mut self, oid: Oid) -> crate::Result<Vec<Oid>>;
}

/// Fills in generation numbers for every ancestor of `seeds` that has none, as version 1
/// topological levels or version 2 corrected commit dates. Upstream `ensure_generations_valid`.
pub(crate) fn ensure_generations_valid(
    source: &mut dyn GenerationSource,
    seeds: &[Oid],
    version: i64,
) -> crate::Result<()> {
    let mut stack: Vec<Oid> = Vec::new();
    for &seed in seeds {
        let raw = source.raw_generation(seed)?;
        if raw != GENERATION_NUMBER_ZERO && raw != GENERATION_NUMBER_INFINITY {
            continue;
        }
        stack.push(seed);
        while let Some(&current) = stack.last() {
            let parents = source.generation_parents(current)?;
            let mut all_parents_computed = true;
            let mut max_gen = 0u64;
            for parent in parents {
                let generation = source.raw_generation(parent)?;
                if generation == GENERATION_NUMBER_ZERO {
                    all_parents_computed = false;
                    stack.push(parent);
                    break;
                }
                if generation > max_gen {
                    max_gen = generation;
                }
            }
            if all_parents_computed {
                stack.pop();
                let date = source.generation_date(current)?;
                let generation = compute_generation_from_max(date, max_gen, version);
                source.set_generation(current, generation)?;
            }
        }
    }
    Ok(())
}

/// Upstream `parse_commit_in_graph` and the paranoia check of `repo_parse_commit_internal`.
/// `None` means the commit is not in the graph, the graph chunk that holds it is unreadable,
/// or paranoia found its object missing; in the last case the notice is recorded.
pub fn parse_commit_in_graph(
    graph: &CommitGraph,
    odb: &crate::odb::Odb,
    oid: &Oid,
    environment: &crate::environment::Environment,
    notices: &crate::odb::Notices,
) -> crate::Result<Option<GraphCommit>> {
    if environment.flag(GIT_TEST_COMMIT_GRAPH_DIE_ON_PARSE, false)? {
        return Err(crate::Error::fatal(format!(
            "dying as requested by the '{GIT_TEST_COMMIT_GRAPH_DIE_ON_PARSE}' variable on commit-graph parse!"
        )));
    }
    let Some(pos) = graph.find_position(oid) else { return Ok(None) };
    let commit = match graph.fill_commit(*oid, pos) {
        Ok(commit) => commit,
        Err(file::FillFailure::ExtraEdgesOutOfBounds) => {
            notices.error("commit-graph extra-edges pointer out of bounds");
            return Ok(None);
        }
        Err(failure) => return Err(failure.into_error()),
    };
    if environment.flag(GIT_COMMIT_GRAPH_PARANOIA, false)? {
        let exists = odb.exists(oid).map_err(|error| match error {
            crate::odb::ReadError::Corrupt(text) => crate::Error::Fatal(text),
            crate::odb::ReadError::Failed(error) => error,
        })?;
        if !exists {
            notices.error(format!("commit {oid} exists in commit-graph but not in the object database"));
            return Ok(None);
        }
    }
    Ok(Some(commit))
}
