//! Turns `git log -p` output into the normalized patches `range-diff` compares.
//!
//! Ported from upstream `range-diff.c` `read_patches` and the `git diff` header
//! parsing of `apply.c`.

use crate::ctype::is_space;
use crate::oid::{HashKind, Oid};
use crate::quote;
use crate::{Error, Result};

#[derive(Clone, Debug)]
pub struct Patch {
    pub oid: Oid,
    pub index: i32,
    pub patch: Vec<u8>,
    pub diff_offset: usize,
    pub diffsize: i64,
    pub matching: i32,
    pub shown: bool,
}

impl Patch {
    pub fn diff(&self) -> &[u8] {
        let start = self.diff_offset.min(self.patch.len());
        &self.patch[start..]
    }
}

struct Builder {
    oid: Oid,
    index: i32,
    diff_offset: usize,
    diffsize: i64,
}

impl Builder {
    fn finish(self, buf: Vec<u8>) -> Patch {
        Patch {
            oid: self.oid,
            index: self.index,
            patch: buf,
            diff_offset: self.diff_offset,
            diffsize: self.diffsize,
            matching: -1,
            shown: false,
        }
    }
}

fn strip_newline(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\n").unwrap_or(line)
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|window| window == needle)
}

#[derive(Default)]
struct Header {
    def_name: Option<Vec<u8>>,
    old_name: Option<Vec<u8>>,
    new_name: Option<Vec<u8>>,
    old_mode: u32,
    new_mode: u32,
    is_new: bool,
    is_delete: bool,
    is_rename: bool,
}

fn parse_mode(text: &[u8]) -> Option<u32> {
    let digits: Vec<u8> = text.iter().copied().take_while(|byte| (b'0'..=b'7').contains(byte)).collect();
    if digits.is_empty() {
        return None;
    }
    let length = digits.len();
    let mut value = 0u32;
    for digit in digits {
        value = value * 8 + u32::from(digit - b'0');
    }
    let next = text.get(length).copied();
    if next.is_some_and(|byte| !is_space(byte)) {
        return None;
    }
    Some(value)
}

fn header_name(line: &[u8]) -> Option<Vec<u8>> {
    let rest = line.strip_prefix(b"diff --git ")?;
    let rest = strip_newline(rest);
    if rest.first() == Some(&b'"') {
        let (first, consumed) = quote::unquote_c_style(rest)?;
        let mut at = consumed;
        while at < rest.len() && is_space(rest[at]) {
            at += 1;
        }
        let second = &rest[at..];
        let decoded = if second.first() == Some(&b'"') {
            quote::unquote_c_style(second)?.0
        } else {
            second.to_vec()
        };
        return (first == decoded).then_some(first);
    }
    let mut position = 0usize;
    while position < rest.len() {
        let byte = rest[position];
        if byte == b' ' || byte == b'\t' {
            let left = &rest[..position];
            let right = &rest[position + 1..];
            if !left.is_empty() && left == right {
                return Some(left.to_vec());
            }
        }
        position += 1;
    }
    None
}

fn name_from_line(text: &[u8]) -> Option<Vec<u8>> {
    let mut end = text.len();
    if let Some(at) = text.iter().position(|&byte| byte == b'\t' || byte == b'\n') {
        end = at;
    }
    let text = &text[..end];
    if text.first() == Some(&b'"') {
        return quote::unquote_c_style(text).map(|(decoded, _)| decoded);
    }
    Some(text.to_vec())
}

fn is_dev_null(text: &[u8]) -> bool {
    let name = name_from_line(text);
    name.as_deref() == Some(b"/dev/null")
}

