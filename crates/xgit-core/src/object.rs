//! Git object types: storage headers, object ids and the format checks `git hash-object`
//! applies before it creates an object.

use crate::oid::{HashKind, Oid};
use crate::{Error, Result};

const MAX_TREE_ENTRY_LEN: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectKind {
    Commit,
    Tree,
    Blob,
    Tag,
}

impl ObjectKind {
    /// Exact lowercase name, as `type_from_string` accepts it.
    pub fn from_name(name: &[u8]) -> Option<Self> {
        match name {
            b"commit" => Some(Self::Commit),
            b"tree" => Some(Self::Tree),
            b"blob" => Some(Self::Blob),
            b"tag" => Some(Self::Tag),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Tree => "tree",
            Self::Blob => "blob",
            Self::Tag => "tag",
        }
    }
}

/// Computes the id of `data` with the loose-object header for `kind`.
pub fn hash_object(kind: HashKind, object: ObjectKind, data: &[u8]) -> Result<Oid> {
    let header = format!("{} {}\0", object.name(), data.len());
    let mut hasher = kind.hasher();
    hasher.update(header.as_bytes());
    hasher.update(data);
    hasher.finish().map_err(|_| Error::fatal("SHA-1 appears to be part of a collision attack"))
}

/// The messages `hash-object` reports before refusing an object. Each is the text after
/// upstream's `error: ` prefix, in order.
pub fn format_check(hash: HashKind, object: ObjectKind, data: &[u8]) -> Vec<Vec<u8>> {
    match object {
        ObjectKind::Blob => Vec::new(),
        ObjectKind::Tree => tree_check(hash, data),
        ObjectKind::Commit => commit_check(hash, data),
        ObjectKind::Tag => tag_check(hash, data),
    }
}

fn fsck_line(report: &mut Vec<Vec<u8>>, id: &str, message: &str) {
    report.push(format!("object fails fsck: {id}: {message}").into_bytes());
}

fn fsck_line_with(report: &mut Vec<Vec<u8>>, id: &str, message: &[u8]) {
    let mut line = format!("object fails fsck: {id}: ").into_bytes();
    line.extend_from_slice(message);
    report.push(line);
}

enum DecodeError {
    TooShort,
    MalformedMode,
    EmptyName,
}

impl DecodeError {
    fn message(&self) -> &'static [u8] {
        match self {
            Self::TooShort => b"too-short tree object",
            Self::MalformedMode => b"malformed mode in tree entry",
            Self::EmptyName => b"empty filename in tree entry",
        }
    }
}

struct TreeEntry {
    mode: u16,
    name: Vec<u8>,
    oid_zero: bool,
    consumed: usize,
}

fn decode_tree_entry(data: &[u8], raw_len: usize) -> std::result::Result<TreeEntry, DecodeError> {
    if data.len() < raw_len + 3 || data[data.len() - (raw_len + 1)] != 0 {
        return Err(DecodeError::TooShort);
    }
    let mut at = 0;
    if data.first() == Some(&b' ') {
        return Err(DecodeError::MalformedMode);
    }
    let mut mode: u16 = 0;
    while at < data.len() && data[at] != b' ' {
        let byte = data[at];
        if !(b'0'..=b'7').contains(&byte) {
            return Err(DecodeError::MalformedMode);
        }
        mode = mode.wrapping_shl(3).wrapping_add(u16::from(byte - b'0'));
        at += 1;
    }
    if at >= data.len() {
        return Err(DecodeError::MalformedMode);
    }
    at += 1;
    let path_start = at;
    if data.get(path_start) == Some(&0) {
        return Err(DecodeError::EmptyName);
    }
    let path_limit = data.len() - raw_len;
    let name_len = match data[path_start..path_limit].iter().position(|&byte| byte == 0) {
        Some(len) => len,
        None => return Err(DecodeError::MalformedMode),
    };
    let oid_start = path_start + name_len + 1;
    let oid = &data[oid_start..oid_start + raw_len];
    Ok(TreeEntry {
        mode,
        name: data[path_start..path_start + name_len].to_vec(),
        oid_zero: oid.iter().all(|&byte| byte == 0),
        consumed: oid_start + raw_len,
    })
}

