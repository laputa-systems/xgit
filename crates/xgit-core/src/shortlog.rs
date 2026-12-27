//! Grouping commits by author and counting them: upstream `shortlog.c` and `shortlog.h`.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use crate::config::Config;
use crate::ctype;
use crate::date::{self, DateMode};
use crate::environment::Environment;
use crate::ident;
use crate::mailmap::Mailmap;
use crate::object_name::ObjectNames;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::pretty::{self, CommitFormat, PrettyCommit, PrettyContext};
use crate::refs::Refs;
use crate::repository::Repository;
use crate::stripspace;
use crate::trailer::{self, ProcessOptions};
use crate::{Error, Result};

pub const DEFAULT_WRAPLEN: i32 = 76;
pub const DEFAULT_INDENT1: i32 = 6;
pub const DEFAULT_INDENT2: i32 = 9;

pub const GROUP_AUTHOR: u8 = 1 << 0;
pub const GROUP_COMMITTER: u8 = 1 << 1;
pub const GROUP_TRAILER: u8 = 1 << 2;
pub const GROUP_FORMAT: u8 = 1 << 3;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Wrap {
    pub wrap: i32,
    pub in1: i32,
    pub in2: i32,
}

#[derive(Default)]
struct Entry {
    count: usize,
    lines: Vec<Vec<u8>>,
}

impl Entry {
    fn total(&self, summary: bool) -> usize {
        if summary { self.count } else { self.lines.len() }
    }
}

pub struct Shortlog {
    pub summary: bool,
    pub email: bool,
    pub wrap_lines: bool,
    pub sort_by_number: bool,
    pub wrap: i32,
    pub in1: i32,
    pub in2: i32,
    pub user_format: bool,
    pub groups: u8,
    pub trailers: Vec<Vec<u8>>,
    pub format: Vec<Vec<u8>>,
    entries: BTreeMap<Vec<u8>, Entry>,
}

impl Default for Shortlog {
    fn default() -> Self {
        Self {
            summary: false,
            email: false,
            wrap_lines: false,
            sort_by_number: false,
            wrap: DEFAULT_WRAPLEN,
            in1: DEFAULT_INDENT1,
            in2: DEFAULT_INDENT2,
            user_format: false,
            groups: 0,
            trailers: Vec::new(),
            format: Vec::new(),
            entries: BTreeMap::new(),
        }
    }
}

fn parse_uint(text: &[u8], comma: Option<u8>, default: i32) -> Option<(i32, &[u8])> {
    let mut at = 0usize;
    let mut value: u64 = 0;
    let mut digits = false;
    while at < text.len() && text[at].is_ascii_digit() {
        value = value.checked_mul(10)?.checked_add(u64::from(text[at] - b'0'))?;
        digits = true;
        at += 1;
    }
    if at < text.len() && Some(text[at]) != comma {
        return None;
    }
    if value > i32::MAX as u64 {
        return None;
    }
    let result = if digits { value as i32 } else { default };
    let rest = if at < text.len() { &text[at + 1..] } else { &text[at..] };
    Some((result, rest))
}

/// Parses `-w[<width>[,<indent1>[,<indent2>]]]`, upstream `parse_wrap_args`.
pub fn parse_wrap(arg: &[u8]) -> Option<Wrap> {
    let (wrap, rest) = parse_uint(arg, Some(b','), DEFAULT_WRAPLEN)?;
    let (in1, rest) = parse_uint(rest, Some(b','), DEFAULT_INDENT1)?;
    let (in2, rest) = parse_uint(rest, None, DEFAULT_INDENT2)?;
    if !rest.is_empty() || wrap < 0 || in1 < 0 || in2 < 0 {
        return None;
    }
    if wrap != 0 && ((in1 != 0 && wrap <= in1) || (in2 != 0 && wrap <= in2)) {
        return None;
    }
    Some(Wrap { wrap, in1, in2 })
}

fn trailing_eq_ignore_case(left: &[u8], right: &[u8]) -> bool {
    left.eq_ignore_ascii_case(right)
}

