//! Reading and writing the index, versions 2 to 4: entries, stages, extensions, stat checks.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, Metadata};
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::convert::Converter;
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::object::{self, ObjectKind};
use crate::odb::{Notice, Notices, Odb};
use crate::oid::{HashKind, Oid};
use crate::permissions::Sharing;
use crate::repository::Repository;
use crate::tree::Mode;
use crate::{Error, Result, loose};

const HEADER: usize = 12;
/// The part of an entry before its object id.
const STAT: usize = 40;

const NAME_LENGTH: u16 = 0x0fff;
const EXTENDED: u16 = 0x4000;
const ASSUME_VALID: u16 = 0x8000;
const SKIP_WORKTREE: u16 = 0x4000;
const INTENT_TO_ADD: u16 = 0x2000;

/// Where an entry stands in a merge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Stage {
    Merged = 0,
    Base = 1,
    Ours = 2,
    Theirs = 3,
}

impl Stage {
    fn from_flags(flags: u16) -> Self {
        match (flags >> 12) & 3 {
            0 => Self::Merged,
            1 => Self::Base,
            2 => Self::Ours,
            _ => Self::Theirs,
        }
    }

    pub fn from_number(number: u8) -> Option<Self> {
        match number {
            0 => Some(Self::Merged),
            1 => Some(Self::Base),
            2 => Some(Self::Ours),
            3 => Some(Self::Theirs),
            _ => None,
        }
    }

    pub fn number(self) -> u16 {
        self as u16
    }
}

/// What `stat` said when the entry was last known to match its file. Each number is cut to 32
/// bits, as the file stores it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stat {
    pub changed: (u32, u32),
    pub modified: (u32, u32),
    pub device: u32,
    pub inode: u32,
    pub user: u32,
    pub group: u32,
    pub size: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// From the worktree root. A sparse directory ends in a slash.
    pub path: Vec<u8>,
    pub stage: Stage,
    pub mode: Mode,
    pub oid: Oid,
    pub stat: Stat,
    pub assume_valid: bool,
    pub skip_worktree: bool,
    pub intent_to_add: bool,
    /// In-core only: the worktree file was seen to match this entry.
    pub uptodate: bool,
}

/// An extension's content, not interpreted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Extension {
    pub signature: [u8; 4],
    pub data: Vec<u8>,
}

/// An index file as read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Index {
    version: u32,
    entries: Vec<Entry>,
    extensions: Vec<Extension>,
    is_sparse: bool,
    resolve_undo: BTreeMap<Vec<u8>, ResolveUndo>,
    /// The index file's modification time when it was read or written.
    timestamp: (u32, u32),
    changed: bool,
}

/// The three stage entries recorded for a path that conflicted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ResolveUndo {
    stages: [Option<(Mode, Oid)>; 3],
}

impl Index {
    /// The index file of the current worktree: `GIT_INDEX_FILE`, relative to `directory`, or
    /// `index` in the Git directory.
    pub fn path(repository: &Repository, environment: &Environment, directory: &Path) -> PathBuf {
        match environment.get("GIT_INDEX_FILE") {
            Some(path) => directory.join(path),
            None => repository.git_dir.join("index"),
        }
    }

    /// Reads an index file. A missing file is an empty index.
    pub fn read(path: &Path, hash: HashKind, notices: &Notices) -> Result<Self> {
        match fs::read(path) {
            Ok(data) => {
                let mut index = Self::parse(path, &data, hash, notices)?;
                index.timestamp = file_mtime(path);
                Ok(index)
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Self {
                version: 0,
                entries: Vec::new(),
                extensions: Vec::new(),
                is_sparse: false,
                resolve_undo: BTreeMap::new(),
                timestamp: (0, 0),
                changed: false,
            }),
            Err(e) => {
                let text = format!(": index file open failed: {}", errno_text(&e));
                Err(Error::Fatal(message([&path as _, &text as _])))
            }
        }
    }

    /// Parses a whole file and checks its order and its checksum. A checksum of zeros, which
    /// `index.skipHash` writes, is not checked.
    pub fn parse(path: &Path, data: &[u8], hash: HashKind, notices: &Notices) -> Result<Self> {
        let corrupt = || Error::fatal("index file corrupt");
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
        let mut at = HEADER;
        for _ in 0..count {
            let previous = (version == 4).then(|| entries.last().map_or(&b""[..], |entry| &entry.path));
            let (entry, length) = parse_entry(&body[at..], previous, hash)?;
            if let Some(previous) = entries.last() {
                check_order(previous, &entry)?;
            }
            entries.push(entry);
            at += length;
        }
        let (extensions, is_sparse, resolve_undo) = parse_extensions(&body[at..], hash, notices)?;
        Ok(Self {
            version,
            entries,
            extensions,
            is_sparse,
            resolve_undo,
            timestamp: (0, 0),
            changed: false,
        })
    }

    pub fn version(&self) -> u32 {
        self.version
    }

    /// Every entry, sorted by path and then by stage.
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Whether some entries stand for whole directories outside a sparse checkout.
    pub fn is_sparse(&self) -> bool {
        self.is_sparse
    }

    pub fn extension(&self, signature: [u8; 4]) -> Option<&[u8]> {
        let found = self.extensions.iter().find(|extension| extension.signature == signature);
        found.map(|extension| extension.data.as_slice())
    }

    pub fn find(&self, path: &[u8], stage: Stage) -> Result<Option<&Entry>> {
        Ok(self.stages(path)?.iter().find(|entry| entry.stage == stage))
    }

    /// All entries for one path: one merged entry, or up to three stages of a conflict.
    pub fn stages(&self, path: &[u8]) -> Result<&[Entry]> {
        let start = self.entries.partition_point(|entry| entry.path.as_slice() < path);
        let before = start.checked_sub(1).map(|at| &self.entries[at]);
        if before.is_some_and(|entry| entry.mode.is_directory() && path.starts_with(&entry.path)) {
            return Err(Error::unsupported("looking up a path inside a sparse index directory"));
        }
        let length = self.entries[start..].iter().take_while(|entry| entry.path == path).count();
        Ok(&self.entries[start..start + length])
    }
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
    let corrupt = || Error::fatal("index file corrupt");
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
    let bits = u16::try_from(field(6)?).map_err(|_| corrupt())?;
    let mode = Mode::from_bits(bits);
    if mode.bits() != bits {
        return Err(corrupt());
    }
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
    if declared != path.len().min(usize::from(NAME_LENGTH)) || path.is_empty() {
        return Err(corrupt());
    }
    if previous.is_none() {
        at = at.next_multiple_of(8);
        if data.len() < at {
            return Err(corrupt());
        }
    }
    let entry = Entry {
        path,
        stage: Stage::from_flags(flags),
        mode,
        oid,
        stat,
        assume_valid: flags & ASSUME_VALID != 0,
        skip_worktree: more & SKIP_WORKTREE != 0,
        intent_to_add: more & INTENT_TO_ADD != 0,
        uptodate: false,
    };
    Ok((entry, at))
}

