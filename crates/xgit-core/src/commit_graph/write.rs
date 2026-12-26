use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::bloom::{self, BloomFilter, BloomFilterSettings, Computed};
use crate::commit_object::Headers;
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::durability::{Component, Durability};
use crate::interrupt;
use crate::lockfile::{Lock, LockOptions};
use crate::number::{Radix, strtoul};
use crate::object::ObjectKind;
use crate::odb::{Notices, Odb, Order, ReadError};
use crate::oid::Oid;
use crate::pack::Pack;
use crate::packidx::PackIndex;
use crate::permissions::Sharing;
use crate::progress::Progress;
use crate::refs::Refs;
use crate::repo;
use crate::repository::Repository;
use crate::tempfile::random_suffix;
use crate::trace2::{self, RepositoryId};
use crate::{Error, Result};

use super::file::{
    CommitGraph, Compatibility, GraphCommit, ReaderSettings, compatibility, parse_commit_headers_strict,
    read_graph_one,
};
use super::{
    CHUNK_BASE, CHUNK_BLOOM_DATA, CHUNK_BLOOM_INDEXES, CHUNK_COMMIT_DATA, CHUNK_EXTRA_EDGES,
    CHUNK_GENERATION_DATA, CHUNK_GENERATION_DATA_OVERFLOW, CHUNK_OID_FANOUT, CHUNK_OID_LOOKUP,
    CORRECTED_COMMIT_DATE_OFFSET_OVERFLOW, GENERATION_NUMBER_INFINITY, GENERATION_NUMBER_V1_MAX,
    GENERATION_NUMBER_V2_OFFSET_MAX, GRAPH_EDGE_LAST_MASK, GRAPH_EXTRA_EDGES_NEEDED,
    GRAPH_HEADER_SIZE, GRAPH_LAST_EDGE, GRAPH_PARENT_NONE, GRAPH_SIGNATURE, GRAPH_VERSION,
    GIT_TEST_COMMIT_GRAPH_CHANGED_PATHS, commit_graph_chain_filename, commit_graph_filename,
    graph_data_width, oid_version, split_graph_dir, split_graph_filename,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SplitFlags {
    #[default]
    Unspecified,
    MergeProhibited,
    Replace,
}

#[derive(Clone, Debug)]
pub struct WriteOptions {
    pub append: bool,
    pub reachable: bool,
    pub stdin_packs: bool,
    pub stdin_commits: bool,
    pub enable_changed_paths: i8,
    pub split: bool,
    pub split_flags: SplitFlags,
    pub max_commits: i32,
    pub size_multiple: i32,
    pub expire_time: u64,
    pub max_new_filters: i32,
    pub progress: bool,
}

impl Default for WriteOptions {
    fn default() -> Self {
        Self {
            append: false,
            reachable: false,
            stdin_packs: false,
            stdin_commits: false,
            enable_changed_paths: -1,
            split: false,
            split_flags: SplitFlags::Unspecified,
            max_commits: 0,
            size_multiple: 0,
            expire_time: 0,
            max_new_filters: -1,
            progress: false,
        }
    }
}

#[derive(Clone, Debug)]
struct Node {
    oid: Oid,
    tree: Oid,
    parents: Vec<Oid>,
    date: i64,
    topo_level: u32,
    generation: u64,
    commit_pos: Option<usize>,
    unparseable: bool,
}

struct Ctx<'a> {
    repository: &'a Repository,
    environment: &'a Environment,
    refs: &'a Refs,
    odb: &'a Odb,
    notices: &'a Notices,
    dir: PathBuf,
    options: &'a WriteOptions,
    stderr: &'a mut dyn Write,
    old_graph: Option<CommitGraph>,
    new_base_depth: Option<usize>,
    changed_paths: bool,
    bloom_settings: BloomFilterSettings,
    bloom_filters: Vec<Option<BloomFilter>>,
    write_generation_data: bool,
}

fn line_error(prefix: &str, line: &[u8]) -> Vec<u8> {
    let mut text = prefix.as_bytes().to_vec();
    text.extend_from_slice(line);
    text
}

fn stdin_lines(input: &[u8]) -> Vec<Vec<u8>> {
    let mut lines = Vec::new();
    let mut at = 0usize;
    while at < input.len() {
        let end = input[at..].iter().position(|&byte| byte == b'\n').map_or(input.len(), |offset| at + offset);
        let mut line = input[at..end].to_vec();
        if end < input.len() && line.last() == Some(&b'\r') {
            line.pop();
        }
        lines.push(line);
        at = if end < input.len() { end + 1 } else { input.len() };
    }
    lines
}

fn env_ulong(environment: &Environment, name: &str, default: u32) -> Result<u32> {
    let Some(value) = environment.get(name) else { return Ok(default) };
    let (number, rest) = strtoul(value.as_bytes(), Radix::Decimal);
    if !rest.is_empty() || value.is_empty() {
        return Err(Error::fatal(format!("failed to parse {name}")));
    }
    Ok(number as u32)
}

fn current_time_seconds() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |duration| duration.as_secs())
}

fn progress_start(
    environment: &Environment,
    enabled: bool,
    title: impl Into<Vec<u8>>,
    total: Option<u64>,
) -> Result<Option<Progress>> {
    if !enabled {
        return Ok(None);
    }
    Ok(Some(Progress::start_delayed(environment, title, total)?))
}

fn progress_update(progress: &mut Option<Progress>, stderr: &mut dyn Write, value: u64) {
    if let Some(progress) = progress.as_mut() {
        progress.update(stderr, value);
    }
}

fn progress_stop(progress: Option<Progress>, stderr: &mut dyn Write) {
    if let Some(progress) = progress {
        progress.stop(stderr);
    }
}

fn odb_error(error: ReadError) -> Error {
    match error {
        ReadError::Corrupt(text) => Error::Fatal(text),
        ReadError::Failed(error) => error,
    }
}

