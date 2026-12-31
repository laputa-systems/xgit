//! Parsing the index file. The content is not trusted: every length is checked, and nothing is
//! allocated from a count alone.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::fs::File;
use std::io::{ErrorKind, Read as _};
use std::path::Path;

use super::{
    ASSUME_VALID, CACHE_TREE, END_OF_ENTRIES, ENTRY_OFFSETS, EXTENDED, Entry, Extension, FSMONITOR, INTENT_TO_ADD,
    Index, NAME_LENGTH, RESOLVE_UNDO, SKIP_WORKTREE, SPARSE_DIRECTORIES, SPLIT_INDEX, Stage, Stat, UNTRACKED_CACHE,
    resolve_undo,
};
use super::split::{self, Link, Split};
use crate::error::{errno_text, message};
use crate::odb::{Notice, Notices};
use crate::oid::{HashKind, Oid};
use crate::tree::Mode;
use crate::{Error, Result};

const HEADER: usize = 12;
/// The part of an entry before its object id.
const STAT: usize = 40;

/// A version 4 file can name long paths in few bytes. No real worktree comes near this many
/// name bytes for each byte of the file, and a file that does would exhaust the memory.
const MAX_EXPANSION: usize = 128;

impl Index {
    /// Reads an index file. A missing file is an empty index.
    pub fn read(path: &Path, hash: HashKind, notices: &Notices) -> Result<Self> {
        Self::read_located(path, None, hash, notices)
    }

    /// Reads an index file, looking for the shared base of a split index in `git_dir` first and
    /// next to `path` second. Upstream `read_index_from`.
    pub(super) fn read_located(
        path: &Path,
        git_dir: Option<&Path>,
        hash: HashKind,
        notices: &Notices,
    ) -> Result<Self> {
        let failed = |what: &str, error: &std::io::Error| {
            let text = format!(": {what}: {}", errno_text(error));
            Error::Fatal(message([&path as _, &text as _]))
        };
        let mut file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::empty(hash)),
            Err(error) => return Err(failed("index file open failed", &error)),
        };
        let meta = file.metadata().map_err(|error| failed("cannot stat the open index", &error))?;
        let mut data = Vec::new();
        file.read_to_end(&mut data).map_err(|error| failed("unable to map index file", &error))?;
        let mut index = Self::parse_located(path, &data, hash, notices, git_dir)?;
        index.timestamp = Stat::from_metadata(&meta).modified;
        Ok(index)
    }

    /// Parses a whole file and checks its order and its checksum. A checksum of zeros, which
    /// `index.skipHash` writes, is not checked.
    pub fn parse(path: &Path, data: &[u8], hash: HashKind, notices: &Notices) -> Result<Self> {
        Self::parse_located(path, data, hash, notices, None)
    }

    fn parse_located(
        path: &Path,
        data: &[u8],
        hash: HashKind,
        notices: &Notices,
        git_dir: Option<&Path>,
    ) -> Result<Self> {
        let (index, raw) = parse_raw(path, data, hash, notices)?;
        finish_parse(index, raw, path, hash, notices, git_dir)
    }

    fn parse_extensions(&mut self, mut data: &[u8], notices: &Notices) -> Result<RawParse> {
        let mut raw = RawParse { link: None, fsmonitor: None };
        while !data.is_empty() {
            let (signature, rest) = data.split_first_chunk::<4>().ok_or_else(corrupt)?;
            let size = read_u32(rest, 0).ok_or_else(corrupt)? as usize;
            let content = rest[4..].get(..size).ok_or_else(corrupt)?;
            data = &rest[4 + size..];
            match *signature {
                CACHE_TREE | UNTRACKED_CACHE => {}
                FSMONITOR => {
                    if let Some((token, dirty)) = parse_fsmonitor_extension(content) {
                        raw.fsmonitor = Some((token, dirty));
                    }
                }
                SPARSE_DIRECTORIES => {
                    self.sparsity = super::sparse::Sparsity::Collapsed;
                    continue;
                }
                END_OF_ENTRIES | ENTRY_OFFSETS => continue,
                RESOLVE_UNDO => {
                    self.resolve_undo = resolve_undo::parse(content, self.hash);
                    if self.resolve_undo.is_none() {
                        notices.error("Index records invalid resolve-undo information");
                    }
                    continue;
                }
                SPLIT_INDEX => {
                    raw.link = Some(split::parse_link(content, self.hash)?);
                    continue;
                }
                [b'A'..=b'Z', ..] => {
                    let text = message([&"ignoring " as _, &&signature[..] as _, &" extension" as _]);
                    notices.push(Notice::Plain(text));
                    continue;
                }
                _ => {
                    let text = " extension, which we do not understand";
                    notices.error(message([&"index uses " as _, &&signature[..] as _, &text as _]));
                    return Err(corrupt());
                }
            }
            self.extensions.push(Extension { signature: *signature, data: content.to_vec() });
        }
        Ok(raw)
    }
}