/// Parses `diff --git` plus the following extended header lines. `index` points at
/// the line after the `diff --git` line and is left at the first line not consumed.
fn parse_header(lines: &[&[u8]], index: &mut usize, diff_line: &[u8]) -> Result<Header> {
    let mut header = Header { def_name: header_name(diff_line), ..Header::default() };
    while *index < lines.len() {
        let raw = lines[*index];
        if !raw.ends_with(b"\n") {
            break;
        }
        let line = strip_newline(raw);
        if line.starts_with(b"@@ -") {
            break;
        } else if let Some(rest) = line.strip_prefix(b"--- ") {
            if header.is_new {
                if !is_dev_null(rest) {
                    return Err(Error::failed(
                        b"git apply: bad git-diff - expected /dev/null".to_vec(),
                    ));
                }
            } else if header.old_name.is_none() {
                header.old_name = name_from_line(rest);
            }
        } else if let Some(rest) = line.strip_prefix(b"+++ ") {
            if header.is_delete {
                if !is_dev_null(rest) {
                    return Err(Error::failed(
                        b"git apply: bad git-diff - expected /dev/null".to_vec(),
                    ));
                }
            } else if header.new_name.is_none() {
                header.new_name = name_from_line(rest);
            }
        } else if let Some(rest) = line.strip_prefix(b"old mode ") {
            header.old_mode = parse_mode(rest)
                .ok_or_else(|| Error::failed(format!("invalid mode: {line:?}").into_bytes()))?;
        } else if let Some(rest) = line.strip_prefix(b"new mode ") {
            header.new_mode = parse_mode(rest)
                .ok_or_else(|| Error::failed(format!("invalid mode: {line:?}").into_bytes()))?;
        } else if let Some(rest) = line.strip_prefix(b"deleted file mode ") {
            header.is_delete = true;
            header.old_name = header.def_name.clone();
            header.old_mode = parse_mode(rest)
                .ok_or_else(|| Error::failed(format!("invalid mode: {line:?}").into_bytes()))?;
            header.new_name = None;
        } else if let Some(rest) = line.strip_prefix(b"new file mode ") {
            header.is_new = true;
            header.new_name = header.def_name.clone();
            header.new_mode = parse_mode(rest)
                .ok_or_else(|| Error::failed(format!("invalid mode: {line:?}").into_bytes()))?;
            header.old_name = None;
        } else if let Some(rest) = line.strip_prefix(b"copy from ") {
            header.old_name = name_from_line(rest);
        } else if let Some(rest) = line.strip_prefix(b"copy to ") {
            header.new_name = name_from_line(rest);
        } else if let Some(rest) = line
            .strip_prefix(b"rename old ")
            .or_else(|| line.strip_prefix(b"rename from "))
        {
            header.is_rename = true;
            header.old_name = name_from_line(rest);
        } else if let Some(rest) = line
            .strip_prefix(b"rename new ")
            .or_else(|| line.strip_prefix(b"rename to "))
        {
            header.is_rename = true;
            header.new_name = name_from_line(rest);
        } else if line.starts_with(b"similarity index ") || line.starts_with(b"dissimilarity index ") {
        } else if let Some(rest) = line.strip_prefix(b"index ") {
            if let Some(mode) = rest.split(|&byte| byte == b' ').nth(1)
                && let Some(parsed) = parse_mode(mode)
            {
                header.old_mode = parsed;
            }
        } else {
            break;
        }
        *index += 1;
    }
    Ok(header)
}

