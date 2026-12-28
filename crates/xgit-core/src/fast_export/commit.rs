//! Commit export of `git fast-export`, ported from upstream `builtin/fast-export.c`.

use crate::diff::{self, Options as DiffOptions};
use crate::diffcore;
use crate::gpg;
use crate::object::ObjectKind;
use crate::odb::ReadError;
use crate::oid::Oid;
use crate::revwalk::{RevCommit, Revision, TREESAME, UNINTERESTING};
use crate::{Error, Result};

use super::options::{ReencodeMode, SignMode};
use super::Engine;

pub(super) fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    (0..=haystack.len() - needle.len()).find(|&at| &haystack[at..at + needle.len()] == needle)
}

fn line_end(data: &[u8], start: usize) -> usize {
    data[start..].iter().position(|&byte| byte == b'\n').map_or(data.len(), |offset| start + offset)
}

fn find_commit_header(buffer: &[u8], start: usize, key: &[u8]) -> Option<(usize, usize, usize)> {
    let mut line = start;
    while line < buffer.len() {
        let eol = line_end(buffer, line);
        if eol == line {
            return None;
        }
        if eol > line + key.len()
            && &buffer[line..line + key.len()] == key
            && buffer[line + key.len()] == b' '
        {
            let value_start = line + key.len() + 1;
            return Some((value_start, eol - value_start, eol));
        }
        if eol == buffer.len() {
            return None;
        }
        line = eol + 1;
    }
    None
}

fn find_multiline_header(buffer: &[u8], start: usize, key: &[u8]) -> Option<(Vec<u8>, usize)> {
    let (value_start, value_len, line_end_index) = find_commit_header(buffer, start, key)?;
    let mut value = buffer[value_start..value_start + value_len].to_vec();
    let mut eol = line_end_index;
    while eol < buffer.len() && buffer[eol] == b'\n' && buffer.get(eol + 1) == Some(&b' ') {
        let next_start = eol + 2;
        let next_end = line_end(buffer, next_start);
        value.push(b'\n');
        value.extend_from_slice(&buffer[next_start..next_end]);
        eol = next_end;
    }
    Some((value, eol))
}

