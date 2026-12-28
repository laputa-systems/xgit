//! The UNTR extension of the index: upstream `dir.c` untracked cache.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use crate::config::parse_bool;
use crate::convert::Precompose;
use crate::ignore::{Dtype, Excludes};
use crate::index::{Entry, Index, Stage};
use crate::object::{hash_object, ObjectKind};
use crate::oid::HashKind;
use crate::odb::Notices;
use crate::repository::Repository;
use crate::trace2;
use crate::tree::Mode;
use crate::Result;

use crate::wt_status::{ShowIgnored, ShowUntracked, Status};

const SHOW_OTHER_DIRECTORIES: u32 = 1 << 1;
const HIDE_EMPTY_DIRECTORIES: u32 = 1 << 2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatData {
    pub ctime_sec: u32,
    pub ctime_nsec: u32,
    pub mtime_sec: u32,
    pub mtime_nsec: u32,
    pub dev: u32,
    pub ino: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u32,
}

impl StatData {
    fn from_metadata(meta: &fs::Metadata) -> Self {
        Self {
            ctime_sec: meta.ctime() as u32,
            ctime_nsec: meta.ctime_nsec() as u32,
            mtime_sec: meta.mtime() as u32,
            mtime_nsec: meta.mtime_nsec() as u32,
            dev: meta.dev() as u32,
            ino: meta.ino() as u32,
            uid: meta.uid(),
            gid: meta.gid(),
            size: meta.size() as u32,
        }
    }

    fn matches(&self, other: &Self, nanosec: bool) -> bool {
        if self.mtime_sec != other.mtime_sec
            || self.ctime_sec != other.ctime_sec
            || self.uid != other.uid
            || self.gid != other.gid
            || self.ino != other.ino
            || self.size != other.size
        {
            return false;
        }
        if nanosec && (self.mtime_nsec != other.mtime_nsec || self.ctime_nsec != other.ctime_nsec) {
            return false;
        }
        true
    }

    fn encode(&self, out: &mut Vec<u8>) {
        for value in [
            self.ctime_sec,
            self.ctime_nsec,
            self.mtime_sec,
            self.mtime_nsec,
            self.dev,
            self.ino,
            self.uid,
            self.gid,
            self.size,
        ] {
            out.extend_from_slice(&value.to_be_bytes());
        }
    }

