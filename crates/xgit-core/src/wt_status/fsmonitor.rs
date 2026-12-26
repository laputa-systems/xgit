//! The file system monitor hook and the valid-entry bitmap of the `FSMN` extension.

use std::collections::HashSet;
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::parse_bool;
use crate::environment::Environment;
use crate::index::{Index, Stage};
use crate::odb::Odb;
use crate::repository::Repository;
use crate::run_command::{ChildProcess, Stream};
use crate::trace2;
use crate::tree::Mode;
use crate::Result;

use super::Status;

fn now_token() -> Vec<u8> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    nanos.to_string().into_bytes()
}

fn read_u32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

pub(super) fn parse_token_and_bitmap(data: &[u8]) -> Option<(Vec<u8>, Vec<usize>)> {
    if data.len() < 8 {
        return None;
    }
    let (token, rest) = match read_u32(data, 0)? {
        1 => {
            let raw = data.get(4..12)?;
            let mut value = 0u64;
            for byte in raw {
                value = (value << 8) | u64::from(*byte);
            }
            (value.to_string().into_bytes(), data.get(12..)?)
        }
        2 => {
            let rest = data.get(4..)?;
            let end = rest.iter().position(|&b| b == 0)?;
            (rest[..end].to_vec(), rest.get(end + 1..)?)
        }
        _ => return None,
    };
    if rest.len() < 4 {
        return None;
    }
    let size = read_u32(rest, 0)? as usize;
    let bitmap = rest.get(4..4 + size)?;
    let bits = parse_ewah(bitmap)?;
    Some((token, bits))
}

fn parse_ewah(data: &[u8]) -> Option<Vec<usize>> {
    let bit_size = read_u32(data, 0)? as usize;
    let word_count = read_u32(data, 4)? as usize;
    let words_start = 8usize;
    let words_bytes = word_count.checked_mul(8)?;
    let words_end = words_start.checked_add(words_bytes)?;
    data.get(words_start..words_end)?;
    let mut words = Vec::with_capacity(word_count);
    for chunk in data[words_start..words_end].as_chunks::<8>().0 {
        words.push(u64::from_be_bytes(*chunk));
    }
    let mut set = Vec::new();
    let mut pos = 0usize;
    let mut pointer = 0usize;
    while pointer < words.len() && pos < bit_size {
        let rlw = words[pointer];
        let run_bit = rlw & 1 != 0;
        let running_len = ((rlw >> 1) & 0xffff_ffff) as usize;
        let literal_words = (rlw >> 33) as usize;
        if run_bit {
            for _ in 0..running_len * 64 {
                if pos < bit_size {
                    set.push(pos);
                }
                pos += 1;
            }
        } else {
            pos += running_len * 64;
        }
        pointer += 1;
        for _ in 0..literal_words {
            let word = *words.get(pointer)?;
            for bit in 0..64usize {
                if word & (1u64 << bit) != 0 && pos < bit_size {
                    set.push(pos);
                }
                pos += 1;
            }
            pointer += 1;
        }
    }
    Some(set)
}

/// Encodes the set bits as an EWAH bitmap, in the form `ewah_serialize_to` writes.
pub(super) fn encode_ewah(bits: &[usize]) -> Vec<u8> {
    let mut set = bits.to_vec();
    set.sort_unstable();
    set.dedup();
    let bit_size = set.last().map_or(0, |&last| last + 1);
    let data_words = bit_size.div_ceil(64);
    let mut words = vec![0u64; data_words];
    for &bit in &set {
        words[bit / 64] |= 1u64 << (bit % 64);
    }
    let mut buffer: Vec<u64> = vec![0u64];
    let mut rlw_position = 0usize;
    let mut at = 0usize;
    while at < words.len() {
        let zero = words[at] == 0;
        let start = at;
        while at < words.len() && (words[at] == 0) == zero {
            at += 1;
        }
        let mut remaining = at - start;
        let mut from = start;
        while remaining > 0 {
            if zero {
                let chunk = remaining.min(1usize << 32);
                buffer.push((chunk as u64) << 1);
                rlw_position = buffer.len() - 1;
                remaining -= chunk;
            } else {
                let chunk = remaining.min(1usize << 31);
                buffer.push((chunk as u64) << 33);
                rlw_position = buffer.len() - 1;
                buffer.extend_from_slice(&words[from..from + chunk]);
                from += chunk;
                remaining -= chunk;
            }
        }
    }
    let mut out = Vec::with_capacity(16 + buffer.len() * 8);
    out.extend_from_slice(&(bit_size as u32).to_be_bytes());
    out.extend_from_slice(&(buffer.len() as u32).to_be_bytes());
    for word in &buffer {
        out.extend_from_slice(&word.to_be_bytes());
    }
    out.extend_from_slice(&(rlw_position as u32).to_be_bytes());
    out
}

