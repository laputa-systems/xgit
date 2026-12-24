//! Building tree objects from non-recursive `ls-tree` text, as `git mktree` does.

use crate::object::ObjectKind;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::quote::unquote_c_style;
use crate::{Error, Result};

use super::{compare_names, Mode};

/// One entry of a tree being built, with its mode exactly as read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeEntry {
    /// Raw mode bits, kept as parsed rather than canonicalized.
    pub mode: u32,
    /// Entry name; the input forbids `/`.
    pub name: Vec<u8>,
    /// Object the entry names.
    pub oid: Oid,
}

/// The type of object a raw tree-entry mode names. Upstream `object_type`.
pub fn object_type(mode: u32) -> ObjectKind {
    match mode & 0o170_000 {
        0o040_000 => ObjectKind::Tree,
        0o160_000 => ObjectKind::Commit,
        _ => ObjectKind::Blob,
    }
}

fn is_gitlink(mode: u32) -> bool {
    mode & 0o170_000 == 0o160_000
}

fn c_string(bytes: &[u8]) -> &[u8] {
    match bytes.iter().position(|&byte| byte == 0) {
        Some(end) => &bytes[..end],
        None => bytes,
    }
}

fn input_format_error(line: &[u8]) -> Error {
    let mut text = b"input format error: ".to_vec();
    text.extend_from_slice(line);
    Error::Fatal(text)
}

fn fatal(parts: &[&[u8]]) -> Error {
    Error::Fatal(parts.concat())
}

/// One `strtoul(text, &end, 8)` conversion, returning `(value as unsigned, end)`.
fn parse_octal_prefix(bytes: &[u8]) -> Option<(u32, usize)> {
    let mut at = 0;
    while let Some(&byte) = bytes.get(at)
        && matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
    {
        at += 1;
    }
    let mut negative = false;
    match bytes.get(at).copied() {
        Some(b'+') => at += 1,
        Some(b'-') => {
            negative = true;
            at += 1;
        }
        _ => {}
    }
    let digits_start = at;
    let mut magnitude = 0_u64;
    let mut overflow = false;
    while let Some(&byte) = bytes.get(at) {
        if !(b'0'..=b'7').contains(&byte) {
            break;
        }
        if !overflow {
            match magnitude.checked_mul(8).and_then(|value| value.checked_add(u64::from(byte - b'0'))) {
                Some(value) => magnitude = value,
                None => {
                    overflow = true;
                    magnitude = u64::MAX;
                }
            }
        }
        at += 1;
    }
    if at == digits_start {
        return None;
    }
    let value = if overflow {
        u64::MAX
    } else if negative {
        0_u64.wrapping_sub(magnitude)
    } else {
        magnitude
    };
    Some((value as u32, at))
}