fn case_cmp(left: &[u8], right: &[u8]) -> Ordering {
    let mut index = 0usize;
    loop {
        match (left.get(index), right.get(index)) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(&a), Some(&b)) => {
                let a = a.to_ascii_lowercase();
                let b = b.to_ascii_lowercase();
                if a != b {
                    return a.cmp(&b);
                }
            }
        }
        index += 1;
    }
}

impl Shortlog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Upstream `shortlog_finish_setup`.
    pub fn finish_setup(&mut self) {
        if self.groups & GROUP_AUTHOR != 0 {
            let format: &[u8] = if self.email { b"%aN <%aE>" } else { b"%aN" };
            self.format.push(format.to_vec());
        }
        if self.groups & GROUP_COMMITTER != 0 {
            let format: &[u8] = if self.email { b"%cN <%cE>" } else { b"%cN" };
            self.format.push(format.to_vec());
        }
        self.trailers.sort_by(|left, right| case_cmp(left, right));
    }

    fn needs_dedup(&self) -> bool {
        self.groups.count_ones() > 1 || self.format.len() > 1 || !self.trailers.is_empty()
    }

    /// The name and optional address to show for a commit or trailer identity, with the
    /// mailmap applied. `None` when the text is not a `Name <email>` identity.
    pub fn parse_ident(mailmap: &Mailmap, email: bool, value: &[u8]) -> Option<Vec<u8>> {
        let ident = ident::split_ident_line(value)?;
        let (name, mail) = mailmap.map(ident.name, ident.mail).unwrap_or((ident.name, ident.mail));
        let mut out = name.to_vec();
        if email {
            out.extend_from_slice(b" <");
            out.extend_from_slice(mail);
            out.push(b'>');
        }
        Some(out)
    }

    fn insert_one_record(&mut self, ident: Vec<u8>, oneline: &[u8]) {
        let entry = self.entries.entry(ident).or_default();
        if self.summary {
            entry.count += 1;
            return;
        }
        let mut text = oneline;
        while let Some(&byte) = text.first() {
            if !ctype::is_space(byte) {
                break;
            }
            text = &text[1..];
        }
        let eol = text.iter().position(|&byte| byte == b'\n').unwrap_or(text.len());
        if text.starts_with(b"[PATCH")
            && let Some(close) = text.iter().position(|&byte| byte == b']')
            && close < eol
        {
            text = &text[close + 1..];
        }
        while let Some(&byte) = text.first() {
            if !ctype::is_space(byte) || byte == b'\n' {
                break;
            }
            text = &text[1..];
        }
        let mut subject = Vec::new();
        pretty::format_subject(&mut subject, text, b" ");
        entry.lines.push(subject);
    }

    fn insert_record(&mut self, ident: Vec<u8>, oneline: &[u8]) {
        self.insert_one_record(ident, oneline);
    }

    /// Upstream `shortlog_add_commit`.
    pub fn add_commit(
        &mut self,
        context: &PrettyContext<'_>,
        mailmap: &Mailmap,
        commit: &PrettyCommit,
    ) -> Result<()> {
        let mut oneline = Vec::new();
        if !self.summary {
            if self.user_format {
                pretty::format_commit_message(context, commit, context.user_format, &mut oneline)?;
            } else {
                pretty::format_commit_message(context, commit, b"%s", &mut oneline)?;
            }
        }
        let oneline_text: &[u8] = if oneline.is_empty() { b"<none>" } else { &oneline };
        let mut dups = HashSet::new();
        if !self.trailers.is_empty() {
            let output_encoding = context.output_encoding.as_slice();
            let encoding = if output_encoding.is_empty() { None } else { Some(output_encoding) };
            let (buffer, _) = pretty::logmsg_reencode(&commit.raw, encoding);
            if let Some(separator) = buffer.windows(2).position(|window| window == b"\n\n") {
                let comment_line = stripspace::comment_marker(context.config)?;
                let options = ProcessOptions {
                    only_trailers: true,
                    unfold: true,
                    no_divider: true,
                    separator: Some(vec![0]),
                    key_value_separator: Some(vec![0]),
                    ..ProcessOptions::default()
                };
                let formatted =
                    trailer::format_trailers_from_commit(context.config, &comment_line, &options, &buffer[separator..])?;
                let mut parts = formatted.split(|&byte| byte == 0);
                loop {
                    let Some(key) = parts.next() else { break };
                    let Some(value) = parts.next() else { break };
                    if !self.trailers.iter().any(|trailer| trailing_eq_ignore_case(trailer, key)) {
                        continue;
                    }
                    let ident = Self::parse_ident(mailmap, self.email, value).unwrap_or_else(|| value.to_vec());
                    if self.needs_dedup() && !dups.insert(ident.clone()) {
                        continue;
                    }
                    self.insert_record(ident, oneline_text);
                }
            }
        }
        let needs_dedup = self.needs_dedup();
        for format in self.format.clone() {
            let mut buffer = Vec::new();
            pretty::format_commit_message(context, commit, &format, &mut buffer)?;
            if !needs_dedup || dups.insert(buffer.clone()) {
                self.insert_record(buffer, oneline_text);
            }
        }
        Ok(())
    }

    /// Upstream `shortlog_output`: authors sorted by name, or by count with `-n`.
    pub fn output(&self, out: &mut Vec<u8>) {
        let mut list: Vec<(&Vec<u8>, &Entry)> = self.entries.iter().collect();
        if self.sort_by_number {
            let summary = self.summary;
            list.sort_by(|left, right| right.1.total(summary).cmp(&left.1.total(summary)));
        }
        for (ident, entry) in list {
            if self.summary {
                out.extend_from_slice(format!("{:6}\t", entry.count).as_bytes());
                out.extend_from_slice(ident);
                out.push(b'\n');
                continue;
            }
            out.extend_from_slice(ident);
            out.extend_from_slice(format!(" ({}):\n", entry.lines.len()).as_bytes());
            for line in entry.lines.iter().rev() {
                if self.wrap_lines {
                    pretty::wrapped_text(out, line, self.in1, self.in2, self.wrap);
                    out.push(b'\n');
                } else {
                    out.extend_from_slice(b"      ");
                    out.extend_from_slice(line);
                    out.push(b'\n');
                }
            }
            out.push(b'\n');
        }
    }

    /// Reads `git log` output from standard input, as upstream `read_from_stdin`.
    pub fn read_stdin(&mut self, mailmap: &Mailmap, input: &[u8]) -> Result<()> {
        if self.groups.count_ones() > 1 {
            return Err(Error::Fatal(
                b"using multiple --group options with stdin is not supported".to_vec(),
            ));
        }
        let author = match self.groups {
            GROUP_AUTHOR => true,
            GROUP_COMMITTER => false,
            GROUP_TRAILER => {
                return Err(Error::Fatal(
                    b"using --group=trailer with stdin is not supported".to_vec(),
                ))
            }
            GROUP_FORMAT => {
                return Err(Error::Fatal(
                    b"using --group=format with stdin is not supported".to_vec(),
                ))
            }
            _ => {
                return Err(Error::Fatal(
                    b"using multiple --group options with stdin is not supported".to_vec(),
                ))
            }
        };
        let mut lines: Vec<&[u8]> = Vec::new();
        let mut at = 0usize;
        while at < input.len() {
            let end = input[at..]
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(input.len(), |offset| at + offset);
            lines.push(&input[at..end]);
            at = if end < input.len() { end + 1 } else { end };
        }
        let prefixes: [&[u8]; 2] = if author {
            [b"Author: ", b"author "]
        } else {
            [b"Commit: ", b"committer "]
        };
        let mut index = 0usize;
        while index < lines.len() {
            let line = lines[index];
            index += 1;
            let value = if let Some(rest) = line.strip_prefix(prefixes[0]) {
                rest
            } else if let Some(rest) = line.strip_prefix(prefixes[1]) {
                rest
            } else {
                continue;
            };
            while index < lines.len() && !lines[index].is_empty() {
                index += 1;
            }
            while index < lines.len() && lines[index].is_empty() {
                index += 1;
            }
            let oneline = if index < lines.len() {
                let line = lines[index];
                index += 1;
                line
            } else {
                &[][..]
            };
            let Some(ident) = Self::parse_ident(mailmap, self.email, value) else { continue };
            self.insert_one_record(ident, oneline);
        }
        Ok(())
    }
}