fn file_mtime(path: &Path) -> (u32, u32) {
    fs::metadata(path).map_or((0, 0), |meta| (meta.mtime() as u32, meta.mtime_nsec() as u32))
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

type ParsedExtensions = (Vec<Extension>, bool, BTreeMap<Vec<u8>, ResolveUndo>);

fn parse_extensions(
    mut data: &[u8],
    hash: HashKind,
    notices: &Notices,
) -> Result<ParsedExtensions> {
    let corrupt = || Error::fatal("index file corrupt");
    let mut extensions = Vec::new();
    let mut is_sparse = false;
    let mut resolve_undo = BTreeMap::new();
    while !data.is_empty() {
        let (signature, rest) = data.split_first_chunk::<4>().ok_or_else(corrupt)?;
        let size = read_u32(rest, 0).ok_or_else(corrupt)? as usize;
        let content = rest[4..].get(..size).ok_or_else(corrupt)?;
        data = &rest[4 + size..];
        match signature {
            b"TREE" | b"UNTR" | b"FSMN" | b"EOIE" | b"IEOT" => {}
            b"REUC" => match parse_resolve_undo(content, hash) {
                Some(records) => resolve_undo = records,
                None => notices.error("Index records invalid resolve-undo information"),
            },
            b"sdir" => is_sparse = true,
            b"link" => {
                let base = content.get(..hash.raw_len()).ok_or_else(corrupt)?;
                if base.iter().any(|&byte| byte != 0) {
                    return Err(Error::unsupported("reading a split index"));
                }
            }
            [b'A'..=b'Z', ..] => {
                let text = message([&"ignoring " as _, &&signature[..] as _, &" extension" as _]);
                notices.push(Notice::Plain(text));
            }
            _ => {
                let text = " extension, which we do not understand";
                notices.error(message([&"index uses " as _, &&signature[..] as _, &text as _]));
                return Err(corrupt());
            }
        }
        extensions.push(Extension { signature: *signature, data: content.to_vec() });
    }
    Ok((extensions, is_sparse, resolve_undo))
}

fn parse_resolve_undo(data: &[u8], hash: HashKind) -> Option<BTreeMap<Vec<u8>, ResolveUndo>> {
    let mut records = BTreeMap::new();
    let mut rest = data;
    while !rest.is_empty() {
        let end = rest.iter().position(|&byte| byte == 0)?;
        let path = rest[..end].to_vec();
        rest = &rest[end + 1..];
        let mut stages = [None; 3];
        let mut modes = [0_u16; 3];
        for mode in &mut modes {
            if rest.is_empty() {
                return None;
            }
            let end = rest[1..].iter().position(|&byte| byte == 0)? + 1;
            let text = &rest[..end];
            if text.is_empty() || !text.iter().all(|byte| (b'0'..=b'7').contains(byte)) {
                return None;
            }
            let mut bits = 0_u32;
            for &digit in text {
                bits = bits * 8 + u32::from(digit - b'0');
                if bits > u32::from(u16::MAX) {
                    return None;
                }
            }
            *mode = bits as u16;
            rest = &rest[end + 1..];
        }
        for index in 0..3 {
            if modes[index] == 0 {
                continue;
            }
            let raw = rest.get(..hash.raw_len())?;
            let oid = Oid::from_raw(hash, raw)?;
            stages[index] = Some((Mode::from_bits(modes[index]), oid));
            rest = &rest[hash.raw_len()..];
        }
        records.insert(path, ResolveUndo { stages });
    }
    Some(records)
}

/// Settings from `core.*` and `index.*` that decide stat matching and path checks.
#[derive(Clone, Debug)]
pub struct Settings {
    pub symlinks: bool,
    pub trust_executable: bool,
    pub trust_ctime: bool,
    pub check_stat: bool,
    pub use_nanosec: bool,
    pub ignore_case: bool,
    pub assume_unchanged: bool,
    pub protect_hfs: bool,
    pub protect_ntfs: bool,
    pub max_path: usize,
}

impl Settings {
    pub fn from_config(config: &Config) -> Result<Self> {
        let check_stat = match config.get("core.checkstat") {
            None => true,
            Some(entry) => match entry.string()? {
                value if value.eq_ignore_ascii_case(b"default") => true,
                value if value.eq_ignore_ascii_case(b"minimal") => false,
                value => {
                    return Err(Error::Fatal(message([
                        &"invalid value for 'core.checkstat': '" as _,
                        &value as _,
                        &"'" as _,
                    ])));
                }
            },
        };
        let max_path = match config.integer("index.maxpathlen")? {
            None => (i32::MAX / 2 - 1024) as usize,
            Some(value) if value > i64::from(i32::MAX) => {
                return Err(Error::Fatal(message([
                    &"value for 'index.maxpathlen' exceeds maximum of " as _,
                    &i32::MAX.to_string() as _,
                ])));
            }
            Some(value) if value < 0 => 0,
            Some(value) => value as usize,
        };
        Ok(Self {
            symlinks: config.flag("core.symlinks")?.unwrap_or(true),
            trust_executable: config.flag("core.filemode")?.unwrap_or(true),
            trust_ctime: config.flag("core.trustctime")?.unwrap_or(true),
            check_stat,
            use_nanosec: config.flag("core.usenanosec")?.unwrap_or(false),
            ignore_case: config.flag("core.ignorecase")?.unwrap_or(false),
            assume_unchanged: config.flag("core.ignorestat")?.unwrap_or(false),
            protect_hfs: config.flag("core.protecthfs")?.unwrap_or(false),
            protect_ntfs: config.flag("core.protectntfs")?.unwrap_or(true),
            max_path,
        })
    }
}

/// Everything an index entry needs from the surrounding repository to be compared or added.
pub struct WorkContext<'a> {
    pub hash: HashKind,
    pub settings: Settings,
    pub converter: &'a Converter,
    pub odb: &'a Odb,
    pub objects_dir: &'a Path,
    pub sharing: Sharing,
    pub compression: i32,
    pub empty_blob: Oid,
}

impl<'a> WorkContext<'a> {
    #[allow(clippy::too_many_arguments, reason = "the collaborators an index update uses")]
    pub fn new(
        hash: HashKind,
        settings: Settings,
        converter: &'a Converter,
        odb: &'a Odb,
        objects_dir: &'a Path,
        sharing: Sharing,
        compression: i32,
    ) -> Result<Self> {
        let empty_blob = object::hash_object(hash, ObjectKind::Blob, b"")?;
        Ok(Self {
            hash,
            settings,
            converter,
            odb,
            objects_dir,
            sharing,
            compression,
            empty_blob,
        })
    }
}

/// What `update-index` does to the flags of one path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    None,
    Valid(bool),
    SkipWorktree(bool),
}

#[derive(Clone, Copy, Debug)]
pub struct PathOptions {
    pub add: bool,
    pub replace: bool,
    pub remove: bool,
    pub info_only: bool,
    pub force_remove: bool,
    pub ignore_skip_worktree: bool,
    pub mark: Mark,
}

impl Default for PathOptions {
    fn default() -> Self {
        Self {
            add: false,
            replace: false,
            remove: false,
            info_only: false,
            force_remove: false,
            ignore_skip_worktree: false,
            mark: Mark::None,
        }
    }
}