/// Decodes one `mode SP type SP oid TAB name` line, checks the entry and its object, and
/// returns it ready to sort into a tree. Upstream `mktree_line`.
pub fn parse_ls_tree_entry(
    line: &[u8],
    nul_terminated: bool,
    allow_missing: bool,
    odb: &Odb,
) -> Result<TreeEntry> {
    let line = c_string(line);
    let Some((mode, end)) = parse_octal_prefix(line) else {
        return Err(input_format_error(line));
    };
    if line.get(end) != Some(&b' ') {
        return Err(input_format_error(line));
    }
    let after_mode = &line[end + 1..];
    let Some(type_end) = after_mode.iter().position(|&byte| byte == b' ') else {
        return Err(input_format_error(line));
    };
    let type_name = &after_mode[..type_end];
    let after_type = &after_mode[type_end + 1..];
    let hash = odb.hash();
    let Some((hex, rest)) = after_type.split_at_checked(hash.hex_len()) else {
        return Err(input_format_error(line));
    };
    if rest.first() != Some(&b'\t') {
        return Err(input_format_error(line));
    }
    let Some(oid) = Oid::from_hex(hash, hex) else {
        return Err(input_format_error(line));
    };
    let path = &rest[1..];
    let decoded;
    let path = if !nul_terminated && path.first() == Some(&b'"') {
        let Some((mut unquoted, _)) = unquote_c_style(path) else {
            return Err(Error::fatal("invalid quoting"));
        };
        let end = c_string(&unquoted).len();
        unquoted.truncate(end);
        decoded = unquoted;
        &decoded[..]
    } else {
        path
    };

    let mode_type = object_type(mode);
    let Some(declared_type) = ObjectKind::from_name(type_name) else {
        return Err(fatal(&[b"invalid object type \"", type_name, b"\""]));
    };
    if declared_type != mode_type {
        return Err(fatal(&[
            b"entry '",
            path,
            b"' object type (",
            type_name,
            b") doesn't match mode type (",
            mode_type.name().as_bytes(),
            b")",
        ]));
    }

    let allow_missing = allow_missing || is_gitlink(mode);
    let existing = match odb.info(&oid) {
        Ok(Some(info)) => Some(info.kind),
        Ok(None) | Err(_) => None,
    };
    match existing {
        Some(kind) if kind != mode_type => {
            return Err(fatal(&[
                b"entry '",
                path,
                b"' object ",
                oid.to_string().as_bytes(),
                b" is a ",
                kind.name().as_bytes(),
                b" but specified type was (",
                mode_type.name().as_bytes(),
                b")",
            ]));
        }
        None if !allow_missing => {
            return Err(fatal(&[
                b"entry '",
                path,
                b"' object ",
                oid.to_string().as_bytes(),
                b" is unavailable",
            ]));
        }
        _ => {}
    }

    if path.contains(&b'/') {
        return Err(fatal(&[b"path ", path, b" contains slash"]));
    }
    Ok(TreeEntry { mode, name: path.to_vec(), oid })
}

fn push_octal(out: &mut Vec<u8>, value: u32) {
    let mut digits = [0_u8; 11];
    let mut start = digits.len();
    let mut rest = value;
    loop {
        start -= 1;
        digits[start] = b'0' + (rest & 7) as u8;
        rest >>= 3;
        if rest == 0 {
            break;
        }
    }
    out.extend_from_slice(&digits[start..]);
}

