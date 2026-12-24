//! `.mailmap` parsing and author/committer/tagger rewriting for `cat-file --use-mailmap`.
//!
//! Adapted from upstream Git `mailmap.c` and `ident.c`.

use std::fs;
use std::path::Path;

use crate::Result;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    old_name: Option<Vec<u8>>,
    old_email: Vec<u8>,
    new_name: Option<Vec<u8>>,
    new_email: Option<Vec<u8>>,
}

#[derive(Clone, Debug, Default)]
pub struct Mailmap {
    entries: Vec<Entry>,
}

impl Mailmap {
    pub fn load(path: &Path) -> Result<Self> {
        let data = match fs::read(path) {
            Ok(data) => data,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(crate::Error::io("unable to read mailmap", path, &error)),
        };
        Ok(Self::parse(&data))
    }

    pub fn parse(data: &[u8]) -> Self {
        let mut entries = Vec::new();
        for line in data.split(|&byte| byte == b'\n') {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            let line = trim_ascii(line);
            if line.is_empty() || line[0] == b'#' {
                continue;
            }
            if let Some(entry) = parse_line(line) {
                entries.push(entry);
            }
        }
        Self { entries }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Rewrites the identity headers of a commit or tag object, leaving everything else
    /// byte-for-byte as it was.
    pub fn apply(&self, data: &[u8]) -> Vec<u8> {
        if self.entries.is_empty() {
            return data.to_vec();
        }
        let mut out = Vec::with_capacity(data.len());
        let mut at = 0usize;
        while at < data.len() {
            let end = data[at..].iter().position(|&byte| byte == b'\n').map_or(data.len(), |len| at + len);
            let line = &data[at..end];
            let prefix_len = [b"author ".as_slice(), b"committer ".as_slice(), b"tagger ".as_slice()]
                .into_iter()
                .find(|prefix| line.starts_with(prefix))
                .map(<[u8]>::len);
            if let Some(prefix_len) = prefix_len
                && let Some(rewritten) = self.rewrite_ident(&line[prefix_len..])
            {
                out.extend_from_slice(&line[..prefix_len]);
                out.extend_from_slice(&rewritten);
            } else {
                out.extend_from_slice(line);
            }
            if end < data.len() {
                out.push(b'\n');
                at = end + 1;
            } else {
                break;
            }
        }
        out
    }

    fn rewrite_ident(&self, ident: &[u8]) -> Option<Vec<u8>> {
        let lt = ident.iter().position(|&byte| byte == b'<')?;
        let gt = ident[lt + 1..].iter().position(|&byte| byte == b'>')? + lt + 1;
        let name = if lt > 0 { trim_ascii(&ident[..lt]) } else { b"" };
        let email = &ident[lt + 1..gt];
        let suffix = &ident[gt + 1..];
        let entry = self
            .entries
            .iter()
            .rev()
            .find(|entry| entry.old_email == email && entry.old_name.as_deref().is_none_or(|old| old == name))?;
        let new_name = entry.new_name.as_deref().unwrap_or(name);
        let new_email = entry.new_email.as_deref().unwrap_or(email);
        let mut out = Vec::with_capacity(ident.len() + new_name.len() + new_email.len());
        out.extend_from_slice(new_name);
        out.extend_from_slice(b" <");
        out.extend_from_slice(new_email);
        out.extend_from_slice(b">");
        out.extend_from_slice(suffix);
        Some(out)
    }
}

fn parse_line(line: &[u8]) -> Option<Entry> {
    let mut angle: Vec<(usize, usize)> = Vec::new();
    let mut at = 0usize;
    while at < line.len() {
        if line[at] == b'<'
            && let Some(len) = line[at + 1..].iter().position(|&byte| byte == b'>')
        {
            angle.push((at, at + 1 + len));
            at = at + 2 + len;
            continue;
        }
        at += 1;
    }
    match angle.as_slice() {
        [] => None,
        [(lt, gt)] => {
            let new_email = line[lt + 1..*gt].to_vec();
            let before = trim_ascii(&line[..*lt]);
            if before.is_empty() {
                Some(Entry { old_name: None, old_email: new_email.clone(), new_name: None, new_email: Some(new_email) })
            } else {
                Some(Entry {
                    old_name: None,
                    old_email: new_email,
                    new_name: Some(before.to_vec()),
                    new_email: None,
                })
            }
        }
        [(first_lt, first_gt), (second_lt, second_gt)] => {
            let first_email = line[first_lt + 1..*first_gt].to_vec();
            let second_email = line[second_lt + 1..*second_gt].to_vec();
            let proper_name = trim_ascii(&line[..*first_lt]);
            let between = trim_ascii(&line[*first_gt + 1..*second_lt]);
            let new_name = (!proper_name.is_empty()).then(|| proper_name.to_vec());
            let old_name = (!between.is_empty()).then(|| between.to_vec());
            // A single `<proper> <commit>` pair is rare but accepted by upstream as email only.
            if new_name.is_none() && old_name.is_none() {
                return Some(Entry {
                    old_name: None,
                    old_email: second_email,
                    new_name: None,
                    new_email: Some(first_email),
                });
            }
            Some(Entry {
                old_name,
                old_email: second_email,
                new_name,
                new_email: Some(first_email),
            })
        }
        _ => None,
    }
}

fn trim_ascii(mut bytes: &[u8]) -> &[u8] {
    while let [first, rest @ ..] = bytes {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let [rest @ .., last] = bytes {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_author_identity_and_keeps_dates() {
        let map = Mailmap::parse(b"Proper Name <proper@example.com> Old Name <old@example.com>\n");
        let commit = b"tree 0000\nauthor Old Name <old@example.com> 123 +0000\ncommitter Other <o@x> 4 +0000\n\nmsg\n";
        let out = map.apply(commit);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("author Proper Name <proper@example.com> 123 +0000\n"));
        assert!(text.contains("committer Other <o@x> 4 +0000\n"));
    }
}