pub fn parse_log(output: &[u8], hash: HashKind, include_merges: bool) -> Result<Vec<Patch>> {
    let lines: Vec<&[u8]> = output.split_inclusive(|&byte| byte == b'\n').collect();
    let mut list: Vec<Patch> = Vec::new();
    let mut buf: Vec<u8> = Vec::new();
    let mut current: Option<Builder> = None;
    let mut in_header = true;
    let mut current_filename: Option<Vec<u8>> = None;
    let mut at = 0usize;
    while at < lines.len() {
        let raw = lines[at];
        at += 1;
        let line = strip_newline(raw);

        if let Some(rest) = line.strip_prefix(b"commit ") {
            if let Some(builder) = current.take() {
                list.push(builder.finish(std::mem::take(&mut buf)));
            }
            let mut name = rest;
            if include_merges
                && let Some(position) = find_bytes(name, b" (from ")
            {
                name = &name[..position];
            }
            let token = name.split(|&byte| is_space(byte)).next().unwrap_or(name);
            let Some(oid) = Oid::from_hex(hash, token) else {
                return Err(Error::failed(
                    [b"could not parse commit '".as_slice(), token, b"'"].concat(),
                ));
            };
            current = Some(Builder {
                oid,
                index: list.len() as i32,
                diff_offset: 0,
                diffsize: 0,
            });
            in_header = true;
            continue;
        }

        let Some(builder) = current.as_mut() else {
            return Err(Error::failed(
                [
                    b"could not parse first line of `log` output: did not start with 'commit ': '"
                        .as_slice(),
                    line,
                    b"'",
                ]
                .concat(),
            ));
        };

        if line.starts_with(b"diff --git") {
            let header = parse_header(&lines, &mut at, raw)?;
            in_header = false;
            buf.push(b'\n');
            if builder.diff_offset == 0 {
                builder.diff_offset = buf.len();
            }
            let old_name = header.old_name;
            let new_name = header.new_name;
            let (old_name, new_name) = if old_name.is_none() && new_name.is_none() {
                let Some(def) = header.def_name else {
                    return Err(Error::failed(b"git diff header lacks filename information".to_vec()));
                };
                (Some(def.clone()), Some(def))
            } else {
                (old_name, new_name)
            };
            let old_name = match (old_name, header.is_new) {
                (Some(name), _) => name,
                (None, true) => Vec::new(),
                (None, false) => {
                    return Err(Error::failed(b"git diff header lacks old filename".to_vec()))
                }
            };
            let new_name = match (new_name, header.is_delete) {
                (Some(name), _) => name,
                (None, true) => Vec::new(),
                (None, false) => {
                    return Err(Error::failed(b"git diff header lacks new filename".to_vec()))
                }
            };
            buf.extend_from_slice(b" ## ");
            if header.is_new {
                buf.extend_from_slice(&new_name);
                buf.extend_from_slice(b" (new)");
            } else if header.is_delete {
                buf.extend_from_slice(&old_name);
                buf.extend_from_slice(b" (deleted)");
            } else if header.is_rename {
                buf.extend_from_slice(&old_name);
                buf.extend_from_slice(b" => ");
                buf.extend_from_slice(&new_name);
            } else {
                buf.extend_from_slice(&new_name);
            }
            current_filename = Some(if header.is_delete { old_name } else { new_name });
            if header.new_mode != 0
                && header.old_mode != 0
                && header.old_mode != header.new_mode
            {
                buf.extend_from_slice(
                    format!(" (mode change {:06o} => {:06o})", header.old_mode, header.new_mode)
                        .as_bytes(),
                );
            }
            buf.extend_from_slice(b" ##");
            buf.push(b'\n');
            builder.diffsize += 1;
            continue;
        }

        if in_header {
            if line.starts_with(b"Author: ") {
                buf.extend_from_slice(b" ## Metadata ##\n");
                buf.extend_from_slice(line);
                buf.extend_from_slice(b"\n\n ## Commit message ##\n");
            } else if line.starts_with(b"Notes") && line.last() == Some(&b':') {
                buf.extend_from_slice(b"\n\n ## ");
                buf.extend_from_slice(&line[..line.len() - 1]);
                buf.extend_from_slice(b" ##\n");
            } else if line.starts_with(b"    ") {
                let mut end = line.len();
                while end > 0 && is_space(line[end - 1]) {
                    end -= 1;
                }
                buf.extend_from_slice(&line[..end]);
                buf.push(b'\n');
            }
            continue;
        }

        if let Some(rest) = line.strip_prefix(b"@@ ") {
            let closing = find_bytes(rest, b"@@");
            buf.extend_from_slice(b"@@");
            if let Some(position) = closing {
                let after = &rest[position + 2..];
                if current_filename.is_some() && !after.is_empty() {
                    buf.push(b' ');
                    buf.extend_from_slice(current_filename.as_deref().unwrap_or_default());
                    buf.push(b':');
                }
                buf.extend_from_slice(after);
            }
        } else if line.is_empty() {
            continue;
        } else {
            match line[0] {
                b'>' => {
                    buf.push(b'+');
                    buf.extend_from_slice(&line[1..]);
                }
                b'<' => {
                    buf.push(b'-');
                    buf.extend_from_slice(&line[1..]);
                }
                b'#' => {
                    buf.push(b' ');
                    buf.extend_from_slice(&line[1..]);
                }
                _ => {
                    buf.push(b' ');
                    buf.extend_from_slice(line);
                }
            }
        }
        buf.push(b'\n');
        builder.diffsize += 1;
    }
    if let Some(builder) = current.take() {
        list.push(builder.finish(buf));
    }
    Ok(list)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_header_and_diff_are_normalized() {
        let hash = HashKind::Sha1;
        let oid = "0123456789abcdef0123456789abcdef01234567";
        let text = format!(
            "commit {oid}\nAuthor: A <a@example.com>\nDate:   Thu Jan 1 00:00:00 1970 +0000\n\n    subject   \n\ndiff --git file file\nindex 1111111..2222222 100644\n--- file\n+++ file\n@@ -1,2 +1,2 @@ A\n#one\n<two\n>three\n"
        );
        let patches = parse_log(text.as_bytes(), hash, false).unwrap();
        assert_eq!(patches.len(), 1);
        let patch = &patches[0];
        assert_eq!(
            patch.patch,
            b" ## Metadata ##\nAuthor: A <a@example.com>\n\n ## Commit message ##\n    subject\n\n ## file ##\n@@ file: A\n one\n-two\n+three\n"
        );
        assert_eq!(patch.diff(), b" ## file ##\n@@ file: A\n one\n-two\n+three\n");
    }

    #[test]
    fn mode_change_has_no_hunks() {
        let hash = HashKind::Sha1;
        let oid = "0123456789abcdef0123456789abcdef01234567";
        let text = format!(
            "commit {oid}\nAuthor: A <a@example.com>\n\n    mode\n\ndiff --git other other\nold mode 100644\nnew mode 100755\n\ncommit {oid}\n"
        );
        let patches = parse_log(text.as_bytes(), hash, false).unwrap();
        assert_eq!(patches.len(), 2);
        assert_eq!(
            patches[0].patch,
            b" ## Metadata ##\nAuthor: A <a@example.com>\n\n ## Commit message ##\n    mode\n\n ## other (mode change 100644 => 100755) ##\n"
        );
    }
}