fn tree_check(hash: HashKind, data: &[u8]) -> Vec<Vec<u8>> {
    let raw_len = hash.raw_len();
    let mut report = Vec::new();
    let mut has_null_sha1 = false;
    let mut has_full_path = false;
    let mut has_dot = false;
    let mut has_dotdot = false;
    let mut has_dotgit = false;
    let mut has_zero_pad = false;
    let mut has_bad_modes = false;
    let mut has_dup_entries = false;
    let mut not_properly_sorted = false;
    let mut has_large_name = false;

    let mut remaining = data;
    let mut entry = if remaining.is_empty() {
        None
    } else {
        match decode_tree_entry(remaining, raw_len) {
            Ok(entry) => Some(entry),
            Err(error) => {
                report.push(error.message().to_vec());
                fsck_line(&mut report, "badTree", "cannot be parsed as a tree");
                return report;
            }
        }
    };
    let mut previous: Option<(u16, Vec<u8>)> = None;
    let mut candidates: Vec<Vec<u8>> = Vec::new();
    while let Some(current) = entry.take() {
        has_zero_pad |= remaining.first() == Some(&b'0');
        has_null_sha1 |= current.oid_zero;
        has_full_path |= current.name.contains(&b'/');
        has_dot |= current.name == b".";
        has_dotdot |= current.name == b"..";
        has_dotgit |= is_dotgit(&current.name);
        has_large_name |= current.name.len() > MAX_TREE_ENTRY_LEN;

        if let Some((previous_mode, previous_name)) = &previous {
            match verify_ordered(
                *previous_mode,
                previous_name,
                current.mode,
                &current.name,
                &mut candidates,
            ) {
                Ordering::Unordered => not_properly_sorted = true,
                Ordering::Duplicates => has_dup_entries = true,
                Ordering::Ordered => {}
            }
        }
        previous = Some((current.mode, current.name));
        let valid_mode = matches!(
            current.mode as u32,
            0o100755 | 0o100644 | 0o120000 | 0o040000 | 0o160000
        );
        has_bad_modes |= !valid_mode;

        remaining = &remaining[current.consumed..];
        if !remaining.is_empty() {
            match decode_tree_entry(remaining, raw_len) {
                Ok(next) => entry = Some(next),
                Err(error) => {
                    report.push(error.message().to_vec());
                    fsck_line(&mut report, "badTree", "cannot be parsed as a tree");
                    break;
                }
            }
        }
    }

    if has_null_sha1 {
        fsck_line(&mut report, "nullSha1", "contains entries pointing to null sha1");
    }
    if has_full_path {
        fsck_line(&mut report, "fullPathname", "contains full pathnames");
    }
    if has_dot {
        fsck_line(&mut report, "hasDot", "contains '.'");
    }
    if has_dotdot {
        fsck_line(&mut report, "hasDotdot", "contains '..'");
    }
    if has_dotgit {
        fsck_line(&mut report, "hasDotgit", "contains '.git'");
    }
    if has_zero_pad {
        fsck_line(&mut report, "zeroPaddedFilemode", "contains zero-padded file modes");
    }
    if has_bad_modes {
        fsck_line(&mut report, "badFilemode", "contains bad file modes");
    }
    if has_dup_entries {
        fsck_line(&mut report, "duplicateEntries", "contains duplicate file entries");
    }
    if not_properly_sorted {
        fsck_line(&mut report, "treeNotSorted", "not properly sorted");
    }
    if has_large_name {
        fsck_line(&mut report, "largePathname", "contains excessively large pathname");
    }
    report
}

fn is_dotgit(name: &[u8]) -> bool {
    let end = name
        .iter()
        .rposition(|&byte| byte != b'.' && byte != b' ')
        .map_or(0, |last| last + 1);
    name[..end].eq_ignore_ascii_case(b".git")
}

fn is_dir(mode: u16) -> bool {
    (u32::from(mode) & 0o170000) == 0o040000
}

fn is_less_than_slash(byte: u8) -> bool {
    byte != 0 && byte < b'/'
}

enum Ordering {
    Ordered,
    Unordered,
    Duplicates,
}

fn verify_ordered(
    mode1: u16,
    name1: &[u8],
    mode2: u16,
    name2: &[u8],
    candidates: &mut Vec<Vec<u8>>,
) -> Ordering {
    let len = name1.len().min(name2.len());
    match name1[..len].cmp(&name2[..len]) {
        std::cmp::Ordering::Less => return Ordering::Ordered,
        std::cmp::Ordering::Greater => return Ordering::Unordered,
        std::cmp::Ordering::Equal => {}
    }
    let mut c1 = name1.get(len).copied().unwrap_or(0);
    let mut c2 = name2.get(len).copied().unwrap_or(0);
    if c1 == 0 && c2 == 0 {
        return Ordering::Duplicates;
    }
    if c1 == 0 && is_dir(mode1) {
        c1 = b'/';
    }
    if c2 == 0 && is_dir(mode2) {
        c2 = b'/';
    }
    if c1 == 0 && is_less_than_slash(c2) {
        candidates.push(name1.to_vec());
    } else if c2 == b'/' && is_less_than_slash(c1) {
        while let Some(name) = candidates.pop() {
            let Some(rest) = name2.strip_prefix(name.as_slice()) else { continue };
            if rest.is_empty() {
                return Ordering::Duplicates;
            }
            if is_less_than_slash(rest[0]) {
                candidates.push(name);
                break;
            }
        }
    }
    if c1 < c2 { Ordering::Ordered } else { Ordering::Unordered }
}