fn read_headers_write(odb: &Odb, oid: &Oid) -> Result<Option<Headers>> {
    let object = match odb.read(oid) {
        Ok(Some(object)) => object,
        Ok(None) => return Ok(None),
        Err(ReadError::Corrupt(_)) => return Ok(None),
        Err(ReadError::Failed(error)) => return Err(error),
    };
    if object.kind != ObjectKind::Commit {
        return Ok(None);
    }
    match parse_commit_headers_strict(odb.hash(), oid, &object.data) {
        Ok(headers) => Ok(Some(headers)),
        Err(Error::Fatal(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

impl<'a> Ctx<'a> {
    fn base_layer(&self) -> Option<&CommitGraph> {
        let root = self.old_graph.as_ref()?;
        root.layer_at_depth(self.new_base_depth?)
    }

    fn tree_of_first_parent(&self, node: &Node) -> Result<Option<Oid>> {
        let Some(parent) = node.parents.first() else { return Ok(None) };
        if let Some(headers) = read_headers_write(self.odb, parent)? {
            return Ok(Some(headers.tree));
        }
        if let Some(layer) = self.base_layer()
            && let Some(pos) = layer.find_position(parent)
            && let Ok(commit) = layer.fill_commit(*parent, pos)
        {
            return Ok(Some(commit.tree));
        }
        if let Some(root) = self.old_graph.as_ref()
            && let Some(pos) = root.find_position(parent)
            && let Ok(commit) = root.fill_commit(*parent, pos)
        {
            return Ok(Some(commit.tree));
        }
        Ok(None)
    }
}

fn collect_reachable(ctx: &mut Ctx<'_>, oids: &mut Vec<Oid>) -> Result<()> {
    let mut set: HashSet<Oid> = HashSet::new();
    let mut ordered: Vec<Oid> = Vec::new();
    let mut progress = progress_start(
        ctx.environment,
        ctx.options.progress,
        "Collecting referenced commits",
        Some(0),
    )?;
    let references = ctx.refs.list(b"")?;
    for reference in references {
        let maybe_peeled = match ctx.refs.peel(&reference, ctx.odb) {
            Ok(Some(oid)) => oid,
            Ok(None) => reference.oid,
            Err(_) => continue,
        };
        if let Ok(Some(info)) = ctx.odb.info(&maybe_peeled)
            && info.kind == ObjectKind::Commit
            && set.insert(maybe_peeled)
        {
            ordered.push(maybe_peeled);
        }
        progress_update(&mut progress, ctx.stderr, set.len() as u64);
    }
    progress_stop(progress, ctx.stderr);
    oids.extend(ordered);
    Ok(())
}

fn collect_stdin_commits(ctx: &mut Ctx<'_>, input: &[u8], oids: &mut Vec<Oid>) -> Result<bool> {
    let mut set: HashSet<Oid> = HashSet::new();
    let mut ordered: Vec<Oid> = Vec::new();
    let mut progress = progress_start(
        ctx.environment,
        ctx.options.progress,
        "Collecting commits from input",
        Some(0),
    )?;
    for line in stdin_lines(input) {
        let Some(oid) = Oid::from_hex(ctx.repository.format.hash, &line) else {
            ctx.notices.error(line_error("unexpected non-hex object ID: ", &line));
            progress_stop(progress, ctx.stderr);
            return Ok(false);
        };
        match ctx.odb.peel_tags(&oid) {
            Ok(Some((final_oid, object))) => {
                if object.kind == ObjectKind::Commit && set.insert(final_oid) {
                    ordered.push(final_oid);
                }
            }
            _ => {
                ctx.notices.error(line_error("invalid object: ", &line));
                progress_stop(progress, ctx.stderr);
                return Ok(false);
            }
        }
        progress_update(&mut progress, ctx.stderr, set.len() as u64);
    }
    progress_stop(progress, ctx.stderr);
    oids.extend(ordered);
    Ok(true)
}

fn replace_suffix(bytes: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let mut out = bytes[..bytes.len() - from.len()].to_vec();
    out.extend_from_slice(to);
    out
}

fn collect_stdin_packs(
    ctx: &mut Ctx<'_>,
    input: &[u8],
    oids: &mut Vec<Oid>,
    commit_pos: &mut HashMap<Oid, usize>,
    max_pos: &mut usize,
) -> Result<bool> {
    let lines = stdin_lines(input);
    let title = if lines.len() == 1 {
        "Finding commits for commit graph in 1 pack".to_owned()
    } else {
        format!("Finding commits for commit graph in {} packs", lines.len())
    };
    let mut progress = progress_start(ctx.environment, ctx.options.progress, title, Some(0))?;
    let hash = ctx.repository.format.hash;
    let mut done = 0u64;
    for line in lines {
        let path = ctx.dir.join("pack").join(OsStr::from_bytes(&line));
        if !path.exists() {
            ctx.notices.error(line_error("error adding pack ", path.as_os_str().as_bytes()));
            progress_stop(progress, ctx.stderr);
            return Ok(false);
        }
        let bytes = path.as_os_str().as_bytes();
        let (idx_bytes, pack_bytes) = if bytes.ends_with(b".idx") {
            (bytes.to_vec(), replace_suffix(bytes, b".idx", b".pack"))
        } else if bytes.ends_with(b".pack") {
            (replace_suffix(bytes, b".pack", b".idx"), bytes.to_vec())
        } else {
            ctx.notices.error(line_error("error adding pack ", bytes));
            progress_stop(progress, ctx.stderr);
            return Ok(false);
        };
        let idx_path = PathBuf::from(OsStr::from_bytes(&idx_bytes));
        let pack_path = PathBuf::from(OsStr::from_bytes(&pack_bytes));
        if !idx_path.exists() {
            ctx.notices.error(line_error("error opening index for ", bytes));
            progress_stop(progress, ctx.stderr);
            return Ok(false);
        }
        let index = match PackIndex::open(&idx_path, hash) {
            Ok(index) => index,
            Err(_) => {
                ctx.notices.error(line_error("error opening index for ", bytes));
                progress_stop(progress, ctx.stderr);
                return Ok(false);
            }
        };
        let pack = Pack::new(pack_path, index, ctx.notices.clone());
        let count = pack.index().len();
        for pos in 0..count {
            let Some(oid) = pack.index().oid(pos) else { continue };
            let info = {
                let odb = ctx.odb;
                match pack.info(pos, &|base| odb.read(base)) {
                    Ok(info) => info,
                    Err(ReadError::Corrupt(_)) => {
                        return Err(Error::fatal(format!("unable to get type of object {oid}")));
                    }
                    Err(ReadError::Failed(error)) => return Err(error),
                }
            };
            if info.kind == ObjectKind::Commit {
                oids.push(oid);
                commit_pos.insert(oid, *max_pos);
                *max_pos += 1;
            }
            done += 1;
            progress_update(&mut progress, ctx.stderr, done);
        }
    }
    progress_stop(progress, ctx.stderr);
    Ok(true)
}

fn collect_all_packs(
    ctx: &mut Ctx<'_>,
    oids: &mut Vec<Oid>,
    commit_pos: &mut HashMap<Oid, usize>,
    max_pos: &mut usize,
) -> Result<()> {
    let all = ctx.odb.objects(Order::ByStorage).map_err(odb_error)?;
    let approx = all.len() as u64;
    let mut progress = progress_start(
        ctx.environment,
        ctx.options.progress,
        "Finding commits for commit graph among packed objects",
        Some(approx),
    )?;
    let mut done = 0u64;
    for oid in all {
        if ctx.odb.packed(&oid).map_err(odb_error)?
            && let Some(info) = ctx.odb.info(&oid).map_err(odb_error)?
            && info.kind == ObjectKind::Commit
        {
            oids.push(oid);
            commit_pos.insert(oid, *max_pos);
            *max_pos += 1;
        }
        done += 1;
        progress_update(&mut progress, ctx.stderr, done);
    }
    if done < approx {
        progress_update(&mut progress, ctx.stderr, approx);
    }
    progress_stop(progress, ctx.stderr);
    Ok(())
}

fn close_reachable(ctx: &mut Ctx<'_>, oids: &mut Vec<Oid>) -> Result<()> {
    let mut reachable: HashSet<Oid> = HashSet::new();
    let mut progress = progress_start(
        ctx.environment,
        ctx.options.progress,
        "Loading known commits in commit graph",
        Some(oids.len() as u64),
    )?;
    for (index, oid) in oids.iter().enumerate() {
        progress_update(&mut progress, ctx.stderr, index as u64 + 1);
        reachable.insert(*oid);
    }
    progress_stop(progress, ctx.stderr);

    let mut progress = progress_start(
        ctx.environment,
        ctx.options.progress,
        "Expanding reachable commits in commit graph",
        Some(0),
    )?;
    let split = ctx.options.split;
    let replace = ctx.options.split_flags == SplitFlags::Replace;
    let mut index = 0usize;
    while index < oids.len() {
        progress_update(&mut progress, ctx.stderr, index as u64 + 1);
        let oid = oids[index];
        index += 1;
        let in_graph = ctx.old_graph.as_ref().and_then(|graph| graph.find_position(&oid));
        let mut parents: Option<Vec<Oid>> = None;
        if split && !replace {
            if in_graph.is_none()
                && let Some(headers) = read_headers_write(ctx.odb, &oid)?
            {
                parents = Some(headers.parents);
            }
        } else if split && replace {
            if let Some(pos) = in_graph {
                let commit = ctx.old_graph.as_ref().and_then(|graph| graph.fill_commit(oid, pos).ok());
                if let Some(commit) = commit {
                    parents = Some(commit.parents);
                } else if let Some(headers) = read_headers_write(ctx.odb, &oid)? {
                    parents = Some(headers.parents);
                }
            } else if let Some(headers) = read_headers_write(ctx.odb, &oid)? {
                parents = Some(headers.parents);
            }
        } else if let Some(headers) = read_headers_write(ctx.odb, &oid)? {
            parents = Some(headers.parents);
        }
        if let Some(parents) = parents {
            for parent in parents {
                if reachable.insert(parent) {
                    oids.push(parent);
                }
            }
        }
    }
    progress_stop(progress, ctx.stderr);

    let mut progress = progress_start(
        ctx.environment,
        ctx.options.progress,
        "Clearing commit marks in commit graph",
        Some(oids.len() as u64),
    )?;
    for index in 0..oids.len() {
        progress_update(&mut progress, ctx.stderr, index as u64 + 1);
    }
    reachable.clear();
    progress_stop(progress, ctx.stderr);
    Ok(())
}

fn copy_oids_to_commits(
    ctx: &mut Ctx<'_>,
    oids: &mut Vec<Oid>,
    commit_pos: &HashMap<Oid, usize>,
) -> Result<Vec<Node>> {
    oids.sort_unstable_by(|a, b| a.as_raw().cmp(b.as_raw()));
    oids.dedup();
    let mut progress = progress_start(
        ctx.environment,
        ctx.options.progress,
        "Finding extra edges in commit graph",
        Some(oids.len() as u64),
    )?;
    let mut commits = Vec::new();
    let mut num_extra_edges = 0usize;
    for (index, oid) in oids.iter().enumerate() {
        progress_update(&mut progress, ctx.stderr, index as u64 + 1);
        let in_graph = ctx.old_graph.as_ref().and_then(|graph| graph.find_position(oid));
        if ctx.options.split && ctx.options.split_flags != SplitFlags::Replace && in_graph.is_some() {
            continue;
        }
        let parsed = match read_headers_write(ctx.odb, oid)? {
            Some(headers) => Some((headers.tree, headers.parents, headers.date)),
            None if ctx.options.split && ctx.options.split_flags == SplitFlags::Replace => ctx
                .old_graph
                .as_ref()
                .and_then(|graph| graph.find_position(oid))
                .and_then(|pos| graph_fill(ctx.old_graph.as_ref(), oid, pos))
                .map(|commit| (commit.tree, commit.parents, commit.date)),
            None => None,
        };
        let (tree, parents, date, unparseable) = match parsed {
            Some((tree, parents, date)) => (tree, parents, date, false),
            None => (Oid::null(ctx.repository.format.hash), Vec::new(), 0, true),
        };
        if parents.len() > 2 {
            num_extra_edges += parents.len() - 1;
        }
        commits.push(Node {
            oid: *oid,
            tree,
            parents,
            date,
            topo_level: 0,
            generation: 0,
            commit_pos: commit_pos.get(oid).copied(),
            unparseable,
        });
    }
    progress_stop(progress, ctx.stderr);
    let _ = num_extra_edges;
    Ok(commits)
}

fn graph_fill(
    graph: Option<&CommitGraph>,
    oid: &Oid,
    pos: u32,
) -> Option<GraphCommit> {
    graph?.fill_commit(*oid, pos).ok()
}

#[derive(Clone, Debug)]
struct BeforeLayer {
    filename: PathBuf,
}

fn before_layers(old_graph: Option<&CommitGraph>) -> Vec<BeforeLayer> {
    let mut layers = Vec::new();
    let mut current = old_graph;
    while let Some(layer) = current {
        layers.push(BeforeLayer { filename: layer.filename.clone() });
        current = layer.base_graph.as_deref();
    }
    layers.reverse();
    layers
}

struct SplitState {
    num_after: usize,
    new_base_depth: Option<usize>,
    write_generation_data: bool,
    filenames_after: Vec<PathBuf>,
    hash_after: Vec<String>,
    base_graph_name: Option<PathBuf>,
}

fn split_merge_strategy(
    ctx: &Ctx<'_>,
    commits_len: usize,
    layers: &[BeforeLayer],
    write_generation_data_initial: bool,
) -> Result<SplitState> {
    let flags = ctx.options.split_flags;
    let num_before = layers.len();
    let mut new_base_depth = None;
    let mut num_after = if flags == SplitFlags::Replace { 1 } else { num_before + 1 };
    let mut write_generation_data = write_generation_data_initial;
    let mut g_depth = ctx.old_graph.as_ref().map(|_| 0usize);
    if flags != SplitFlags::MergeProhibited && flags != SplitFlags::Replace && g_depth.is_some() {
        let size_mult = if ctx.options.size_multiple != 0 { ctx.options.size_multiple } else { 2 };
        let mut num_commits = commits_len as u64;
        while let Some(depth) = g_depth {
            let Some(layer) = ctx.old_graph.as_ref().and_then(|root| root.layer_at_depth(depth)) else { break };
            let size_cond = (layer.num_commits as i128) <= (size_mult as i128) * (num_commits as i128);
            let max_cond = ctx.options.max_commits != 0 && (num_commits as i64) > i64::from(ctx.options.max_commits);
            if !size_cond && !max_cond {
                break;
            }
            if layer.dir != ctx.dir {
                break;
            }
            num_commits = match num_commits.checked_add(u64::from(layer.num_commits)) {
                Some(v) => v,
                None => {
                    return Err(Error::fatal(format!(
                        "cannot merge graphs with {}, {} commits",
                        num_commits, layer.num_commits
                    )));
                }
            };
            g_depth = layer.base_graph.as_ref().map(|_| depth + 1);
            num_after -= 1;
        }
    }
    if flags != SplitFlags::Replace {
        new_base_depth = g_depth;
    }
    if num_after == 2 {
        let depth = g_depth.unwrap_or(0);
        if let Some(layer) = ctx.old_graph.as_ref().and_then(|root| root.layer_at_depth(depth)) {
            let old_graph_name = commit_graph_filename(&layer.dir);
            if layer.filename == old_graph_name && layer.dir != ctx.dir {
                num_after = 1;
                new_base_depth = None;
            }
        }
    }
    let mut filenames_after = vec![PathBuf::new(); num_after];
    let mut hash_after = vec![String::new(); num_after];
    for i in 0..num_after.min(num_before) {
        filenames_after[i] = layers[i].filename.clone();
    }
    if let Some(root) = ctx.old_graph.as_ref() {
        let total = layers.len();
        let mut current = Some(root);
        let mut depth = 0usize;
        let mut i = total as i64 - 1;
        while let Some(layer) = current {
            if i >= 0 && (i as usize) < num_after {
                hash_after[i as usize] = layer.oid.to_string();
            }
            if i == num_after as i64 - 2 {
                write_generation_data = layer.has_generation_data_chunk();
            }
            i -= 1;
            depth += 1;
            current = layer.base_graph.as_deref();
        }
        let _ = depth;
    }
    Ok(SplitState {
        num_after,
        new_base_depth,
        write_generation_data,
        filenames_after,
        hash_after,
        base_graph_name: None,
    })
}

fn merge_commit_graphs(
    ctx: &mut Ctx<'_>,
    commits: &mut Vec<Node>,
    state: &mut SplitState,
    layers: &[BeforeLayer],
    commit_pos: &HashMap<Oid, usize>,
) -> Result<()> {
    let num_before = layers.len();
    let num_after = state.num_after;
    let merged_count = if num_after <= num_before { num_before - num_after + 1 } else { 0 };
    let mut depth = 0usize;
    while depth < merged_count {
        let layer_oids: Vec<Oid> = {
            let Some(layer) = ctx.old_graph.as_ref().and_then(|root| root.layer_at_depth(depth)) else { break };
            (0..layer.num_commits as usize).map(|lex| layer.oid_at_lex(lex)).collect()
        };
        let mut progress = progress_start(
            ctx.environment,
            ctx.options.progress,
            "Merging commit-graph",
            Some(0),
        )?;
        for (index, oid) in layer_oids.iter().enumerate() {
            let node = if let Some(headers) = read_headers_write(ctx.odb, oid)? {
                Some(Node {
                    oid: *oid,
                    tree: headers.tree,
                    parents: headers.parents,
                    date: headers.date,
                    topo_level: 0,
                    generation: 0,
                    commit_pos: commit_pos.get(oid).copied(),
                    unparseable: false,
                })
            } else {
                ctx.old_graph.as_ref().and_then(|root| root.find_position(oid)).and_then(|pos| {
                    ctx.old_graph
                        .as_ref()
                        .and_then(|root| root.fill_commit(*oid, pos).ok())
                        .map(|commit| Node {
                            oid: *oid,
                            tree: commit.tree,
                            parents: commit.parents,
                            date: commit.date,
                            topo_level: 0,
                            generation: 0,
                            commit_pos: commit_pos.get(oid).copied(),
                            unparseable: false,
                        })
                })
            };
            if let Some(node) = node {
                commits.push(node);
            }
            progress_update(&mut progress, ctx.stderr, index as u64 + 1);
        }
        progress_stop(progress, ctx.stderr);
        depth += 1;
    }
    let retained_depth = if merged_count < num_before { Some(merged_count) } else { None };
    ctx.new_base_depth = retained_depth;
    if let Some(depth) = retained_depth
        && let Some(layer) = ctx.old_graph.as_ref().and_then(|root| root.layer_at_depth(depth))
    {
        state.base_graph_name = Some(layer.filename.clone());
    }
    sort_and_scan_merged_commits(ctx, commits)
}

fn sort_and_scan_merged_commits(ctx: &mut Ctx<'_>, commits: &mut Vec<Node>) -> Result<()> {
    let total = commits.len() as u64;
    let mut progress = progress_start(
        ctx.environment,
        ctx.options.progress,
        "Scanning merged commits",
        Some(total),
    )?;
    commits.sort_by(|a, b| a.oid.as_raw().cmp(b.oid.as_raw()));
    let mut kept: Vec<Node> = Vec::with_capacity(commits.len());
    let mut num_extra_edges = 0usize;
    for (index, node) in commits.drain(..).enumerate() {
        progress_update(&mut progress, ctx.stderr, index as u64 + 1);
        if kept.last().is_some_and(|previous| previous.oid == node.oid) {
            continue;
        }
        if node.parents.len() > 2 {
            num_extra_edges += node.parents.len() - 1;
        }
        kept.push(node);
    }
    *commits = kept;
    let _ = num_extra_edges;
    progress_stop(progress, ctx.stderr);
    Ok(())
}


#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GenKey {
    New(usize),
    Base(u32),
}

struct GenState<'a> {
    old_graph: Option<&'a CommitGraph>,
    new_base_depth: Option<usize>,
    commits: &'a mut [Node],
    new_index: HashMap<Oid, usize>,
    base_info: HashMap<u32, GraphCommit>,
    base_topo_override: HashMap<u32, u32>,
    base_generation_override: HashMap<u32, u64>,
    steps: u64,
}

impl<'a> GenState<'a> {
    fn base_layer(&self) -> Option<&CommitGraph> {
        self.old_graph?.layer_at_depth(self.new_base_depth?)
    }

    fn base_commit(&mut self, pos: u32) -> Result<GraphCommit> {
        if let Some(commit) = self.base_info.get(&pos) {
            return Ok(commit.clone());
        }
        let layer = self.base_layer().ok_or_else(|| Error::fatal("missing base commit-graph"))?;
        let oid = layer
            .oid_at_position(pos)
            .ok_or_else(|| Error::fatal("invalid commit position. commit-graph is likely corrupt"))?;
        let commit = layer.fill_commit(oid, pos).map_err(|failure| failure.into_error())?;
        self.base_info.insert(pos, commit.clone());
        Ok(commit)
    }

    fn resolve_parent(&self, parent: Oid, child: Oid) -> Result<GenKey> {
        if let Some(index) = self.new_index.get(&parent) {
            return Ok(GenKey::New(*index));
        }
        if let Some(layer) = self.base_layer()
            && let Some(pos) = layer.find_position(&parent)
        {
            return Ok(GenKey::Base(pos));
        }
        Err(Error::fatal(format!("missing parent {parent} for commit {child}")))
    }

    fn parents(&mut self, key: GenKey) -> Result<Vec<GenKey>> {
        match key {
            GenKey::New(index) => {
                let oid = self.commits[index].oid;
                let parents = self.commits[index].parents.clone();
                parents.into_iter().map(|parent| self.resolve_parent(parent, oid)).collect()
            }
            GenKey::Base(pos) => {
                let commit = self.base_commit(pos)?;
                Ok(commit.parent_positions.iter().map(|&parent_pos| GenKey::Base(parent_pos)).collect())
            }
        }
    }

    fn generation(&mut self, key: GenKey, version: u64) -> Result<u64> {
        match key {
            GenKey::New(index) => {
                Ok(if version == 1 { u64::from(self.commits[index].topo_level) } else { self.commits[index].generation })
            }
            GenKey::Base(pos) => {
                if version == 1 {
                    if let Some(value) = self.base_topo_override.get(&pos) {
                        return Ok(u64::from(*value));
                    }
                    Ok(u64::from(self.base_commit(pos)?.raw_generation))
                } else {
                    if let Some(value) = self.base_generation_override.get(&pos) {
                        return Ok(*value);
                    }
                    Ok(self.base_commit(pos)?.generation)
                }
            }
        }
    }

    fn set_generation(&mut self, key: GenKey, value: u64, version: u64) {
        match key {
            GenKey::New(index) => {
                if version == 1 {
                    self.commits[index].topo_level = value as u32;
                } else {
                    self.commits[index].generation = value;
                }
            }
            GenKey::Base(pos) => {
                if version == 1 {
                    self.base_topo_override.insert(pos, value as u32);
                } else {
                    self.base_generation_override.insert(pos, value);
                }
            }
        }
    }

    fn date(&mut self, key: GenKey) -> Result<u64> {
        match key {
            GenKey::New(index) => Ok(self.commits[index].date as u64),
            GenKey::Base(pos) => Ok(self.base_commit(pos)?.date as u64),
        }
    }

    fn compute_reachable(&mut self, version: u64, progress: &mut Option<Progress>, stderr: &mut dyn Write) -> Result<()> {
        let count = self.commits.len();
        let mut stack: Vec<GenKey> = Vec::new();
        for index in 0..count {
            progress_update(progress, stderr, index as u64 + 1);
            let generation = self.generation(GenKey::New(index), version)?;
            if generation != super::GENERATION_NUMBER_ZERO && generation != GENERATION_NUMBER_INFINITY {
                continue;
            }
            stack.push(GenKey::New(index));
            while let Some(&current) = stack.last() {
                self.steps = self.steps.saturating_add(1);
                let mut all_parents = true;
                let mut max_generation = 0u64;
                for parent in self.parents(current)? {
                    let generation = self.generation(parent, version)?;
                    if generation == 0 {
                        all_parents = false;
                        stack.push(parent);
                        break;
                    }
                    if generation > max_generation {
                        max_generation = generation;
                    }
                }
                if all_parents {
                    stack.pop();
                    let generation = if version == 1 {
                        let capped = max_generation.min(GENERATION_NUMBER_V1_MAX - 1);
                        capped + 1
                    } else {
                        let date = self.date(current)?;
                        let mut max = max_generation;
                        if date != 0 && date > max {
                            max = date - 1;
                        }
                        max.wrapping_add(1)
                    };
                    self.set_generation(current, generation, version);
                }
            }
        }
        Ok(())
    }
}

fn compute_topological_levels(ctx: &mut Ctx<'_>, commits: &mut [Node]) -> Result<()> {
    let mut progress = progress_start(
        ctx.environment,
        ctx.options.progress,
        "Computing commit graph topological levels",
        Some(commits.len() as u64),
    )?;
    let new_index: HashMap<Oid, usize> = commits.iter().enumerate().map(|(index, node)| (node.oid, index)).collect();
    let steps = {
        let old_graph = ctx.old_graph.as_ref();
        let mut state = GenState {
            old_graph,
            new_base_depth: ctx.new_base_depth,
            commits,
            new_index,
            base_info: HashMap::new(),
            base_topo_override: HashMap::new(),
            base_generation_override: HashMap::new(),
            steps: 0,
        };
        state.compute_reachable(1, &mut progress, ctx.stderr)?;
        state.steps
    };
    progress_stop(progress, ctx.stderr);
    trace_generation_steps(ctx, steps);
    Ok(())
}

fn compute_generation_numbers(ctx: &mut Ctx<'_>, commits: &mut [Node]) -> Result<()> {
    let mut progress = progress_start(
        ctx.environment,
        ctx.options.progress,
        "Computing commit graph generation numbers",
        Some(commits.len() as u64),
    )?;
    let new_index: HashMap<Oid, usize> = commits.iter().enumerate().map(|(index, node)| (node.oid, index)).collect();
    let steps = {
        let old_graph = ctx.old_graph.as_ref();
        let mut state = GenState {
            old_graph,
            new_base_depth: ctx.new_base_depth,
            commits,
            new_index,
            base_info: HashMap::new(),
            base_topo_override: HashMap::new(),
            base_generation_override: HashMap::new(),
            steps: 0,
        };
        state.compute_reachable(2, &mut progress, ctx.stderr)?;
        state.steps
    };
    progress_stop(progress, ctx.stderr);
    trace_generation_steps(ctx, steps);
    Ok(())
}

fn trace_generation_steps(ctx: &Ctx<'_>, steps: u64) {
    let id = RepositoryId::of(ctx.repository);
    trace2::data_integer("commit-graph", Some(id), "generation-dfs-steps", i64::try_from(steps).unwrap_or(i64::MAX));
}

fn compute_bloom_filters(ctx: &mut Ctx<'_>, commits: &[Node], order_by_pack: bool) -> Result<()> {
    let mut progress = progress_start(
        ctx.environment,
        ctx.options.progress,
        "Computing commit changed paths Bloom filters",
        Some(commits.len() as u64),
    )?;
    let mut order: Vec<usize> = (0..commits.len()).collect();
    if order_by_pack {
        order.sort_by_key(|&index| commits[index].commit_pos.unwrap_or(0));
    } else {
        order.sort_by(|&a, &b| {
            commits[a]
                .generation
                .cmp(&commits[b].generation)
                .then_with(|| commits[a].date.cmp(&commits[b].date))
        });
    }
    let max_new_filters = if ctx.options.max_new_filters >= 0 {
        ctx.options.max_new_filters as usize
    } else {
        commits.len()
    };
    let upgrade_enabled = ctx.environment.flag("GIT_TEST_UPGRADE_BLOOM_FILTERS", true)?;
    let mut filters: Vec<Option<BloomFilter>> = vec![None; commits.len()];
    let mut count_computed = 0i64;
    let mut count_not_computed = 0i64;
    let mut count_trunc_empty = 0i64;
    let mut count_trunc_large = 0i64;
    let mut count_upgraded = 0i64;
    for (position, &index) in order.iter().enumerate() {
        let node = &commits[index];
        let mut computed = Computed::default();
        computed.insert(Computed::NOT_COMPUTED);
        let compute_if_not_present = (count_computed as usize) < max_new_filters;
        let mut filter: Option<BloomFilter> = None;
        if let Some(root) = ctx.old_graph.as_ref()
            && let Some(pos) = root.find_position(&node.oid)
            && let Some(existing) = root.bloom_filter_at(pos, ctx.notices)
            && existing.len > 0
        {
            let existing = BloomFilter {
                data: existing.data.to_vec(),
                len: existing.len,
                version: existing.version,
            };
            if existing.version == ctx.bloom_settings.hash_version {
                filter = Some(existing);
            } else if compute_if_not_present && upgrade_enabled {
                let tree_high = bloom::tree_has_high_bit_paths(ctx.odb, &node.tree);
                let allowed = if tree_high {
                    false
                } else {
                    match ctx.tree_of_first_parent(node)? {
                        Some(parent_tree) => {
                            !bloom::tree_has_high_bit_paths(ctx.odb, &parent_tree)
                        }
                        None => node.parents.is_empty(),
                    }
                };
                if allowed {
                    let mut upgraded = existing;
                    upgraded.version = ctx.bloom_settings.hash_version;
                    filter = Some(upgraded);
                    computed = Computed::UPGRADED;
                }
            }
        }
        if filter.is_none() && compute_if_not_present {
            let parent_tree = ctx.tree_of_first_parent(node)?;
            let (new_filter, flags) = bloom::compute_filter(
                ctx.odb,
                parent_tree,
                node.tree,
                &ctx.bloom_settings,
            )?;
            filter = Some(new_filter);
            computed = flags;
        }
        if computed.computed {
            count_computed += 1;
            if computed.trunc_empty {
                count_trunc_empty += 1;
            }
            if computed.trunc_large {
                count_trunc_large += 1;
            }
        } else if computed.upgraded {
            count_upgraded += 1;
        } else if computed.not_computed {
            count_not_computed += 1;
        }
        filters[index] = filter;
        progress_update(&mut progress, ctx.stderr, position as u64 + 1);
    }
    progress_stop(progress, ctx.stderr);
    if trace2::enabled() {
        let id = RepositoryId::of(ctx.repository);
        trace2::data_integer("commit-graph", Some(id), "filter-computed", count_computed);
        trace2::data_integer("commit-graph", Some(id), "filter-not-computed", count_not_computed);
        trace2::data_integer("commit-graph", Some(id), "filter-trunc-empty", count_trunc_empty);
        trace2::data_integer("commit-graph", Some(id), "filter-trunc-large", count_trunc_large);
        trace2::data_integer("commit-graph", Some(id), "filter-upgraded", count_upgraded);
    }
    ctx.bloom_filters = filters;
    Ok(())
}

fn be32(value: u32) -> [u8; 4] {
    value.to_be_bytes()
}

fn be64(value: u64) -> [u8; 8] {
    value.to_be_bytes()
}

struct BuiltGraph {
    content: Vec<u8>,
    oid: Oid,
}

fn build_graph_content(
    ctx: &mut Ctx<'_>,
    commits: &[Node],
    state: &SplitState,
) -> Result<Option<BuiltGraph>> {
    let Ctx {
        repository,
        old_graph,
        new_base_depth,
        bloom_filters,
        changed_paths,
        bloom_settings,
        options,
        environment,
        notices,
        stderr,
        ..
    } = ctx;
    let hash = repository.format.hash;
    let raw = hash.raw_len();
    let count = commits.len();
    let new_index: HashMap<Oid, usize> = commits.iter().enumerate().map(|(index, node)| (node.oid, index)).collect();
    let base_num = new_base_depth
        .and_then(|depth| old_graph.as_ref()?.layer_at_depth(depth))
        .map_or(0u32, |layer| layer.num_commits.wrapping_add(layer.num_commits_in_base));
    let base_layer = new_base_depth.and_then(|depth| old_graph.as_ref()?.layer_at_depth(depth));
    let resolve = |parent: &Oid| -> Result<u32> {
        if let Some(index) = new_index.get(parent) {
            return u32::try_from(*index)
                .ok()
                .and_then(|index| index.checked_add(base_num))
                .ok_or_else(|| Error::fatal("commit position overflow"));
        }
        if let Some(layer) = base_layer
            && let Some(pos) = layer.find_position(parent)
        {
            return Ok(pos);
        }
        Err(Error::fatal(format!("missing parent {parent}")))
    };
    let offsets: Vec<u64> = if state.write_generation_data {
        commits
            .iter()
            .map(|node| {
                let masked = (node.date as u64) & ((1_u64 << 34) - 1);
                node.generation.wrapping_sub(masked)
            })
            .collect()
    } else {
        Vec::new()
    };
    let overflow_count =
        offsets.iter().filter(|&&offset| offset > GENERATION_NUMBER_V2_OFFSET_MAX).count();
    let extra_count: usize = commits
        .iter()
        .map(|node| if node.parents.len() > 2 { node.parents.len() - 1 } else { 0 })
        .sum();
    let mut chunk_count = 3usize;
    if state.write_generation_data {
        chunk_count += 1;
    }
    if overflow_count > 0 {
        chunk_count += 1;
    }
    if extra_count > 0 {
        chunk_count += 1;
    }
    if *changed_paths {
        chunk_count += 2;
    }
    if state.num_after > 1 {
        chunk_count += 1;
    }
    let progress_title = if chunk_count == 1 {
        "Writing out commit graph in 1 pass".to_owned()
    } else {
        format!("Writing out commit graph in {chunk_count} passes")
    };
    let mut progress = progress_start(environment, options.progress, progress_title, Some((chunk_count * count) as u64))?;
    let mut chunks: Vec<(u32, Vec<u8>)> = Vec::with_capacity(chunk_count);
    let _ = notices;

    let mut fanout = Vec::with_capacity(1024);
    let mut fanout_count = 0usize;
    for bucket in 0..256usize {
        while fanout_count < count && commits[fanout_count].oid.as_raw()[0] == bucket as u8 {
            fanout_count += 1;
            progress_update(&mut progress, stderr, fanout_count as u64);
        }
        fanout.extend_from_slice(&be32(fanout_count as u32));
    }
    chunks.push((CHUNK_OID_FANOUT, fanout));

    let mut lookup = Vec::with_capacity(raw * count);
    for (index, node) in commits.iter().enumerate() {
        lookup.extend_from_slice(node.oid.as_raw());
        progress_update(&mut progress, stderr, index as u64 + 1);
    }
    chunks.push((CHUNK_OID_LOOKUP, lookup));

    let width = graph_data_width(hash);
    let mut commit_data = Vec::with_capacity(width * count);
    let mut edges: Vec<u32> = Vec::new();
    for (index, node) in commits.iter().enumerate() {
        if node.unparseable {
            return Err(Error::fatal(format!("unable to parse commit {}", node.oid)));
        }
        commit_data.extend_from_slice(node.tree.as_raw());
        let parent1 = match node.parents.first() {
            Some(parent) => resolve(parent)?,
            None => GRAPH_PARENT_NONE,
        };
        let parent2 = if node.parents.len() < 2 {
            GRAPH_PARENT_NONE
        } else if node.parents.len() > 2 {
            let start = u32::try_from(edges.len()).map_err(|_| Error::fatal("too many extra edges"))?;
            for (number, parent) in node.parents[1..].iter().enumerate() {
                let mut value = resolve(parent)?;
                if number + 2 == node.parents.len() {
                    value |= GRAPH_LAST_EDGE;
                }
                edges.push(value);
            }
            GRAPH_EXTRA_EDGES_NEEDED | start
        } else {
            resolve(&node.parents[1])?
        };
        commit_data.extend_from_slice(&be32(parent1));
        commit_data.extend_from_slice(&be32(parent2));
        let date = node.date as u64;
        let high = (((date >> 32) & 3) as u32) | node.topo_level.wrapping_shl(2);
        let low = date as u32;
        commit_data.extend_from_slice(&be32(high));
        commit_data.extend_from_slice(&be32(low));
        progress_update(&mut progress, stderr, index as u64 + 1);
    }
    chunks.push((CHUNK_COMMIT_DATA, commit_data));

    if state.write_generation_data {
        let mut generation_data = Vec::with_capacity(4 * count);
        let mut overflow_index = 0u32;
        for &offset in &offsets {
            let value = if offset > GENERATION_NUMBER_V2_OFFSET_MAX {
                let value = CORRECTED_COMMIT_DATE_OFFSET_OVERFLOW as u32 | overflow_index;
                overflow_index += 1;
                value
            } else {
                offset as u32
            };
            generation_data.extend_from_slice(&be32(value));
        }
        for index in 0..count {
            progress_update(&mut progress, stderr, index as u64 + 1);
        }
        chunks.push((CHUNK_GENERATION_DATA, generation_data));
    }
    if overflow_count > 0 {
        let mut overflow = Vec::with_capacity(8 * overflow_count);
        for (index, &offset) in offsets.iter().enumerate() {
            if offset > GENERATION_NUMBER_V2_OFFSET_MAX {
                overflow.extend_from_slice(&be64(offset));
            }
            progress_update(&mut progress, stderr, index as u64 + 1);
        }
        chunks.push((CHUNK_GENERATION_DATA_OVERFLOW, overflow));
    }
    if !edges.is_empty() {
        let mut edge_data = Vec::with_capacity(4 * edges.len());
        for value in &edges {
            edge_data.extend_from_slice(&be32(*value));
        }
        for index in 0..count {
            progress_update(&mut progress, stderr, index as u64 + 1);
        }
        chunks.push((CHUNK_EXTRA_EDGES, edge_data));
    }
    if *changed_paths {
        let mut indexes = Vec::with_capacity(4 * count);
        let mut cur_pos = 0u32;
        for (index, filter) in bloom_filters.iter().enumerate() {
            let len = filter.as_ref().map_or(0, |filter| filter.len) as u32;
            cur_pos = cur_pos.wrapping_add(len);
            indexes.extend_from_slice(&be32(cur_pos));
            progress_update(&mut progress, stderr, index as u64 + 1);
        }
        chunks.push((CHUNK_BLOOM_INDEXES, indexes));
        let mut data = Vec::with_capacity(12 + bloom_filters.iter().map(|f| f.as_ref().map_or(0, |f| f.len)).sum::<usize>());
        if trace2::enabled() {
            let id = RepositoryId::of(repository);
            let mut object = trace2::json::Object::new();
            object.member("hash_version", trace2::json::Value::integer(i64::from(bloom_settings.hash_version)));
            object.member("num_hashes", trace2::json::Value::integer(i64::from(bloom_settings.num_hashes)));
            object.member("bits_per_entry", trace2::json::Value::integer(i64::from(bloom_settings.bits_per_entry)));
            object.member("max_changed_paths", trace2::json::Value::integer(i64::from(bloom_settings.max_changed_paths)));
            let value = object.finish();
            trace2::data_json("bloom", Some(id), "settings", &value);
        }
        data.extend_from_slice(&be32(bloom_settings.hash_version));
        data.extend_from_slice(&be32(bloom_settings.num_hashes));
        data.extend_from_slice(&be32(bloom_settings.bits_per_entry));
        for (index, filter) in bloom_filters.iter().enumerate() {
            if let Some(filter) = filter {
                data.extend_from_slice(&filter.data[..filter.len.min(filter.data.len())]);
            }
            progress_update(&mut progress, stderr, index as u64 + 1);
        }
        chunks.push((CHUNK_BLOOM_DATA, data));
    }
    if state.num_after > 1 {
        let mut base_oids = Vec::new();
        let mut current = base_layer;
        while let Some(layer) = current {
            base_oids.push(layer.oid);
            current = layer.base_graph.as_deref();
        }
        base_oids.reverse();
        if base_oids.len() != state.num_after - 1 {
            notices.error("failed to write correct number of base graph ids");
            progress_stop(progress, stderr);
            return Ok(None);
        }
        let mut base = Vec::with_capacity(raw * base_oids.len());
        for oid in base_oids {
            base.extend_from_slice(oid.as_raw());
        }
        chunks.push((CHUNK_BASE, base));
    }
    progress_stop(progress, stderr);

    let mut built = Vec::new();
    built.extend_from_slice(&GRAPH_SIGNATURE.to_be_bytes());
    built.push(GRAPH_VERSION);
    built.push(oid_version(hash));
    built.push(chunks.len() as u8);
    built.push((state.num_after - 1) as u8);
    let mut offset = (GRAPH_HEADER_SIZE + (chunks.len() + 1) * 12) as u64;
    for (id, data) in &chunks {
        built.extend_from_slice(&be32(*id));
        built.extend_from_slice(&be64(offset));
        offset += data.len() as u64;
    }
    built.extend_from_slice(&be32(0));
    built.extend_from_slice(&be64(offset));
    for (_, data) in &chunks {
        built.extend_from_slice(data);
    }
    let Some(oid) = super::hash_bytes(hash, &built) else {
        return Err(Error::fatal("unable to hash commit-graph file"));
    };
    built.extend_from_slice(oid.as_raw());
    Ok(Some(BuiltGraph { content: built, oid }))
}


fn cleanup_temporary(path: &Path) {
    let _ = interrupt::finish_temporary(path, || fs::remove_file(path));
}

fn write_graph_file(
    ctx: &mut Ctx<'_>,
    state: &mut SplitState,
    layers: &[BeforeLayer],
    commits: &[Node],
) -> Result<bool> {
    let sharing = Sharing::from_config(&ctx.repository.config)?;
    let durability = Durability::from_config(&ctx.repository.config, ctx.environment, ctx.notices)?;
    if ctx.options.split {
        let split_dir = split_graph_dir(&ctx.dir);
        if let Err(error) = repo::create_parents(&split_dir.join("placeholder"), sharing) {
            ctx.notices.error(line_error(
                "unable to create leading directories of ",
                split_dir.as_os_str().as_bytes(),
            ));
            let _ = error;
            return Ok(false);
        }
        let chain_path = commit_graph_chain_filename(&ctx.dir);
        let mut lock = Lock::acquire(
            &chain_path,
            LockOptions { mode: 0o444, sharing, ..LockOptions::default() },
        )?;
        let mut temp_path = None;
        let mut temp_file = None;
        for _ in 0..1024 {
            let path = split_dir.join(format!("tmp_graph_{}", random_suffix()));
            match interrupt::create_temporary(&path, || {
                OpenOptions::new().write(true).create_new(true).mode(0o444).open(&path)
            }) {
                Ok(file) => {
                    temp_path = Some(path);
                    temp_file = Some(file);
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(_) => {
                    ctx.notices.error("unable to create temporary graph layer");
                    return Ok(false);
                }
            }
        }
        let (Some(temp_path), Some(mut file)) = (temp_path, temp_file) else {
            ctx.notices.error("unable to create temporary graph layer");
            return Ok(false);
        };
        if sharing.apply(&temp_path).is_err() {
            ctx.notices.error(message([
                &"unable to adjust shared permissions for '" as _,
                &temp_path.as_path() as _,
                &"'" as _,
            ]));
            cleanup_temporary(&temp_path);
            return Ok(false);
        }
        let built = match build_graph_content(ctx, commits, state) {
            Ok(Some(built)) => built,
            Ok(None) => {
                cleanup_temporary(&temp_path);
                return Ok(false);
            }
            Err(error) => {
                cleanup_temporary(&temp_path);
                return Err(error);
            }
        };
        if let Err(error) = file.write_all(&built.content) {
            cleanup_temporary(&temp_path);
            return Err(Error::io("unable to write", &temp_path, &error));
        }
        if let Err(error) = durability.sync(Component::CommitGraph, &file) {
            cleanup_temporary(&temp_path);
            return Err(Error::io("unable to write", &temp_path, &error));
        }
        drop(file);

        if let Some(base_name) = state.base_graph_name.clone() {
            if state.num_after > 1
                && let Some(layer) = ctx
                    .old_graph
                    .as_ref()
                    .and_then(|root| root.layer_at_depth(ctx.new_base_depth.unwrap_or(0)))
            {
                let base_hash = layer.oid.to_string();
                state.hash_after[state.num_after - 2] = base_hash.clone();
                state.filenames_after[state.num_after - 2] =
                    split_graph_filename(&layer.dir, base_hash.as_bytes());
            }
            let mut index = state.num_after - 1;
            if state.num_after > 1 {
                index -= 1;
            }
            let destination = state.filenames_after[index].clone();
            if base_name != destination && fs::rename(&base_name, &destination).is_err() {
                ctx.notices.error("failed to rename base commit-graph file");
                cleanup_temporary(&temp_path);
                return Ok(false);
            }
        } else {
            let _ = fs::remove_file(commit_graph_filename(&ctx.dir));
        }
        let new_hash = built.oid.to_string();
        let last = state.num_after - 1;
        state.hash_after[last] = new_hash.clone();
        state.filenames_after[last] = split_graph_filename(&ctx.dir, new_hash.as_bytes());
        let final_path = state.filenames_after[last].clone();
        if interrupt::finish_temporary(&temp_path, || fs::rename(&temp_path, &final_path)).is_err() {
            ctx.notices.error("failed to rename temporary commit-graph file");
            cleanup_temporary(&temp_path);
            return Ok(false);
        }
        let mut write_error = false;
        for hash in &state.hash_after[..state.num_after] {
            if lock.write_all(hash.as_bytes()).is_err() || lock.write_all(b"\n").is_err() {
                write_error = true;
                break;
            }
        }
        if write_error {
            ctx.notices.error("unable to write commit-graph chain file");
            return Ok(false);
        }
        if let Err(error) = lock.commit() {
            return Err(Error::fatal(format!(
                "unable to commit commit-graph chain file: {}",
                errno_text(&error)
            )));
        }
    } else {
        let target = commit_graph_filename(&ctx.dir);
        if repo::create_parents(&target, sharing).is_err() {
            ctx.notices.error(line_error(
                "unable to create leading directories of ",
                target.as_os_str().as_bytes(),
            ));
            return Ok(false);
        }
        let mut lock = Lock::acquire(&target, LockOptions { mode: 0o444, sharing, ..LockOptions::default() })?;
        let built = match build_graph_content(ctx, commits, state) {
            Ok(Some(built)) => built,
            Ok(None) => return Ok(false),
            Err(error) => return Err(error),
        };
        if let Err(error) = lock.write_all(&built.content) {
            return Err(Error::io("unable to write", &target, &error));
        }
        if durability.covers(Component::CommitGraph)
            && let Err(error) = lock.sync()
        {
            return Err(Error::io("unable to write", &target, &error));
        }
        if let Err(error) = lock.commit() {
            return Err(Error::io("unable to write", &target, &error));
        }
    }
    if ctx.options.split {
        mark_commit_graphs(layers, state.num_after);
    }
    expire_commit_graphs(ctx, state, layers)?;
    Ok(true)
}

fn mark_commit_graphs(layers: &[BeforeLayer], num_after: usize) {
    if num_after == 0 {
        return;
    }
    let start = num_after - 1;
    for layer in layers.iter().skip(start) {
        if let Ok(file) = File::open(&layer.filename) {
            let _ = file.set_modified(SystemTime::now());
        }
    }
}

fn expire_commit_graphs(ctx: &mut Ctx<'_>, state: &SplitState, _layers: &[BeforeLayer]) -> Result<()> {
    let effective_after = if !ctx.options.split {
        let _ = fs::remove_file(commit_graph_chain_filename(&ctx.dir));
        0
    } else {
        state.num_after
    };
    let expire_time = if ctx.options.expire_time != 0 {
        ctx.options.expire_time
    } else {
        current_time_seconds()
    };
    let directory = split_graph_dir(&ctx.dir);
    let Ok(entries) = fs::read_dir(&directory) else { return Ok(()) };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = fs::metadata(&path) else { continue };
        let mtime = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |duration| duration.as_secs());
        if mtime > expire_time {
            continue;
        }
        let ends_graph = path
            .file_name()
            .is_some_and(|name| name.as_bytes().ends_with(b".graph"));
        if !ends_graph {
            continue;
        }
        let found = (0..effective_after)
            .any(|index| state.filenames_after.get(index).is_some_and(|kept| kept == &path));
        if !found {
            let _ = fs::remove_file(&path);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn write(
    repository: &Repository,
    environment: &Environment,
    refs: &Refs,
    odb: &Odb,
    notices: &Notices,
    object_dirs: &[PathBuf],
    dir: &Path,
    options: &WriteOptions,
    input: &[u8],
    stderr: &mut dyn Write,
) -> Result<bool> {
    let core_enabled = repository.config.flag("core.commitgraph")?.unwrap_or(true);
    if !core_enabled {
        notices.warning("attempting to write a commit-graph, but 'core.commitGraph' is disabled");
        return Ok(true);
    }
    if compatibility(repository, environment, false, Some(refs)) != Compatibility::Compatible {
        return Ok(true);
    }
    let settings = ReaderSettings::from_config(&repository.config)?;
    if settings.changed_paths_version < -1 || settings.changed_paths_version > 2 {
        notices.warning(format!(
            "attempting to write a commit-graph, but 'commitGraph.changedPathsVersion' ({}) is not supported",
            settings.changed_paths_version
        ));
        return Ok(true);
    }
    let hash = repository.format.hash;
    let mut old_graph = None;
    for candidate in object_dirs {
        if let Some(graph) = read_graph_one(candidate, object_dirs, hash, &settings, notices) {
            old_graph = Some(graph);
            break;
        }
    }
    let defaults = BloomFilterSettings::default();
    let mut bits_per_entry =
        env_ulong(environment, "GIT_TEST_BLOOM_SETTINGS_BITS_PER_ENTRY", defaults.bits_per_entry)?;
    let mut num_hashes = env_ulong(environment, "GIT_TEST_BLOOM_SETTINGS_NUM_HASHES", defaults.num_hashes)?;
    let mut max_changed_paths =
        env_ulong(environment, "GIT_TEST_BLOOM_SETTINGS_MAX_CHANGED_PATHS", defaults.max_changed_paths)?;
    let mut bloom_version = settings.changed_paths_version;
    let force_bloom = options.enable_changed_paths == 1
        || environment.flag(GIT_TEST_COMMIT_GRAPH_CHANGED_PATHS, false)?;
    let no_write_bloom = options.enable_changed_paths == 0;
    let mut changed_paths = force_bloom;
    if !no_write_bloom
        && let Some(existing) = old_graph.as_ref().and_then(|graph| graph.bloom_filter_settings)
    {
        changed_paths = true;
        if bloom_version == -1 {
            bloom_version = i64::from(existing.hash_version);
        }
        bits_per_entry = existing.bits_per_entry;
        num_hashes = existing.num_hashes;
        max_changed_paths = existing.max_changed_paths;
    }
    let hash_version = if bloom_version == 2 { 2 } else { 1 };
    let bloom_settings = BloomFilterSettings {
        hash_version,
        num_hashes,
        bits_per_entry,
        max_changed_paths,
    };
    let mut ctx = Ctx {
        repository,
        environment,
        refs,
        odb,
        notices,
        dir: dir.to_owned(),
        options,
        stderr,
        old_graph,
        new_base_depth: None,
        changed_paths,
        bloom_settings,
        bloom_filters: Vec::new(),
        write_generation_data: settings.generation_version == 2,
    };
    let mut oids: Vec<Oid> = Vec::new();
    let mut commit_pos: HashMap<Oid, usize> = HashMap::new();
    let mut max_pos = 0usize;
    let mut order_by_pack = false;
    if options.append
        && let Some(root) = ctx.old_graph.as_ref()
    {
        for lex in 0..root.num_commits as usize {
            oids.push(root.oid_at_lex(lex));
        }
    }
    if options.stdin_packs {
        order_by_pack = true;
        if !collect_stdin_packs(&mut ctx, input, &mut oids, &mut commit_pos, &mut max_pos)? {
            return Ok(false);
        }
    } else if options.stdin_commits {
        if !collect_stdin_commits(&mut ctx, input, &mut oids)? {
            return Ok(false);
        }
    } else if options.reachable {
        collect_reachable(&mut ctx, &mut oids)?;
    } else {
        order_by_pack = true;
        collect_all_packs(&mut ctx, &mut oids, &mut commit_pos, &mut max_pos)?;
    }
    close_reachable(&mut ctx, &mut oids)?;
    let mut commits = copy_oids_to_commits(&mut ctx, &mut oids, &commit_pos)?;
    if commits.len() >= GRAPH_EDGE_LAST_MASK as usize {
        notices.error("too many commits to write graph");
        return Ok(false);
    }
    let replace = options.split && options.split_flags == SplitFlags::Replace;
    if commits.is_empty() && !replace {
        return Ok(true);
    }
    let layers = before_layers(ctx.old_graph.as_ref());
    let mut state;
    let write_generation_initial = ctx.write_generation_data;
    if options.split {
        state = split_merge_strategy(&ctx, commits.len(), &layers, write_generation_initial)?;
        if !replace {
            merge_commit_graphs(&mut ctx, &mut commits, &mut state, &layers, &commit_pos)?;
            state.new_base_depth = ctx.new_base_depth;
        } else {
            ctx.new_base_depth = None;
            state.new_base_depth = None;
        }
    } else {
        ctx.new_base_depth = None;
        state = SplitState {
            num_after: 1,
            new_base_depth: None,
            write_generation_data: write_generation_initial,
            filenames_after: Vec::new(),
            hash_after: Vec::new(),
            base_graph_name: None,
        };
    }
    ctx.write_generation_data = state.write_generation_data;
    if let Some(root) = ctx.old_graph.as_mut() {
        super::file::validate_mixed_generation_chain(root);
    }
    compute_topological_levels(&mut ctx, &mut commits)?;
    if state.write_generation_data {
        compute_generation_numbers(&mut ctx, &mut commits)?;
    }
    if ctx.changed_paths {
        compute_bloom_filters(&mut ctx, &commits, order_by_pack)?;
    }
    write_graph_file(&mut ctx, &mut state, &layers, &commits)
}