    fn decode(data: &[u8]) -> Option<Self> {
        let word = |at: usize| -> Option<u32> {
            Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
        };
        Some(Self {
            ctime_sec: word(0)?,
            ctime_nsec: word(4)?,
            mtime_sec: word(8)?,
            mtime_nsec: word(12)?,
            dev: word(16)?,
            ino: word(20)?,
            uid: word(24)?,
            gid: word(28)?,
            size: word(32)?,
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct OidStat {
    pub stat: StatData,
    pub oid: Vec<u8>,
    pub valid: bool,
}

#[derive(Clone, Debug, Default)]
pub struct DirNode {
    pub name: Vec<u8>,
    pub untracked: Vec<Vec<u8>>,
    pub dirs: Vec<DirNode>,
    pub stat: StatData,
    pub valid: bool,
    pub check_only: bool,
    pub recurse: bool,
    pub exclude_oid: Vec<u8>,
}

pub struct UntrackedCache {
    pub info_exclude: OidStat,
    pub excludes_file: OidStat,
    pub ident: Vec<u8>,
    pub exclude_per_dir: Vec<u8>,
    pub dir_flags: u32,
    pub root: Option<DirNode>,
    pub use_fsmonitor: bool,
    pub dir_created: u64,
    pub gitignore_invalidated: u64,
    pub dir_invalidated: u64,
    pub dir_opened: u64,
    pub visited_dirs: u64,
    pub visited_paths: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum PathTreatment {
    None,
    Recurse,
    Excluded,
    Untracked,
}

pub enum CacheAction {
    Keep,
    Write,
    Remove,
}

pub fn ident_for(repository: &Repository) -> Vec<u8> {
    let worktree = repository
        .work_tree
        .as_deref()
        .map_or_else(Vec::new, |path| path.as_os_str().as_bytes().to_vec());
    let info = rustix::system::uname();
    let sysname = info.sysname().to_bytes().to_vec();
    let mut ident = b"Location ".to_vec();
    ident.extend_from_slice(&worktree);
    ident.extend_from_slice(b", system ");
    ident.extend_from_slice(&sysname);
    ident.push(0);
    ident
}

pub fn config_flags(repository: &Repository) -> Result<u32> {
    let all = match repository.config.string("status.showuntrackedfiles")? {
        Some(value) => value.eq_ignore_ascii_case(b"all"),
        None => false,
    };
    Ok(if all { 0 } else { SHOW_OTHER_DIRECTORIES | HIDE_EMPTY_DIRECTORIES })
}

pub fn cache_action(repository: &Repository) -> Result<CacheAction> {
    let configured = match repository.config.string("core.untrackedcache")? {
        Some(value) => parse_bool(value),
        None => None,
    };
    if let Some(enabled) = configured {
        return Ok(if enabled { CacheAction::Write } else { CacheAction::Remove });
    }
    let many_files = repository.config.flag("feature.manyfiles")?.unwrap_or(false);
    Ok(if many_files { CacheAction::Write } else { CacheAction::Keep })
}

fn read_u32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn decode_varint(data: &[u8]) -> Option<(usize, usize)> {
    let mut at = 0usize;
    let mut byte = *data.get(at)?;
    at += 1;
    let mut value = u64::from(byte & 0x7f);
    while byte & 0x80 != 0 {
        value = value.checked_add(1)?;
        if value >> 63 != 0 {
            return None;
        }
        byte = *data.get(at)?;
        at += 1;
        value = (value << 7) + u64::from(byte & 0x7f);
    }
    usize::try_from(value).ok().map(|value| (value, at))
}

fn encode_varint(mut value: usize, out: &mut Vec<u8>) {
    let mut varint = [0u8; 16];
    varint[15] = (value & 0x7f) as u8;
    let mut at = 15usize;
    while {
        value >>= 7;
        value != 0
    } {
        value -= 1;
        at -= 1;
        varint[at] = 128 | (value & 0x7f) as u8;
    }
    out.extend_from_slice(&varint[at..]);
}

fn parse_ewah(data: &[u8]) -> Option<(Vec<usize>, usize)> {
    let bit_size = read_u32(data, 0)? as usize;
    let word_count = read_u32(data, 4)? as usize;
    let words_start = 8usize;
    let words_end = words_start.checked_add(word_count.checked_mul(8)?)?;
    let rlw_at = read_u32(data, words_end)? as usize;
    let total = words_end.checked_add(4)?;
    data.get(..total)?;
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
    let _ = rlw_at;
    Some((set, total))
}

fn encode_ewah(set: &[usize]) -> Vec<u8> {
    let mut bits = set.to_vec();
    bits.sort_unstable();
    bits.dedup();
    let bit_size = bits.last().map_or(0, |&last| last + 1);
    let data_words = bit_size.div_ceil(64);
    let mut words = vec![0u64; data_words];
    for &bit in &bits {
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

impl DirNode {
    fn new(name: Vec<u8>) -> Self {
        Self { name, ..Self::default() }
    }

    /// Upstream `invalidate_one_directory`: forget what the directory has cached.
    fn invalidate_one(count: &mut u64, node: &mut DirNode) {
        *count += 1;
        node.valid = false;
        node.untracked.clear();
    }

    /// Upstream `invalidate_one_component`: invalidates the directory `path` lies in. Returns
    /// whether the cache can show a directory as untracked, so its caller invalidates the parent.
    fn invalidate_one_component(count: &mut u64, dir_flags: u32, node: &mut DirNode, path: &[u8]) -> bool {
        match path.iter().position(|&byte| byte == b'/') {
            Some(slash) => {
                let child = lookup_component(node, &path[..slash]);
                let ret = DirNode::invalidate_one_component(count, dir_flags, child, &path[slash + 1..]);
                if ret {
                    DirNode::invalidate_one(count, node);
                }
                ret
            }
            None => {
                DirNode::invalidate_one(count, node);
                dir_flags & SHOW_OTHER_DIRECTORIES != 0
            }
        }
    }

    fn invalidate_gitignore(count: &mut u64, node: &mut DirNode) {
        *count += 1;
        DirNode::do_invalidate_gitignore(node);
    }

    fn do_invalidate_gitignore(node: &mut DirNode) {
        node.valid = false;
        node.untracked.clear();
        for child in &mut node.dirs {
            DirNode::do_invalidate_gitignore(child);
        }
    }
}

fn lookup_component<'n>(parent: &'n mut DirNode, name: &[u8]) -> &'n mut DirNode {
    let stripped = name.strip_suffix(b"/").unwrap_or(name);
    let position = parent.dirs.binary_search_by(|child| child.name.as_slice().cmp(stripped));
    match position {
        Ok(at) => &mut parent.dirs[at],
        Err(at) => {
            parent.dirs.insert(at, DirNode::new(stripped.to_vec()));
            &mut parent.dirs[at]
        }
    }
}

impl UntrackedCache {
    /// Upstream `untracked_cache_invalidate_path` for a verified path: forgets the cached state
    /// of the directory `path` lies in after the index gained or lost it.
    pub fn invalidate_path(&mut self, path: &[u8]) {
        let dir_flags = self.dir_flags;
        let mut count = self.dir_invalidated;
        if let Some(root) = self.root.as_mut() {
            DirNode::invalidate_one_component(&mut count, dir_flags, root, path);
        }
        self.dir_invalidated = count;
    }
}

/// The empty cache that `update-index --untracked-cache` installs for a repository.
pub fn new_shell_for(repository: &Repository, flags: u32, hash_len: usize) -> Result<UntrackedCache> {
    Ok(UntrackedCache::new_shell(ident_for(repository), flags, b".gitignore".to_vec(), hash_len))
}

impl UntrackedCache {
    pub fn new_shell(ident: Vec<u8>, flags: u32, exclude_per_dir: Vec<u8>, hash_len: usize) -> Self {
        Self {
            info_exclude: OidStat { oid: vec![0; hash_len], ..OidStat::default() },
            excludes_file: OidStat { oid: vec![0; hash_len], ..OidStat::default() },
            ident,
            exclude_per_dir,
            dir_flags: flags,
            root: None,
            use_fsmonitor: false,
            dir_created: 0,
            gitignore_invalidated: 0,
            dir_invalidated: 0,
            dir_opened: 0,
            visited_dirs: 0,
            visited_paths: 0,
        }
    }

    pub fn read(data: &[u8], hash_len: usize) -> Option<Self> {
        if data.len() <= 1 || *data.last()? != 0 {
            return None;
        }
        let body = &data[..data.len() - 1];
        let (ident_len, mut at) = decode_varint(body)?;
        let ident = body.get(at..at.checked_add(ident_len)?)?.to_vec();
        at += ident_len;
        let fixed = 36 * 2 + 4 + 2 * hash_len;
        let dir_offset = at.checked_add(fixed)?;
        if dir_offset + 1 > body.len() {
            return None;
        }
        let info_stat = StatData::decode(body.get(at..at + 36)?)?;
        let excl_stat = StatData::decode(body.get(at + 36..at + 72)?)?;
        let dir_flags = read_u32(body, at + 72)?;
        let info_oid = body.get(at + 76..at + 76 + hash_len)?.to_vec();
        let excl_oid = body.get(at + 76 + hash_len..at + 76 + 2 * hash_len)?.to_vec();
        let rest = body.get(dir_offset..)?;
        let end = rest.iter().position(|&b| b == 0)?;
        let exclude_per_dir = rest[..end].to_vec();
        let mut cache = Self {
            info_exclude: OidStat { stat: info_stat, oid: info_oid, valid: true },
            excludes_file: OidStat { stat: excl_stat, oid: excl_oid, valid: true },
            ident,
            exclude_per_dir,
            dir_flags,
            root: None,
            use_fsmonitor: false,
            dir_created: 0,
            gitignore_invalidated: 0,
            dir_invalidated: 0,
            dir_opened: 0,
            visited_dirs: 0,
            visited_paths: 0,
        };
        let mut next = dir_offset + end + 1;
        if next >= body.len() {
            return Some(cache);
        }
        let (count, used) = decode_varint(body.get(next..)?)?;
        next += used;
        if count == 0 {
            return Some(cache);
        }
        let nodes_area = body.get(next..)?;
        let mut rd = Parse { data: nodes_area, index: 0, count };
        let mut root = read_one_dir(&mut rd)?;
        let mut data_at = nodes_area.len() - rd.data.len();
        let (valid_bits, used) = parse_ewah(nodes_area.get(data_at..)?)?;
        data_at += used;
        let (check_only_bits, used) = parse_ewah(nodes_area.get(data_at..)?)?;
        data_at += used;
        let (sha1_valid_bits, used) = parse_ewah(nodes_area.get(data_at..)?)?;
        data_at += used;
        let mut stat_at = data_at;
        let mut oid_at = data_at + valid_bits.len() * 36;
        let mut index = 0usize;
        apply_bits(
            &mut root,
            &mut index,
            &valid_bits,
            &check_only_bits,
            &sha1_valid_bits,
            nodes_area,
            &mut stat_at,
            &mut oid_at,
            hash_len,
        );
        if index != count {
            return None;
        }
        cache.root = Some(root);
        Some(cache)
    }

    pub fn encode(&self, hash_len: usize) -> Vec<u8> {
        let mut out = Vec::new();
        encode_varint(self.ident.len(), &mut out);
        out.extend_from_slice(&self.ident);
        self.info_exclude.stat.encode(&mut out);
        self.excludes_file.stat.encode(&mut out);
        out.extend_from_slice(&self.dir_flags.to_be_bytes());
        let pad_oid = |out: &mut Vec<u8>, oid: &[u8]| {
            if oid.len() == hash_len {
                out.extend_from_slice(oid);
            } else {
                out.resize(out.len() + hash_len, 0);
            }
        };
        pad_oid(&mut out, &self.info_exclude.oid);
        pad_oid(&mut out, &self.excludes_file.oid);
        out.extend_from_slice(&self.exclude_per_dir);
        out.push(0);
        let Some(root) = &self.root else {
            encode_varint(0, &mut out);
            return out;
        };
        struct WriteData {
            index: usize,
            check_only: Vec<usize>,
            valid: Vec<usize>,
            sha1_valid: Vec<usize>,
            names: Vec<u8>,
            stats: Vec<u8>,
            oids: Vec<u8>,
        }
        fn write_one(node: &DirNode, hash_len: usize, wd: &mut WriteData) {
            let at = wd.index;
            wd.index += 1;
            if node.check_only {
                wd.check_only.push(at);
            }
            if node.valid {
                wd.valid.push(at);
                node.stat.encode(&mut wd.stats);
            }
            if node.exclude_oid.iter().any(|&byte| byte != 0) {
                wd.sha1_valid.push(at);
                if node.exclude_oid.len() == hash_len {
                    wd.oids.extend_from_slice(&node.exclude_oid);
                } else {
                    wd.oids.resize(wd.oids.len() + hash_len, 0);
                }
            }
            encode_varint(node.untracked.len(), &mut wd.names);
            let recursing = node.dirs.iter().filter(|child| child.recurse).count();
            encode_varint(recursing, &mut wd.names);
            wd.names.extend_from_slice(&node.name);
            wd.names.push(0);
            for name in &node.untracked {
                wd.names.extend_from_slice(name);
                wd.names.push(0);
            }
            for child in node.dirs.iter().filter(|child| child.recurse) {
                write_one(child, hash_len, wd);
            }
        }
        let mut wd = WriteData {
            index: 0,
            check_only: Vec::new(),
            valid: Vec::new(),
            sha1_valid: Vec::new(),
            names: Vec::new(),
            stats: Vec::new(),
            oids: Vec::new(),
        };
        write_one(root, hash_len, &mut wd);
        encode_varint(wd.index, &mut out);
        out.extend_from_slice(&wd.names);
        out.extend_from_slice(&encode_ewah(&wd.valid));
        out.extend_from_slice(&encode_ewah(&wd.check_only));
        out.extend_from_slice(&encode_ewah(&wd.sha1_valid));
        out.extend_from_slice(&wd.stats);
        out.extend_from_slice(&wd.oids);
        out.push(0);
        out
    }
}

struct Parse<'a> {
    data: &'a [u8],
    index: usize,
    count: usize,
}

fn read_one_dir(rd: &mut Parse<'_>) -> Option<DirNode> {
    if rd.index >= rd.count {
        return None;
    }
    let area = rd.data;
    let mut at = 0usize;
    let (untracked_count, used) = decode_varint(area.get(at..)?)?;
    at += used;
    let (dirs_count, used) = decode_varint(area.get(at..)?)?;
    at += used;
    let name_end = area.get(at..)?.iter().position(|&b| b == 0)? + at;
    let name = area[at..name_end].to_vec();
    at = name_end + 1;
    let mut untracked = Vec::with_capacity(untracked_count);
    for _ in 0..untracked_count {
        let end = area.get(at..)?.iter().position(|&b| b == 0)? + at;
        untracked.push(area[at..end].to_vec());
        at = end + 1;
    }
    rd.index += 1;
    let mut node = DirNode {
        name,
        untracked,
        dirs: Vec::with_capacity(dirs_count),
        recurse: true,
        exclude_oid: Vec::new(),
        ..DirNode::default()
    };
    rd.data = area.get(at..)?;
    for _ in 0..dirs_count {
        node.dirs.push(read_one_dir(rd)?);
    }
    Some(node)
}

fn apply_bits(
    node: &mut DirNode,
    index: &mut usize,
    valid_bits: &[usize],
    check_only_bits: &[usize],
    sha1_valid_bits: &[usize],
    area: &[u8],
    stat_at: &mut usize,
    oid_at: &mut usize,
    hash_len: usize,
) {
    let at = *index;
    *index += 1;
    node.valid = valid_bits.contains(&at);
    node.check_only = check_only_bits.contains(&at);
    if node.valid {
        if let Some(stat) = area.get(*stat_at..*stat_at + 36).and_then(StatData::decode) {
            node.stat = stat;
        }
        *stat_at += 36;
    }
    if sha1_valid_bits.contains(&at) {
        if let Some(oid) = area.get(*oid_at..*oid_at + hash_len) {
            node.exclude_oid = oid.to_vec();
        }
        *oid_at += hash_len;
    }
    for child in &mut node.dirs {
        apply_bits(child, index, valid_bits, check_only_bits, sha1_valid_bits, area, stat_at, oid_at, hash_len);
    }
}

struct Walker<'a> {
    index: &'a Index,
    hash: HashKind,
    work_tree: PathBuf,
    git_dir: PathBuf,
    ignore_case: bool,
    precompose: Precompose,
    excludes: Excludes<'a>,
    flags: u32,
    fsmonitor_use: bool,
    notices: Notices,
    entries: Vec<Vec<u8>>,
    dir_created: u64,
    gitignore_invalidated: u64,
    dir_invalidated: u64,
    dir_opened: u64,
    visited_dirs: u64,
    visited_paths: u64,
    empty_blob: Vec<u8>,
}

fn fill_stat(meta: &fs::Metadata) -> StatData {
    StatData::from_metadata(meta)
}

impl<'a> Walker<'a> {
    fn resolve_dtype(&self, dtype: Dtype, path: &[u8]) -> Dtype {
        if dtype != Dtype::Unknown {
            return dtype;
        }
        crate::ignore::resolve_dtype(Some(self.index), Some(&self.work_tree), dtype, path)
    }

    fn full_path(&self, relative: &[u8]) -> PathBuf {
        self.work_tree.join(OsStr::from_bytes(relative))
    }

    fn index_entry(&self, path: &[u8]) -> Option<&'a Entry> {
        let entries = self.index.entries();
        let at = entries
            .binary_search_by(|entry| (entry.path.as_slice(), entry.stage).cmp(&(path, Stage::Merged)))
            .ok()?;
        Some(&entries[at])
    }

    fn index_file_exists(&self, path: &[u8]) -> bool {
        self.index_entry(path).is_some()
    }

    fn directory_in_index(&self, dirname: &[u8]) -> bool {
        let entries = self.index.entries();
        let mut position = entries
            .partition_point(|entry| (entry.path.as_slice(), entry.stage) < (dirname, Stage::Merged));
        while position < entries.len() {
            let entry = &entries[position];
            position += 1;
            if entry.path.len() < dirname.len() || &entry.path[..dirname.len()] != dirname {
                break;
            }
            let endchar = entry.path.get(dirname.len()).copied().unwrap_or(0);
            if endchar > b'/' {
                break;
            }
            if endchar == b'/' {
                return true;
            }
            if endchar == 0 && entry.mode == Mode::GITLINK {
                return true;
            }
        }
        false
    }

    fn is_nested_repository(&self, dirname: &[u8]) -> bool {
        let mut dot_git = dirname.to_vec();
        if dot_git.last() != Some(&b'/') {
            dot_git.push(b'/');
        }
        dot_git.extend_from_slice(b".git");
        let candidate = self.full_path(&dot_git);
        let Ok(meta) = fs::symlink_metadata(&candidate) else { return false };
        if meta.is_dir() {
            if let (Ok(left), Ok(right)) = (fs::canonicalize(&candidate), fs::canonicalize(&self.git_dir)) {
                return left != right;
            }
            return true;
        }
        meta.is_file()
    }

    fn oid_stat_for(&self, relative: &[u8], cached: Option<(&StatData, &[u8])>) -> Result<OidStat> {
        let path = self.full_path(relative);
        oid_stat_for_path(self, &path, relative, cached)
    }

    fn refresh_exclude_oid(&mut self, node: &mut DirNode, dir_relative: &[u8]) -> Result<()> {
        if self.excludes.exclude_per_directory().is_none() {
            return Ok(());
        }
        let mut gitignore = dir_relative.to_vec();
        if !gitignore.is_empty() && !gitignore.ends_with(b"/") {
            gitignore.push(b'/');
        }
        gitignore.extend_from_slice(b".gitignore");
        let stored = if node.exclude_oid.is_empty() {
            vec![0; self.empty_blob.len()]
        } else {
            node.exclude_oid.clone()
        };
        let cached_stat = node.stat;
        let cached = stored.iter().any(|&byte| byte != 0).then_some((&cached_stat, stored.as_slice()));
        let fresh = self.oid_stat_for(&gitignore, cached)?;
        if fresh.oid != stored {
            DirNode::invalidate_gitignore(&mut self.gitignore_invalidated, node);
        }
        node.exclude_oid = fresh.oid;
        Ok(())
    }

    fn invalidate_directory(&mut self, node: &mut DirNode) {
        if node.valid {
            self.dir_invalidated += 1;
        }
        node.valid = false;
        node.untracked.clear();
        for child in &mut node.dirs {
            child.recurse = false;
        }
    }

    fn valid_cached_dir(&mut self, node: &mut DirNode, relative: &[u8], check_only: bool) -> Result<bool> {
        if !node.valid {
            return Ok(false);
        }
        if !self.fsmonitor_use {
            let path = if relative.is_empty() { self.work_tree.clone() } else { self.full_path(relative) };
            let Ok(meta) = fs::symlink_metadata(&path) else {
                node.stat = StatData::default();
                return Ok(false);
            };
            let stat = fill_stat(&meta);
            if !node.stat.matches(&stat, true) {
                node.stat = stat;
                return Ok(false);
            }
        }
        if node.check_only != check_only {
            return Ok(false);
        }
        let mut dir = relative.to_vec();
        if !dir.is_empty() && !dir.ends_with(b"/") {
            dir.push(b'/');
        }
        self.refresh_exclude_oid(node, &dir)?;
        Ok(node.valid)
    }

    fn lookup_untracked<'n>(&mut self, parent: &'n mut DirNode, name: &[u8]) -> &'n mut DirNode {
        let stripped = name.strip_suffix(b"/").unwrap_or(name);
        let position = parent.dirs.binary_search_by(|child| child.name.as_slice().cmp(stripped));
        match position {
            Ok(at) => &mut parent.dirs[at],
            Err(at) => {
                self.dir_created += 1;
                parent.dirs.insert(at, DirNode::new(stripped.to_vec()));
                &mut parent.dirs[at]
            }
        }
    }

