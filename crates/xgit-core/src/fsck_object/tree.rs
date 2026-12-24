use std::collections::BTreeSet;

use crate::odb::Notices;
use crate::oid::{HashKind, Oid};

use super::dotname::{Special, is_dotgit, is_ntfs_dotgit, is_ntfs_special, is_special};
use super::{MsgId, Reporter};

const FORMAT: u32 = 0o170_000;
const REGULAR: u32 = 0o100_000;
const DIRECTORY: u32 = 0o040_000;
const SYMLINK: u32 = 0o120_000;
const GITLINK: u32 = 0o160_000;

/// One tree entry as it is stored, with a mode that need not be one Git writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RawEntry<'a> {
    pub mode: u32,
    zero_padded: bool,
    pub name: &'a [u8],
    pub oid: Oid,
}

impl RawEntry<'_> {
    pub fn is_directory(&self) -> bool {
        self.mode & FORMAT == DIRECTORY
    }

    pub fn is_file(&self) -> bool {
        matches!(self.mode & FORMAT, REGULAR | SYMLINK)
    }

    fn is_symlink(&self) -> bool {
        self.mode & FORMAT == SYMLINK
    }
}

/// Reads the entries of a tree until its end or the first one that cannot be decoded.
#[derive(Debug)]
pub(crate) struct RawEntries<'a> {
    rest: &'a [u8],
    hash: HashKind,
}

impl<'a> RawEntries<'a> {
    pub fn new(data: &'a [u8], hash: HashKind) -> Self {
        Self { rest: data, hash }
    }

    /// Upstream `decode_tree_entry`. The error is the text it reports.
    fn decode(&mut self) -> Result<RawEntry<'a>, &'static str> {
        const TOO_SHORT: &str = "too-short tree object";
        const BAD_MODE: &str = "malformed mode in tree entry";
        let raw = self.hash.raw_len();
        let size = self.rest.len();
        if size < raw + 3 || self.rest[size - raw - 1] != 0 {
            return Err(TOO_SHORT);
        }
        let space = self.rest.iter().position(|byte| !matches!(byte, b'0'..=b'7')).ok_or(BAD_MODE)?;
        if space == 0 || self.rest[space] != b' ' {
            return Err(BAD_MODE);
        }
        // Upstream keeps the mode in 16 bits.
        let mode = self.rest[..space].iter().fold(0_u16, |mode, digit| mode << 3 | u16::from(digit - b'0'));
        let name = &self.rest[space + 1..];
        let length = name.iter().position(|&byte| byte == 0).ok_or(TOO_SHORT)?;
        if length == 0 {
            return Err("empty filename in tree entry");
        }
        let (name, rest) = name.split_at(length);
        let (id, rest) = rest[1..].split_at_checked(raw).ok_or(TOO_SHORT)?;
        let oid = Oid::from_raw(self.hash, id).ok_or(TOO_SHORT)?;
        let zero_padded = self.rest[0] == b'0';
        self.rest = rest;
        Ok(RawEntry { mode: mode.into(), zero_padded, name, oid })
    }
}

impl<'a> Iterator for RawEntries<'a> {
    type Item = Result<RawEntry<'a>, &'static str>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.is_empty() {
            return None;
        }
        let decoded = self.decode();
        if decoded.is_err() {
            self.rest = &[];
        }
        Some(decoded)
    }
}

/// The special files of a tree whose content needs a check of its own.
pub(super) struct Found<'a> {
    pub modules: &'a mut BTreeSet<Oid>,
    pub attributes: &'a mut BTreeSet<Oid>,
}