/// Messages and warnings from updating one path.
#[derive(Clone, Debug, Default)]
pub struct UpdateOutcome {
    /// The verbose action line, such as `add 'file'`, without its newline.
    pub action: Option<Vec<u8>>,
    /// The path names a path outside the indexable tree and is reported as ignored.
    pub ignored: bool,
    pub warnings: Vec<Vec<u8>>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RefreshOptions {
    pub really: bool,
    pub unmerged: bool,
    pub ignore_missing: bool,
    pub ignore_submodules: bool,
    pub quiet: bool,
}

#[derive(Clone, Debug, Default)]
pub struct RefreshOutcome {
    pub has_errors: bool,
    /// Lines such as `file: needs update`, each already newline-terminated.
    pub lines: Vec<Vec<u8>>,
}

const MTIME_CHANGED: u32 = 1 << 0;
const CTIME_CHANGED: u32 = 1 << 1;
const OWNER_CHANGED: u32 = 1 << 2;
const MODE_CHANGED: u32 = 1 << 3;
const INODE_CHANGED: u32 = 1 << 4;
const DATA_CHANGED: u32 = 1 << 5;
const TYPE_CHANGED: u32 = 1 << 6;

#[derive(Clone, Copy, PartialEq, Eq)]
enum PathCheck {
    Ok,
    DirWithSep,
    Invalid,
}

impl Stat {
    pub fn from_metadata(meta: &Metadata) -> Self {
        Self {
            changed: (meta.ctime() as u32, meta.ctime_nsec() as u32),
            modified: (meta.mtime() as u32, meta.mtime_nsec() as u32),
            device: meta.dev() as u32,
            inode: meta.ino() as u32,
            user: meta.uid(),
            group: meta.gid(),
            size: munge_size(meta.size()),
        }
    }
}

fn munge_size(size: u64) -> u32 {
    let truncated = size as u32;
    if truncated == 0 && size != 0 { 0x8000_0000 } else { truncated }
}

fn lstat(path: &[u8]) -> std::io::Result<Metadata> {
    fs::symlink_metadata(Path::new(OsStr::from_bytes(path)))
}

fn is_missing(error: &std::io::Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

fn has_symlink_leading_path(path: &[u8]) -> bool {
    path.iter().enumerate().any(|(at, &byte)| {
        byte == b'/'
            && at > 0
            && lstat(&path[..at]).is_ok_and(|meta| meta.file_type().is_symlink())
    })
}

fn is_ntfs_dotgit(name: &[u8]) -> bool {
    if name.len() >= 4 && name[..4].eq_ignore_ascii_case(b".git") {
        return name[4..].iter().all(|&byte| byte == b'.' || byte == b' ');
    }
    if name.len() >= 5 && name[..5].eq_ignore_ascii_case(b"git~1") {
        return name[5..].iter().all(|&byte| byte == b'.' || byte == b' ');
    }
    false
}

fn is_ntfs_dotgitmodules(name: &[u8]) -> bool {
    if name.len() >= 10 && name[..10].eq_ignore_ascii_case(b".gitmodules") {
        return name[10..].iter().all(|&byte| byte == b'.' || byte == b' ');
    }
    name.len() >= 8
        && name[..8].eq_ignore_ascii_case(b"gi7eba~1")
        && name[8..].iter().all(|&byte| byte == b'.' || byte == b' ')
}

fn is_hfs_dotgit(name: &[u8]) -> bool {
    name.eq_ignore_ascii_case(b".git")
}

fn is_hfs_dotgitmodules(name: &[u8]) -> bool {
    name.eq_ignore_ascii_case(b".gitmodules")
}

/// Upstream `verify_path_internal` on a Unix filesystem.
fn verify_path_internal(path: &[u8], mode: u32, settings: &Settings) -> PathCheck {
    if path.is_empty() || path.len() > settings.max_path {
        return PathCheck::Invalid;
    }
    let kind = mode & 0o170_000;
    let is_dir = kind == 0o040_000;
    let is_symlink = kind == 0o120_000;
    let mut at = 0;
    loop {
        if at == path.len() {
            return PathCheck::Ok;
        }
        if path[at] == b'/' {
            return PathCheck::Invalid;
        }
        let start = at;
        while at < path.len() && path[at] != b'/' {
            at += 1;
        }
        let component = &path[start..at];
        if component == b"." || component == b".." {
            return PathCheck::Invalid;
        }
        if component.eq_ignore_ascii_case(b".git")
            || (settings.protect_ntfs && is_ntfs_dotgit(component))
            || (settings.protect_hfs && is_hfs_dotgit(component))
        {
            return PathCheck::Invalid;
        }
        if is_symlink
            && (component.eq_ignore_ascii_case(b".gitmodules")
                || (settings.protect_ntfs && is_ntfs_dotgitmodules(component))
                || (settings.protect_hfs && is_hfs_dotgitmodules(component)))
        {
            return PathCheck::Invalid;
        }
        if at < path.len() {
            at += 1;
            if at == path.len() {
                return if is_dir { PathCheck::DirWithSep } else { PathCheck::Invalid };
            }
        }
    }
}

/// Upstream `verify_path`: a trailing directory separator alone is refused.
pub fn verify_path(path: &[u8], mode: u32, settings: &Settings) -> bool {
    verify_path_internal(path, mode, settings) == PathCheck::Ok
}

fn create_ce_mode(mode: u32) -> Mode {
    match mode & 0o170_000 {
        0o120_000 => Mode::SYMLINK,
        0o040_000 | 0o160_000 => Mode::GITLINK,
        _ => if mode & 0o100 != 0 { Mode::EXECUTABLE } else { Mode::FILE },
    }
}

fn match_stat_data(stored: &Stat, meta: &Metadata, settings: &Settings) -> u32 {
    let mut changed = 0;
    if stored.modified.0 != meta.mtime() as u32 {
        changed |= MTIME_CHANGED;
    }
    if settings.trust_ctime && settings.check_stat && stored.changed.0 != meta.ctime() as u32 {
        changed |= CTIME_CHANGED;
    }
    if settings.use_nanosec {
        if settings.check_stat && stored.modified.1 != meta.mtime_nsec() as u32 {
            changed |= MTIME_CHANGED;
        }
        if settings.trust_ctime && settings.check_stat && stored.changed.1 != meta.ctime_nsec() as u32 {
            changed |= CTIME_CHANGED;
        }
    }
    if settings.check_stat {
        if stored.user != meta.uid() || stored.group != meta.gid() {
            changed |= OWNER_CHANGED;
        }
        if stored.inode != meta.ino() as u32 {
            changed |= INODE_CHANGED;
        }
        if stored.device != meta.dev() as u32 {
            changed |= INODE_CHANGED;
        }
    }
    if stored.size != munge_size(meta.size()) {
        changed |= DATA_CHANGED;
    }
    changed
}

fn is_racy_stat(timestamp: (u32, u32), stored: &Stat, settings: &Settings) -> bool {
    timestamp.0 != 0
        && if settings.use_nanosec {
            timestamp.0 < stored.modified.0
                || (timestamp.0 == stored.modified.0 && timestamp.1 <= stored.modified.1)
        } else {
            timestamp.0 <= stored.modified.0
        }
}

fn is_racy_timestamp(index: &Index, entry: &Entry, settings: &Settings) -> bool {
    entry.mode != Mode::GITLINK && is_racy_stat(index.timestamp, &entry.stat, settings)
}

fn ce_match_stat_basic(entry: &Entry, meta: &Metadata, work: &WorkContext) -> u32 {
    let mut changed = 0;
    let file_type = meta.file_type();
    if matches!(entry.mode, Mode::FILE | Mode::EXECUTABLE) {
        if !file_type.is_file() {
            changed |= TYPE_CHANGED;
        } else if work.settings.trust_executable
            && (entry.mode.bits() & 0o100) != (meta.mode() as u16 & 0o100)
        {
            changed |= MODE_CHANGED;
        }
    } else if entry.mode == Mode::SYMLINK {
        if !file_type.is_symlink() && (work.settings.symlinks || !file_type.is_file()) {
            changed |= TYPE_CHANGED;
        }
    } else if entry.mode == Mode::GITLINK {
        if !meta.is_dir() {
            changed |= TYPE_CHANGED;
        } else if resolve_gitlink_head(work.hash, &entry.path)
            .is_some_and(|oid| oid != entry.oid)
        {
            changed |= DATA_CHANGED;
        }
        return changed;
    } else if entry.mode == Mode::DIRECTORY && !meta.is_dir() {
        changed |= TYPE_CHANGED;
    }
    changed |= match_stat_data(&entry.stat, meta, &work.settings);
    if entry.stat.size == 0 && entry.oid != work.empty_blob {
        changed |= DATA_CHANGED;
    }
    changed
}

fn ce_modified_check_fs(entry: &Entry, meta: &Metadata, work: &WorkContext) -> Result<bool> {
    let file_type = meta.file_type();
    if file_type.is_file() {
        let Ok(data) = fs::read(Path::new(OsStr::from_bytes(&entry.path))) else {
            return Ok(true);
        };
        let converted = work.converter.convert_to_git(&entry.path, &data, false)?;
        let Ok(oid) = object::hash_object(work.hash, ObjectKind::Blob, &converted.data) else {
            return Ok(true);
        };
        Ok(oid != entry.oid)
    } else if file_type.is_symlink() {
        let Ok(target) = fs::read_link(Path::new(OsStr::from_bytes(&entry.path))) else {
            return Ok(true);
        };
        let target = target.as_os_str().as_bytes();
        let object = match work.odb.read(&entry.oid) {
            Ok(Some(object)) if object.kind == ObjectKind::Blob => object,
            _ => return Ok(true),
        };
        Ok(object.data != target)
    } else if meta.is_dir() && entry.mode == Mode::GITLINK {
        Ok(resolve_gitlink_head(work.hash, &entry.path)
            .is_some_and(|oid| oid != entry.oid))
    } else {
        Ok(true)
    }
}

fn ie_match_stat(
    index: &Index,
    entry: &Entry,
    meta: &Metadata,
    work: &WorkContext,
    ignore_valid: bool,
    ignore_skip_worktree: bool,
    racy_is_dirty: bool,
) -> Result<u32> {
    if !ignore_skip_worktree && entry.skip_worktree {
        return Ok(0);
    }
    if !ignore_valid && entry.assume_valid {
        return Ok(0);
    }
    if entry.intent_to_add {
        return Ok(DATA_CHANGED | TYPE_CHANGED | MODE_CHANGED);
    }
    let mut changed = ce_match_stat_basic(entry, meta, work);
    if changed == 0
        && is_racy_timestamp(index, entry, &work.settings)
        && (racy_is_dirty || ce_modified_check_fs(entry, meta, work)?)
    {
        changed |= DATA_CHANGED;
    }
    Ok(changed)
}

fn ie_modified(
    entry: &Entry,
    meta: &Metadata,
    work: &WorkContext,
    changed: u32,
) -> Result<bool> {
    if changed == 0 {
        return Ok(false);
    }
    if changed & (MODE_CHANGED | TYPE_CHANGED) != 0 {
        return Ok(true);
    }
    ce_modified_check_fs(entry, meta, work)
}

enum Refreshed {
    Unchanged { mark_uptodate: bool },
    MissingIgnored,
    Updated(Box<Entry>),
    Problem { content_changed: bool },
}

fn refresh_entry(
    index: &Index,
    entry: &Entry,
    work: &WorkContext,
    options: RefreshOptions,
) -> Result<Refreshed> {
    if entry.uptodate {
        return Ok(Refreshed::Unchanged { mark_uptodate: false });
    }
    if entry.skip_worktree {
        return Ok(Refreshed::Unchanged { mark_uptodate: true });
    }
    if !options.really && entry.assume_valid {
        return Ok(Refreshed::Unchanged { mark_uptodate: true });
    }
    if has_symlink_leading_path(&entry.path) {
        if options.ignore_missing {
            return Ok(Refreshed::MissingIgnored);
        }
        return Ok(Refreshed::Problem { content_changed: false });
    }
    let meta = match lstat(&entry.path) {
        Ok(meta) => meta,
        Err(error) => {
            if error.kind() == ErrorKind::NotFound && options.ignore_missing {
                return Ok(Refreshed::MissingIgnored);
            }
            return Ok(Refreshed::Problem { content_changed: false });
        }
    };
    let changed = ie_match_stat(index, entry, &meta, work, options.really, false, false)?;
    if changed == 0 {
        return Ok(Refreshed::Unchanged { mark_uptodate: entry.mode != Mode::GITLINK });
    }
    if ie_modified(entry, &meta, work, changed)? {
        return Ok(Refreshed::Problem { content_changed: true });
    }
    let mut updated = entry.clone();
    updated.stat = Stat::from_metadata(&meta);
    if work.settings.assume_unchanged {
        updated.assume_valid = true;
    }
    updated.uptodate = meta.file_type().is_file();
    Ok(Refreshed::Updated(Box::new(updated)))
}

fn ce_mode_from_stat(work: &WorkContext, old: Option<&Entry>, meta: &Metadata) -> Mode {
    let raw = meta.mode();
    if meta.file_type().is_file()
        && !work.settings.symlinks
        && old.is_some_and(|entry| entry.mode == Mode::SYMLINK)
    {
        return Mode::SYMLINK;
    }
    if meta.file_type().is_file() && !work.settings.trust_executable {
        if let Some(entry) = old
            && matches!(entry.mode, Mode::FILE | Mode::EXECUTABLE)
        {
            return entry.mode;
        }
        return Mode::FILE;
    }
    create_ce_mode(raw)
}

fn quoted_action(verb: &str, path: &[u8]) -> Vec<u8> {
    let mut line = format!("{verb} '").into_bytes();
    line.extend_from_slice(path);
    line.push(b'\'');
    line
}

fn add_report(path: &[u8]) -> Vec<u8> {
    quoted_action("add", path)
}

fn chmod_report(flip: char, path: &[u8]) -> Vec<u8> {
    quoted_action(&format!("chmod {flip}x"), path)
}

fn path_is_below(parent: &[u8], child: &[u8]) -> bool {
    child.len() > parent.len()
        && child.starts_with(parent)
        && child[parent.len()] == b'/'
}

/// The gitdir of a submodule worktree, from its `.git` directory or gitfile.
fn gitlink_gitdir(submodule: &Path) -> Option<PathBuf> {
    let dot_git = submodule.join(".git");
    let meta = fs::symlink_metadata(&dot_git).ok()?;
    if meta.is_dir() {
        return is_git_directory(&dot_git).then_some(dot_git);
    }
    if !meta.is_file() || meta.len() > (1 << 20) {
        return None;
    }
    let text = fs::read(&dot_git).ok()?;
    let end = text.iter().rposition(|byte| !matches!(byte, b'\n' | b'\r')).map_or(0, |at| at + 1);
    let rest = text[..end].strip_prefix(b"gitdir: ")?;
    if rest.is_empty() {
        return None;
    }
    let named = Path::new(OsStr::from_bytes(rest));
    let git_dir = if named.is_absolute() { named.to_path_buf() } else { submodule.join(named) };
    is_git_directory(&git_dir).then_some(git_dir)
}

fn is_git_directory(path: &Path) -> bool {
    let valid_head = fs::read(path.join("HEAD")).is_ok_and(|head| {
        let trimmed = trim_trailing_newlines(&head);
        if let Some(target) = trimmed.strip_prefix(b"ref:") {
            let target = target.trim_ascii_start();
            return target.starts_with(b"refs/") || target.starts_with(b"HEAD");
        }
        Oid::from_hex(HashKind::Sha1, trimmed).is_some()
            || Oid::from_hex(HashKind::Sha256, trimmed).is_some()
    });
    valid_head && path.join("objects").is_dir() && path.join("refs").is_dir()
}

fn trim_trailing_newlines(text: &[u8]) -> &[u8] {
    let end = text
        .iter()
        .rposition(|byte| !matches!(byte, b'\n' | b'\r'))
        .map_or(0, |at| at + 1);
    &text[..end]
}

fn read_ref_file(git_dir: &Path, name: &[u8]) -> Option<Oid> {
    let path = git_dir.join(OsStr::from_bytes(name));
    if let Ok(text) = fs::read(path) {
        let trimmed = trim_trailing_newlines(&text);
        if let Some(oid) = Oid::from_hex(HashKind::Sha1, trimmed)
            .or_else(|| Oid::from_hex(HashKind::Sha256, trimmed))
        {
            return Some(oid);
        }
        if let Some(target) = trimmed.strip_prefix(b"ref:") {
            let target = target.trim_ascii_start();
            if target != name {
                return read_ref_file(git_dir, target);
            }
        }
    }
    let packed = fs::read(git_dir.join("packed-refs")).ok()?;
    for line in packed.split(|&byte| byte == b'\n') {
        if line.is_empty() || line[0] == b'#' || line[0] == b'^' {
            continue;
        }
        let mut fields = line.splitn(2, |&byte| byte == b' ');
        let (Some(hex), Some(refname)) = (fields.next(), fields.next()) else { continue };
        if refname == name {
            let trimmed = trim_trailing_newlines(hex);
            return Oid::from_hex(HashKind::Sha1, trimmed)
                .or_else(|| Oid::from_hex(HashKind::Sha256, trimmed));
        }
    }
    None
}

/// Upstream `repo_resolve_gitlink_ref(submodule, "HEAD")`.
fn resolve_gitlink_head(hash: HashKind, path: &[u8]) -> Option<Oid> {
    let submodule = Path::new(OsStr::from_bytes(path));
    let git_dir = gitlink_gitdir(submodule)?;
    let head = fs::read(git_dir.join("HEAD")).ok()?;
    let trimmed = trim_trailing_newlines(&head);
    let oid = if let Some(target) = trimmed.strip_prefix(b"ref:") {
        let name = trim_trailing_newlines(target.trim_ascii_start());
        read_ref_file(&git_dir, name)?
    } else {
        Oid::from_hex(HashKind::Sha1, trimmed)
            .or_else(|| Oid::from_hex(HashKind::Sha256, trimmed))?
    };
    (oid.kind() == hash).then_some(oid)
}

fn encode_varint(mut value: u64, out: &mut Vec<u8>) {
    let mut buffer = [0_u8; 16];
    let mut pos = buffer.len() - 1;
    buffer[pos] = (value & 127) as u8;
    loop {
        value >>= 7;
        if value == 0 {
            break;
        }
        value -= 1;
        pos -= 1;
        buffer[pos] = 128 | (value & 127) as u8;
    }
    out.extend_from_slice(&buffer[pos..]);
}

fn parse_decimal_u32(text: &[u8]) -> Option<u32> {
    if text.is_empty() || !text.iter().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let text = std::str::from_utf8(text).ok()?;
    text.parse().ok()
}

fn index_write_version(environment: &Environment, config: &Config) -> Result<u32> {
    let default_version = 3;
    if let Some(name) = environment.get("GIT_INDEX_VERSION") {
        return Ok(match parse_decimal_u32(name.as_bytes()) {
            Some(version) if (2..=4).contains(&version) => version,
            _ => default_version,
        });
    }
    let many_files = config.flag("feature.manyfiles")?.unwrap_or(false);
    let mut version: i64 = if many_files { 4 } else { -1 };
    if let Ok(Some(configured)) = config.integer("index.version") {
        version = configured;
    }
    Ok(if version < 0 {
        default_version
    } else if (2..=4).contains(&version) {
        version as u32
    } else {
        default_version
    })
}

fn skip_index_hash(config: &Config) -> Result<bool> {
    let many_files = config.flag("feature.manyfiles")?.unwrap_or(false);
    Ok(config.flag("index.skiphash")?.unwrap_or(many_files))
}

fn write_resolve_undo(records: &BTreeMap<Vec<u8>, ResolveUndo>) -> Vec<u8> {
    let mut out = Vec::new();
    for (path, record) in records {
        if record.stages.iter().all(Option::is_none) {
            continue;
        }
        out.extend_from_slice(path);
        out.push(0);
        for stage in &record.stages {
            let bits = stage.map_or(0, |(mode, _)| mode.bits());
            out.extend_from_slice(format!("{bits:o}").as_bytes());
            out.push(0);
        }
        for (_, oid) in record.stages.iter().flatten() {
            out.extend_from_slice(oid.as_raw());
        }
    }
    out
}

pub fn write_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_be_bytes());
}