    fn add_result(&mut self, path: &[u8]) {
        if self.index_file_exists(path) {
            return;
        }
        self.entries.push(path.to_vec());
    }

    fn finish_cached_dir(node: &mut DirNode) {
        node.valid = true;
        node.recurse = true;
    }

    fn read_directory_recursive(
        &mut self,
        base: &[u8],
        node: &mut DirNode,
        check_only: bool,
        stop_at_first_file: bool,
    ) -> Result<PathTreatment> {
        let relative = base.strip_suffix(b"/").unwrap_or(base).to_vec();
        if node.valid && self.valid_cached_dir(node, &relative, check_only)? {
            return self.read_cached_entries(base, node, check_only, stop_at_first_file);
        }
        self.dir_opened += 1;
        self.invalidate_directory(node);
        let path = if relative.is_empty() { self.work_tree.clone() } else { self.full_path(&relative) };
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(error) => {
                use crate::error::errno_text;
                self.notices.warning(crate::error::message([
                    &"could not open directory '" as _,
                    &if relative.is_empty() { b".".to_vec() } else { relative.clone() } as _,
                    &format!("': {}", errno_text(&error)) as _,
                ]));
                return Ok(PathTreatment::None);
            }
        };
        node.stat = fill_stat(&meta);
        node.check_only = check_only;
        self.visited_dirs += 1;
        let listing = match fs::read_dir(&path) {
            Ok(listing) => listing,
            Err(error) => {
                use crate::error::errno_text;
                self.notices.warning(crate::error::message([
                    &"could not open directory '" as _,
                    &if relative.is_empty() { b".".to_vec() } else { relative.clone() } as _,
                    &format!("': {}", errno_text(&error)) as _,
                ]));
                return Ok(PathTreatment::None);
            }
        };
        let mut items: Vec<(Vec<u8>, Dtype)> = Vec::new();
        for entry in listing {
            let Ok(entry) = entry else { continue };
            let name = self.precompose.bytes(entry.file_name().as_bytes());
            if name == b"." || name == b".." {
                continue;
            }
            let dtype = match entry.file_type() {
                Ok(kind) if kind.is_dir() => Dtype::Dir,
                Ok(kind) if kind.is_file() => Dtype::File,
                Ok(kind) if kind.is_symlink() => Dtype::Symlink,
                _ => Dtype::Unknown,
            };
            items.push((name, dtype));
        }
        items.sort_by(|left, right| left.0.cmp(&right.0));
        let mut dir_state = PathTreatment::None;
        for (name, dtype) in items {
            self.visited_paths += 1;
            let mut path = base.to_vec();
            path.extend_from_slice(&name);
            let (state, sub_state) = self.treat_path(&mut path, dtype, node, check_only, stop_at_first_file)?;
            if let Some(sub) = sub_state
                && sub > dir_state
            {
                dir_state = sub;
            }
            if state > dir_state {
                dir_state = state;
            }
            if check_only {
                if stop_at_first_file && dir_state >= PathTreatment::Excluded {
                    dir_state = PathTreatment::Excluded;
                    break;
                }
                if dir_state == PathTreatment::Untracked {
                    Walker::add_untracked(node, &path[base.len()..]);
                    break;
                }
                continue;
            }
            if state == PathTreatment::Untracked {
                self.add_result(&path);
                Walker::add_untracked(node, &path[base.len()..]);
            }
        }
        node.valid = true;
        node.recurse = true;
        Ok(dir_state)
    }

    fn add_untracked(node: &mut DirNode, name: &[u8]) {
        node.untracked.push(name.to_vec());
    }

    fn treat_path(
        &mut self,
        path: &mut Vec<u8>,
        raw_dtype: Dtype,
        parent: &mut DirNode,
        check_only: bool,
        stop_at_first_file: bool,
    ) -> Result<(PathTreatment, Option<PathTreatment>)> {
        let name_start = path
            .iter()
            .rposition(|&byte| byte == b'/')
            .map_or(0, |at| at + 1);
        let name = path[name_start..].to_vec();
        if name == b"." || name == b".." || name == b".git"
            || (self.ignore_case && name.eq_ignore_ascii_case(b".git"))
        {
            return Ok((PathTreatment::None, None));
        }
        let dtype = self.resolve_dtype(raw_dtype, path);
        if dtype != Dtype::Dir && self.index_file_exists(path) {
            return Ok((PathTreatment::None, None));
        }
        let excluded = self.excludes.is_excluded(path, dtype)?;
        let dir_prefix = path
            .iter()
            .rposition(|&byte| byte == b'/')
            .map_or_else(Vec::new, |at| path[..=at].to_vec());
        self.refresh_exclude_oid(parent, &dir_prefix)?;
        if excluded {
            return Ok((PathTreatment::Excluded, None));
        }
        match dtype {
            Dtype::Dir => {
                path.push(b'/');
                let dirname = path.clone();
                let child = self.lookup_untracked(parent, &name);
                let state = self.treat_directory(&dirname, child, check_only, stop_at_first_file)?;
                if state == PathTreatment::Recurse {
                    let sub = self.read_directory_recursive(&dirname, child, check_only, stop_at_first_file)?;
                    return Ok((PathTreatment::Recurse, Some(sub)));
                }
                Ok((state, None))
            }
            Dtype::File | Dtype::Symlink => Ok((PathTreatment::Untracked, None)),
            Dtype::Unknown => Ok((PathTreatment::None, None)),
        }
    }

    fn treat_directory(
        &mut self,
        dirname: &[u8],
        node: &mut DirNode,
        parent_check_only: bool,
        stop_at_first_file: bool,
    ) -> Result<PathTreatment> {
        let without_slash = &dirname[..dirname.len() - 1];
        if self.directory_in_index(without_slash) {
            return Ok(PathTreatment::Recurse);
        }
        if self.is_nested_repository(dirname) {
            return Ok(PathTreatment::Untracked);
        }
        if self.flags & SHOW_OTHER_DIRECTORIES == 0 {
            return Ok(PathTreatment::Recurse);
        }
        let check_only = self.flags & HIDE_EMPTY_DIRECTORIES != 0;
        let state = self.read_directory_recursive(
            dirname,
            node,
            check_only || parent_check_only,
            stop_at_first_file,
        )?;
        if state == PathTreatment::None && self.flags & HIDE_EMPTY_DIRECTORIES == 0 {
            return Ok(PathTreatment::Untracked);
        }
        Ok(state)
    }

    fn read_cached_entries(
        &mut self,
        base: &[u8],
        node: &mut DirNode,
        check_only: bool,
        stop_at_first_file: bool,
    ) -> Result<PathTreatment> {
        let mut dir_state = PathTreatment::None;
        let mut dir_index = 0usize;
        let mut file_index = 0usize;
        loop {
            if dir_index < node.dirs.len() {
                let child = &mut node.dirs[dir_index];
                dir_index += 1;
                if !child.recurse {
                    continue;
                }
                let mut path = base.to_vec();
                path.extend_from_slice(&child.name);
                path.push(b'/');
                let state = if child.check_only {
                    let state = self.read_directory_recursive(&path, child, true, stop_at_first_file)?;
                    if state > dir_state {
                        dir_state = state;
                    }
                    state
                } else {
                    PathTreatment::Recurse
                };
                match state {
                    PathTreatment::Recurse => {
                        let sub = self.read_directory_recursive(&path, child, check_only, stop_at_first_file)?;
                        if sub > dir_state {
                            dir_state = sub;
                        }
                        if check_only && dir_state == PathTreatment::Untracked {
                            break;
                        }
                        continue;
                    }
                    PathTreatment::Untracked if !check_only => {
                        self.add_result(&path);
                    }
                    _ => {}
                }
                if check_only && dir_state == PathTreatment::Untracked {
                    break;
                }
                continue;
            }
            if file_index < node.untracked.len() {
                let name = node.untracked[file_index].clone();
                file_index += 1;
                let mut path = base.to_vec();
                path.extend_from_slice(&name);
                let state = PathTreatment::Untracked;
                if state > dir_state {
                    dir_state = state;
                }
                if check_only {
                    if dir_state == PathTreatment::Untracked {
                        break;
                    }
                    continue;
                }
                self.add_result(&path);
                continue;
            }
            break;
        }
        Walker::finish_cached_dir(node);
        Ok(dir_state)
    }
}