fn corrupt() -> Error {
    Error::fatal("index file corrupt")
}

struct RawParse {
    link: Option<Link>,
    fsmonitor: Option<(Vec<u8>, Vec<usize>)>,
}

fn parse_raw(path: &Path, data: &[u8], hash: HashKind, notices: &Notices) -> Result<(Index, RawParse)> {
    if data.len() < HEADER + hash.raw_len() {
        let text = ": index file smaller than expected";
        return Err(Error::Fatal(message([&path as _, &text as _])));
    }
    let (body, trailer) = data.split_at(data.len() - hash.raw_len());
    if !body.starts_with(b"DIRC") {
        let signature = u32::from_ne_bytes([body[0], body[1], body[2], body[3]]);
        notices.error(format!("bad signature 0x{signature:08x}"));
        return Err(corrupt());
    }
    let version = read_u32(body, 4).ok_or_else(corrupt)?;
    if !(2..=4).contains(&version) {
        notices.error(format!("bad index version {version}"));
        return Err(corrupt());
    }
    let checksum = Oid::from_raw(hash, trailer).ok_or_else(corrupt)?;
    if !checksum.is_null() {
        let mut hasher = hash.hasher();
        hasher.update(body);
        if hasher.finish() != Ok(checksum) {
            notices.error("bad index file sha1 signature");
            return Err(corrupt());
        }
    }

    let count = read_u32(body, 8).ok_or_else(corrupt)?;
    let mut entries: Vec<Entry> = Vec::new();
    let mut names = 0_usize;
    let mut at = HEADER;
    for _ in 0..count {
        let previous = (version == 4).then(|| entries.last().map_or(&b""[..], |entry| &entry.path));
        let (entry, length) = parse_entry(&body[at..], previous, hash)?;
        names = names.saturating_add(entry.path.len());
        if names / MAX_EXPANSION > data.len() {
            return Err(Error::unsupported("an index whose paths take over 128 times its size"));
        }
        entries.push(entry);
        at += length;
    }
    let mut index = Index { version, entries, ..Index::empty(hash) };
    if index.entries.iter().any(|entry| entry.mode.is_directory()) {
        index.sparsity = super::sparse::Sparsity::Collapsed;
    }
    let raw = index.parse_extensions(&body[at..], notices)?;
    Ok((index, raw))
}