impl Index {
    pub fn changed(&self) -> bool {
        self.changed
    }

    pub fn clear_changed(&mut self) {
        self.changed = false;
    }

    pub fn set_version(&mut self, version: u32) {
        if self.version != version {
            self.version = version;
            self.changed = true;
        }
    }

    pub fn encode(
        &mut self,
        work: &WorkContext,
        environment: &Environment,
        config: &Config,
    ) -> Result<Vec<u8>> {
        let extended = self.entries.iter().any(|entry| entry.skip_worktree || entry.intent_to_add);
        let mut version = if self.version == 0 {
            index_write_version(environment, config)?
        } else {
            self.version
        };
        if version == 2 || version == 3 {
            version = if extended { 3 } else { 2 };
        }
        self.version = version;
        let skip_hash = skip_index_hash(config)?;
        let mut out = Vec::new();
        out.extend_from_slice(b"DIRC");
        write_u32(&mut out, version);
        write_u32(&mut out, u32::try_from(self.entries.len()).map_err(|_| Error::fatal("index too large"))?);
        let mut previous: Vec<u8> = Vec::new();
        for original in &self.entries {
            let mut entry = original.clone();
            if !entry.uptodate && is_racy_timestamp(self, &entry, &work.settings)
                && let Ok(meta) = lstat(&entry.path)
                && ce_match_stat_basic(&entry, &meta, work) == 0
                && ce_modified_check_fs(&entry, &meta, work)?
            {
                entry.stat.size = 0;
            }
            let start = out.len();
            write_u32(&mut out, entry.stat.changed.0);
            write_u32(&mut out, entry.stat.changed.1);
            write_u32(&mut out, entry.stat.modified.0);
            write_u32(&mut out, entry.stat.modified.1);
            write_u32(&mut out, entry.stat.device);
            write_u32(&mut out, entry.stat.inode);
            write_u32(&mut out, u32::from(entry.mode.bits()));
            write_u32(&mut out, entry.stat.user);
            write_u32(&mut out, entry.stat.group);
            write_u32(&mut out, entry.stat.size);
            out.extend_from_slice(entry.oid.as_raw());
            let name_len = entry.path.len().min(0x0fff) as u16;
            let has_extended = entry.skip_worktree || entry.intent_to_add;
            let mut flags = name_len | (entry.stage.number() << 12);
            if entry.assume_valid {
                flags |= ASSUME_VALID;
            }
            if has_extended {
                flags |= EXTENDED;
            }
            out.extend_from_slice(&flags.to_be_bytes());
            if has_extended {
                let more = (if entry.skip_worktree { SKIP_WORKTREE } else { 0 })
                    | (if entry.intent_to_add { INTENT_TO_ADD } else { 0 });
                out.extend_from_slice(&more.to_be_bytes());
            }
            if version == 4 {
                let common = entry
                    .path
                    .iter()
                    .zip(previous.iter())
                    .take_while(|(a, b)| a == b)
                    .count();
                encode_varint((previous.len() - common) as u64, &mut out);
                out.extend_from_slice(&entry.path[common..]);
                out.push(0);
                previous = entry.path;
            } else {
                out.extend_from_slice(&entry.path);
                out.push(0);
                while !(out.len() - start).is_multiple_of(8) {
                    out.push(0);
                }
            }
        }
        if !self.resolve_undo.is_empty() {
            let content = write_resolve_undo(&self.resolve_undo);
            if !content.is_empty() {
                out.extend_from_slice(b"REUC");
                write_u32(&mut out, u32::try_from(content.len()).map_err(|_| Error::fatal("index extension too large"))?);
                out.extend_from_slice(&content);
            }
        }
        if skip_hash {
            out.extend(std::iter::repeat_n(0_u8, work.hash.raw_len()));
        } else {
            let mut hasher = work.hash.hasher();
            hasher.update(&out);
            let oid = hasher
                .finish()
                .map_err(|_| Error::fatal("SHA-1 appears to be part of a collision attack"))?;
            out.extend_from_slice(oid.as_raw());
        }
        Ok(out)
    }

