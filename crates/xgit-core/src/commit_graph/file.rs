use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::bloom::{BloomFilterRef, BloomFilterSettings};
use crate::environment::Environment;
use crate::odb::Notices;
use crate::oid::{HashKind, Oid};
use crate::repository::Repository;
use crate::{Error, Result};

use super::{
    CHUNK_BASE, CHUNK_BLOOM_DATA, CHUNK_BLOOM_INDEXES, CHUNK_COMMIT_DATA, CHUNK_EXTRA_EDGES,
    CHUNK_GENERATION_DATA, CHUNK_GENERATION_DATA_OVERFLOW, CHUNK_OID_FANOUT, CHUNK_OID_LOOKUP,
    CORRECTED_COMMIT_DATE_OFFSET_OVERFLOW, GRAPH_EDGE_LAST_MASK, GRAPH_EXTRA_EDGES_NEEDED,
    GRAPH_FANOUT_SIZE, GRAPH_HEADER_SIZE, GRAPH_PARENT_NONE, GRAPH_SIGNATURE, GRAPH_VERSION,
    commit_graph_chain_filename, commit_graph_filename, graph_data_width, graph_min_size,
    oid_version,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReaderSettings {
    pub generation_version: i64,
    pub changed_paths_version: i64,
}

impl Default for ReaderSettings {
    fn default() -> Self {
        Self { generation_version: 2, changed_paths_version: -1 }
    }
}

impl ReaderSettings {
    pub fn from_config(config: &crate::config::Config) -> Result<Self> {
        let generation_version = config.integer("commitgraph.generationversion")?.unwrap_or(2);
        let changed_paths_version = get_changed_paths_version(config)?;
        Ok(Self { generation_version, changed_paths_version })
    }
}

pub fn get_changed_paths_version(config: &crate::config::Config) -> Result<i64> {
    if let Some(value) = config.integer("commitgraph.changedpathsversion")? {
        return Ok(value);
    }
    let read = config.flag("commitgraph.readchangedpaths")?.unwrap_or(true);
    Ok(if read { -1 } else { 0 })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chunk {
    pub id: u32,
    pub offset: usize,
    pub size: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitGraphInfo {
    pub num_chunks: u8,
    pub num_commits: u32,
    pub num_commits_in_base: u32,
    pub base_graphs: u32,
    pub read_generation_data: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphCommit {
    pub oid: Oid,
    pub tree: Oid,
    pub parents: Vec<Oid>,
    pub parent_positions: Vec<u32>,
    pub date: i64,
    pub generation: u64,
    pub raw_generation: u32,
    pub graph_pos: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compatibility {
    Compatible,
    Shallow,
    Grafts,
    ReplaceRefs,
}

#[derive(Clone, Debug)]
pub struct CommitGraph {
    pub data: Vec<u8>,
    pub hash: HashKind,
    pub dir: PathBuf,
    pub filename: PathBuf,
    pub oid: Oid,
    pub num_chunks: u8,
    pub num_commits: u32,
    pub num_commits_in_base: u32,
    pub read_generation_data: bool,
    pub bloom_filter_settings: Option<BloomFilterSettings>,
    pub base_graph: Option<Box<CommitGraph>>,
    oid_fanout: usize,
    oid_lookup: usize,
    commit_data: usize,
    generation_data: Option<usize>,
    generation_data_overflow: Option<usize>,
    generation_data_overflow_size: usize,
    extra_edges: Option<usize>,
    extra_edges_size: usize,
    bloom_indexes: Option<usize>,
    bloom_data: Option<usize>,
    bloom_data_size: usize,
    base_graphs: Option<usize>,
    base_graphs_size: usize,
}

impl CommitGraph {
    pub fn info(&self) -> CommitGraphInfo {
        CommitGraphInfo {
            num_chunks: self.num_chunks,
            num_commits: self.num_commits,
            num_commits_in_base: self.num_commits_in_base,
            base_graphs: (self.base_graphs_size / self.hash.raw_len()) as u32,
            read_generation_data: self.read_generation_data,
        }
    }

    pub(crate) fn be32(&self, at: usize) -> u32 {
        let bytes = &self.data[at..at + 4];
        u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
    }

    pub(crate) fn fanout(&self, bucket: usize) -> u32 {
        self.be32(self.oid_fanout + 4 * bucket)
    }

    pub(crate) fn oid_at_lex(&self, lex: usize) -> Oid {
        let raw = self.hash.raw_len();
        let at = self.oid_lookup + raw * lex;
        match Oid::from_raw(self.hash, &self.data[at..at + raw]) {
            Some(oid) => oid,
            None => Oid::null(self.hash),
        }
    }

    fn bsearch(&self, oid: &Oid) -> Option<u32> {
        let raw = self.hash.raw_len();
        let target = oid.as_raw();
        let first = target[0] as usize;
        let mut lo = if first == 0 { 0 } else { self.fanout(first - 1) };
        let mut hi = self.fanout(first);
        let count = self.num_commits;
        if lo > count || hi > count || lo > hi {
            return None;
        }
        while lo < hi {
            let mi = lo + (hi - lo) / 2;
            let at = self.oid_lookup + raw * mi as usize;
            let entry = &self.data[at..at + raw];
            match entry.cmp(target) {
                std::cmp::Ordering::Equal => return Some(mi),
                std::cmp::Ordering::Greater => hi = mi,
                std::cmp::Ordering::Less => lo = mi + 1,
            }
        }
        None
    }

    pub fn find_position(&self, oid: &Oid) -> Option<u32> {
        let mut current = self;
        loop {
            if let Some(lex) = current.bsearch(oid) {
                return lex.checked_add(current.num_commits_in_base);
            }
            current = current.base_graph.as_deref()?;
        }
    }

    pub fn oid_at_position(&self, pos: u32) -> Option<Oid> {
        let (layer, lex) = self.locate(pos)?;
        Some(layer.oid_at_lex(lex))
    }

    fn locate(&self, pos: u32) -> Option<(&CommitGraph, usize)> {
        let mut current = self;
        while pos < current.num_commits_in_base {
            current = current.base_graph.as_deref()?;
        }
        let lex = pos - current.num_commits_in_base;
        if lex >= current.num_commits {
            return None;
        }
        Some((current, lex as usize))
    }

    fn locate_layer(&self, pos: u32) -> Option<(&CommitGraph, usize)> {
        let mut current: Option<&CommitGraph> = Some(self);
        while let Some(layer) = current {
            if pos >= layer.num_commits_in_base && pos < layer.num_commits_in_base + layer.num_commits {
                return Some((layer, (pos - layer.num_commits_in_base) as usize));
            }
            current = layer.base_graph.as_deref();
        }
        None
    }

    pub fn parent_oid(&self, layer: &CommitGraph, pos: u32) -> std::result::Result<Option<Oid>, FillFailure> {
        if pos >= layer.num_commits_in_base + layer.num_commits {
            return Err(FillFailure::InvalidParent(pos));
        }
        let mut current = layer;
        while pos < current.num_commits_in_base {
            current = current.base_graph.as_deref().ok_or(FillFailure::InvalidCommitPosition)?;
        }
        let lex = (pos - current.num_commits_in_base) as usize;
        if lex >= current.num_commits as usize {
            return Err(FillFailure::InvalidCommitPosition);
        }
        Ok(Some(current.oid_at_lex(lex)))
    }

    fn read_generation_at(&self, layer: &CommitGraph, lex: usize, date: i64) -> std::result::Result<(u64, u32), FillFailure> {
        let width = graph_data_width(self.hash);
        let cdat = layer.commit_data + width * lex;
        let raw_generation = layer.be32(cdat + self.hash.raw_len() + 8) >> 2;
        if layer.read_generation_data {
            let gda = layer.generation_data.ok_or(FillFailure::InvalidCommitPosition)?;
            let offset = u64::from(layer.be32(gda + 4 * lex));
            if offset & CORRECTED_COMMIT_DATE_OFFSET_OVERFLOW != 0 {
                let Some(gdo) = layer.generation_data_overflow else {
                    return Err(FillFailure::MissingOverflowData);
                };
                let offset_pos = (offset ^ CORRECTED_COMMIT_DATE_OFFSET_OVERFLOW) as usize;
                if layer.generation_data_overflow_size / 8 <= offset_pos {
                    return Err(FillFailure::OverflowTooSmall);
                }
                let at = gdo + 8 * offset_pos;
                let bytes = &layer.data[at..at + 8];
                let value = u64::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7]]);
                Ok(((date as u64).wrapping_add(value), raw_generation))
            } else {
                Ok(((date as u64).wrapping_add(offset), raw_generation))
            }
        } else {
            Ok((u64::from(raw_generation), raw_generation))
        }
    }

    pub fn fill_commit(&self, oid: Oid, pos: u32) -> std::result::Result<GraphCommit, FillFailure> {
        let (layer, lex) = self.locate_layer(pos).ok_or(FillFailure::InvalidCommitPosition)?;
        let width = graph_data_width(self.hash);
        let cdat_at = layer.commit_data + width * lex;
        let cdat = &layer.data[cdat_at..cdat_at + width];
        let tree = Oid::from_raw(self.hash, &cdat[..self.hash.raw_len()]).ok_or(FillFailure::InvalidCommitPosition)?;
        let raw = self.hash.raw_len();
        let date_high = u64::from(u32::from_be_bytes([cdat[raw + 8], cdat[raw + 9], cdat[raw + 10], cdat[raw + 11]]) & 3);
        let date_low = u64::from(u32::from_be_bytes([cdat[raw + 12], cdat[raw + 13], cdat[raw + 14], cdat[raw + 15]]));
        let date = ((date_high << 32) | date_low) as i64;
        let (generation, raw_generation) = self.read_generation_at(layer, lex, date)?;
        let mut parents = Vec::new();
        let mut parent_positions = Vec::new();
        let edge1 = u32::from_be_bytes([cdat[raw], cdat[raw + 1], cdat[raw + 2], cdat[raw + 3]]);
        if edge1 == GRAPH_PARENT_NONE {
            return Ok(GraphCommit { oid, tree, parents, parent_positions, date, generation, raw_generation, graph_pos: pos });
        }
        let parent1 = self.parent_oid(layer, edge1)?.ok_or(FillFailure::InvalidParent(edge1))?;
        parents.push(parent1);
        parent_positions.push(edge1);
        let edge2 = u32::from_be_bytes([cdat[raw + 4], cdat[raw + 5], cdat[raw + 6], cdat[raw + 7]]);
        if edge2 == GRAPH_PARENT_NONE {
            return Ok(GraphCommit { oid, tree, parents, parent_positions, date, generation, raw_generation, graph_pos: pos });
        }
        if edge2 & GRAPH_EXTRA_EDGES_NEEDED == 0 {
            let parent = self.parent_oid(layer, edge2)?.ok_or(FillFailure::InvalidParent(edge2))?;
            parents.push(parent);
            parent_positions.push(edge2);
            return Ok(GraphCommit { oid, tree, parents, parent_positions, date, generation, raw_generation, graph_pos: pos });
        }
        let Some(edges) = layer.extra_edges else {
            return Err(FillFailure::ExtraEdgesOutOfBounds);
        };
        let mut data_pos = (edge2 & GRAPH_EDGE_LAST_MASK) as usize;
        loop {
            if layer.extra_edges_size / 4 <= data_pos {
                return Err(FillFailure::ExtraEdgesOutOfBounds);
            }
            let at = edges + 4 * data_pos;
            let edge = u32::from_be_bytes([layer.data[at], layer.data[at + 1], layer.data[at + 2], layer.data[at + 3]]);
            let parent_pos = edge & GRAPH_EDGE_LAST_MASK;
            let parent = self.parent_oid(layer, parent_pos)?.ok_or(FillFailure::InvalidParent(parent_pos))?;
            parents.push(parent);
            parent_positions.push(parent_pos);
            data_pos += 1;
            if edge & super::GRAPH_LAST_EDGE != 0 {
                break;
            }
        }
        Ok(GraphCommit { oid, tree, parents, parent_positions, date, generation, raw_generation, graph_pos: pos })
    }

    pub fn bloom_filter_at(&self, graph_pos: u32, notices: &Notices) -> Option<BloomFilterRef<'_>> {
        let mut current = self;
        while graph_pos < current.num_commits_in_base {
            current = current.base_graph.as_deref()?;
        }
        let indexes = current.bloom_indexes?;
        let data_at = current.bloom_data?;
        let settings = current.bloom_filter_settings.as_ref()?;
        let lex = (graph_pos - current.num_commits_in_base) as usize;
        let end_index = current.be32(indexes + 4 * lex);
        let start_index = if lex > 0 { current.be32(indexes + 4 * (lex - 1)) } else { 0 };
        let limit = (current.bloom_data_size - crate::bloom::BLOOM_DATA_CHUNK_HEADER_SIZE) as u64;
        if !check_bloom_offset(current, lex as u32, u64::from(end_index), limit, notices)
            || !check_bloom_offset(current, lex.wrapping_sub(1) as u32, u64::from(start_index), limit, notices)
        {
            return None;
        }
        if end_index < start_index {
            notices.warning(format!(
                "ignoring decreasing changed-path index offsets ({} > {}) for positions {} and {} of {}",
                start_index,
                end_index,
                lex.wrapping_sub(1),
                lex,
                current.filename.as_os_str().to_string_lossy()
            ));
            return None;
        }
        let start = crate::bloom::BLOOM_DATA_CHUNK_HEADER_SIZE + start_index as usize;
        let end = crate::bloom::BLOOM_DATA_CHUNK_HEADER_SIZE + end_index as usize;
        let data = &current.data[data_at + start..data_at + end];
        Some(BloomFilterRef { data, len: data.len(), version: settings.hash_version })
    }

    pub fn generation_numbers_enabled(&self) -> bool {
        if self.num_commits == 0 {
            return false;
        }
        let at = self.commit_data + self.hash.raw_len() + 8;
        self.be32(at) >> 2 != 0
    }

    pub fn corrected_commit_dates_enabled(&self) -> bool {
        self.num_commits != 0 && self.read_generation_data
    }

    pub fn get_bloom_filter_settings(&self) -> Option<&BloomFilterSettings> {
        let mut current = Some(self);
        while let Some(layer) = current {
            if let Some(settings) = &layer.bloom_filter_settings {
                return Some(settings);
            }
            current = layer.base_graph.as_deref();
        }
        None
    }

    pub fn chain_len(&self) -> usize {
        let mut count = 1;
        let mut current = self.base_graph.as_deref();
        while let Some(layer) = current {
            count += 1;
            current = layer.base_graph.as_deref();
        }
        count
    }

    pub fn chain_mut(&mut self, visit: &mut dyn FnMut(&mut CommitGraph)) {
        visit(self);
        if let Some(base) = &mut self.base_graph {
            base.chain_mut(visit);
        }
    }
}

fn check_bloom_offset(g: &CommitGraph, pos: u32, offset: u64, limit: u64, notices: &Notices) -> bool {
    if offset <= limit {
        return true;
    }
    notices.warning(format!(
        "ignoring out-of-range offset ({}) for changed-path filter at pos {} of {} (chunk size: {})",
        offset,
        pos,
        g.filename.as_os_str().to_string_lossy(),
        g.bloom_data_size
    ));
    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FillFailure {
    InvalidParent(u32),
    InvalidCommitPosition,
    ExtraEdgesOutOfBounds,
    MissingOverflowData,
    OverflowTooSmall,
}

impl FillFailure {
    pub fn into_error(self) -> Error {
        match self {
            Self::InvalidParent(pos) => Error::fatal(format!("invalid parent position {pos}")),
            Self::InvalidCommitPosition => Error::fatal("invalid commit position. commit-graph is likely corrupt"),
            Self::ExtraEdgesOutOfBounds => Error::fatal("commit-graph extra-edges pointer out of bounds"),
            Self::MissingOverflowData => {
                Error::fatal("commit-graph requires overflow generation data but has none")
            }
            Self::OverflowTooSmall => Error::fatal("commit-graph overflow generation data is too small"),
        }
    }
}

pub fn compatibility(
    repository: &Repository,
    environment: &Environment,
    check_replace_refs: bool,
    refs: Option<&crate::refs::Refs>,
) -> Compatibility {
    if check_replace_refs
        && let Some(refs) = refs
        && super::replace_refs_present(environment, refs, &repository.config)
    {
        return Compatibility::ReplaceRefs;
    }
    let graft = match environment.get("GIT_GRAFT_FILE") {
        Some(path) if path.is_empty() => None,
        Some(path) => Some(repository.common_dir.join(path)),
        None => Some(repository.common_dir.join("info/grafts")),
    };
    if let Some(path) = graft
        && std::fs::metadata(&path).is_ok_and(|metadata| metadata.len() > 0)
    {
        return Compatibility::Grafts;
    }
    let shallow = match environment.get("GIT_SHALLOW_FILE") {
        Some(path) if path.is_empty() => None,
        Some(path) => Some(repository.common_dir.join(path)),
        None => Some(repository.common_dir.join("shallow")),
    };
    if let Some(path) = shallow
        && std::fs::metadata(&path).is_ok()
    {
        return Compatibility::Shallow;
    }
    Compatibility::Compatible
}

pub fn read_table_of_contents(
    data: &[u8],
    hash: HashKind,
    toc_offset: usize,
    toc_length: usize,
    expected_alignment: u64,
    notices: &Notices,
) -> Option<Vec<Chunk>> {
    let mut chunks: Vec<Chunk> = Vec::with_capacity(toc_length);
    let mut at = toc_offset;
    let raw = hash.raw_len();
    if data.len() < raw {
        return None;
    }
    let end_limit = data.len() - raw;
    for _ in 0..toc_length {
        if at + 12 > data.len() {
            return None;
        }
        let id = u32::from_be_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]);
        let offset = u64::from_be_bytes([
            data[at + 4],
            data[at + 5],
            data[at + 6],
            data[at + 7],
            data[at + 8],
            data[at + 9],
            data[at + 10],
            data[at + 11],
        ]);
        if id == 0 {
            notices.error("terminating chunk id appears earlier than expected");
            return None;
        }
        if !offset.is_multiple_of(expected_alignment) {
            notices.error(format!(
                "chunk id {id:x} not {expected_alignment}-byte aligned"
            ));
            return None;
        }
        let next_at = at + 12;
        let next = if next_at + 12 <= data.len() {
            let at4 = next_at + 4;
            u64::from_be_bytes([
                data[at4],
                data[at4 + 1],
                data[at4 + 2],
                data[at4 + 3],
                data[at4 + 4],
                data[at4 + 5],
                data[at4 + 6],
                data[at4 + 7],
            ])
        } else {
            0
        };
        if next < offset || next > end_limit as u64 {
            notices.error(format!("improper chunk offset(s) {offset:x} and {next:x}"));
            return None;
        }
        if chunks.iter().any(|chunk| chunk.id == id) {
            notices.error(format!("duplicate chunk ID {id:x} found"));
            return None;
        }
        chunks.push(Chunk {
            id,
            offset: offset as usize,
            size: (next - offset) as usize,
        });
        at += 12;
    }
    if at + 12 <= data.len() {
        let id = u32::from_be_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]);
        if id != 0 {
            notices.error(format!("final chunk has non-zero id {id:x}"));
            return None;
        }
    }
    Some(chunks)
}