fn verify_headers(data: &[u8], report: &mut Vec<Vec<u8>>) -> bool {
    for (index, &byte) in data.iter().enumerate() {
        match byte {
            0 => {
                let message = format!("unterminated header: NUL at offset {index}");
                fsck_line(report, "nulInHeader", &message);
                return false;
            }
            b'\n' if data.get(index + 1) == Some(&b'\n') => return true,
            _ => {}
        }
    }
    if data.last() == Some(&b'\n') {
        return true;
    }
    fsck_line(report, "unterminatedHeader", "unterminated header");
    false
}

fn parse_oid_line(data: &[u8], at: &mut usize, hex_len: usize) -> bool {
    let end = *at + hex_len;
    if end >= data.len() || data[end] != b'\n' {
        return false;
    }
    if Oid::from_hex(
        if hex_len == 40 { HashKind::Sha1 } else { HashKind::Sha256 },
        &data[*at..end],
    )
    .is_none()
    {
        return false;
    }
    *at = end + 1;
    true
}

fn commit_check(hash: HashKind, data: &[u8]) -> Vec<Vec<u8>> {
    let mut report = Vec::new();
    if !verify_headers(data, &mut report) {
        return report;
    }
    let hex_len = hash.hex_len();
    let mut at = 0;
    if !data[at..].starts_with(b"tree ") {
        fsck_line(&mut report, "missingTree", "invalid format - expected 'tree' line");
        return report;
    }
    at += 5;
    if !parse_oid_line(data, &mut at, hex_len) {
        fsck_line(&mut report, "badTreeSha1", "invalid 'tree' line format - bad sha1");
        return report;
    }
    while data[at..].starts_with(b"parent ") {
        at += 7;
        if !parse_oid_line(data, &mut at, hex_len) {
            fsck_line(&mut report, "badParentSha1", "invalid 'parent' line format - bad sha1");
            return report;
        }
    }
    let mut authors = 0;
    while data[at..].starts_with(b"author ") {
        at += 7;
        authors += 1;
        if !check_ident(data, &mut at, &mut report) {
            return report;
        }
    }
    if authors == 0 {
        fsck_line(&mut report, "missingAuthor", "invalid format - expected 'author' line");
        return report;
    }
    if authors > 1 {
        fsck_line(&mut report, "multipleAuthors", "invalid format - multiple 'author' lines");
        return report;
    }
    if !data[at..].starts_with(b"committer ") {
        fsck_line(&mut report, "missingCommitter", "invalid format - expected 'committer' line");
        return report;
    }
    at += b"committer ".len();
    if !check_ident(data, &mut at, &mut report) {
        return report;
    }
    if data.contains(&0) {
        fsck_line(&mut report, "nulInCommit", "NUL byte in the commit object body");
    }
    report
}