    fn find_pos(&self, path: &[u8], stage: Stage) -> usize {
        self.entries.partition_point(|entry| {
            entry.path.as_slice() < path
                || (entry.path.as_slice() == path && entry.stage < stage)
        })
    }

    fn stage0_position(&self, path: &[u8]) -> Option<usize> {
        let pos = self.find_pos(path, Stage::Merged);
        self.entries
            .get(pos)
            .filter(|entry| entry.path == path && entry.stage == Stage::Merged)
            .map(|_| pos)
    }

    fn remove_entry_at(&mut self, pos: usize) {
        let entry = self.entries.remove(pos);
        if entry.stage != Stage::Merged {
            let record = self
                .resolve_undo
                .entry(entry.path.clone())
                .or_insert(ResolveUndo { stages: [None; 3] });
            record.stages[entry.stage.number() as usize - 1] = Some((entry.mode, entry.oid));
        }
        self.changed = true;
    }

    pub fn remove_file(&mut self, path: &[u8]) {
        let pos = self.entries.partition_point(|entry| entry.path.as_slice() < path);
        while pos < self.entries.len() && self.entries[pos].path == path {
            self.remove_entry_at(pos);
        }
    }

    fn add_entry(
        &mut self,
        entry: Entry,
        allow_add: bool,
        allow_replace: bool,
        settings: &Settings,
    ) -> Result<()> {
        let pos = self.find_pos(&entry.path, entry.stage);
        if let Some(existing) = self.entries.get(pos)
            && existing.path == entry.path
            && existing.stage == entry.stage
        {
            self.entries[pos] = entry;
            self.changed = true;
            return Ok(());
        }
        let mut allowed = allow_add;
        if entry.stage == Stage::Merged {
            while pos < self.entries.len() && self.entries[pos].path == entry.path {
                self.remove_entry_at(pos);
                allowed = true;
            }
        }
        if !allowed {
            return Err(Error::Failed {
                message: message([&entry.path as _, &": cannot add to the index - missing --add option?" as _]),
                status: 1,
            });
        }
        if verify_path_internal(&entry.path, u32::from(entry.mode.bits()), settings) == PathCheck::Invalid {
            return Err(Error::Failed {
                message: message([&"invalid path '" as _, &entry.path as _, &"'" as _]),
                status: 1,
            });
        }
        loop {
            let conflict = self.entries.iter().position(|other| {
                other.stage == entry.stage
                    && (path_is_below(&entry.path, &other.path)
                        || path_is_below(&other.path, &entry.path))
            });
            let Some(at) = conflict else { break };
            if !allow_replace {
                return Err(Error::Failed {
                    message: message([
                        &"'" as _,
                        &entry.path as _,
                        &"' appears as both a file and as a directory" as _,
                    ]),
                    status: 1,
                });
            }
            self.remove_entry_at(at);
        }
        let pos = self.find_pos(&entry.path, entry.stage);
        self.entries.insert(pos, entry);
        self.changed = true;
        Ok(())
    }