pub fn parse_graph(
    data: Vec<u8>,
    dir: PathBuf,
    filename: PathBuf,
    hash: HashKind,
    settings: &ReaderSettings,
    notices: &Notices,
) -> Option<CommitGraph> {
    if data.len() < graph_min_size(hash) {
        return None;
    }
    let signature = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
    if signature != GRAPH_SIGNATURE {
        notices.error(format!(
            "commit-graph signature {signature:X} does not match signature {GRAPH_SIGNATURE:X}"
        ));
        return None;
    }
    let version = data[4];
    if version != GRAPH_VERSION {
        notices.error(format!("commit-graph version {version:X} does not match version {GRAPH_VERSION:X}"));
        return None;
    }
    let hash_version = data[5];
    let expected_hash = oid_version(hash);
    if hash_version != expected_hash {
        notices.error(format!(
            "commit-graph hash version {hash_version:X} does not match version {expected_hash:X}"
        ));
        return None;
    }
    let num_chunks = data[6];
    let raw = hash.raw_len();
    if data.len() < GRAPH_HEADER_SIZE + (usize::from(num_chunks) + 1) * 12 + GRAPH_FANOUT_SIZE + raw {
        notices.error(format!("commit-graph file is too small to hold {num_chunks} chunks"));
        return None;
    }
    let chunks = read_table_of_contents(&data, hash, GRAPH_HEADER_SIZE, usize::from(num_chunks), 1, notices)?;
    let chunk = |id: u32| chunks.iter().find(|chunk| chunk.id == id).cloned();

    let fanout = chunk(CHUNK_OID_FANOUT);
    let Some(fanout) = fanout else {
        notices.error("commit-graph required OID fanout chunk missing or corrupted");
        return None;
    };
    if fanout.size != GRAPH_FANOUT_SIZE {
        notices.error("commit-graph oid fanout chunk is wrong size");
        notices.error("commit-graph required OID fanout chunk missing or corrupted");
        return None;
    }
    let fanout_value = |bucket: usize| -> u32 {
        let at = fanout.offset + 4 * bucket;
        u32::from_be_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]])
    };
    let num_commits = fanout_value(255);
    for i in 0..255 {
        if fanout_value(i) > fanout_value(i + 1) {
            notices.error("commit-graph fanout values out of order");
            notices.error("commit-graph required OID fanout chunk missing or corrupted");
            return None;
        }
    }
    let oid_lookup = chunk(CHUNK_OID_LOOKUP);
    let Some(oid_lookup) = oid_lookup else {
        notices.error("commit-graph required OID lookup chunk missing or corrupted");
        return None;
    };
    if oid_lookup.size / raw != num_commits as usize {
        notices.error("commit-graph OID lookup chunk is the wrong size");
        notices.error("commit-graph required OID lookup chunk missing or corrupted");
        return None;
    }
    let commit_data = chunk(CHUNK_COMMIT_DATA);
    let Some(commit_data) = commit_data else {
        notices.error("commit-graph required commit data chunk missing or corrupted");
        return None;
    };
    if commit_data.size / (raw + 16) != num_commits as usize {
        notices.error("commit-graph commit data chunk is wrong size");
        notices.error("commit-graph required commit data chunk missing or corrupted");
        return None;
    }
    let extra_edges = chunk(CHUNK_EXTRA_EDGES);
    let base_graphs = chunk(CHUNK_BASE);
    let mut generation_data = None;
    let mut generation_data_overflow = None;
    let mut read_generation_data = false;
    if settings.generation_version >= 2 {
        if let Some(gda) = chunk(CHUNK_GENERATION_DATA) {
            if gda.size / 4 == num_commits as usize {
                generation_data = Some(gda.offset);
                read_generation_data = true;
            } else {
                notices.error("commit-graph generations chunk is wrong size");
            }
        }
        generation_data_overflow = chunk(CHUNK_GENERATION_DATA_OVERFLOW).map(|chunk| chunk.offset);
    }
    let mut bloom_indexes = None;
    let mut bloom_data = None;
    let mut bloom_filter_settings = None;
    if settings.changed_paths_version != 0 {
        if let Some(bidx) = chunk(CHUNK_BLOOM_INDEXES) {
            if bidx.size / 4 == num_commits as usize {
                bloom_indexes = Some(bidx.offset);
            } else {
                notices.warning("commit-graph changed-path index chunk is too small");
            }
        }
        if let Some(bdat) = chunk(CHUNK_BLOOM_DATA) {
            if bdat.size < crate::bloom::BLOOM_DATA_CHUNK_HEADER_SIZE {
                notices.warning(format!(
                    "ignoring too-small changed-path chunk ({} < {}) in commit-graph file",
                    bdat.size,
                    crate::bloom::BLOOM_DATA_CHUNK_HEADER_SIZE
                ));
            } else {
                let at = bdat.offset;
                let be32 = |offset: usize| {
                    u32::from_be_bytes([data[offset], data[offset + 1], data[offset + 2], data[offset + 3]])
                };
                bloom_filter_settings = Some(BloomFilterSettings {
                    hash_version: be32(at),
                    num_hashes: be32(at + 4),
                    bits_per_entry: be32(at + 8),
                    max_changed_paths: crate::bloom::DEFAULT_BLOOM_MAX_CHANGES,
                });
                bloom_data = Some(at);
            }
        }
    }
    if bloom_indexes.is_none() || bloom_data.is_none() {
        bloom_indexes = None;
        bloom_data = None;
        bloom_filter_settings = None;
    }
    let oid = Oid::from_raw(hash, &data[data.len() - raw..])?;
    let bloom_data_size = chunk(CHUNK_BLOOM_DATA).map_or(0, |chunk| chunk.size);
    let generation_data_overflow_size = chunk(CHUNK_GENERATION_DATA_OVERFLOW).map_or(0, |chunk| chunk.size);
    let extra_edges_offset = extra_edges.as_ref().map(|chunk| chunk.offset);
    let extra_edges_size = extra_edges.map_or(0, |chunk| chunk.size);
    let base_graphs_offset = base_graphs.as_ref().map(|chunk| chunk.offset);
    let base_graphs_size = base_graphs.map_or(0, |chunk| chunk.size);
    Some(CommitGraph {
        data,
        hash,
        dir,
        filename,
        oid,
        num_chunks,
        num_commits,
        num_commits_in_base: 0,
        read_generation_data,
        bloom_filter_settings,
        base_graph: None,
        oid_fanout: fanout.offset,
        oid_lookup: oid_lookup.offset,
        commit_data: commit_data.offset,
        generation_data,
        generation_data_overflow,
        generation_data_overflow_size,
        extra_edges: extra_edges_offset,
        extra_edges_size,
        bloom_indexes,
        bloom_data,
        bloom_data_size,
        base_graphs: base_graphs_offset,
        base_graphs_size,
    })
}