fn collect_signatures(
    signatures: &mut Vec<(Vec<u8>, &'static str)>,
    buffer: &[u8],
    position: usize,
    header: &[u8],
    object_hash: &'static str,
) -> usize {
    let mut start = position;
    let mut end = position;
    while let Some((value, eol)) = find_multiline_header(buffer, start + 1, header) {
        signatures.push((value, object_hash));
        start = eol;
        end = eol;
    }
    end
}

fn reencode(text: &[u8], from: &[u8], to: &[u8]) -> Option<Vec<u8>> {
    let official = |name: &[u8]| -> Vec<u8> {
        if crate::commit_object::is_utf8_encoding(Some(name)) {
            b"UTF-8".to_vec()
        } else if name.eq_ignore_ascii_case(b"latin-1") {
            b"ISO-8859-1".to_vec()
        } else {
            name.to_vec()
        }
    };
    let mut converter = crate::system::Iconv::open(from, to)
        .or_else(|| crate::system::Iconv::open(&official(from), &official(to)))?;
    converter.convert(text)
}

impl Engine<'_> {
    pub(super) fn write_commit_line(&mut self, label: &[u8], value: &[u8]) -> Result<()> {
        let mut line = label.to_vec();
        line.extend_from_slice(value);
        line.push(b'\n');
        self.write(&line)
    }

    /// Upstream `print_signature`.
    fn print_signature(&mut self, signature: &[u8], object_hash: &str) -> Result<()> {
        let format = gpg::Format::from_signature(signature).map_or("unknown", |format| format.name());
        let mut line = format!("gpgsig {object_hash} {format}\ndata {}\n", signature.len()).into_bytes();
        line.extend_from_slice(signature);
        line.push(b'\n');
        self.write(&line)
    }

    pub(super) fn commit_tree(&mut self, oid: &Oid) -> Result<Oid> {
        match self.odb.commit(oid) {
            Ok(Some(headers)) => Ok(headers.tree),
            Ok(None) => Err(Error::fatal(format!("unable to parse commit {oid}"))),
            Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => Err(error),
        }
    }

    /// Upstream `handle_commit`: export one commit, the blobs it changes and its file changes.
    pub(super) fn handle_commit(
        &mut self,
        commit: &RevCommit,
        revision: &Revision<'_>,
        diff_options: &mut DiffOptions,
        max_depth: i64,
    ) -> Result<()> {
        let buffer = match self.odb.read(&commit.oid) {
            Ok(Some(object)) if object.kind == ObjectKind::Commit => object.data,
            Ok(_) => return Err(Error::fatal(format!("could not read commit {}", commit.oid))),
            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => return Err(error),
        };
        let author_pos = find_subslice(&buffer, b"\nauthor ")
            .ok_or_else(|| Error::fatal(format!("could not find author in commit {}", commit.oid)))?;
        let author_start = author_pos + 1;
        let author_end = line_end(&buffer, author_start);
        let committer_marker = find_subslice(&buffer[author_end..], b"\ncommitter ")
            .ok_or_else(|| Error::fatal(format!("could not find committer in commit {}", commit.oid)))?;
        let committer_start = author_end + committer_marker + 1;
        let committer_end = line_end(&buffer, committer_start);
        let mut cursor = committer_end;

        let mut encoding: Option<(usize, usize)> = None;
        if buffer.get(cursor) == Some(&b'\n')
            && let Some((start, len, eol)) = find_commit_header(&buffer, cursor + 1, b"encoding")
        {
            encoding = Some((start, len));
            cursor = eol;
        }

        let mut signatures: Vec<(Vec<u8>, &'static str)> = Vec::new();
        if buffer.get(cursor) == Some(&b'\n') {
            let after_sha1 = collect_signatures(&mut signatures, &buffer, cursor, b"gpgsig", "sha1");
            let after_sha256 =
                collect_signatures(&mut signatures, &buffer, cursor, b"gpgsig-sha256", "sha256");
            cursor = after_sha1.max(after_sha256);
        }
        let message: &[u8] = find_subslice(&buffer[cursor..], b"\n\n")
            .map_or(&[][..], |at| &buffer[cursor + at + 2..]);

        let parents = self.normalized_parents(&commit.parents, revision);
        let parent_tree = if let Some(parent) = parents.first()
            && (self.marks.get(parent).copied().unwrap_or(0) != 0
                || self.options.reference_excluded_parents)
            && !self.options.full_tree
        {
            Some(self.commit_tree(parent)?)
        } else {
            None
        };
        let mut pairs = Vec::new();
        diff::diff_trees(
            self.odb,
            &mut pairs,
            parent_tree,
            Some(commit.tree),
            b"",
            diff_options,
            max_depth,
        )?;
        diffcore::standard(diff_options, &mut pairs, self.odb)?;
        if diff_options.detect_rename != 0 {
            pairs.retain(|pair| !diffcore::diff_unmodified_pair(pair));
        }
        for pair in &pairs {
            let mode = pair.two.mode;
            if mode & super::GITLINK_MASK == super::GITLINK_MODE {
                continue;
            }
            self.export_blob(&pair.two.oid)?;
        }

        let refname = self.sources.get(&commit.oid).cloned().unwrap_or_default();
        self.extra_refs.retain(|entry| entry.name != refname);
        let refname = if self.options.anonymize {
            self.anonymizer.refname(&refname)
        } else {
            refname
        };
        let (author_line, committer_line) = if self.options.anonymize {
            let committer = self.anonymizer.ident_line(&buffer[committer_start..committer_end]);
            let author = self.anonymizer.ident_line(&buffer[author_start..author_end]);
            (author, committer)
        } else {
            (
                buffer[author_start..author_end].to_vec(),
                buffer[committer_start..committer_end].to_vec(),
            )
        };

        let mark = self.mark_next_object(commit.oid);
        self.commit_marks.insert(mark, commit.oid);

        let mut reencoded: Option<Vec<u8>> = if self.options.anonymize {
            Some(self.anonymizer.commit_message())
        } else {
            None
        };
        if !self.options.anonymize && let Some((start, len)) = encoding {
            let encoding_bytes = &buffer[start..start + len];
            match self.options.reencode_mode {
                ReencodeMode::Yes => {
                    reencoded = reencode(message, encoding_bytes, b"UTF-8");
                }
                ReencodeMode::No => {}
                ReencodeMode::Abort => {
                    return Err(Error::fatal(format!(
                        "encountered commit-specific encoding {} in commit {}; use --reencode=[yes|no] to handle it",
                        String::from_utf8_lossy(encoding_bytes),
                        commit.oid
                    )));
                }
            }
        }

        let mut out = Vec::new();
        if parents.is_empty() {
            out.extend_from_slice(b"reset ");
            out.extend_from_slice(&refname);
            out.push(b'\n');
        }
        out.extend_from_slice(b"commit ");
        out.extend_from_slice(&refname);
        out.extend_from_slice(b"\nmark :");
        out.extend_from_slice(mark.to_string().as_bytes());
        out.push(b'\n');
        if self.options.show_original_ids {
            out.extend_from_slice(b"original-oid ");
            out.extend_from_slice(commit.oid.to_string().as_bytes());
            out.push(b'\n');
        }
        out.extend_from_slice(&author_line);
        out.push(b'\n');
        out.extend_from_slice(&committer_line);
        out.push(b'\n');
        self.write(&out)?;

        if !signatures.is_empty() {
            match self.options.signed_commit_mode {
                SignMode::WarnVerbatim => {
                    let text = format!(
                        "exporting {} signature(s) for commit {}",
                        signatures.len(),
                        commit.oid
                    );
                    self.warn(text.as_bytes())?;
                    for (signature, hash) in &signatures {
                        self.print_signature(signature, hash)?;
                    }
                }
                SignMode::Verbatim => {
                    for (signature, hash) in &signatures {
                        self.print_signature(signature, hash)?;
                    }
                }
                SignMode::WarnStrip => {
                    let text = format!("stripping signature(s) from commit {}", commit.oid);
                    self.warn(text.as_bytes())?;
                }
                SignMode::Strip => {}
                SignMode::Abort => {
                    return Err(Error::fatal(format!(
                        "encountered signed commit {}; use --signed-commits=<mode> to handle it",
                        commit.oid
                    )));
                }
            }
        }
        if reencoded.is_none()
            && let Some((start, len)) = encoding
        {
            let mut line = b"encoding ".to_vec();
            line.extend_from_slice(&buffer[start..start + len]);
            line.push(b'\n');
            self.write(&line)?;
        }
        let data: &[u8] = reencoded.as_deref().unwrap_or(message);
        self.write_commit_line(b"data ", data.len().to_string().as_bytes())?;
        self.write(data)?;

        let mut parent_index = 0usize;
        for parent in &parents {
            let parent_mark = self.marks.get(parent).copied().unwrap_or(0);
            if parent_mark == 0 && !self.options.reference_excluded_parents {
                continue;
            }
            let label: &[u8] = if parent_index == 0 { b"from " } else { b"merge " };
            let value: Vec<u8> = if parent_mark != 0 {
                format!(":{parent_mark}").into_bytes()
            } else if self.options.anonymize {
                self.anonymizer.oid(parent)
            } else {
                parent.to_string().into_bytes()
            };
            self.write_commit_line(label, &value)?;
            parent_index += 1;
        }
        if self.options.full_tree {
            self.write(b"deleteall\n")?;
        }
        self.show_filemodify(&mut pairs)?;
        self.write(b"\n")?;
        self.show_progress()
    }

    fn normalize_parent(&self, parent: Oid, revision: &Revision<'_>) -> Option<Oid> {
        let options = revision.options();
        if !(options.prune
            && options.dense
            && options.simplify_history
            && (options.rewrite_parents || options.children))
        {
            return Some(parent);
        }
        let mut current = parent;
        loop {
            let flags = revision.node_flags(&current);
            if flags & UNINTERESTING != 0 || flags & TREESAME == 0 {
                return Some(current);
            }
            let parents = revision.parents_of(&current);
            let Some(last) = parents.last() else { return None };
            current = *last;
        }
    }

    fn normalized_parents(&self, parents: &[Oid], revision: &Revision<'_>) -> Vec<Oid> {
        let mut kept = Vec::new();
        for &parent in parents {
            if let Some(rewritten) = self.normalize_parent(parent, revision)
                && !kept.contains(&rewritten)
            {
                kept.push(rewritten);
            }
        }
        kept
    }

    pub(super) fn rewrite_commit(&self, oid: &Oid, revision: &Revision<'_>) -> Option<Oid> {
        let mut current = *oid;
        loop {
            let parents = revision.parents_of(&current);
            if parents.len() > 1 {
                break;
            }
            let flags = revision.node_flags(&current);
            if flags & UNINTERESTING != 0 {
                break;
            }
            if flags & TREESAME == 0 {
                break;
            }
            if parents.is_empty() {
                return None;
            }
            current = parents[0];
        }
        Some(current)
    }
}
