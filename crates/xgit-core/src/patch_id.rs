//! Patch IDs computed from unified diff text, as `git patch-id` defines them.
//!
//! Upstream `builtin/patch-id.c`, with the carry-sum of per-file hashes from
//! `flush_one_hunk` in `diff.c`.

use std::fmt;

use crate::ctype::is_space;
use crate::error::Error;
use crate::number::leading_decimal;
use crate::oid::{HashKind, Hasher, Oid};
use crate::Result;

const MAX_HEX_LEN: usize = HashKind::Sha256.hex_len();

/// Which patch ID algorithm to use. Upstream passes `stable` and `verbatim` booleans;
/// `verbatim` implies `stable`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// `--unstable`: one hash over the whole patch, whitespace removed.
    Unstable,
    /// `--stable`: a carry-sum of per-file hashes, whitespace removed.
    Stable,
    /// `--verbatim`: like [`Mode::Stable`], without removing whitespace.
    Verbatim,
}

impl Mode {
    fn stable(self) -> bool {
        !matches!(self, Self::Unstable)
    }

    fn verbatim(self) -> bool {
        matches!(self, Self::Verbatim)
    }
}

/// Feeds input lines and yields `(patch id, commit id)` as each patch completes.
///
/// Upstream `generate_id_list` and `get_one_patchid`: each line is the whole line including
/// its trailing newline, as `strbuf_getwholeline` reads it.
pub struct Scanner {
    kind: HashKind,
    mode: Mode,
    commit: Oid,
    ctx: Hasher,
    result: Vec<u8>,
    patchlen: usize,
    before: i32,
    after: i32,
    diff_is_binary: bool,
    pre_oid: Vec<u8>,
    post_oid: Vec<u8>,
}

impl fmt::Debug for Scanner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Scanner")
            .field("kind", &self.kind)
            .field("mode", &self.mode)
            .field("commit", &self.commit)
            .finish_non_exhaustive()
    }
}

impl Scanner {
    /// A scanner producing `kind`'s ids with the `mode` algorithm.
    pub fn new(kind: HashKind, mode: Mode) -> Self {
        Self {
            kind,
            mode,
            commit: Oid::null(kind),
            ctx: kind.hasher(),
            result: vec![0; kind.raw_len()],
            patchlen: 0,
            before: -1,
            after: -1,
            diff_is_binary: false,
            pre_oid: Vec::new(),
            post_oid: Vec::new(),
        }
    }

    /// Adds the hash of the bytes since the last flush to `result` with byte carry, then
    /// starts a fresh hash. Upstream `flush_one_hunk`.
    fn flush_one_hunk(&mut self) -> Result<()> {
        let ctx = std::mem::replace(&mut self.ctx, self.kind.hasher());
        let hash = ctx
            .finish()
            .map_err(|_| Error::fatal("SHA-1 appears to be part of a collision attack"))?;
        let mut carry = 0_u16;
        for (slot, byte) in self.result.iter_mut().zip(hash.as_raw()) {
            carry += u16::from(*slot) + u16::from(*byte);
            *slot = carry as u8;
            carry >>= 8;
        }
        Ok(())
    }

    /// Ends the patch being accumulated and starts the next one with `commit` as its id.
    fn end_patch(&mut self, commit: Option<Oid>) -> Result<Option<(Oid, Oid)>> {
        self.flush_one_hunk()?;
        let finished = if self.patchlen > 0 {
            let Some(patch) = Oid::from_raw(self.kind, &self.result) else {
                return Err(Error::fatal("patch id has the wrong length"));
            };
            Some((patch, self.commit))
        } else {
            None
        };
        self.commit = commit.unwrap_or_else(|| Oid::null(self.kind));
        self.ctx = self.kind.hasher();
        self.result.fill(0);
        self.patchlen = 0;
        self.before = -1;
        self.after = -1;
        self.diff_is_binary = false;
        self.pre_oid.clear();
        self.post_oid.clear();
        Ok(finished)
    }

