//! Reading the index, versions 2 to 4. Split indexes are refused, and so is any lookup that
//! needs a sparse directory expanded.

use std::cmp::Ordering;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::odb::{Notice, Notices};
use crate::oid::{HashKind, Oid};
use crate::repository::Repository;
use crate::tree::Mode;
use crate::{Error, Result};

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
            Ok(data) => Self::parse(path, &data, hash, notices),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                Ok(Self { version: 2, entries: Vec::new(), extensions: Vec::new(), is_sparse: false })
            }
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
        let (extensions, is_sparse) = parse_extensions(&body[at..], hash, notices)?;
        Ok(Self { version, entries, extensions, is_sparse })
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

fn parse_extensions(mut data: &[u8], hash: HashKind, notices: &Notices) -> Result<(Vec<Extension>, bool)> {
    let corrupt = || Error::fatal("index file corrupt");
    let mut extensions = Vec::new();
    let mut is_sparse = false;
    while !data.is_empty() {
        let (signature, rest) = data.split_first_chunk::<4>().ok_or_else(corrupt)?;
        let size = read_u32(rest, 0).ok_or_else(corrupt)? as usize;
        let content = rest[4..].get(..size).ok_or_else(corrupt)?;
        data = &rest[4 + size..];
        match signature {
            b"TREE" | b"REUC" | b"UNTR" | b"FSMN" | b"EOIE" | b"IEOT" => {}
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
    Ok((extensions, is_sparse))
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