/// Whether `core.fsmonitor` asks for a file system monitor.
pub fn enabled(repository: &Repository, environment: &Environment) -> bool {
    let Some(entry) = repository.config.get("core.fsmonitor") else {
        return environment.get("GIT_TEST_FSMONITOR").is_some_and(|value| !value.is_empty());
    };
    match entry.value.as_deref().and_then(parse_bool) {
        Some(flag) => flag,
        None => entry
            .value
            .as_deref()
            .is_some_and(|value| !value.is_empty() && !value.eq_ignore_ascii_case(b"false")),
    }
}

fn hook_path(repository: &Repository, environment: &Environment) -> Result<Option<PathBuf>> {
    let Some(entry) = repository.config.get("core.fsmonitor") else { return Ok(None) };
    let Some(value) = entry.value.as_deref() else { return Ok(None) };
    if parse_bool(value).is_some() || value.is_empty() {
        return Ok(None);
    }
    entry.path(environment)
}

fn run_hook(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    path: &std::path::Path,
    version: &str,
    token: &[u8],
) -> (i32, Vec<u8>) {
    let arguments = vec![
        OsString::from(path.as_os_str()),
        OsString::from(version),
        OsString::from(std::ffi::OsStr::from_bytes(token)),
    ];
    let mut process = ChildProcess::new(environment, arguments);
    process.shell = true;
    process.directory = repository.work_tree.as_deref();
    process.stdin = Stream::Null;
    process.stdout = Stream::Pipe;
    process.stderr = Stream::Inherit;
    let region = trace2::Region::new("fsm_hook", "query", None);
    trace2::region_enter(&region);
    let result = match process.start(odb.notices()) {
        Ok(mut running) => {
            let exchange = running.exchange(b"");
            let code = running.finish();
            if code == 0 {
                trace2::data_integer("fsm_hook", None, "query/response-length", exchange.output.len() as i64);
            } else {
                trace2::data_integer("fsm_hook", None, "query/failed", i64::from(code));
            }
            (code, exchange.output)
        }
        Err(_) => {
            trace2::data_integer("fsm_hook", None, "query/failed", 1);
            (-1, Vec::new())
        }
    };
    trace2::region_leave(&region);
    result
}

struct Query {
    token: Vec<u8>,
    paths: Vec<Vec<u8>>,
    trivial: bool,
}

fn split_paths(rest: &[u8]) -> (bool, Vec<Vec<u8>>) {
    if rest.first() == Some(&b'/') && (rest.len() == 1 || rest[1] == 0) {
        return (true, Vec::new());
    }
    let paths = rest
        .split(|&b| b == 0)
        .filter(|path| !path.is_empty())
        .map(<[u8]>::to_vec)
        .collect();
    (false, paths)
}

fn query(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    path: &std::path::Path,
    version: Option<i64>,
    token: &[u8],
) -> Option<Query> {
    let try_v2 = || -> Option<Query> {
        let (code, output) = run_hook(repository, environment, odb, path, "2", token);
        if code != 0 {
            return None;
        }
        let end = output.iter().position(|&b| b == 0)?;
        let new_token = &output[..end];
        if new_token.is_empty() {
            return None;
        }
        let rest = output.get(end + 1..).unwrap_or_default();
        let (trivial, paths) = split_paths(rest);
        Some(Query { token: new_token.to_vec(), paths, trivial })
    };
    let try_v1 = || -> Option<Query> {
        let token = now_token();
        let (code, output) = run_hook(repository, environment, odb, path, "1", &token);
        if code != 0 {
            return None;
        }
        let (trivial, paths) = split_paths(&output);
        Some(Query { token, paths, trivial })
    };
    match version {
        Some(1) => try_v1(),
        Some(2) => try_v2(),
        _ => try_v2().or_else(try_v1),
    }
}

/// What reading the index learned from the file system monitor.
#[derive(Clone, Debug, Default)]
struct FsmonitorState {
    /// A monitor is configured and the index can carry its state.
    pub active: bool,
    /// The new token, present when the hook answered.
    pub token: Option<Vec<u8>>,
    /// Index positions of entries the monitor knows to be unchanged.
    pub valid: HashSet<usize>,
    /// Paths the monitor reported as changed.
    pub reported: Vec<Vec<u8>>,
    /// The answer named the changed paths and can be trusted for the untracked cache.
    pub apply: bool,
}

