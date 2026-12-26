use std::collections::HashMap;
use std::io::Write;

use crate::commit_object::Headers;
use crate::environment::Environment;
use crate::object::ObjectKind;
use crate::odb::{Notices, Odb, ReadError};
use crate::oid::Oid;
use crate::progress::Progress;
use crate::{Error, Result};

use super::file::{CommitGraph, FillFailure, GraphCommit};
use super::file::parse_commit_headers_strict;
use super::{GENERATION_NUMBER_INFINITY, GENERATION_NUMBER_V1_MAX, hash_bytes};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VerifyFlags {
    pub shallow: bool,
    pub progress: bool,
}

struct Filled {
    commits: HashMap<Oid, GraphCommit>,
    positions: HashMap<Oid, u32>,
}

impl Filled {
    fn new() -> Self {
        Self { commits: HashMap::new(), positions: HashMap::new() }
    }
}

fn fill_one(
    root: &CommitGraph,
    filled: &mut Filled,
    oid: &Oid,
    notices: &Notices,
) -> Result<Option<GraphCommit>> {
    if let Some(commit) = filled.commits.get(oid) {
        return Ok(Some(commit.clone()));
    }
    let pos = match filled.positions.get(oid).copied().or_else(|| root.find_position(oid)) {
        Some(pos) => pos,
        None => return Ok(None),
    };
    match root.fill_commit(*oid, pos) {
        Ok(commit) => {
            filled.positions.insert(*oid, pos);
            for (parent, parent_pos) in commit.parents.iter().zip(commit.parent_positions.iter()) {
                filled.positions.insert(*parent, *parent_pos);
            }
            filled.commits.insert(*oid, commit.clone());
            Ok(Some(commit))
        }
        Err(FillFailure::ExtraEdgesOutOfBounds) => {
            notices.error("commit-graph extra-edges pointer out of bounds");
            Ok(None)
        }
        Err(other) => Err(other.into_error()),
    }
}