pub fn open_and_load_one(
    dir: &Path,
    filename: &Path,
    hash: HashKind,
    settings: &ReaderSettings,
    notices: &Notices,
) -> io::Result<Option<CommitGraph>> {
    let mut file = File::open(filename)?;
    let mut data = Vec::new();
    file.read_to_end(&mut data)?;
    if data.len() < graph_min_size(hash) {
        notices.error("commit-graph file is too small");
        return Ok(None);
    }
    Ok(parse_graph(
        data,
        dir.to_owned(),
        filename.to_owned(),
        hash,
        settings,
        notices,
    ))
}

pub fn load_one(
    dir: &Path,
    filename: &Path,
    hash: HashKind,
    settings: &ReaderSettings,
    notices: &Notices,
) -> Option<CommitGraph> {
    open_and_load_one(dir, filename, hash, settings, notices).ok().flatten()
}

pub struct ChainLoad {
    pub graph: Option<CommitGraph>,
    pub incomplete: bool,
}

pub fn load_chain(
    data: &[u8],
    object_dirs: &[PathBuf],
    hash: HashKind,
    settings: &ReaderSettings,
    notices: &Notices,
) -> ChainLoad {
    let hex_len = hash.hex_len();
    let count = data.len() / (hex_len + 1);
    let mut oids: Vec<Oid> = Vec::with_capacity(count);
    let mut graph_chain: Option<CommitGraph> = None;
    let mut valid = true;
    let mut at = 0usize;
    for _ in 0..count {
        if at >= data.len() {
            break;
        }
        let end = data[at..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(data.len(), |offset| at + offset);
        let line = &data[at..end];
        at = if end < data.len() { end + 1 } else { data.len() };
        let Some(oid) = Oid::from_hex(hash, line) else {
            notices.warning(format!(
                "invalid commit-graph chain: line '{}' not a hash",
                String::from_utf8_lossy(line)
            ));
            valid = false;
            break;
        };
        let index = oids.len();
        oids.push(oid);
        valid = false;
        let mut name = b"graph-".to_vec();
        name.extend_from_slice(line);
        name.extend_from_slice(b".graph");
        for dir in object_dirs {
            let filename = dir.join("info").join("commit-graphs").join(OsStr::from_bytes(&name));
            let Some(graph) = load_one(dir, &filename, hash, settings, notices) else { continue };
            if let Some(next) = add_graph_to_chain(graph, &mut graph_chain, &oids, index, notices) {
                graph_chain = Some(next);
                valid = true;
            }
            break;
        }
        if !valid {
            notices.warning("unable to find all commit-graph files");
            break;
        }
    }
    if let Some(root) = graph_chain.as_mut() {
        validate_mixed_generation_chain(root);
        let mut bloom = None;
        root.validate_bloom_settings(&mut bloom, notices);
    }
    ChainLoad { graph: graph_chain, incomplete: !valid }
}

fn add_graph_to_chain(
    mut g: CommitGraph,
    chain: &mut Option<CommitGraph>,
    oids: &[Oid],
    n: usize,
    notices: &Notices,
) -> Option<CommitGraph> {
    if n > 0 && g.base_graphs.is_none() {
        notices.warning("commit-graph has no base graphs chunk");
        return None;
    }
    let raw = g.hash.raw_len();
    if g.base_graphs_size / raw < n {
        notices.warning("commit-graph base graphs chunk is too small");
        return None;
    }
    if n > 0 {
        let Some(base_at) = g.base_graphs else {
            notices.warning("commit-graph has no base graphs chunk");
            return None;
        };
        let mut remaining = n;
        let mut current = chain.as_ref();
        while remaining > 0 {
            remaining -= 1;
            let Some(cur) = current else {
                notices.warning("commit-graph chain does not match");
                return None;
            };
            let data_at = base_at + raw * remaining;
            if oids[remaining] != cur.oid || &g.data[data_at..data_at + raw] != oids[remaining].as_raw() {
                notices.warning("commit-graph chain does not match");
                return None;
            }
            current = cur.base_graph.as_deref();
        }
    }
    if let Some(previous) = chain.take() {
        let Some(total) = previous.num_commits.checked_add(previous.num_commits_in_base) else {
            notices.warning(format!(
                "commit count in base graph too high: {}",
                previous.num_commits_in_base
            ));
            *chain = Some(previous);
            return None;
        };
        g.num_commits_in_base = total;
        g.base_graph = Some(Box::new(previous));
    }
    Some(g)
}

impl CommitGraph {
    fn all_read_generation_data(&self) -> bool {
        self.read_generation_data
            && self
                .base_graph
                .as_deref()
                .is_none_or(CommitGraph::all_read_generation_data)
    }

    fn clear_read_generation_data(&mut self) {
        self.read_generation_data = false;
        if let Some(base) = &mut self.base_graph {
            base.clear_read_generation_data();
        }
    }

    fn validate_bloom_settings(&mut self, seen: &mut Option<BloomFilterSettings>, notices: &Notices) {
        if let Some(settings) = self.bloom_filter_settings {
            match seen {
                None => *seen = Some(settings),
                Some(previous)
                    if previous.bits_per_entry != settings.bits_per_entry
                        || previous.num_hashes != settings.num_hashes
                        || previous.hash_version != settings.hash_version =>
                {
                    notices.warning(format!(
                        "disabling Bloom filters for commit-graph layer '{}' due to incompatible settings",
                        self.oid
                    ));
                    self.bloom_indexes = None;
                    self.bloom_data = None;
                    self.bloom_filter_settings = None;
                }
                Some(_) => {}
            }
        }
        if let Some(base) = &mut self.base_graph {
            base.validate_bloom_settings(seen, notices);
        }
    }
}

pub(crate) fn validate_mixed_generation_chain(root: &mut CommitGraph) {
    if !root.all_read_generation_data() {
        root.clear_read_generation_data();
    }
}

pub fn read_chain_from_dir(
    dir: &Path,
    object_dirs: &[PathBuf],
    hash: HashKind,
    settings: &ReaderSettings,
    notices: &Notices,
) -> Option<CommitGraph> {
    let path = commit_graph_chain_filename(dir);
    let Ok(mut file) = File::open(&path) else { return None };
    let mut data = Vec::new();
    if file.read_to_end(&mut data).is_err() {
        return None;
    }
    if data.len() < hash.hex_len() {
        if !data.is_empty() {
            notices.warning("commit-graph chain file too small");
        }
        return None;
    }
    load_chain(&data, object_dirs, hash, settings, notices).graph
}

pub fn read_graph_one(
    dir: &Path,
    object_dirs: &[PathBuf],
    hash: HashKind,
    settings: &ReaderSettings,
    notices: &Notices,
) -> Option<CommitGraph> {
    let graph_name = commit_graph_filename(dir);
    if let Some(graph) = load_one(dir, &graph_name, hash, settings, notices) {
        return Some(graph);
    }
    read_chain_from_dir(dir, object_dirs, hash, settings, notices)
}

pub struct VerifyOpen {
    pub graph: Option<CommitGraph>,
    pub opened: bool,
    pub incomplete: bool,
}

pub fn open_for_verify(
    dir: &Path,
    object_dirs: &[PathBuf],
    hash: HashKind,
    settings: &ReaderSettings,
    notices: &Notices,
) -> Result<VerifyOpen> {
    let graph_name = commit_graph_filename(dir);
    match File::open(&graph_name) {
        Ok(mut file) => {
            let mut data = Vec::new();
            file.read_to_end(&mut data).map_err(|error| Error::io("Could not open commit-graph", &graph_name, &error))?;
            if data.len() < graph_min_size(hash) {
                notices.error("commit-graph file is too small");
                return Ok(VerifyOpen { graph: None, opened: true, incomplete: false });
            }
            let graph = parse_graph(data, dir.to_owned(), graph_name, hash, settings, notices);
            return Ok(VerifyOpen { graph, opened: true, incomplete: false });
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(Error::io("Could not open commit-graph", &graph_name, &error)),
    }
    let chain_name = commit_graph_chain_filename(dir);
    match File::open(&chain_name) {
        Ok(mut file) => {
            let mut data = Vec::new();
            file.read_to_end(&mut data)
                .map_err(|error| Error::io("could not open commit-graph chain", &chain_name, &error))?;
            if data.len() < hash.hex_len() {
                if data.is_empty() {
                    return Ok(VerifyOpen { graph: None, opened: false, incomplete: false });
                }
                notices.warning("commit-graph chain file too small");
                let mut text = b"could not open commit-graph chain '".to_vec();
                text.extend_from_slice(chain_name.as_os_str().as_bytes());
                text.extend_from_slice(b"': Invalid argument");
                return Err(Error::Fatal(text));
            }
            let loaded = load_chain(&data, object_dirs, hash, settings, notices);
            Ok(VerifyOpen { graph: loaded.graph, opened: true, incomplete: loaded.incomplete })
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Ok(VerifyOpen { graph: None, opened: false, incomplete: false })
        }
        Err(error) => Err(Error::io("could not open commit-graph chain", &chain_name, &error)),
    }
}

pub(crate) fn parse_commit_headers_strict(
    hash: HashKind,
    oid: &Oid,
    data: &[u8],
) -> Result<crate::commit_object::Headers> {
    let tree_len = 5 + hash.hex_len();
    if data.len() <= tree_len + 1 || !data.starts_with(b"tree ") || data[tree_len] != b'\n' {
        return Err(Error::fatal(format!("bogus commit object {oid}")));
    }
    crate::commit_object::Headers::parse(oid, data)
}

impl CommitGraph {
    pub(crate) fn has_generation_data_chunk(&self) -> bool {
        self.generation_data.is_some()
    }

    pub(crate) fn layer_at_depth(&self, depth: usize) -> Option<&CommitGraph> {
        let mut current = self;
        for _ in 0..depth {
            current = current.base_graph.as_deref()?;
        }
        Some(current)
    }
}