/// The `--commit-list-format=shortlog` cover letter of `git format-patch`.
pub fn shortlog_cover(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    refs: &Refs,
    odb: &Odb,
    names: &ObjectNames<'_>,
    config: &Config,
    mailmap: Option<&Mailmap>,
    commits: &[Oid],
    out: &mut Vec<u8>,
) -> Result<()> {
    let mut log = Shortlog::new();
    log.wrap_lines = true;
    log.wrap = 72;
    log.in1 = 2;
    log.in2 = 4;
    log.groups = GROUP_AUTHOR;
    log.finish_setup();
    let empty = Mailmap::default();
    let mailmap = mailmap.unwrap_or(&empty);
    let output_encoding = pretty::output_encoding(config, None)?;
    let abbrev = pretty::configured_abbrev(config, None)?;
    let now = date::now(environment);
    let user_format = Vec::new();
    let context = PrettyContext {
        format: CommitFormat::UserFormat,
        user_format: &user_format,
        date_mode: DateMode::default(),
        date_mode_explicit: false,
        abbrev,
        use_color: false,
        expand_tabs_in_log: 0,
        output_encoding: output_encoding.clone(),
        graph_width: 0,
        mailmap: Some(mailmap),
        decorations: None,
        decoration_full: false,
        sources: None,
        grep: None,
        config,
        repository,
        environment,
        directory,
        odb,
        refs,
        names,
        now,
        rev_nr: None,
        subject_prefix: Vec::new(),
    };
    for oid in commits {
        let commit = PrettyCommit::load(odb, *oid, 0)?;
        log.add_commit(&context, mailmap, &commit)?;
    }
    log.output(out);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_arguments_follow_upstream_defaults() {
        assert_eq!(parse_wrap(b""), Some(Wrap { wrap: 76, in1: 6, in2: 9 }));
        assert_eq!(parse_wrap(b"0,1,2"), Some(Wrap { wrap: 0, in1: 1, in2: 2 }));
        assert_eq!(parse_wrap(b"40,2"), Some(Wrap { wrap: 40, in1: 2, in2: 9 }));
        assert_eq!(parse_wrap(b"5,5"), None);
        assert_eq!(parse_wrap(b"="), None);
        assert_eq!(parse_wrap(b"10,1,2,3"), None);
    }

    #[test]
    fn stdin_groups_commits_and_prints_subjects_oldest_first() {
        let mut log = Shortlog::new();
        log.groups = GROUP_AUTHOR;
        log.finish_setup();
        let input = b"commit 1\nAuthor: A <a@x>\nDate: Thu\n\n    first\n\ncommit 2\nAuthor: A <a@x>\nDate: Thu\n\n    second\n";
        log.read_stdin(&Mailmap::default(), input).unwrap();
        let mut out = Vec::new();
        log.output(&mut out);
        assert_eq!(out, b"A (2):\n      second\n      first\n\n");
    }

    #[test]
    fn summary_is_numbered_and_right_aligned() {
        let mut log = Shortlog::new();
        log.summary = true;
        log.sort_by_number = true;
        log.groups = GROUP_AUTHOR;
        log.finish_setup();
        log.read_stdin(
            &Mailmap::default(),
            b"Author: A <a@x>\n\n    one\nAuthor: B <b@x>\n\n    two\nAuthor: A <a@x>\n\n    three\n",
        )
        .unwrap();
        let mut out = Vec::new();
        log.output(&mut out);
        assert_eq!(out, b"     2\tA\n     1\tB\n");
    }
}