/// Collects untracked entries using the UNTR cache when it applies. `None` means the cache
/// could not be used and the caller should walk the worktree directly.
pub fn collect(status: &mut Status<'_>, index: &Index) -> Result<Option<Vec<Vec<u8>>>> {
    if status.show_untracked_files == ShowUntracked::No {
        return Ok(None);
    }
    if status.show_ignored_mode != ShowIgnored::No {
        return Ok(None);
    }
    if !status.pathspec.items.is_empty() || status.prefix.as_ref().is_some_and(|prefix| !prefix.is_empty()) {
        return Ok(None);
    }
    if status.environment.get("GIT_DISABLE_UNTRACKED_CACHE").is_some_and(|value| {
        parse_bool(value.as_bytes()).unwrap_or(false)
    }) {
        return Ok(None);
    }
    let repository = status.repository;
    let hash_len = status.odb.hash().raw_len();
    let action = cache_action(repository)?;
    let mut source = match index.extension(*b"UNTR").and_then(|data| UntrackedCache::read(data, hash_len)) {
        Some(cache) => cache,
        None => {
            if matches!(action, CacheAction::Remove | CacheAction::Keep) {
                return Ok(None);
            }
            UntrackedCache::new_shell(
                ident_for(repository),
                config_flags(repository)?,
                b".gitignore".to_vec(),
                hash_len,
            )
        }
    };
    if matches!(action, CacheAction::Remove) {
        if index.extension(*b"UNTR").is_some() {
            status.drop_untracked_cache = true;
        }
        return Ok(None);
    }
    let ident = ident_for(repository);
    if source.ident != ident {
        status.odb.notices().warning("untracked cache is disabled on this system or location");
        return Ok(None);
    }
    if source.exclude_per_dir != b".gitignore" {
        return Ok(None);
    }
    let requested_flags = if status.show_untracked_files == ShowUntracked::All {
        0
    } else {
        SHOW_OTHER_DIRECTORIES | HIDE_EMPTY_DIRECTORIES
    };
    if source.dir_flags != requested_flags {
        if source.dir_flags != config_flags(repository)? {
            source = UntrackedCache::new_shell(ident.clone(), config_flags(repository)?, b".gitignore".to_vec(), hash_len);
        } else {
            return Ok(None);
        }
    }
    if source.root.is_none() {
        source.root = Some(DirNode::new(Vec::new()));
    }
    let mut walker = Walker {
        index,
        hash: status.odb.hash(),
        work_tree: repository
            .work_tree
            .clone()
            .ok_or_else(|| crate::Error::fatal("this operation must be run in a work tree"))?,
        git_dir: repository.git_dir.clone(),
        ignore_case: repository.config.flag("core.ignorecase")?.unwrap_or(false),
        precompose: Precompose::from_config(&repository.config)?,
        excludes: Excludes::new(status.environment, repository, Some(index), Some(status.odb), status.odb.notices())?,
        flags: requested_flags,
        fsmonitor_use: status.fsmonitor_trusted && status.fsmonitor_active,
        notices: status.odb.notices().clone(),
        entries: Vec::new(),
        dir_created: 0,
        gitignore_invalidated: 0,
        dir_invalidated: 0,
        dir_opened: 0,
        visited_dirs: 0,
        visited_paths: 0,
        empty_blob: Vec::new(),
    };
    walker.empty_blob = hash_object(walker.hash, ObjectKind::Blob, b"")?.as_raw().to_vec();
    walker.excludes.setup_standard_excludes()?;
    let info_exclude_path = repository.common_dir.join("info/exclude");
    let info_cached_stat = source.info_exclude.stat;
    let info_cached_oid = source.info_exclude.oid.clone();
    let info_stat = oid_stat_for_path(
        &walker,
        &info_exclude_path,
        b"",
        Some((&info_cached_stat, info_cached_oid.as_slice())),
    )?;
    let excludes_file_stat = match repository.config.get("core.excludesfile") {
        Some(entry) => match entry.path(status.environment)? {
            Some(path) if path.is_file() => {
                let cached_stat = source.excludes_file.stat;
                let cached_oid = source.excludes_file.oid.clone();
                oid_stat_for_path(
                    &walker,
                    &path,
                    b"",
                    Some((&cached_stat, cached_oid.as_slice())),
                )?
            }
            _ => OidStat { oid: vec![0; hash_len], ..OidStat::default() },
        },
        None => OidStat { oid: vec![0; hash_len], ..OidStat::default() },
    };
    let mut ignore_invalidations = source.gitignore_invalidated;
    let Some(root) = source.root.as_mut() else { return Ok(None) };
    if info_stat.oid != source.info_exclude.oid {
        DirNode::invalidate_gitignore(&mut ignore_invalidations, root);
        source.info_exclude = info_stat;
    }
    if excludes_file_stat.oid != source.excludes_file.oid {
        DirNode::invalidate_gitignore(&mut ignore_invalidations, root);
        source.excludes_file = excludes_file_stat;
    }
    walker.gitignore_invalidated = ignore_invalidations;
    let info_exclude = source.info_exclude.clone();
    let excludes_file = source.excludes_file.clone();
    let exclude_per_dir = source.exclude_per_dir.clone();
    let dir_flags = source.dir_flags;
    let ident = source.ident.clone();
    let Some(mut root) = source.root.take() else { return Ok(None) };
    let repo_id = trace2::RepositoryId::of(repository);
    let region = trace2::Region::new("dir", "read_directory", Some(repo_id));
    trace2::region_enter(&region);
    let walked = walker.read_directory_recursive(b"", &mut root, false, false);
    trace2::data("read_directory", Some(repo_id), "path", b"");
    trace2::data_integer("read_directory", Some(repo_id), "directories-visited", walker.visited_dirs as i64);
    trace2::data_integer("read_directory", Some(repo_id), "paths-visited", walker.visited_paths as i64);
    trace2::data_integer("read_directory", Some(repo_id), "node-creation", walker.dir_created as i64);
    trace2::data_integer("read_directory", Some(repo_id), "gitignore-invalidation", walker.gitignore_invalidated as i64);
    trace2::data_integer("read_directory", Some(repo_id), "directory-invalidation", walker.dir_invalidated as i64);
    trace2::data_integer("read_directory", Some(repo_id), "opendir", walker.dir_opened as i64);
    trace2::region_leave(&region);
    walked?;
    let cache = UntrackedCache {
        info_exclude,
        excludes_file,
        ident,
        exclude_per_dir,
        dir_flags,
        root: Some(root),
        use_fsmonitor: walker.fsmonitor_use,
        dir_created: walker.dir_created,
        gitignore_invalidated: walker.gitignore_invalidated,
        dir_invalidated: walker.dir_invalidated,
        dir_opened: walker.dir_opened,
        visited_dirs: walker.visited_dirs,
        visited_paths: walker.visited_paths,
    };
    let encoded = cache.encode(hash_len);
    status.untracked_extension = Some(encoded);
    let mut entries = walker.entries;
    entries.sort();
    Ok(Some(entries))
}