/// Upstream `tweak_fsmonitor` followed by `refresh_fsmonitor`: the hook is asked for the
/// paths that changed since the token stored in the `FSMN` extension.
fn query_index(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &Index,
) -> Result<FsmonitorState> {
    if !enabled(repository, environment) {
        return Ok(FsmonitorState::default());
    }
    let Some(path) = hook_path(repository, environment)? else {
        return Ok(FsmonitorState::default());
    };
    let extension = index.extension(*b"FSMN").and_then(parse_token_and_bitmap);
    let token = extension
        .as_ref()
        .map(|(token, _)| token.clone())
        .unwrap_or_else(now_token);
    let version = match repository.config.integer("core.fsmonitorhookversion") {
        Ok(Some(1)) => Some(1),
        Ok(Some(2)) => Some(2),
        _ => None,
    };
    let Some(result) = query(repository, environment, odb, &path, version, &token) else {
        return Ok(FsmonitorState { active: true, ..FsmonitorState::default() });
    };
    if result.trivial {
        trace2::data_integer("fsm_hook", None, "query/trivial-response", 1);
        return Ok(FsmonitorState { active: true, token: Some(result.token), ..FsmonitorState::default() });
    }
    let mut valid: HashSet<usize> = HashSet::new();
    if let Some((_, dirty)) = &extension {
        let dirty: HashSet<usize> = dirty.iter().copied().collect();
        for (at, entry) in index.entries().iter().enumerate() {
            if entry.mode != Mode::GITLINK && !dirty.contains(&at) {
                valid.insert(at);
            }
        }
    }
    let entries = index.entries();
    for reported in &result.paths {
        invalidate_reported(&mut valid, entries, reported);
    }
    Ok(FsmonitorState {
        active: true,
        token: Some(result.token),
        valid,
        reported: result.paths,
        apply: true,
    })
}

/// Upstream `fsmonitor_refresh_callback`: a reported file, or a directory and all under it.
fn invalidate_reported(valid: &mut HashSet<usize>, entries: &[crate::index::Entry], reported: &[u8]) {
    if reported.ends_with(b"/") {
        for (at, entry) in entries.iter().enumerate() {
            if entry.path.starts_with(reported) {
                valid.remove(&at);
            }
        }
        return;
    }
    let exact = entries
        .binary_search_by(|entry| (entry.path.as_slice(), entry.stage).cmp(&(reported, Stage::Merged)));
    if let Ok(at) = exact
        && entries[at].path == reported
        && entries[at].stage == Stage::Merged
    {
        valid.remove(&at);
        return;
    }
    let prefix = [reported, b"/"].concat();
    for (at, entry) in entries.iter().enumerate() {
        if entry.path.starts_with(&prefix) {
            valid.remove(&at);
        }
    }
}

impl Status<'_> {
    pub fn run_fsmonitor_hook(&mut self, index: &Index) -> Result<()> {
        self.fsmonitor_valid.clear();
        self.fsmonitor_active = false;
        self.fsmonitor_token = None;
        self.fsmonitor_trusted = false;
        self.fsmonitor_suppress_untracked = false;
        self.fsmonitor_reported.clear();
        let state = query_index(self.repository, self.environment, self.odb, index)?;
        self.fsmonitor_active = state.active;
        self.fsmonitor_token = state.token;
        for at in &state.valid {
            if let Some(entry) = index.entries().get(*at) {
                self.fsmonitor_valid.insert(entry.path.clone());
            }
        }
        self.fsmonitor_trusted = state.apply && current_untracked_cache_true(self);
        self.fsmonitor_reported = state.reported;
        self.fsmonitor_suppress_untracked = self.fsmonitor_trusted && self.fsmonitor_reported.is_empty();
        Ok(())
    }

    /// The `FSMN` extension to store: the new token with a bit for every entry not known valid.
    pub fn fsmonitor_extension(&self, index: &Index) -> Option<Vec<u8>> {
        if !self.fsmonitor_active {
            return None;
        }
        let token = self.fsmonitor_token.as_deref()?;
        let dirty: Vec<usize> = index
            .entries()
            .iter()
            .enumerate()
            .filter(|(_, entry)| !self.fsmonitor_valid.contains(&entry.path))
            .map(|(at, _)| at)
            .collect();
        let bitmap = encode_ewah(&dirty);
        let mut out = Vec::new();
        out.extend_from_slice(&2u32.to_be_bytes());
        out.extend_from_slice(token);
        out.push(0);
        out.extend_from_slice(&(bitmap.len() as u32).to_be_bytes());
        out.extend_from_slice(&bitmap);
        Some(out)
    }
}

fn current_untracked_cache_true(status: &Status<'_>) -> bool {
    let Some(entry) = status.repository.config.get("core.untrackedcache") else { return false };
    match entry.value.as_deref() {
        None => true,
        Some(value) => parse_bool(value).unwrap_or(false),
    }
}

/// The entries the monitor knows to be unchanged, by index position.
pub fn valid_positions(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &Index,
) -> Result<HashSet<usize>> {
    Ok(query_index(repository, environment, odb, index)?.valid)
}