    /// One line from standard input, including its newline when it has one.
    ///
    /// # Errors
    ///
    /// Returns an error when a patch id cannot be finalized, as upstream `die` does.
    pub fn push_line(&mut self, raw: &[u8]) -> Result<Option<(Oid, Oid)>> {
        let end = raw.iter().position(|&byte| byte == 0).unwrap_or(raw.len());
        let line = &raw[..end];
        let mut p = line;
        let prefixed = if let Some(rest) = line.strip_prefix(b"commit ") {
            p = rest;
            true
        } else if let Some(rest) = line.strip_prefix(b"From ") {
            p = rest;
            true
        } else {
            false
        };
        if !prefixed && line.starts_with(b"\\ ") && line.len() > 12 {
            if self.mode.verbatim() {
                self.ctx.update(line);
            }
            return Ok(None);
        }
        if let Some(oid) = parse_hex(self.kind, p) {
            return self.end_patch(Some(oid));
        }
        if self.patchlen == 0 && !line.starts_with(b"diff ") {
            return Ok(None);
        }
        if self.before == -1 {
            if line.starts_with(b"GIT binary patch") || line.starts_with(b"Binary files") {
                self.diff_is_binary = true;
                self.before = 0;
                self.ctx.update(&self.pre_oid);
                self.ctx.update(&self.post_oid);
                if self.mode.stable() {
                    self.flush_one_hunk()?;
                }
                return Ok(None);
            } else if let Some(rest) = line.strip_prefix(b"index ") {
                self.set_index_oids(line, line.len() - rest.len());
                return Ok(None);
            } else if line.starts_with(b"--- ") {
                self.before = 1;
                self.after = 1;
            } else if !line.first().is_some_and(u8::is_ascii_alphabetic) {
                return self.end_patch(None);
            }
        }
        if self.diff_is_binary {
            if line.starts_with(b"diff ") {
                self.diff_is_binary = false;
                self.before = -1;
            }
            return Ok(None);
        }
        if self.before == 0 && self.after == 0 {
            if line.starts_with(b"@@ -") {
                self.scan_hunk_header(line);
                return Ok(None);
            }
            if !line.starts_with(b"diff ") {
                return self.end_patch(None);
            }
            if self.mode.stable() {
                self.flush_one_hunk()?;
            }
            self.before = -1;
            self.after = -1;
        }
        let first = line.first().copied();
        if matches!(first, Some(b'-' | b' ')) {
            self.before -= 1;
        }
        if matches!(first, Some(b'+' | b' ')) {
            self.after -= 1;
        }
        if self.mode.verbatim() {
            self.patchlen += line.len();
            self.ctx.update(line);
        } else {
            let stripped: Vec<u8> = line.iter().copied().filter(|&byte| !is_space(byte)).collect();
            self.patchlen += stripped.len();
            self.ctx.update(&stripped);
        }
        Ok(None)
    }

    /// Ends the input: emits the last patch if it has content.
    ///
    /// # Errors
    ///
    /// Returns an error when the last patch id cannot be finalized.
    pub fn finish(&mut self) -> Result<Option<(Oid, Oid)>> {
        self.end_patch(None)
    }

    /// Upstream `index <pre>..<post>[ <mode>]` parsing: remembers the two hex strings that a
    /// binary patch hashes, keeping at most `GIT_MAX_HEXSZ` bytes of each as `strlcpy` does.
    fn set_index_oids(&mut self, line: &[u8], prefix: usize) {
        let Some(at) = line.windows(2).position(|window| window == b"..") else { return };
        let end = line[at..]
            .iter()
            .position(|&byte| byte == b' ')
            .map_or(line.len().saturating_sub(1), |position| at + position);
        if at < prefix {
            return;
        }
        let pre_end = at.min(prefix + MAX_HEX_LEN);
        self.pre_oid = line[prefix..pre_end].to_vec();
        self.post_oid.clear();
        let post_start = at + 2;
        if end > post_start {
            let post_end = end.min(post_start + MAX_HEX_LEN);
            self.post_oid.extend_from_slice(&line[post_start..post_end]);
        }
    }

    /// Upstream `scan_hunk_header`: ignores the line numbers and counts the lines each side
    /// of the hunk promises. A malformed header leaves the counts as far as it read them.
    fn scan_hunk_header(&mut self, line: &[u8]) {
        let count_digits = |from: usize| {
            line.get(from..)
                .map_or(0, |rest| rest.iter().take_while(|byte| byte.is_ascii_digit()).count())
        };
        let atoi = |from: usize| {
            line.get(from..)
                .and_then(leading_decimal)
                .map_or(0, |(value, _)| value as i32)
        };
        let mut q = 4;
        let mut n = count_digits(q);
        if line.get(q + n) == Some(&b',') {
            q += n + 1;
            self.before = atoi(q);
            n = count_digits(q);
        } else {
            self.before = 1;
        }
        if n == 0 || line.get(q + n) != Some(&b' ') || line.get(q + n + 1) != Some(&b'+') {
            return;
        }
        let mut r = q + n + 2;
        n = count_digits(r);
        if line.get(r + n) == Some(&b',') {
            r += n + 1;
            self.after = atoi(r);
        } else {
            self.after = 1;
        }
    }
}