/// Returns whether the reporter counted an error. Upstream `fsck_tree`.
pub(super) fn check(data: &[u8], reporter: &mut Reporter<'_>, found: Found<'_>, notices: &Notices) -> bool {
    let strict = reporter.options.strict();
    let limit = reporter.options.max_tree_entry_len();
    let mut failed = false;
    let mut problems = BTreeSet::new();
    let mut previous = None;
    let mut candidates = Vec::new();
    let mut entries = RawEntries::new(data, reporter.options.hash());
    let mut next = entries.next();
    while let Some(decoded) = next {
        let entry = match decoded {
            Ok(entry) => entry,
            Err(text) => {
                notices.error(text);
                failed |= reporter.report(MsgId::BadTree, b"cannot be parsed as a tree");
                break;
            }
        };
        let mut note = |id, present: bool| {
            if present {
                problems.insert(id);
            }
        };
        note(MsgId::NullSha1, entry.oid.is_null());
        note(MsgId::FullPathname, entry.name.contains(&b'/'));
        note(MsgId::HasDot, entry.name == b".");
        note(MsgId::HasDotdot, entry.name == b"..");
        note(MsgId::HasDotgit, is_dotgit(entry.name));
        note(MsgId::ZeroPaddedFilemode, entry.zero_padded);
        note(MsgId::LargePathname, entry.name.len() > limit);

        let mut modules = |reporter: &mut Reporter<'_>| {
            if entry.is_symlink() {
                return reporter.report(MsgId::GitmodulesSymlink, b".gitmodules is a symbolic link");
            }
            found.modules.insert(entry.oid);
            false
        };
        if is_special(entry.name, Special::Modules) {
            failed |= modules(reporter);
        }
        if is_special(entry.name, Special::Attributes) {
            if entry.is_symlink() {
                failed |= reporter.report(MsgId::GitattributesSymlink, b".gitattributes is a symlink");
            } else {
                found.attributes.insert(entry.oid);
            }
        }
        if entry.is_symlink() {
            if is_special(entry.name, Special::Ignore) {
                failed |= reporter.report(MsgId::GitignoreSymlink, b".gitignore is a symlink");
            }
            if is_special(entry.name, Special::Mailmap) {
                failed |= reporter.report(MsgId::MailmapSymlink, b".mailmap is a symlink");
            }
        }
        for (at, _) in entry.name.iter().enumerate().filter(|(_, byte)| **byte == b'\\') {
            let part = &entry.name[at + 1..];
            note(MsgId::HasDotgit, is_ntfs_dotgit(part));
            if is_ntfs_special(part, Special::Modules) {
                failed |= modules(reporter);
            }
        }

        // Upstream looks at the next entry first, and skips these checks when it is broken.
        next = entries.next();
        if matches!(next, Some(Err(_))) {
            continue;
        }
        let usual = match entry.mode {
            0o100_755 | 0o100_644 | SYMLINK | DIRECTORY | GITLINK => true,
            0o100_664 => !strict,
            _ => false,
        };
        note(MsgId::BadFilemode, !usual);
        if let Some(previous) = previous {
            match order(&previous, &entry, &mut candidates) {
                Order::Sorted => {}
                Order::Unsorted => note(MsgId::TreeNotSorted, true),
                Order::Duplicate => note(MsgId::DuplicateEntries, true),
            }
        }
        previous = Some(entry);
    }
    for (id, text) in SUMMARIES {
        if problems.contains(id) {
            failed |= reporter.report(*id, text.as_bytes());
        }
    }
    failed
}

/// Problems that are reported once for a whole tree, in this order. An empty name is a
/// decoding error before upstream's own check for it can see it.
const SUMMARIES: &[(MsgId, &str)] = &[
    (MsgId::NullSha1, "contains entries pointing to null sha1"),
    (MsgId::FullPathname, "contains full pathnames"),
    (MsgId::HasDot, "contains '.'"),
    (MsgId::HasDotdot, "contains '..'"),
    (MsgId::HasDotgit, "contains '.git'"),
    (MsgId::ZeroPaddedFilemode, "contains zero-padded file modes"),
    (MsgId::BadFilemode, "contains bad file modes"),
    (MsgId::DuplicateEntries, "contains duplicate file entries"),
    (MsgId::TreeNotSorted, "not properly sorted"),
    (MsgId::LargePathname, "contains excessively large pathname"),
];

enum Order {
    Sorted,
    Unsorted,
    Duplicate,
}

/// Compares neighbors in path order, where a directory's name ends in a slash. So `foo`,
/// `foo.bar` and `foo/` can be in order although `foo` is there twice: `candidates` holds
/// the files that a later directory may repeat. Upstream `verify_ordered`.
fn order<'a>(first: &RawEntry<'a>, second: &RawEntry<'a>, candidates: &mut Vec<&'a [u8]>) -> Order {
    let below_slash = |byte: u8| byte > 0 && byte < b'/';
    let length = first.name.len().min(second.name.len());
    match first.name[..length].cmp(&second.name[..length]) {
        std::cmp::Ordering::Less => return Order::Sorted,
        std::cmp::Ordering::Greater => return Order::Unsorted,
        std::cmp::Ordering::Equal => {}
    }
    let after = |entry: &RawEntry<'_>| match entry.name.get(length) {
        Some(&byte) => byte,
        None if entry.is_directory() => b'/',
        None => 0,
    };
    if first.name.len() == second.name.len() {
        return Order::Duplicate;
    }
    let (left, right) = (after(first), after(second));
    if left == 0 && below_slash(right) {
        candidates.push(first.name);
    } else if right == b'/' && below_slash(left) {
        while let Some(candidate) = candidates.pop() {
            let Some(rest) = second.name.strip_prefix(candidate) else { continue };
            match rest.first() {
                None => return Order::Duplicate,
                Some(&byte) if below_slash(byte) => {
                    candidates.push(candidate);
                    break;
                }
                Some(_) => {}
            }
        }
    }
    if left < right { Order::Sorted } else { Order::Unsorted }
}

