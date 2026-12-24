//! Reading tree objects, `ls-tree`-style formatting and the C-style path quoting that
//! `cat-file -p <tree>` uses.
//!
//! Adapted from upstream Git `tree-walk.c` and `quote.c`.

use crate::oid::Oid;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeEntry {
    pub mode: u32,
    pub name: Vec<u8>,
    pub oid: Oid,
}

/// Parses with the repository's concrete hash kind.
pub fn parse_with(data: &[u8], kind: crate::oid::HashKind) -> Result<Vec<TreeEntry>, Vec<u8>> {
    let raw_len = kind.raw_len();
    let mut entries = Vec::new();
    let mut at = 0usize;
    while at < data.len() {
        let mut mode: u32 = 0;
        let mut digits = 0usize;
        while at < data.len() && data[at] != b' ' {
            let byte = data[at];
            if !(b'0'..=b'7').contains(&byte) {
                return Err(b"malformed mode in tree entry".to_vec());
            }
            mode = mode
                .checked_mul(8)
                .and_then(|value| value.checked_add(u32::from(byte - b'0')))
                .ok_or_else(|| b"malformed mode in tree entry".to_vec())?;
            at += 1;
            digits += 1;
        }
        if digits == 0 || at >= data.len() {
            return Err(b"malformed mode in tree entry".to_vec());
        }
        at += 1;
        let name_start = at;
        let Some(name_len) = data[at..].iter().position(|&byte| byte == 0) else {
            return Err(b"truncated tree entry".to_vec());
        };
        if name_len == 0 {
            return Err(b"empty filename in tree entry".to_vec());
        }
        let name = data[name_start..name_start + name_len].to_vec();
        at = name_start + name_len + 1;
        if at + raw_len > data.len() {
            return Err(b"too-short tree object".to_vec());
        }
        let oid = Oid::from_raw(kind, &data[at..at + raw_len]).ok_or_else(|| b"bad object id in tree entry".to_vec())?;
        at += raw_len;
        entries.push(TreeEntry { mode, name, oid });
    }
    Ok(entries)
}

pub const S_IFMT: u32 = 0o170000;
pub const S_IFREG: u32 = 0o100000;
pub const S_IFDIR: u32 = 0o040000;
pub const S_IFLNK: u32 = 0o120000;
pub const S_IFGITLINK: u32 = 0o160000;

pub fn is_dir(mode: u32) -> bool {
    mode & S_IFMT == S_IFDIR
}

pub fn is_symlink(mode: u32) -> bool {
    mode & S_IFMT == S_IFLNK
}

pub fn is_gitlink(mode: u32) -> bool {
    mode & S_IFMT == S_IFGITLINK
}

pub fn is_regular(mode: u32) -> bool {
    mode & S_IFMT == S_IFREG
}

/// The type word `ls-tree` prints for a mode.
pub fn mode_type(mode: u32) -> &'static str {
    if is_dir(mode) {
        "tree"
    } else if is_gitlink(mode) {
        "commit"
    } else {
        "blob"
    }
}

/// One `ls-tree` line as `cat-file -p <tree>` prints it.
pub fn append_pretty(out: &mut Vec<u8>, mode: u32, oid: &Oid, name: &[u8]) {
    out.extend_from_slice(format!("{:06o} {} {}\t", mode, mode_type(mode), oid).as_bytes());
    quote_c_style(name, out);
    out.push(b'\n');
}

/// Upstream `quote_c_style`: quote bytes that would be ambiguous or unprintable.
pub fn quote_c_style(text: &[u8], out: &mut Vec<u8>) {
    let needs = text.iter().any(|&byte| byte < 0x20 || byte == 0x7f || byte >= 0x80 || byte == b'"' || byte == b'\\');
    if !needs {
        out.extend_from_slice(text);
        return;
    }
    out.push(b'"');
    for &byte in text {
        match byte {
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\t' => out.extend_from_slice(b"\\t"),
            b'\r' => out.extend_from_slice(b"\\r"),
            0x07 => out.extend_from_slice(b"\\a"),
            0x08 => out.extend_from_slice(b"\\b"),
            0x0b => out.extend_from_slice(b"\\v"),
            0x0c => out.extend_from_slice(b"\\f"),
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            byte if byte < 0x20 || byte == 0x7f || byte >= 0x80 => {
                out.extend_from_slice(format!("\\{byte:03o}").as_bytes());
            }
            byte => out.push(byte),
        }
    }
    out.push(b'"');
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oid::HashKind;

    #[test]
    fn parses_entries_and_formats_pretty_lines() {
        let oid = Oid::from_hex(HashKind::Sha1, b"ce013625030ba8dba906f756967f9e9ca394464a").unwrap();
        let mut data = Vec::new();
        data.extend_from_slice(b"100644 hello\0");
        data.extend_from_slice(oid.as_raw());
        let entries = parse_with(&data, HashKind::Sha1).unwrap();
        assert_eq!(entries, vec![TreeEntry { mode: 0o100644, name: b"hello".to_vec(), oid }]);
        let mut out = Vec::new();
        append_pretty(&mut out, 0o100644, &oid, b"hello");
        assert_eq!(
            out,
            b"100644 blob ce013625030ba8dba906f756967f9e9ca394464a\thello\n".to_vec()
        );
        let mut quoted = Vec::new();
        quote_c_style(b"a\tb", &mut quoted);
        assert_eq!(quoted, b"\"a\\tb\"".to_vec());
    }
}