fn check_ident(data: &[u8], at: &mut usize, report: &mut Vec<Vec<u8>>) -> bool {
    let start = *at;
    let Some(offset) = data[start..].iter().position(|&byte| byte == b'\n') else {
        fsck_line(report, "missingEmail", "invalid author/committer line - missing email");
        return false;
    };
    let line = &data[start..start + offset];
    *at = start + offset + 1;
    if line.first() == Some(&b'<') {
        fsck_line(report, "missingNameBeforeEmail", "invalid author/committer line - missing space before email");
        return false;
    }
    let Some(lt) = line.iter().position(|&byte| byte == b'<') else {
        fsck_line(report, "missingEmail", "invalid author/committer line - missing email");
        return false;
    };
    if line[..lt].contains(&b'>') {
        fsck_line(report, "badName", "invalid author/committer line - bad name");
        return false;
    }
    if lt == 0 || line[lt - 1] != b' ' {
        fsck_line(report, "missingSpaceBeforeEmail", "invalid author/committer line - missing space before email");
        return false;
    }
    let email_start = lt + 1;
    let Some(gt_rel) = line[email_start..].iter().position(|&byte| byte == b'>') else {
        fsck_line(report, "badEmail", "invalid author/committer line - bad email");
        return false;
    };
    if line[email_start..email_start + gt_rel].contains(&b'<') {
        fsck_line(report, "badEmail", "invalid author/committer line - bad email");
        return false;
    }
    let mut cursor = email_start + gt_rel + 1;
    if line.get(cursor) != Some(&b' ') {
        fsck_line(report, "missingSpaceBeforeDate", "invalid author/committer line - missing space before date");
        return false;
    }
    cursor += 1;
    while matches!(line.get(cursor), Some(b' ' | b'\t')) {
        cursor += 1;
    }
    if !line.get(cursor).is_some_and(u8::is_ascii_digit) {
        fsck_line(report, "badDate", "invalid author/committer line - bad date");
        return false;
    }
    if line[cursor] == b'0' && line.get(cursor + 1) != Some(&b' ') {
        fsck_line(report, "zeroPaddedDate", "invalid author/committer line - zero-padded date");
        return false;
    }
    let mut digits = 0usize;
    let mut value: u64 = 0;
    let mut overflow = false;
    while let Some(&byte) = line.get(cursor) {
        if !byte.is_ascii_digit() {
            break;
        }
        digits += 1;
        if digits > 19 {
            overflow = true;
        } else {
            value = value * 10 + u64::from(byte - b'0');
            if value > i64::MAX as u64 {
                overflow = true;
            }
        }
        cursor += 1;
    }
    if overflow {
        fsck_line(report, "badDateOverflow", "invalid author/committer line - date causes integer overflow");
        return false;
    }
    if line.get(cursor) != Some(&b' ') {
        fsck_line(report, "badDate", "invalid author/committer line - bad date");
        return false;
    }
    cursor += 1;
    let zone_ok = line.len() == cursor + 5
        && matches!(line[cursor], b'+' | b'-')
        && line[cursor + 1..cursor + 5].iter().all(u8::is_ascii_digit);
    if !zone_ok {
        fsck_line(report, "badTimezone", "invalid author/committer line - bad time zone");
        return false;
    }
    true
}

fn tag_check(hash: HashKind, data: &[u8]) -> Vec<Vec<u8>> {
    let mut report = Vec::new();
    if !verify_headers(data, &mut report) {
        return report;
    }
    let hex_len = hash.hex_len();
    let mut at = 0;
    if !data[at..].starts_with(b"object ") {
        fsck_line(&mut report, "missingObject", "invalid format - expected 'object' line");
        return report;
    }
    at += 7;
    if !parse_oid_line(data, &mut at, hex_len) {
        fsck_line(&mut report, "badObjectSha1", "invalid 'object' line format - bad sha1");
        return report;
    }
    if !data[at..].starts_with(b"type ") {
        fsck_line(&mut report, "missingTypeEntry", "invalid format - expected 'type' line");
        return report;
    }
    at += 5;
    let Some(line_end) = data[at..].iter().position(|&byte| byte == b'\n') else {
        fsck_line(&mut report, "missingType", "invalid format - unexpected end after 'type' line");
        return report;
    };
    if ObjectKind::from_name(&data[at..at + line_end]).is_none() {
        fsck_line(&mut report, "badType", "invalid 'type' value");
        return report;
    }
    at += line_end + 1;
    if !data[at..].starts_with(b"tag ") {
        fsck_line(&mut report, "missingTagEntry", "invalid format - expected 'tag' line");
        return report;
    }
    at += 4;
    let Some(line_end) = data[at..].iter().position(|&byte| byte == b'\n') else {
        fsck_line(&mut report, "missingTag", "invalid format - unexpected end after 'type' line");
        return report;
    };
    let name = &data[at..at + line_end];
    if !valid_tag_name(name) {
        let mut message = b"invalid 'tag' name: ".to_vec();
        message.extend_from_slice(name);
        fsck_line_with(&mut report, "badTagName", &message);
        return report;
    }
    at += line_end + 1;
    if !data[at..].starts_with(b"tagger ") {
        fsck_line(&mut report, "missingTaggerEntry", "invalid format - expected 'tagger' line");
        return report;
    }
    at += 7;
    if !check_ident(data, &mut at, &mut report) {
        return report;
    }
    if data[at..].starts_with(b"gpgsig ") || data[at..].starts_with(b"gpgsig-sha256 ") {
        let prefix = if data[at..].starts_with(b"gpgsig ") { 7 } else { 14 };
        at += prefix;
        let Some(end) = data[at..].iter().position(|&byte| byte == b'\n') else {
            fsck_line(&mut report, "badGpgsig", "invalid format - unexpected end after 'gpgsig' or 'gpgsig-sha256' line");
            return report;
        };
        at += end + 1;
        while data[at..].starts_with(b" ") {
            let Some(end) = data[at..].iter().position(|&byte| byte == b'\n') else {
                fsck_line(&mut report, "badHeaderContinuation", "invalid format - unexpected end in 'gpgsig' or 'gpgsig-sha256' continuation line");
                return report;
            };
            at += end + 1;
        }
    }
    report
}