#[cfg(test)]
mod tests {
    use super::super::{MsgType, Options, Problem};
    use super::*;

    const ID: [u8; 20] = [7; 20];

    fn raw(entries: &[(&str, &str)]) -> Vec<u8> {
        entries.iter().flat_map(|(mode, name)| [format!("{mode} {name}\0").as_bytes(), &ID].concat()).collect()
    }

    /// The ids that are reported for a tree, and how many files need a check of their own.
    fn problems(data: &[u8], strict: bool) -> (Vec<&'static str>, usize) {
        let options = Options::new(HashKind::Sha1, strict);
        let mut seen = Vec::new();
        let mut callback = |problem: &Problem<'_>| {
            seen.push(problem.id.name());
            problem.msg_type == MsgType::Error
        };
        let (mut modules, mut attributes) = (BTreeSet::new(), BTreeSet::new());
        let mut reporter = Reporter { options: &options, oid: None, callback: &mut callback };
        let found = Found { modules: &mut modules, attributes: &mut attributes };
        check(data, &mut reporter, found, &Notices::default());
        (seen, modules.len() + attributes.len())
    }

    #[test]
    fn ordinary_trees_have_no_problems() {
        let entries = [
            ("100644", ".gitattributes"),
            ("100644", ".gitmodules"),
            ("120000", "a"),
            ("100755", "a-b"),
            ("40000", "a.c"),
            ("160000", "module"),
        ];
        assert_eq!(problems(&raw(&entries), true), (vec![], 2));
        assert_eq!(problems(b"", true), (vec![], 0));
    }

    #[test]
    fn each_problem_is_reported_once() {
        type Case<'a> = (&'a [(&'a str, &'a str)], &'a [&'a str]);
        let cases: [Case<'_>; 12] = [
            (&[("100644", "."), ("100644", "..")], &["hasDot", "hasDotdot"]),
            (&[("40000", ".GIT"), ("40000", ".git")], &["hasDotgit"]),
            (&[("40000", "git~1")], &["hasDotgit"]),
            (&[("100644", "a\\.git")], &["hasDotgit"]),
            (&[("100644", "a/b")], &["fullPathname"]),
            (&[("040000", "a")], &["zeroPaddedFilemode"]),
            (&[("100600", "a")], &["badFilemode"]),
            (&[("120000", ".gitmodules")], &["gitmodulesSymlink"]),
            (&[("120000", ".gitattributes"), ("120000", ".gitignore")], &["gitattributesSymlink", "gitignoreSymlink"]),
            (&[("120000", ".mailmap")], &["mailmapSymlink"]),
            (&[("100644", "b"), ("100644", "a")], &["treeNotSorted"]),
            (&[("100644", "a"), ("100644", "a")], &["duplicateEntries"]),
        ];
        for (entries, expected) in cases {
            assert_eq!(problems(&raw(entries), true).0, expected, "{entries:?}");
        }
        let null = [&b"100644 a\0"[..], &[0; 20]].concat();
        assert_eq!(problems(&null, true).0, ["nullSha1"]);
        let long = "x".repeat(4097);
        assert_eq!(problems(&raw(&[("100644", &long)]), true).0, ["largePathname"]);
    }

    #[test]
    fn group_writable_files_are_bad_only_when_strict() {
        let data = raw(&[("100664", "a")]);
        assert_eq!(problems(&data, true).0, ["badFilemode"]);
        assert!(problems(&data, false).0.is_empty());
    }

    #[test]
    fn a_directory_can_repeat_a_file_further_up() {
        let apart = raw(&[("100644", "a"), ("100644", "a-b"), ("100644", "a.c"), ("40000", "a")]);
        assert_eq!(problems(&apart, true).0, ["duplicateEntries"]);
        let distinct = raw(&[("100644", "a"), ("100644", "a-b"), ("40000", "a-b.c"), ("40000", "a.c")]);
        assert!(problems(&distinct, true).0.is_empty());
    }

    #[test]
    fn damaged_trees_cannot_be_parsed() {
        let good = raw(&[("100644", "a"), ("100644", "b")]);
        let mode = raw(&[("10x644", "a")]);
        let empty = raw(&[("100644", "")]);
        for bad in [&good[..good.len() - 1], &good[..20], b"100644", &mode, &empty] {
            assert_eq!(problems(bad, true).0, ["badTree"], "{bad:?}");
        }
    }
}
