//! The file system monitor hook and the valid-entry bitmap of the `FSMN` extension.

use std::collections::HashSet;
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::parse_bool;
use crate::index::Index;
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
        let count = at - start;
        if zero {
            let mut remaining = count;
            while remaining > 0 {
                let chunk = remaining.min(0xffff_ffff);
                buffer.push((chunk as u64) << 1);
                rlw_position = buffer.len() - 1;
                remaining -= chunk;
            }
        } else {
            let mut remaining = count;
            let mut from = start;
            while remaining > 0 {
                let chunk = remaining.min(1usize << 31);
                let rlw = (chunk as u64) << 33;
                buffer.push(rlw);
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

fn hook_path(status: &Status<'_>) -> Result<Option<PathBuf>> {
    let Some(entry) = status.repository.config.get("core.fsmonitor") else { return Ok(None) };
    let Some(value) = entry.value.as_deref() else { return Ok(None) };
    if parse_bool(value).is_some() || value.is_empty() {
        return Ok(None);
    }
    entry.path(status.environment)
}

fn run_hook(status: &Status<'_>, path: &std::path::Path, version: &str, token: &[u8]) -> (i32, Vec<u8>) {
    let arguments = vec![
        OsString::from(path.as_os_str()),
        OsString::from(version),
        OsString::from(std::ffi::OsStr::from_bytes(token)),
    ];
    let mut process = ChildProcess::new(status.environment, arguments);
    process.shell = true;
    process.directory = status.repository.work_tree.as_deref();
    process.stdin = Stream::Null;
    process.stdout = Stream::Pipe;
    process.stderr = Stream::Inherit;
    let region = trace2::Region::new("fsm_hook", "query", None);
    trace2::region_enter(&region);
    let result = match process.start(status.odb.notices()) {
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

fn query(status: &Status<'_>, path: &std::path::Path, version: Option<i64>, token: &[u8]) -> Option<Query> {
    let try_v2 = || -> Option<Query> {
        let (code, output) = run_hook(status, path, "2", token);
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
        let (code, output) = run_hook(status, path, "1", &token);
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

impl Status<'_> {
    pub fn run_fsmonitor_hook(&mut self, index: &Index) -> Result<()> {
        self.fsmonitor_valid.clear();
        self.fsmonitor_active = false;
        self.fsmonitor_token = None;
        self.fsmonitor_trusted = false;
        self.fsmonitor_suppress_untracked = false;
        self.fsmonitor_reported.clear();
        if !self.fsmonitor_enabled() {
            return Ok(());
        }
        let Some(path) = hook_path(self)? else { return Ok(()) };
        self.fsmonitor_active = true;
        let extension = index.extension(*b"FSMN").and_then(parse_token_and_bitmap);
        let token = extension
            .as_ref()
            .map(|(token, _)| token.clone())
            .unwrap_or_else(now_token);
        let version = match self.repository.config.integer("core.fsmonitorhookversion") {
            Ok(Some(1)) => Some(1),
            Ok(Some(2)) => Some(2),
            _ => None,
        };
        let Some(result) = query(self, &path, version, &token) else {
            self.fsmonitor_active = false;
            self.fsmonitor_token = None;
            return Ok(());
        };
        self.fsmonitor_token = Some(result.token);
        if result.trivial {
            trace2::data_integer("fsm_hook", None, "query/trivial-response", 1);
            return Ok(());
        }
        let mut valid: HashSet<Vec<u8>> = HashSet::new();
        if let Some((_, dirty)) = &extension {
            let dirty: HashSet<usize> = dirty.iter().copied().collect();
            for (at, entry) in index.entries().iter().enumerate() {
                if entry.mode == Mode::GITLINK || entry.stage != crate::index::Stage::Merged {
                    continue;
                }
                if !dirty.contains(&at) {
                    valid.insert(entry.path.clone());
                }
            }
        } else {
            for entry in index.entries() {
                if entry.mode != Mode::GITLINK && entry.stage == crate::index::Stage::Merged {
                    valid.insert(entry.path.clone());
                }
            }
        }
        let paths = result.paths;
        for reported in &paths {
            if reported.ends_with(b"/") {
                valid.retain(|path| !path.starts_with(reported));
            } else if valid.contains(reported.as_slice()) {
                valid.remove(reported.as_slice());
            } else {
                let prefix = [reported.as_slice(), b"/"].concat();
                valid.retain(|path| !path.starts_with(&prefix));
            }
        }
        self.fsmonitor_valid = valid;
        self.fsmonitor_trusted = current_untracked_cache_true(self);
        self.fsmonitor_reported = paths;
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
