//! Tree objects: file modes, entries in upstream order, and finding a path below a tree.

mod find;
mod mktree;
mod walk;

use std::cmp::Ordering;
use std::fmt;

use crate::object::ObjectKind;
use crate::oid::{HashKind, Oid};
use crate::{Error, Result};

#[doc(inline)]
pub use find::{find, find_following_symlinks, Located, Outcome};
#[doc(inline)]
pub use mktree::{object_type, parse_ls_tree_entry, serialize_tree, TreeEntry};
#[doc(inline)]
pub use walk::{read_tree, Visit};

/// A file mode as trees and the index store it. Prints as six octal digits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Mode(u16);

impl Mode {
    pub const FILE: Self = Self(0o100_644);
    pub const EXECUTABLE: Self = Self(0o100_755);
    pub const SYMLINK: Self = Self(0o120_000);
    pub const DIRECTORY: Self = Self(0o040_000);
    /// A commit of a submodule.
    pub const GITLINK: Self = Self(0o160_000);

    /// The one of the five modes that upstream reads `bits` as. Upstream `canon_mode`.
    pub fn from_bits(bits: u16) -> Self {
        match bits & 0o170_000 {
            0o100_000 if bits & 0o100 != 0 => Self::EXECUTABLE,
            0o100_000 => Self::FILE,
            0o120_000 => Self::SYMLINK,
            0o040_000 => Self::DIRECTORY,
            _ => Self::GITLINK,
        }
    }

    pub fn bits(self) -> u16 {
        self.0
    }

    pub fn is_directory(self) -> bool {
        self == Self::DIRECTORY
    }

    pub fn is_symlink(self) -> bool {
        self == Self::SYMLINK
    }

    /// The type of the object that an entry with this mode names.
    pub fn object_kind(self) -> ObjectKind {
        match self {
            Self::DIRECTORY => ObjectKind::Tree,
            Self::GITLINK => ObjectKind::Commit,
            _ => ObjectKind::Blob,
        }
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:06o}", self.0)
    }
}

/// One entry of a tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry<'a> {
    pub mode: Mode,
    pub name: &'a [u8],
    pub oid: Oid,
}

/// The entries of the tree with content `data`, as stored. A malformed entry is an error and
/// ends the iteration.
pub fn entries(data: &[u8], hash: HashKind) -> Entries<'_> {
    Entries { rest: data, hash }
}

#[derive(Clone, Debug)]
pub struct Entries<'a> {
    rest: &'a [u8],
    hash: HashKind,
}

impl<'a> Iterator for Entries<'a> {
    type Item = Result<Entry<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.is_empty() {
            return None;
        }
        let result = parse(self.rest, self.hash);
        self.rest = result.as_ref().map_or(&[], |(_, rest)| rest);
        Some(result.map(|(entry, _)| entry))
    }
}

fn parse(data: &[u8], hash: HashKind) -> Result<(Entry<'_>, &[u8])> {
    let too_short = || Error::fatal("too-short tree object");
    let malformed = || Error::fatal("malformed mode in tree entry");
    if data.len() < hash.raw_len() + 3 || data[data.len() - hash.raw_len() - 1] != 0 {
        return Err(too_short());
    }
    let space = data.iter().position(|&byte| byte == b' ').filter(|&at| at > 0).ok_or_else(malformed)?;
    let mut bits = 0_u16;
    for digit in &data[..space] {
        if !(b'0'..=b'7').contains(digit) {
            return Err(malformed());
        }
        bits = (bits << 3) | u16::from(digit - b'0');
    }
    let rest = &data[space + 1..];
    let end = rest.iter().position(|&byte| byte == 0).ok_or_else(too_short)?;
    if end == 0 {
        return Err(Error::fatal("empty filename in tree entry"));
    }
    let (raw, tail) = rest[end + 1..].split_at_checked(hash.raw_len()).ok_or_else(too_short)?;
    let oid = Oid::from_raw(hash, raw).ok_or_else(too_short)?;
    Ok((Entry { mode: Mode::from_bits(bits), name: &rest[..end], oid }, tail))
}

/// The order of entries in a tree: by bytes, a directory as if its name ended in a slash.
/// Upstream `base_name_compare`.
pub fn compare_names(a: (&[u8], Mode), b: (&[u8], Mode)) -> Ordering {
    let slash = |(_, mode): (&[u8], Mode)| mode.is_directory().then_some(&b'/');
    a.0.iter().chain(slash(a)).cmp(b.0.iter().chain(slash(b)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(mode: &str, name: &str, hash: HashKind) -> Vec<u8> {
        [mode.as_bytes(), b" ", name.as_bytes(), b"\0", &vec![7; hash.raw_len()]].concat()
    }

    fn read(data: &[u8], hash: HashKind) -> Result<Vec<Entry<'_>>> {
        entries(data, hash).collect()
    }

    #[test]
    fn entries_keep_their_order_and_get_canonical_modes() {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let data = [
                entry("100664", "a", hash),
                entry("100755", "b", hash),
                entry("40000", "c", hash),
                entry("120777", "d", hash),
                entry("160000", "e", hash),
            ]
            .concat();
            let modes: Vec<_> = read(&data, hash).unwrap().iter().map(|entry| entry.mode.to_string()).collect();
            assert_eq!(modes, ["100644", "100755", "040000", "120000", "160000"]);
            assert_eq!(read(b"", hash), Ok(Vec::new()));
        }
    }

    #[test]
    fn malformed_entries_are_errors() {
        let hash = HashKind::Sha1;
        let good = [entry("100644", "a", hash), entry("40000", "dir", hash)].concat();
        for length in 1..good.len() {
            if length != entry("100644", "a", hash).len() {
                assert!(read(&good[..length], hash).is_err(), "{length}");
            }
        }
        let message = |data: Vec<u8>| read(&data, hash).unwrap_err();
        assert_eq!(message(entry("", "a", hash)), Error::fatal("malformed mode in tree entry"));
        assert_eq!(message(entry("1008", "a", hash)), Error::fatal("malformed mode in tree entry"));
        assert_eq!(message(entry("100644", "", hash)), Error::fatal("empty filename in tree entry"));
        assert_eq!(message(vec![b'1'; 30]), Error::fatal("too-short tree object"));
    }

    #[test]
    fn directories_sort_as_if_they_ended_in_a_slash() {
        let compare = |a: &str, a_mode, b: &str, b_mode| {
            compare_names((a.as_bytes(), a_mode), (b.as_bytes(), b_mode))
        };
        assert_eq!(compare("a", Mode::FILE, "a.b", Mode::FILE), Ordering::Less);
        assert_eq!(compare("a", Mode::DIRECTORY, "a.b", Mode::FILE), Ordering::Greater);
        assert_eq!(compare("a", Mode::DIRECTORY, "a0", Mode::FILE), Ordering::Less);
        assert_eq!(compare("a", Mode::GITLINK, "a", Mode::FILE), Ordering::Equal);
    }
}