    #[allow(clippy::too_many_arguments, reason = "an explicit entry and the add policy it obeys")]
    pub fn add_cacheinfo(
        &mut self,
        work: &WorkContext,
        mode: u32,
        oid: Oid,
        path: &[u8],
        stage: u8,
        allow_add: bool,
        allow_replace: bool,
    ) -> Result<()> {
        if !verify_path(path, mode, &work.settings) {
            return Err(Error::Failed {
                message: message([&"Invalid path '" as _, &path as _, &"'" as _]),
                status: 1,
            });
        }
        let Some(stage) = Stage::from_number(stage) else {
            return Err(Error::fatal("invalid stage"));
        };
        let entry = Entry {
            path: path.to_vec(),
            stage,
            mode: create_ce_mode(mode),
            oid,
            stat: Stat::default(),
            assume_valid: work.settings.assume_unchanged,
            skip_worktree: false,
            intent_to_add: false,
            uptodate: false,
        };
        self.add_entry(entry, allow_add, allow_replace, &work.settings)
    }

    fn mark_flags(&mut self, path: &[u8], which: Mark, mark: bool) -> bool {
        let Some(pos) = self.stage0_position(path) else { return false };
        match which {
            Mark::Valid(_) => self.entries[pos].assume_valid = mark,
            Mark::SkipWorktree(_) => self.entries[pos].skip_worktree = mark,
            Mark::None => return false,
        }
        self.changed = true;
        true
    }

    pub fn chmod_path(&mut self, flip: char, path: &[u8]) -> Result<Vec<u8>> {
        let fail = || {
            Error::Fatal(message([
                &"git update-index: cannot chmod " as _,
                &format!("{flip}x").as_bytes() as _,
                &" '" as _,
                &path as _,
                &"'" as _,
            ]))
        };
        let Some(pos) = self.stage0_position(path) else { return Err(fail()) };
        let mode = match (self.entries[pos].mode, flip) {
            (Mode::FILE | Mode::EXECUTABLE, '+') => Mode::EXECUTABLE,
            (Mode::FILE | Mode::EXECUTABLE, '-') => Mode::FILE,
            _ => return Err(fail()),
        };
        self.entries[pos].mode = mode;
        self.changed = true;
        Ok(chmod_report(flip, path))
    }

    pub fn clear_resolve_undo(&mut self) {
        if !self.resolve_undo.is_empty() {
            self.resolve_undo.clear();
            self.changed = true;
        }
    }