fn valid_tag_name(name: &[u8]) -> bool {
    let mut full = b"refs/tags/".to_vec();
    full.extend_from_slice(name);
    valid_refname(&full)
}

fn valid_refname(name: &[u8]) -> bool {
    if name.is_empty() || name == b"@" || name.starts_with(b"/") || name.ends_with(b"/") {
        return false;
    }
    if name.contains(&0) || name.ends_with(b".") {
        return false;
    }
    for byte in name {
        if *byte < 0x20 || *byte == 0x7f {
            return false;
        }
        if b" ~^:?*[\\".contains(byte) {
            return false;
        }
    }
    if name.windows(2).any(|pair| pair == b".." || pair == b"@{" || pair == b"//") {
        return false;
    }
    for component in name.split(|&byte| byte == b'/') {
        if component.is_empty()
            || component.starts_with(b".")
            || component.ends_with(b".lock")
        {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_respect_the_object_header_and_algorithm() {
        assert_eq!(
            hash_object(HashKind::Sha1, ObjectKind::Blob, b"").unwrap().to_string(),
            "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
        );
        assert_eq!(
            hash_object(HashKind::Sha1, ObjectKind::Blob, b"Hello World").unwrap().to_string(),
            "5e1c309dae7f45e0f39b1bf3ac3cd9db12e7d689"
        );
        assert_eq!(
            hash_object(HashKind::Sha256, ObjectKind::Blob, b"Hello World").unwrap().to_string(),
            "1e3b6c04d2eeb2b3e45c8a330445404c0b7cc7b257e2b097167d26f5230090c4"
        );
    }

    #[test]
    fn tree_checks_report_upstream_ids_and_decode_errors() {
        assert_eq!(
            format_check(HashKind::Sha1, ObjectKind::Tree, b"abc"),
            [
                b"too-short tree object".to_vec(),
                b"object fails fsck: badTree: cannot be parsed as a tree".to_vec(),
            ]
        );
        let malformed = b"9100644 \0aaaaaaaaaaaaaaaaaaaa";
        assert_eq!(
            format_check(HashKind::Sha1, ObjectKind::Tree, malformed),
            [
                b"malformed mode in tree entry".to_vec(),
                b"object fails fsck: badTree: cannot be parsed as a tree".to_vec(),
            ]
        );
        let empty = b"100644 \0aaaaaaaaaaaaaaaaaaaa";
        assert_eq!(
            format_check(HashKind::Sha1, ObjectKind::Tree, empty),
            [
                b"empty filename in tree entry".to_vec(),
                b"object fails fsck: badTree: cannot be parsed as a tree".to_vec(),
            ]
        );
        let mut duplicate = Vec::new();
        duplicate.extend_from_slice(b"100644 file\0aaaaaaaaaaaaaaaaaaaa");
        duplicate.extend_from_slice(b"100644 file\0aaaaaaaaaaaaaaaaaaaa");
        let report = format_check(HashKind::Sha1, ObjectKind::Tree, &duplicate);
        assert!(report.iter().any(|line| line.ends_with(b"duplicateEntries: contains duplicate file entries")));
    }

    #[test]
    fn commit_and_tag_checks_require_valid_headers() {
        let commit = format_check(HashKind::Sha1, ObjectKind::Commit, b"");
        assert_eq!(
            commit,
            [b"object fails fsck: unterminatedHeader: unterminated header".to_vec()]
        );
        let tag = format_check(HashKind::Sha1, ObjectKind::Tag, b"");
        assert_eq!(
            tag,
            [b"object fails fsck: unterminatedHeader: unterminated header".to_vec()]
        );
        let commit = format!(
            "tree {}\nauthor A <a@b> 1 +0000\ncommitter A <a@b> 1 +0000\n\nmsg\n",
            "1".repeat(40)
        );
        assert!(format_check(HashKind::Sha1, ObjectKind::Commit, commit.as_bytes()).is_empty());
        let tag = format!(
            "object {}\ntype commit\ntag v1\ntagger A <a@b> 1 +0000\n\nmsg\n",
            "1".repeat(40)
        );
        assert!(format_check(HashKind::Sha1, ObjectKind::Tag, tag.as_bytes()).is_empty());
    }
}