fn finish_parse(
    mut index: Index,
    raw: RawParse,
    path: &Path,
    hash: HashKind,
    notices: &Notices,
    git_dir: Option<&Path>,
) -> Result<Index> {
    let RawParse { link, fsmonitor } = raw;
    match link {
        Some(link) if !link.base_oid.is_null() => {
            let parent = path.parent().unwrap_or_else(|| Path::new("."));
            let adjacent = parent.join(format!("sharedindex.{}", link.base_oid));
            let primary = git_dir.map(|dir| dir.join(format!("sharedindex.{}", link.base_oid)));
            let base_path = primary.clone().unwrap_or_else(|| adjacent.clone());
            let missing = || {
                Error::fatal(format!(
                    "broken index, expect {} in {}, got {}",
                    link.base_oid,
                    base_path.display(),
                    Oid::null(hash)
                ))
            };
            let read = |candidate: &Path| match std::fs::read(candidate) {
                Ok(data) => Ok(Some(data)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(Error::io("cannot read", candidate, &error)),
            };
            let (used_path, data) = match primary.as_deref() {
                Some(primary) => match read(primary)? {
                    Some(data) => (primary.to_owned(), data),
                    None => match read(&adjacent)? {
                        Some(data) => (adjacent.clone(), data),
                        None => return Err(missing()),
                    },
                },
                None => match read(&adjacent)? {
                    Some(data) => (adjacent.clone(), data),
                    None => return Err(missing()),
                },
            };
            let (base_index, base_raw) = parse_raw(&used_path, &data, hash, notices)?;
            if base_raw.link.is_some() {
                return Err(Error::fatal("a shared index cannot be split"));
            }
            let got = data
                .get(data.len() - hash.raw_len()..)
                .and_then(|raw| Oid::from_raw(hash, raw))
                .unwrap_or_else(|| Oid::null(hash));
            if got != link.base_oid {
                return Err(Error::fatal(format!(
                    "broken index, expect {} in {}, got {}",
                    link.base_oid,
                    base_path.display(),
                    got
                )));
            }
            let _ = split::freshen(&base_path);
            let base_entries = base_index.entries;
            if base_entries.iter().any(|entry| entry.path.is_empty()) {
                return Err(corrupt());
            }
            let main_entries = std::mem::take(&mut index.entries);
            let replacements = link.replace.len();
            if replacements > main_entries.len()
                || main_entries[..replacements].iter().any(|entry| !entry.path.is_empty())
                || main_entries[replacements..].iter().any(|entry| entry.path.is_empty())
            {
                return Err(corrupt());
            }
            let base_len = base_entries.len();
            let mut slots: Vec<Option<Entry>> = base_entries
                .iter()
                .cloned()
                .enumerate()
                .map(|(at, mut entry)| {
                    entry.base_index = u32::try_from(at + 1).unwrap_or(u32::MAX);
                    Some(entry)
                })
                .collect();
            for (at, &position) in link.replace.iter().enumerate() {
                if position >= base_len {
                    return Err(Error::fatal(format!(
                        "position for replacement {position} exceeds base index size {base_len}"
                    )));
                }
                let mut entry = main_entries[at].clone();
                entry.path = base_entries[position].path.clone();
                entry.base_index = u32::try_from(position + 1).unwrap_or(u32::MAX);
                entry.update_in_base = true;
                slots[position] = Some(entry);
            }
            for &position in &link.delete {
                if position >= base_len {
                    return Err(Error::fatal(format!(
                        "position for delete {position} exceeds base index size {base_len}"
                    )));
                }
                slots[position] = None;
            }
            let base: Vec<Entry> = slots.into_iter().flatten().collect();
            let entries = merge_sorted(base, &main_entries[replacements..]);
            let base_snapshot = base_entries
                .into_iter()
                .map(|mut entry| {
                    entry.base_index = 0;
                    entry.update_in_base = false;
                    entry
                })
                .collect();
            index.entries = entries;
            index.split = Some(Split { base_oid: Some(link.base_oid), base: base_snapshot, ordered: false });
        }
        Some(_) => {
            if index.entries.iter().any(|entry| entry.path.is_empty()) {
                return Err(corrupt());
            }
            index.split = Some(Split { base_oid: None, base: Vec::new(), ordered: false });
        }
        None => {
            if index.entries.iter().any(|entry| entry.path.is_empty()) {
                return Err(corrupt());
            }
        }
    }
    if let Some((token, dirty)) = fsmonitor {
        let dirty: HashSet<usize> = dirty.into_iter().collect();
        for (at, entry) in index.entries.iter_mut().enumerate() {
            entry.fsmonitor_valid = entry.mode != Mode::GITLINK && !dirty.contains(&at);
        }
        index.fsmonitor_token = Some(token);
    }
    Ok(index)
}

fn merge_sorted(base: Vec<Entry>, additions: &[Entry]) -> Vec<Entry> {
    let mut out = Vec::with_capacity(base.len() + additions.len());
    let mut at = 0usize;
    let mut next = 0usize;
    while at < base.len() || next < additions.len() {
        if next >= additions.len() {
            out.push(base[at].clone());
            at += 1;
            continue;
        }
        if at >= base.len() {
            out.push(additions[next].clone());
            next += 1;
            continue;
        }
        let base_key = (base[at].path.as_slice(), base[at].stage);
        let add_key = (additions[next].path.as_slice(), additions[next].stage);
        match base_key.cmp(&add_key) {
            Ordering::Less => {
                out.push(base[at].clone());
                at += 1;
            }
            Ordering::Greater => {
                out.push(additions[next].clone());
                next += 1;
            }
            Ordering::Equal => {
                at += 1;
                out.push(additions[next].clone());
                next += 1;
            }
        }
    }
    out
}

impl Index {
    /// Upstream `check_ce_order`: only `fsck` asks for this check.
    pub fn verify_order(&self) -> Result<()> {
        for pair in self.entries.windows(2) {
            check_order(&pair[0], &pair[1])?;
        }
        Ok(())
    }
}

/// The token and dirty entries of the `FSMN` extension. Upstream
/// `read_fsmonitor_extension`.
pub(crate) fn parse_fsmonitor_extension(data: &[u8]) -> Option<(Vec<u8>, Vec<usize>)> {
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
    let (bits, _) = parse_ewah(bitmap)?;
    Some((token, bits))
}

pub(super) fn parse_ewah(data: &[u8]) -> Option<(Vec<usize>, usize)> {
    let bit_size = read_u32(data, 0)? as usize;
    let word_count = read_u32(data, 4)? as usize;
    let words_start = 8usize;
    let words_bytes = word_count.checked_mul(8)?;
    let words_end = words_start.checked_add(words_bytes)?;
    data.get(words_start..words_end)?;
    let used = words_end.checked_add(4)?;
    data.get(used..)?;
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
    Some((set, used))
}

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

/// The `FSMN` extension for `token` with a bit for every entry not known valid. Upstream
/// `write_fsmonitor_extension`.
pub(crate) fn encode_fsmonitor_extension(token: &[u8], dirty: &[usize]) -> Vec<u8> {
    let bitmap = encode_ewah(dirty);
    let mut out = Vec::new();
    out.extend_from_slice(&2u32.to_be_bytes());
    out.extend_from_slice(token);
    out.push(0);
    out.extend_from_slice(&(bitmap.len() as u32).to_be_bytes());
    out.extend_from_slice(&bitmap);
    out
}

fn read_u32(data: &[u8], at: usize) -> Option<u32> {
    data.get(at..)?.first_chunk::<4>().map(|bytes| u32::from_be_bytes(*bytes))
}

fn read_u16(data: &[u8], at: usize) -> Option<u16> {
    data.get(at..)?.first_chunk::<2>().map(|bytes| u16::from_be_bytes(*bytes))
}

/// Parses the entry at the start of `data` and returns its length. `previous` is the path that
/// a version 4 entry builds on.
fn parse_entry(data: &[u8], previous: Option<&[u8]>, hash: HashKind) -> Result<(Entry, usize)> {
    let field = |at: usize| read_u32(data, at * 4).ok_or_else(corrupt);
    let stat = Stat {
        changed: (field(0)?, field(1)?),
        modified: (field(2)?, field(3)?),
        device: field(4)?,
        inode: field(5)?,
        user: field(7)?,
        group: field(8)?,
        size: field(9)?,
    };
    let bits = field(6)?;
    let mode = u16::try_from(bits).ok().map(Mode::from_bits).filter(|mode| u32::from(mode.bits()) == bits);
    let mode = mode.ok_or_else(|| Error::unsupported(format!("an index entry with mode {bits:o}")))?;
    let mut at = STAT + hash.raw_len();
    let oid = data.get(STAT..at).and_then(|raw| Oid::from_raw(hash, raw)).ok_or_else(corrupt)?;
    let flags = read_u16(data, at).ok_or_else(corrupt)?;
    at += 2;
    let mut more = 0;
    if flags & EXTENDED != 0 {
        more = read_u16(data, at).ok_or_else(corrupt)?;
        at += 2;
        if more & !(SKIP_WORKTREE | INTENT_TO_ADD) != 0 {
            return Err(Error::fatal(format!("unknown index entry format 0x{more:04x}0000")));
        }
    }

    let mut path = Vec::new();
    if let Some(previous) = previous {
        let (strip, used) = varint(&data[at..]).ok_or_else(corrupt)?;
        at += used;
        let keep = usize::try_from(strip).ok().and_then(|strip| previous.len().checked_sub(strip));
        let keep = keep.ok_or_else(|| {
            let text = "malformed name field in the index, near path '";
            Error::Fatal(message([&text as _, &previous as _, &"'" as _]))
        })?;
        path.extend_from_slice(&previous[..keep]);
    }
    let end = data[at..].iter().position(|&byte| byte == 0).ok_or_else(corrupt)?;
    path.extend_from_slice(&data[at..at + end]);
    at += end + 1;
    let declared = usize::from(flags & NAME_LENGTH);
    if declared != path.len().min(usize::from(NAME_LENGTH)) {
        return Err(corrupt());
    }
    if previous.is_none() {
        at = at.next_multiple_of(8);
        if data.len() < at {
            return Err(corrupt());
        }
    }
    let entry = Entry {
        stat,
        assume_valid: flags & ASSUME_VALID != 0,
        skip_worktree: more & SKIP_WORKTREE != 0,
        intent_to_add: more & INTENT_TO_ADD != 0,
        ..Entry::new(path, Stage::from_flags(flags), mode, oid)
    };
    Ok((entry, at))
}

/// Reads the offset encoding that packs also use and returns the bytes it took.
fn varint(data: &[u8]) -> Option<(u64, usize)> {
    let mut value = 0_u64;
    for (at, byte) in data.iter().enumerate() {
        value = value.checked_mul(128)?.checked_add(u64::from(byte & 127))?;
        if byte & 128 == 0 {
            return Some((value, at + 1));
        }
        value = value.checked_add(1)?;
    }
    None
}

/// Upstream `check_ce_order`.
fn check_order(entry: &Entry, next: &Entry) -> Result<()> {
    let about = |text: &str| Error::Fatal(message([&text as _, &entry.path as _, &"'" as _]));
    match entry.path.cmp(&next.path) {
        Ordering::Less => Ok(()),
        Ordering::Greater => Err(Error::fatal("unordered stage entries in index")),
        Ordering::Equal if entry.stage == Stage::Merged => {
            Err(about("multiple stage entries for merged file '"))
        }
        Ordering::Equal if entry.stage > next.stage => Err(about("unordered stage entries for '")),
        Ordering::Equal => Ok(()),
    }
}