/// Sorts `entries` in upstream tree order and returns the content of the tree object.
pub fn serialize_tree(entries: &mut [TreeEntry]) -> Vec<u8> {
    entries.sort_by(|a, b| {
        compare_names(
            (&a.name, Mode::from_bits(a.mode as u16)),
            (&b.name, Mode::from_bits(b.mode as u16)),
        )
    });
    let mut out = Vec::new();
    for entry in entries.iter() {
        push_octal(&mut out, entry.mode);
        out.push(b' ');
        out.extend_from_slice(&entry.name);
        out.push(0);
        out.extend_from_slice(entry.oid.as_raw());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::odb::tests::Fixture;
    use crate::object;
    use crate::oid::HashKind;

    fn line(mode: &str, kind: &str, oid: Oid, name: &[u8]) -> Vec<u8> {
        let mut text = format!("{mode} {kind} {oid}\t").into_bytes();
        text.extend_from_slice(name);
        text
    }

    #[test]
    fn octal_modes_scan_like_strtoul() {
        assert_eq!(parse_octal_prefix(b"100644 blob"), Some((0o100644, 6)));
        assert_eq!(parse_octal_prefix(b" \t+100644 rest"), Some((0o100644, 9)));
        assert_eq!(parse_octal_prefix(b"40000 tree"), Some((0o40000, 5)));
        assert_eq!(parse_octal_prefix(b"-1 x"), Some((u32::MAX, 2)));
        assert_eq!(parse_octal_prefix(b"1777777777777777777777 x"), Some((u32::MAX, 22)));
        assert_eq!(parse_octal_prefix(b"no digits"), None);
        assert_eq!(parse_octal_prefix(b"  -"), None);
    }

    #[test]
    fn modes_derive_the_same_object_types_as_upstream() {
        assert_eq!(object_type(0o100644), ObjectKind::Blob);
        assert_eq!(object_type(0o100755), ObjectKind::Blob);
        assert_eq!(object_type(0o120000), ObjectKind::Blob);
        assert_eq!(object_type(0o040000), ObjectKind::Tree);
        assert_eq!(object_type(0o160000), ObjectKind::Commit);
        assert_eq!(object_type(0), ObjectKind::Blob);
    }

    #[test]
    fn ls_tree_lines_parse_check_and_normalize() {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let fixture = Fixture::new("tree-mktree-parse", hash);
            let blob = fixture.put(ObjectKind::Blob, b"x");
            let tree = fixture.tree(&[]);
            let commit = fixture.commit(tree, &[], 5, "m");
            let odb = fixture.odb();

            let entry = parse_ls_tree_entry(&line("100644", "blob", blob, b"file"), false, false, &odb).unwrap();
            assert_eq!(entry, TreeEntry { mode: 0o100644, name: b"file".to_vec(), oid: blob });
            let entry = parse_ls_tree_entry(&line("040000", "tree", tree, b"dir"), false, false, &odb).unwrap();
            assert_eq!(entry.mode, 0o040000);
            let entry =
                parse_ls_tree_entry(&line("160000", "commit", commit, b"sub"), false, false, &odb).unwrap();
            assert_eq!(entry.mode, 0o160000);
            let entry = parse_ls_tree_entry(&line("100664", "blob", blob, b"odd"), false, false, &odb).unwrap();
            assert_eq!(entry.mode, 0o100664);

            let quoted = line("100644", "blob", blob, b"\"a\\tb\\303\\251\" trailing");
            let entry = parse_ls_tree_entry(&quoted, false, false, &odb).unwrap();
            assert_eq!(entry.name, b"a\tb\xc3\xa9");
            let raw = parse_ls_tree_entry(&quoted, true, false, &odb).unwrap();
            assert_eq!(raw.name, b"\"a\\tb\\303\\251\" trailing");

            let nul_escaped = line("100644", "blob", blob, b"\"a\\000b\"");
            let entry = parse_ls_tree_entry(&nul_escaped, false, false, &odb).unwrap();
            assert_eq!(entry.name, b"a");

            let spaced = line("100644", "blob", blob, b"name with spaces");
            assert_eq!(parse_ls_tree_entry(&spaced, false, false, &odb).unwrap().name, b"name with spaces");
            let padded = line(" 0100644", "blob", blob, b"padded");
            assert_eq!(parse_ls_tree_entry(&padded, false, false, &odb).unwrap().mode, 0o100644);

            let missing_blob = object::hash_object(hash, ObjectKind::Blob, b"absent").unwrap();
            let missing = line("100644", "blob", missing_blob, b"gone");
            assert_eq!(
                parse_ls_tree_entry(&missing, false, false, &odb).unwrap_err(),
                Error::Fatal(format!("entry 'gone' object {missing_blob} is unavailable").into_bytes())
            );
            assert_eq!(parse_ls_tree_entry(&missing, false, true, &odb).unwrap().oid, missing_blob);

            let missing_commit = object::hash_object(hash, ObjectKind::Commit, b"absent").unwrap();
            let gitlink = line("160000", "commit", missing_commit, b"sub");
            assert_eq!(
                parse_ls_tree_entry(&gitlink, false, false, &odb).unwrap().oid,
                missing_commit
            );

            let wrong = line("040000", "tree", blob, b"dir");
            assert_eq!(
                parse_ls_tree_entry(&wrong, false, false, &odb).unwrap_err(),
                Error::Fatal(format!("entry 'dir' object {blob} is a blob but specified type was (tree)").into_bytes())
            );
            let gitlink_wrong = line("160000", "commit", blob, b"sub");
            assert!(parse_ls_tree_entry(&gitlink_wrong, true, true, &odb).is_err());

            let mismatch = line("100644", "tree", blob, b"file");
            assert_eq!(
                parse_ls_tree_entry(&mismatch, false, false, &odb).unwrap_err(),
                Error::Fatal(b"entry 'file' object type (tree) doesn't match mode type (blob)".to_vec())
            );
            let unknown = line("100644", "nope", blob, b"file");
            assert_eq!(
                parse_ls_tree_entry(&unknown, false, false, &odb).unwrap_err(),
                Error::Fatal(b"invalid object type \"nope\"".to_vec())
            );
            let bad_quote = line("100644", "blob", blob, b"\"open");
            assert_eq!(
                parse_ls_tree_entry(&bad_quote, false, false, &odb).unwrap_err(),
                Error::fatal("invalid quoting")
            );
            let slash = line("100644", "blob", blob, b"a/b");
            assert_eq!(
                parse_ls_tree_entry(&slash, false, false, &odb).unwrap_err(),
                Error::Fatal(b"path a/b contains slash".to_vec())
            );
        }
    }

    #[test]
    fn malformed_lines_are_rejected_with_the_input() {
        let fixture = Fixture::new("tree-mktree-malformed", HashKind::Sha1);
        let blob = fixture.put(ObjectKind::Blob, b"x");
        let odb = fixture.odb();
        let good = format!("100644 blob {blob}\tfile");
        let bad_oid = "100644 blob zzzz\tfile".to_string();
        let uppercase = format!("100644 blob {}\tfile", blob.to_string().to_uppercase());
        let cases = [
            "100644".to_string(),
            "100644 blob".to_string(),
            bad_oid,
            format!("100644 blob {blob} file"),
            format!("100644 blob {blob}"),
            format!("100644 blob {blob}\tfile"),
        ];
        for text in &cases[..5] {
            assert_eq!(
                parse_ls_tree_entry(text.as_bytes(), false, false, &odb).unwrap_err(),
                Error::Fatal(format!("input format error: {text}").into_bytes()),
                "{text}"
            );
        }
        assert_eq!(
            parse_ls_tree_entry(cases[5].as_bytes(), false, false, &odb).unwrap().oid,
            blob
        );
        assert_eq!(
            parse_ls_tree_entry(uppercase.as_bytes(), false, false, &odb).unwrap().oid,
            blob
        );
        assert_eq!(
            parse_ls_tree_entry(good.as_bytes(), false, false, &odb).unwrap().oid,
            blob
        );
    }

    #[test]
    fn serialization_sorts_and_prints_raw_modes() {
        let fixture = Fixture::new("tree-mktree-serialize", HashKind::Sha1);
        let blob = fixture.put(ObjectKind::Blob, b"x");
        let tree = fixture.tree(&[]);
        let mut entries = vec![
            TreeEntry { mode: 0o100644, name: b"a0".to_vec(), oid: blob },
            TreeEntry { mode: 0o040000, name: b"a".to_vec(), oid: tree },
            TreeEntry { mode: 0o100664, name: b"a.".to_vec(), oid: blob },
            TreeEntry { mode: 0o100755, name: b"a-".to_vec(), oid: blob },
        ];
        let data = serialize_tree(&mut entries);
        let mut expected = Vec::new();
        for (mode, name, oid) in [
            ("100755", &b"a-"[..], blob),
            ("100664", b"a.", blob),
            ("40000", b"a", tree),
            ("100644", b"a0", blob),
        ] {
            expected.extend_from_slice(mode.as_bytes());
            expected.push(b' ');
            expected.extend_from_slice(name);
            expected.push(0);
            expected.extend_from_slice(oid.as_raw());
        }
        assert_eq!(data, expected);
        assert_eq!(serialize_tree(&mut []), Vec::<u8>::new());
    }
}