    pub fn unresolve_path(&mut self, path: &[u8], settings: &Settings) -> Result<bool> {
        let Some(record) = self.resolve_undo.remove(path) else { return Ok(true) };
        self.changed = true;
        let pos = self.find_pos(path, Stage::Merged);
        if let Some(entry) = self.entries.get(pos)
            && entry.path == path
            && entry.stage != Stage::Merged
        {
            return Ok(true);
        }
        if self
            .entries
            .get(pos)
            .is_some_and(|entry| entry.path == path && entry.stage == Stage::Merged)
        {
            self.remove_entry_at(pos);
        }
        for (index, stage) in record.stages.iter().enumerate() {
            let Some((mode, oid)) = stage else { continue };
            let Some(stage) = Stage::from_number((index + 1) as u8) else { return Ok(false) };
            let entry = Entry {
                path: path.to_vec(),
                stage,
                mode: *mode,
                oid: *oid,
                stat: Stat::default(),
                assume_valid: false,
                skip_worktree: false,
                intent_to_add: false,
                uptodate: false,
            };
            if self.add_entry(entry, true, false, settings).is_err() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn index_path(
        &self,
        work: &WorkContext,
        path: &[u8],
        meta: &Metadata,
        options: &PathOptions,
        outcome: &mut UpdateOutcome,
    ) -> Result<Oid> {
        let file_type = meta.file_type();
        if file_type.is_file() {
            let data = fs::read(Path::new(OsStr::from_bytes(path))).map_err(|error| {
                Error::Fatal(message([
                    &"open(\"" as _,
                    &path as _,
                    &"\"): " as _,
                    &errno_text(&error) as _,
                ]))
            })?;
            let converted = work.converter.convert_to_git(path, &data, !options.info_only)?;
            outcome.warnings.extend(converted.warnings.iter().cloned());
            let oid = object::hash_object(work.hash, ObjectKind::Blob, &converted.data)?;
            if !options.info_only {
                loose::write(
                    work.objects_dir,
                    work.sharing,
                    work.compression,
                    ObjectKind::Blob,
                    &converted.data,
                    oid,
                )?;
            }
            Ok(oid)
        } else if file_type.is_symlink() {
            let target = fs::read_link(Path::new(OsStr::from_bytes(path))).map_err(|error| {
                Error::Fatal(message([
                    &"readlink(\"" as _,
                    &path as _,
                    &"\"): " as _,
                    &errno_text(&error) as _,
                ]))
            })?;
            let data = target.as_os_str().as_bytes();
            let oid = object::hash_object(work.hash, ObjectKind::Blob, data)?;
            if !options.info_only {
                loose::write(
                    work.objects_dir,
                    work.sharing,
                    work.compression,
                    ObjectKind::Blob,
                    data,
                    oid,
                )?;
            }
            Ok(oid)
        } else if meta.is_dir() {
            resolve_gitlink_head(work.hash, path).ok_or_else(|| {
                Error::Fatal(message([
                    &"'" as _,
                    &path as _,
                    &"' does not have a commit checked out" as _,
                ]))
            })
        } else {
            Err(Error::Fatal(message([&path as _, &": unsupported file type" as _])))
        }
    }

    fn add_one_path(
        &mut self,
        work: &WorkContext,
        old: Option<&Entry>,
        path: &[u8],
        meta: &Metadata,
        options: &PathOptions,
        outcome: &mut UpdateOutcome,
    ) -> Result<()> {
        if let Some(old) = old
            && old.stage == Stage::Merged
            && ie_match_stat(self, old, meta, work, false, false, false)? == 0
        {
            return Ok(());
        }
        let mode = ce_mode_from_stat(work, old, meta);
        let oid = self.index_path(work, path, meta, options, outcome)?;
        let entry = Entry {
            path: path.to_vec(),
            stage: Stage::Merged,
            mode,
            oid,
            stat: Stat::from_metadata(meta),
            assume_valid: work.settings.assume_unchanged,
            skip_worktree: false,
            intent_to_add: false,
            uptodate: meta.file_type().is_file(),
        };
        self.add_entry(entry, options.add, options.replace, &work.settings)
    }

    fn remove_one_path(&mut self, path: &[u8], options: &PathOptions) -> Result<()> {
        if !options.remove {
            return Err(Error::Fatal(message([&"Unable to process path " as _, &path as _])));
        }
        self.remove_file(path);
        Ok(())
    }

    fn process_directory(
        &mut self,
        work: &WorkContext,
        path: &[u8],
        meta: &Metadata,
        existing: Option<Entry>,
        options: &PathOptions,
        outcome: &mut UpdateOutcome,
    ) -> Result<()> {
        if let Some(existing) = existing {
            if existing.mode == Mode::GITLINK {
                if resolve_gitlink_head(work.hash, path).is_none() {
                    return Ok(());
                }
                return self.add_one_path(work, Some(&existing), path, meta, options, outcome);
            }
            return self.remove_one_path(path, options);
        }
        if self.entries.iter().any(|entry| path_is_below(path, &entry.path)) {
            return Err(Error::Fatal(message([&"Unable to process path " as _, &path as _])));
        }
        if resolve_gitlink_head(work.hash, path).is_some() {
            self.add_one_path(work, None, path, meta, options, outcome)
        } else {
            Err(Error::Fatal(message([&"Unable to process path " as _, &path as _])))
        }
    }

    pub fn update_worktree_path(
        &mut self,
        work: &WorkContext,
        path: &[u8],
        options: &PathOptions,
    ) -> Result<UpdateOutcome> {
        let mut outcome = UpdateOutcome::default();
        let (meta, stat_error) = if options.mark != Mark::None || options.force_remove {
            (None, None)
        } else {
            match lstat(path) {
                Ok(meta) => (Some(meta), None),
                Err(error) => (None, Some(error)),
            }
        };
        let mode = meta.as_ref().map_or(0, |meta| meta.mode());
        if !verify_path(path, mode, &work.settings) {
            outcome.ignored = true;
            return Ok(outcome);
        }
        match options.mark {
            Mark::Valid(mark) => {
                if !self.mark_flags(path, Mark::Valid(mark), mark) {
                    return Err(Error::Fatal(message([&"Unable to mark file " as _, &path as _])));
                }
                return Ok(outcome);
            }
            Mark::SkipWorktree(mark) => {
                if !self.mark_flags(path, Mark::SkipWorktree(mark), mark) {
                    return Err(Error::Fatal(message([&"Unable to mark file " as _, &path as _])));
                }
                return Ok(outcome);
            }
            Mark::None => {}
        }
        if options.force_remove {
            self.remove_file(path);
            outcome.action = Some(quoted_action("remove", path));
            return Ok(outcome);
        }
        if has_symlink_leading_path(path) {
            return Err(Error::Fatal(message([&"Unable to process path " as _, &path as _])));
        }
        let existing = self.find(path, Stage::Merged)?.cloned();
        if let Some(entry) = &existing
            && entry.skip_worktree
        {
            if !options.ignore_skip_worktree && options.remove {
                self.remove_file(path);
            }
            outcome.action = Some(add_report(path));
            return Ok(outcome);
        }
        if let Some(error) = stat_error {
            if is_missing(&error) {
                self.remove_one_path(path, options)?;
                outcome.action = Some(add_report(path));
                return Ok(outcome);
            }
            return Err(Error::Fatal(message([&"Unable to process path " as _, &path as _])));
        }
        let Some(meta) = meta else {
            return Err(Error::Fatal(message([&"Unable to process path " as _, &path as _])));
        };
        if meta.is_dir() {
            self.process_directory(work, path, &meta, existing, options, &mut outcome)?;
        } else {
            self.add_one_path(work, existing.as_ref(), path, &meta, options, &mut outcome)?;
        }
        outcome.action = Some(add_report(path));
        Ok(outcome)
    }

    pub fn has_racy_timestamp(&self, settings: &Settings) -> bool {
        self.entries
            .iter()
            .any(|entry| is_racy_timestamp(self, entry, settings))
    }

    pub fn refresh(&mut self, work: &WorkContext, options: RefreshOptions) -> Result<RefreshOutcome> {
        let mut outcome = RefreshOutcome::default();
        let mut at = 0;
        while at < self.entries.len() {
            let entry = self.entries[at].clone();
            if options.ignore_submodules && entry.mode == Mode::GITLINK {
                at += 1;
                continue;
            }
            if entry.mode == Mode::DIRECTORY {
                at += 1;
                continue;
            }
            if entry.stage != Stage::Merged {
                let path = entry.path.clone();
                let mut next = at + 1;
                while next < self.entries.len() && self.entries[next].path == path {
                    next += 1;
                }
                at = next;
                if options.unmerged {
                    continue;
                }
                let mut line = path;
                line.extend_from_slice(b": needs merge\n");
                outcome.lines.push(line);
                outcome.has_errors = true;
                continue;
            }
            match refresh_entry(self, &entry, work, options)? {
                Refreshed::Unchanged { mark_uptodate } => {
                    if mark_uptodate {
                        self.entries[at].uptodate = true;
                    }
                }
                Refreshed::MissingIgnored => {}
                Refreshed::Updated(updated) => {
                    self.entries[at] = *updated;
                    self.changed = true;
                }
                Refreshed::Problem { content_changed } => {
                    if options.really && content_changed {
                        self.entries[at].assume_valid = false;
                        self.changed = true;
                    }
                    if !options.quiet {
                        let mut line = entry.path;
                        line.extend_from_slice(b": needs update\n");
                        outcome.lines.push(line);
                    }
                    outcome.has_errors = true;
                }
            }
            at += 1;
        }
        if self.has_racy_timestamp(&work.settings) {
            self.changed = true;
        }
        Ok(outcome)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Serializes entries given as path, stage, mode and extended flags, in the given order.
    pub(crate) struct Builder {
        pub version: u32,
        pub hash: HashKind,
        pub entries: Vec<(Vec<u8>, u16, Mode, u16, Oid)>,
        pub extensions: Vec<u8>,
    }

    impl Builder {
        pub(crate) fn new(version: u32, hash: HashKind) -> Self {
            Self { version, hash, entries: Vec::new(), extensions: Vec::new() }
        }

        pub(crate) fn add(mut self, path: &str, stage: u16, mode: Mode, oid: Oid) -> Self {
            self.entries.push((path.as_bytes().to_vec(), stage, mode, 0, oid));
            self
        }

        fn body(&self) -> Vec<u8> {
            let mut out = b"DIRC".to_vec();
            out.extend_from_slice(&self.version.to_be_bytes());
            out.extend_from_slice(&u32::try_from(self.entries.len()).unwrap().to_be_bytes());
            let mut previous: &[u8] = b"";
            for (path, stage, mode, more, oid) in &self.entries {
                let start = out.len();
                for field in [1, 2, 3, 4, 5, 6, u32::from(mode.bits()), 7, 8, 9] {
                    out.extend_from_slice(&u32::to_be_bytes(field));
                }
                out.extend_from_slice(oid.as_raw());
                let length = u16::try_from(path.len().min(0xfff)).unwrap();
                let extended = if *more == 0 { 0 } else { EXTENDED };
                out.extend_from_slice(&(length | stage << 12 | extended).to_be_bytes());
                if *more != 0 {
                    out.extend_from_slice(&more.to_be_bytes());
                }
                if self.version == 4 {
                    let shared = path.iter().zip(previous).take_while(|(a, b)| a == b).count();
                    let strip = previous.len() - shared;
                    assert!(strip < 128);
                    out.push(u8::try_from(strip).unwrap());
                    out.extend_from_slice(&path[shared..]);
                    out.push(0);
                } else {
                    out.extend_from_slice(path);
                    out.push(0);
                    while !(out.len() - start).is_multiple_of(8) {
                        out.push(0);
                    }
                }
                previous = path;
            }
            out.extend_from_slice(&self.extensions);
            out
        }

        pub(crate) fn build(&self) -> Vec<u8> {
            sealed(self.body(), self.hash)
        }
    }

    fn sealed(mut body: Vec<u8>, hash: HashKind) -> Vec<u8> {
        let mut hasher = hash.hasher();
        hasher.update(&body);
        body.extend_from_slice(hasher.finish().unwrap().as_raw());
        body
    }

    fn parse(data: &[u8], hash: HashKind) -> Result<Index> {
        Index::parse(Path::new("index"), data, hash, &Notices::default())
    }

    fn id(hash: HashKind) -> Oid {
        Oid::from_raw(hash, &vec![3; hash.raw_len()]).unwrap()
    }

    fn sample(version: u32, hash: HashKind) -> Builder {
        let long = "x".repeat(5000);
        let mut builder = Builder::new(version, hash)
            .add("a", 0, Mode::FILE, id(hash))
            .add("dir/both", 1, Mode::FILE, id(hash))
            .add("dir/both", 2, Mode::EXECUTABLE, id(hash))
            .add("dir/both", 3, Mode::SYMLINK, id(hash))
            .add(&format!("dir/{long}"), 0, Mode::GITLINK, id(hash));
        if version > 2 {
            builder.entries[0].3 = SKIP_WORKTREE;
        }
        builder.extensions = b"TREE\0\0\0\x02hiEXTR\0\0\0\0".to_vec();
        builder
    }

    #[test]
    fn every_version_and_hash_reads_back() {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            for version in [2, 3, 4] {
                let notices = Notices::default();
                let data = sample(version, hash).build();
                let index = Index::parse(Path::new("index"), &data, hash, &notices).unwrap();
                assert_eq!((index.version(), index.entries().len()), (version, 5));
                let first = &index.entries()[0];
                assert_eq!((first.stat.size, first.stat.modified, first.stat.user), (9, (3, 4), 7));
                assert_eq!(first.skip_worktree, version > 2);
                assert_eq!(index.stages(b"dir/both").unwrap().len(), 3);
                let ours = index.find(b"dir/both", Stage::Ours).unwrap().unwrap();
                assert_eq!((ours.mode, ours.oid), (Mode::EXECUTABLE, id(hash)));
                assert_eq!(index.find(b"dir/both", Stage::Merged), Ok(None));
                assert_eq!(index.find(b"dir", Stage::Merged), Ok(None));
                assert_eq!(index.entries()[4].path.len(), 5004);
                assert_eq!(index.extension(*b"TREE"), Some(&b"hi"[..]));
                assert_eq!(notices.take(), [Notice::Plain(b"ignoring EXTR extension".to_vec())]);
            }
        }
    }

    #[test]
    fn a_wrong_checksum_is_refused_and_a_null_one_is_not_checked() {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let mut data = sample(2, hash).build();
            let end = data.len() - hash.raw_len();
            data[end] ^= 1;
            assert_eq!(parse(&data, hash).unwrap_err(), Error::fatal("index file corrupt"));
            data[end..].fill(0);
            assert_eq!(parse(&data, hash).unwrap().entries().len(), 5);
        }
    }

    #[test]
    fn truncated_files_are_errors_at_every_length() {
        let hash = HashKind::Sha1;
        for version in [2, 4] {
            let mut builder = sample(version, hash);
            builder.entries.pop();
            let body = builder.body();
            let between_extensions = [body.len() - builder.extensions.len(), body.len() - 8];
            for length in 0..body.len() {
                let cut = sealed(body[..length].to_vec(), hash);
                assert_eq!(parse(&cut, hash).is_ok(), between_extensions.contains(&length), "{length}");
            }
        }
        assert_eq!(parse(b"DIRC", hash).unwrap_err(), Error::fatal("index: index file smaller than expected"));
    }

    #[test]
    fn hostile_content_is_refused() {
        let hash = HashKind::Sha1;
        let id = id(hash);
        let failure = |builder: Builder| parse(&builder.build(), hash).unwrap_err();
        let new = |version| Builder::new(version, hash);
        let file = Mode::FILE;
        assert_eq!(failure(new(5)), Error::fatal("index file corrupt"));
        assert_eq!(
            failure(new(2).add("b", 0, file, id).add("a", 0, file, id)),
            Error::fatal("unordered stage entries in index")
        );
        assert_eq!(
            failure(new(2).add("a", 0, file, id).add("a", 1, file, id)),
            Error::fatal("multiple stage entries for merged file 'a'")
        );
        assert_eq!(
            failure(new(2).add("a", 2, file, id).add("a", 1, file, id)),
            Error::fatal("unordered stage entries for 'a'")
        );
        let with = |extensions: &[u8]| Builder { extensions: extensions.to_vec(), ..new(2) };
        assert_eq!(failure(with(b"zzzz\0\0\0\0")), Error::fatal("index file corrupt"));
        assert_eq!(failure(with(b"TREE\xff\xff\xff\xff")), Error::fatal("index file corrupt"));
        let link = [&b"link\0\0\0\x14"[..], &[1; 20]].concat();
        assert!(matches!(failure(with(&link)), Error::Unsupported(_)));

        let mut unknown = new(3).add("a", 0, file, id);
        unknown.entries[0].3 = 1;
        assert_eq!(failure(unknown), Error::fatal("unknown index entry format 0x00010000"));

        let mut body = new(4).add("a", 0, file, id).body();
        let strip = body.len() - 3;
        body[strip] = 9;
        let error = parse(&sealed(body, hash), hash).unwrap_err();
        assert_eq!(error, Error::fatal("malformed name field in the index, near path ''"));

        let mut many = new(2).body();
        many[8..12].copy_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(parse(&sealed(many, hash), hash).unwrap_err(), Error::fatal("index file corrupt"));
    }

    #[test]
    fn paths_inside_a_sparse_directory_are_refused() {
        let hash = HashKind::Sha1;
        let mut builder = Builder::new(3, hash)
            .add("a", 0, Mode::FILE, id(hash))
            .add("dir/", 0, Mode::DIRECTORY, id(hash));
        builder.extensions = b"sdir\0\0\0\0".to_vec();
        let index = parse(&builder.build(), hash).unwrap();
        assert!(index.is_sparse());
        assert!(matches!(index.find(b"dir/x", Stage::Merged), Err(Error::Unsupported(_))));
        assert_eq!(index.find(b"e", Stage::Merged), Ok(None));
    }
}