fn oid_stat_for_path(
    walker: &Walker<'_>,
    path: &Path,
    relative: &[u8],
    cached: Option<(&StatData, &[u8])>,
) -> Result<OidStat> {
    let hash_len = walker.empty_blob.len();
    let mut result = OidStat { oid: vec![0; hash_len], ..OidStat::default() };
    let mut options = fs::OpenOptions::new();
    options.read(true);
    options.custom_flags(libc::O_NOFOLLOW);
    let Ok(mut file) = options.open(path) else {
        if !relative.is_empty()
            && let Some(entry) = walker.index_entry(relative)
            && entry.stage == Stage::Merged
            && entry.skip_worktree
        {
            result.oid = entry.oid.as_raw().to_vec();
        }
        return Ok(result);
    };
    let Ok(meta) = file.metadata() else { return Ok(result) };
    let stat = fill_stat(&meta);
    if meta.len() == 0 {
        result.stat = stat;
        result.oid = walker.empty_blob.clone();
        result.valid = true;
        return Ok(result);
    }
    if meta.len() > 100 * 1024 * 1024 {
        return Ok(result);
    }
    let mut content = Vec::new();
    {
        use std::io::Read as _;
        if file.read_to_end(&mut content).is_err() {
            return Ok(result);
        }
    }
    if let Some((cached_stat, cached_oid)) = cached
        && cached_stat.matches(&stat, true)
    {
        result.oid = cached_oid.to_vec();
    } else if !relative.is_empty()
        && let Some(entry) = walker.index_entry(relative)
        && entry.stage == Stage::Merged
        && entry.uptodate
    {
        result.oid = entry.oid.as_raw().to_vec();
    } else {
        content.push(b'\n');
        result.oid = hash_object(walker.hash, ObjectKind::Blob, &content)?.as_raw().to_vec();
    }
    result.stat = stat;
    result.valid = true;
    Ok(result)
}