fn parse_odb_commit(odb: &Odb, oid: &Oid, notices: &Notices) -> Result<Option<Headers>> {
    let object = match odb.read(oid) {
        Ok(Some(object)) => object,
        Ok(None) => {
            notices.error(format!("Could not read {oid}"));
            return Ok(None);
        }
        Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
        Err(ReadError::Failed(error)) => {
            notices.report(error);
            return Ok(None);
        }
    };
    if object.kind != ObjectKind::Commit {
        notices.error(format!("Object {oid} not a commit"));
        return Ok(None);
    }
    match parse_commit_headers_strict(odb.hash(), oid, &object.data) {
        Ok(headers) => Ok(Some(headers)),
        Err(Error::Fatal(text)) => {
            notices.error(text);
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn report(notices: &Notices, text: Vec<u8>, error: &mut u32) {
    *error |= 1;
    notices.push(crate::odb::Notice::Plain(text));
}

#[allow(clippy::too_many_arguments)]
fn verify_one(
    layer: &CommitGraph,
    root: &CommitGraph,
    odb: &Odb,
    filled: &mut Filled,
    notices: &Notices,
    progress: &mut Option<Progress>,
    stderr: &mut dyn Write,
    seen: &mut u64,
) -> Result<u32> {
    let mut error = 0u32;
    if !checksum_valid(layer) {
        report(
            notices,
            b"the commit-graph file has incorrect checksum and is likely corrupt".to_vec(),
            &mut error,
        );
        error = 2;
    }
    let mut prev_oid: Option<Oid> = None;
    let mut cur_fanout_pos = 0usize;
    for i in 0..layer.num_commits as usize {
        let cur_oid = layer.oid_at_lex(i);
        if let Some(prev) = prev_oid
            && prev.as_raw() >= cur_oid.as_raw()
        {
            report(
                notices,
                format!("commit-graph has incorrect OID order: {prev} then {cur_oid}").into_bytes(),
                &mut error,
            );
        }
        prev_oid = Some(cur_oid);
        while usize::from(cur_oid.as_raw()[0]) > cur_fanout_pos {
            let fanout_value = layer.fanout(cur_fanout_pos);
            if i != fanout_value as usize {
                report(
                    notices,
                    format!(
                        "commit-graph has incorrect fanout value: fanout[{cur_fanout_pos}] = {fanout_value} != {i}"
                    )
                    .into_bytes(),
                    &mut error,
                );
            }
            cur_fanout_pos += 1;
        }
        if fill_one(root, filled, &cur_oid, notices)?.is_none() {
            report(
                notices,
                format!("failed to parse commit {cur_oid} from commit-graph").into_bytes(),
                &mut error,
            );
        }
    }
    while cur_fanout_pos < 256 {
        let fanout_value = layer.fanout(cur_fanout_pos);
        if layer.num_commits != fanout_value {
            report(
                notices,
                format!(
                    "commit-graph has incorrect fanout value: fanout[{cur_fanout_pos}] = {fanout_value} != {}",
                    layer.num_commits
                )
                .into_bytes(),
                &mut error,
            );
        }
        cur_fanout_pos += 1;
    }
    if error & !2 != 0 {
        return Ok(error);
    }
    let mut seen_gen_zero: Option<Oid> = None;
    let mut seen_gen_non_zero: Option<Oid> = None;
    for i in 0..layer.num_commits as usize {
        if let Some(progress) = progress.as_mut() {
            *seen += 1;
            progress.update(stderr, *seen);
        }
        let cur_oid = layer.oid_at_lex(i);
        let graph_commit = match filled.commits.get(&cur_oid).cloned() {
            Some(commit) => commit,
            None => {
                report(
                    notices,
                    format!("failed to parse commit {cur_oid} from commit-graph").into_bytes(),
                    &mut error,
                );
                continue;
            }
        };
        let Some(odb_commit) = parse_odb_commit(odb, &cur_oid, notices)? else {
            report(
                notices,
                format!("failed to parse commit {cur_oid} from object database for commit-graph")
                    .into_bytes(),
                &mut error,
            );
            continue;
        };
        if graph_commit.tree != odb_commit.tree {
            report(
                notices,
                format!(
                    "root tree OID for commit {cur_oid} in commit-graph is {} != {}",
                    graph_commit.tree, odb_commit.tree
                )
                .into_bytes(),
                &mut error,
            );
        }
        let mut max_generation = 0u64;
        let mut graph_index = 0usize;
        while graph_index < graph_commit.parents.len() {
            let parent_oid = graph_commit.parents[graph_index];
            if graph_index >= odb_commit.parents.len() {
                report(
                    notices,
                    format!("commit-graph parent list for commit {cur_oid} is too long").into_bytes(),
                    &mut error,
                );
                break;
            }
            let parent_commit = fill_one(root, filled, &parent_oid, notices)?;
            if parent_oid != odb_commit.parents[graph_index] {
                report(
                    notices,
                    format!(
                        "commit-graph parent for {cur_oid} is {parent_oid} != {}",
                        odb_commit.parents[graph_index]
                    )
                    .into_bytes(),
                    &mut error,
                );
            }
            let generation = parent_commit.map_or(GENERATION_NUMBER_INFINITY, |commit| commit.generation);
            if generation > max_generation {
                max_generation = generation;
            }
            graph_index += 1;
        }
        if graph_index < odb_commit.parents.len() {
            report(
                notices,
                format!("commit-graph parent list for commit {cur_oid} terminates early").into_bytes(),
                &mut error,
            );
        }
        if graph_commit.generation != 0 {
            seen_gen_non_zero = Some(cur_oid);
        } else {
            seen_gen_zero = Some(cur_oid);
        }
        if seen_gen_zero.is_some() {
            continue;
        }
        if !layer.read_generation_data && max_generation == GENERATION_NUMBER_V1_MAX {
            max_generation -= 1;
        }
        let generation = graph_commit.generation;
        let needed = max_generation.saturating_add(1);
        if generation < needed {
            report(
                notices,
                format!("commit-graph generation for commit {cur_oid} is {generation} < {needed}").into_bytes(),
                &mut error,
            );
        }
        if graph_commit.date != odb_commit.date {
            report(
                notices,
                format!(
                    "commit date for commit {cur_oid} in commit-graph is {} != {}",
                    graph_commit.date as u64, odb_commit.date as u64
                )
                .into_bytes(),
                &mut error,
            );
        }
    }
    if let (Some(zero), Some(non_zero)) = (seen_gen_zero, seen_gen_non_zero) {
        report(
            notices,
            format!(
                "commit-graph has both zero and non-zero generations (e.g., commits '{zero}' and '{non_zero}')"
            )
            .into_bytes(),
            &mut error,
        );
    }
    Ok(error)
}

fn checksum_valid(graph: &CommitGraph) -> bool {
    let raw = graph.hash.raw_len();
    if graph.data.len() < raw {
        return false;
    }
    let body = &graph.data[..graph.data.len() - raw];
    let trailer = &graph.data[graph.data.len() - raw..];
    match hash_bytes(graph.hash, body) {
        Some(oid) => oid.as_raw() == trailer,
        None => false,
    }
}

pub fn verify(
    graph: &CommitGraph,
    flags: VerifyFlags,
    odb: &Odb,
    environment: &Environment,
    notices: &Notices,
    stderr: &mut dyn Write,
) -> Result<u8> {
    let mut progress = if flags.progress {
        let total = u64::from(graph.num_commits)
            + if flags.shallow { 0 } else { u64::from(graph.num_commits_in_base) };
        Some(Progress::start(environment, "Verifying commits in commit graph", Some(total)))
    } else {
        None
    };
    let mut filled = Filled::new();
    let mut seen = 0u64;
    let mut local_error = 0u32;
    let mut current = Some(graph);
    while let Some(layer) = current {
        local_error |= verify_one(
            layer,
            graph,
            odb,
            &mut filled,
            notices,
            &mut progress,
            stderr,
            &mut seen,
        )?;
        if flags.shallow {
            break;
        }
        current = layer.base_graph.as_deref();
    }
    if let Some(progress) = progress {
        progress.stop(stderr);
    }
    Ok(u8::try_from(local_error).unwrap_or(1))
}