/// Upstream `get_oid_hex`: the leading full-length id, ignoring what follows it.
fn parse_hex(kind: HashKind, text: &[u8]) -> Option<Oid> {
    let hex = text.get(..kind.hex_len())?;
    Oid::from_hex(kind, hex)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(mode: Mode, input: &[u8]) -> Vec<(String, String)> {
        let mut scanner = Scanner::new(HashKind::Sha1, mode);
        let mut out = Vec::new();
        let mut rest = input;
        while !rest.is_empty() {
            let end = rest.iter().position(|&byte| byte == b'\n').map_or(rest.len(), |at| at + 1);
            let (line, tail) = rest.split_at(end);
            rest = tail;
            if let Some((patch, commit)) = scanner.push_line(line).unwrap() {
                out.push((patch.to_string(), commit.to_string()));
            }
        }
        if let Some((patch, commit)) = scanner.finish().unwrap() {
            out.push((patch.to_string(), commit.to_string()));
        }
        out
    }

    const SIMPLE: &[u8] = b"diff --git a/a b/a\nindex e69de29..7898192 100644\n--- a/a\n+++ b/a\n@@ -0,0 +1 @@\n+a\n";

    #[test]
    fn simple_diff_matches_upstream_ids() {
        let zero = "0".repeat(40);
        for mode in [Mode::Unstable, Mode::Stable] {
            assert_eq!(
                ids(mode, SIMPLE),
                [("ab06626d30c2462f1532dbb30a97a014487a6b8a".to_owned(), zero.clone())]
            );
        }
        assert_eq!(
            ids(Mode::Verbatim, SIMPLE),
            [("45ab80d682044036d33de6d557460c2747278d6d".to_owned(), zero)]
        );
    }

    #[test]
    fn stable_ignores_file_order_and_verbatim_keeps_whitespace() {
        let file = |name: &str, content: &str| {
            format!(
                "diff --git a/{name} b/{name}\nindex e69de29..7898192 100644\n--- a/{name}\n+++ b/{name}\n@@ -0,0 +1 @@\n+{content}\n"
            )
        };
        let one = file("one", "a");
        let two = file("two", "b");
        let both = format!("{one}{two}");
        let swapped = format!("{two}{one}");
        assert_eq!(ids(Mode::Stable, both.as_bytes()), ids(Mode::Stable, swapped.as_bytes()));
        assert_ne!(ids(Mode::Unstable, both.as_bytes()), ids(Mode::Unstable, swapped.as_bytes()));
        let tight = file("one", "a b");
        let spaced = file("one", "a   b");
        assert_eq!(ids(Mode::Stable, tight.as_bytes()), ids(Mode::Stable, spaced.as_bytes()));
        assert_ne!(ids(Mode::Verbatim, tight.as_bytes()), ids(Mode::Verbatim, spaced.as_bytes()));
    }

    #[test]
    fn commit_markers_pair_the_patch_with_the_commit() {
        let first = "1".repeat(40);
        let second = "2".repeat(40);
        let mut input = format!("commit {first}\nFrom {first} Mon Sep 17 00:00:00 2001\nSubj\n\n");
        let patch = String::from_utf8(SIMPLE.to_vec()).unwrap();
        input.push_str(&patch);
        input.push_str(&format!("commit {second}\n"));
        input.push_str(&patch.replace("+a", "+b").replace("7898192", "6178079"));
        let got = ids(Mode::Stable, input.as_bytes());
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].1, first);
        assert_eq!(got[1].1, second);
    }

    #[test]
    fn no_newline_markers_are_skipped_unless_verbatim() {
        let marker = "diff --git i/a w/a\nindex e69de29..2e65efe 100644\n--- i/a\n+++ w/a\n@@ -0,0 +1 @@\n+a\n\\ No newline at end of file\n";
        let no_marker = marker.replace("\\ No newline at end of file\n", "");
        assert_eq!(ids(Mode::Stable, marker.as_bytes()), ids(Mode::Stable, no_marker.as_bytes()));
        assert_ne!(ids(Mode::Verbatim, marker.as_bytes()), ids(Mode::Verbatim, no_marker.as_bytes()));
    }
}
