//! User format strings: upstream `format_commit_one` and its padding,
//! wrapping and placeholder helpers.

use crate::color;
use crate::describe::{self, Describe};
use crate::log_tree::{self, DecorationOptions};
use crate::pretty::encode::same_encoding;
use crate::pretty::message::{format_person_part, format_sanitized_subject, format_subject};
use crate::pretty::utf8::{
    display_mode_esc_sequence_len_counted, strbuf_utf8_replace, utf8_strnwidth, wrapped_text,
};
use crate::pretty::{logmsg_reencode, PrettyCommit, PrettyContext, ReflogView};
use crate::Result;

const FORMATTING_LIMIT: i64 = 16 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Flush {
    None,
    Right,
    Left,
    LeftAndSteal,
    Both,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Trunc {
    None,
    Left,
    Middle,
    Right,
}

struct FormatContext<'a, 'b> {
    context: &'a PrettyContext<'b>,
    commit: &'a PrettyCommit,
    raw: Vec<u8>,
    encoding: Option<Vec<u8>>,
    header_parsed: bool,
    message_parsed: bool,
    author: (usize, usize),
    committer: (usize, usize),
    message_off: usize,
    subject_off: usize,
    body_off: usize,
    auto_color: bool,
    flush: Flush,
    truncate: Trunc,
    width: i32,
    indent1: i32,
    indent2: i32,
    padding: i32,
    wrap_start: usize,
    signature: Option<crate::gpg::SignatureCheck>,
}

fn hex2chr(pair: &[u8]) -> Option<u8> {
    if pair.len() < 2 {
        return None;
    }
    let digit = |byte: u8| -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    };
    Some((digit(pair[0])? << 4) | digit(pair[1])?)
}

/// Upstream `strbuf_expand_literal`: `%n` and `%xHH`.
fn expand_literal(out: &mut Vec<u8>, placeholder: &[u8]) -> Option<usize> {
    match placeholder.first().copied()? {
        b'n' => {
            out.push(b'\n');
            Some(1)
        }
        b'x' => {
            let value = hex2chr(placeholder.get(1..3)?)?;
            out.push(value);
            Some(3)
        }
        _ => None,
    }
}

impl<'a, 'b> FormatContext<'a, 'b> {
    fn new(context: &'a PrettyContext<'b>, commit: &'a PrettyCommit) -> Self {
        let (raw, encoding) = logmsg_reencode(&commit.raw, Some(b"UTF-8"));
        Self {
            context,
            commit,
            raw,
            encoding,
            header_parsed: false,
            message_parsed: false,
            author: (0, 0),
            committer: (0, 0),
            message_off: 0,
            subject_off: 0,
            body_off: 0,
            auto_color: false,
            flush: Flush::None,
            truncate: Trunc::None,
            width: 0,
            indent1: 0,
            indent2: 0,
            padding: 0,
            wrap_start: 0,
            signature: None,
        }
    }

    /// Upstream `check_commit_signature` cached on the commit's format context.
    fn signature_check(&mut self) -> Result<&crate::gpg::SignatureCheck> {
        if self.signature.is_none() {
            let check = crate::gpg::check_commit_signature(
                &self.commit.raw,
                self.context.odb.hash(),
                self.context.config,
                self.context.environment,
                self.context.odb.notices(),
            )?;
            self.signature = Some(check);
        }
        Ok(self.signature.as_ref().expect("signature check was just stored"))
    }

    fn parse_header(&mut self) {
        if self.header_parsed {
            return;
        }
        self.header_parsed = true;
        let data = &self.raw;
        let mut at = 0usize;
        while at < data.len() {
            let end = data[at..].iter().position(|&byte| byte == b'\n').map_or(data.len(), |offset| at + offset);
            if end == at {
                self.message_off = at;
                self.message_parsed = false;
                return;
            }
            let line = &data[at..end];
            if let Some(rest) = line.strip_prefix(b"author ") {
                self.author = (at + 7, rest.len());
            } else if let Some(rest) = line.strip_prefix(b"committer ") {
                self.committer = (at + 10, rest.len());
            }
            at = (end + 1).min(data.len());
        }
        self.message_off = data.len();
        self.message_parsed = false;
    }

    fn parse_message(&mut self) {
        if self.message_parsed {
            return;
        }
        self.message_parsed = true;
        self.parse_header();
        let start = self.message_off.saturating_add(1).min(self.raw.len());
        let msg = &self.raw[start..];
        let skip = crate::pretty::message::skip_blank_lines(msg);
        let subject_off = start + skip;
        let subject_len = format_subject(&mut Vec::new(), &self.raw[subject_off..], b" ");
        let after_subject = subject_off + subject_len;
        let body_skip = crate::pretty::message::skip_blank_lines(&self.raw[after_subject..]);
        self.subject_off = subject_off;
        self.body_off = after_subject + body_skip;
    }

    fn rewrap(&mut self, out: &mut Vec<u8>, new_width: i32, new_indent1: i32, new_indent2: i32) {
        if self.width == new_width && self.indent1 == new_indent1 && self.indent2 == new_indent2 {
            return;
        }
        if self.wrap_start < out.len() {
            let tail = out[self.wrap_start..].to_vec();
            out.truncate(self.wrap_start);
            wrapped_text(out, &tail, self.indent1, self.indent2, self.width);
        }
        self.wrap_start = out.len();
        self.width = new_width;
        self.indent1 = new_indent1;
        self.indent2 = new_indent2;
    }

    fn color_enabled(&self) -> bool {
        self.context.use_color
    }

    fn parse_color(&mut self, out: &mut Vec<u8>, placeholder: &[u8]) -> usize {
        if placeholder.get(1) == Some(&b'(') {
            let begin = &placeholder[2..];
            let Some(end) = begin.iter().position(|&byte| byte == b')') else { return 0 };
            let mut spec = &begin[..end];
            if let Some(rest) = spec.strip_prefix(b"auto,") {
                if !self.color_enabled() {
                    return end + 3;
                }
                spec = rest;
            } else if let Some(rest) = spec.strip_prefix(b"always,") {
                spec = rest;
            } else if !self.color_enabled() {
                return end + 3;
            }
            match color::parse(spec) {
                Some(parsed) => out.extend_from_slice(&parsed),
                None => return 0,
            }
            return end + 3;
        }
        let rest = &placeholder[1..];
        let basic: Option<&[u8]> = if rest.starts_with(b"red") {
            Some(b"red")
        } else if rest.starts_with(b"green") {
            Some(b"green")
        } else if rest.starts_with(b"blue") {
            Some(b"blue")
        } else if rest.starts_with(b"reset") {
            Some(b"reset")
        } else {
            None
        };
        let Some(name) = basic else { return 0 };
        if self.color_enabled()
            && let Some(parsed) = color::parse(name)
        {
            out.extend_from_slice(&parsed);
        }
        name.len() + 1
    }

    fn parse_padding(&mut self, placeholder: &[u8]) -> usize {
        let mut ch = 0usize;
        let flush = match placeholder.get(ch) {
            Some(b'<') => {
                ch += 1;
                Flush::Right
            }
            Some(b'>') => {
                ch += 1;
                if placeholder.get(ch) == Some(&b'<') {
                    ch += 1;
                    Flush::Both
                } else if placeholder.get(ch) == Some(&b'>') {
                    ch += 1;
                    Flush::LeftAndSteal
                } else {
                    Flush::Left
                }
            }
            _ => return 0,
        };
        let mut to_column = false;
        if placeholder.get(ch) == Some(&b'|') {
            to_column = true;
            ch += 1;
        }
        if placeholder.get(ch) != Some(&b'(') {
            return 0;
        }
        ch += 1;
        let start = ch;
        while ch < placeholder.len() && placeholder[ch] != b',' && placeholder[ch] != b')' {
            ch += 1;
        }
        let end = ch;
        if end == start || end >= placeholder.len() {
            return 0;
        }
        let text = std::str::from_utf8(&placeholder[start..end]).ok().unwrap_or("");
        let width = match text.parse::<i32>() {
            Ok(width) => width,
            Err(_) => return 0,
        };
        if !(-(FORMATTING_LIMIT as i32)..=(FORMATTING_LIMIT as i32)).contains(&width) || width == 0 {
            return 0;
        }
        let mut width = width;
        if width < 0 {
            if to_column {
                width += columns(self.context);
            }
            if width < 0 {
                return 0;
            }
        }
        self.padding = if to_column { -width } else { width };
        self.flush = flush;
        if placeholder.get(end) == Some(&b',') {
            let rest = &placeholder[end + 1..];
            let Some(close) = rest.iter().position(|&byte| byte == b')') else { return 0 };
            let word = &rest[..close];
            self.truncate = match word {
                b"trunc" => Trunc::Right,
                b"ltrunc" => Trunc::Left,
                b"mtrunc" => Trunc::Middle,
                _ => return 0,
            };
            end + 1 + close + 1
        } else if placeholder.get(end) == Some(&b')') {
            self.truncate = Trunc::None;
            end + 1
        } else {
            0
        }
    }

    fn match_arg_value(
        text: &[u8],
        candidate: &[u8],
    ) -> Option<(Option<Vec<u8>>, usize)> {
        let rest = text.strip_prefix(candidate)?;
        let (value, at) = if rest.first() == Some(&b'=') {
            let after = &rest[1..];
            let len = after
                .iter()
                .position(|&byte| byte == b',' || byte == b')')
                .unwrap_or(after.len());
            (Some(after[..len].to_vec()), 1 + len)
        } else {
            if rest.first() != Some(&b',') && rest.first() != Some(&b')') {
                return None;
            }
            (None, 0)
        };
        match rest.get(at).copied() {
            Some(b',') => Some((value, candidate.len() + at + 1)),
            Some(b')') => Some((value, candidate.len() + at)),
            _ => None,
        }
    }

    fn expand_literal_value(value: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut at = 0usize;
        while at < value.len() {
            if value[at] == b'%' {
                if value.get(at + 1) == Some(&b'%') {
                    out.push(b'%');
                    at += 2;
                    continue;
                }
                if let Some(consumed) = expand_literal(&mut out, &value[at + 1..]) {
                    at += 1 + consumed;
                    continue;
                }
            }
            out.push(value[at]);
            at += 1;
        }
        out
    }

    fn format_decorations(
        &self,
        out: &mut Vec<u8>,
        options: &DecorationOptions,
    ) -> Result<()> {
        let Some(decorations) = self.context.decorations else { return Ok(()) };
        log_tree::format_decorations(
            out,
            self.commit.oid,
            Some(decorations),
            self.context.decoration_full,
            self.auto_color,
            self.context.config,
            options,
            self.context.refs,
        );
        Ok(())
    }

    fn reflog_selector(&self, view: &ReflogView, shorten: bool) -> Vec<u8> {
        let reference = if shorten { view.short_ref.clone() } else { view.display_ref.clone() };
        let mut out = reference;
        out.extend_from_slice(b"@{");
        if view.selector_is_date {
            let mode = &self.context.date_mode;
            if let Ok(text) = crate::date::show_date(view.entry.time, view.entry.zone, mode, self.context.now)
            {
                out.extend_from_slice(&text);
            }
        } else {
            out.extend_from_slice(view.selector_index.to_string().as_bytes());
        }
        out.push(b'}');
        out
    }

    fn expand_describe(&self, out: &mut Vec<u8>, placeholder: &[u8]) -> Result<usize> {
        let rest = &placeholder[b"(describe".len()..];
        let mut at = 0usize;
        let mut options = describe::Options {
            debug: false,
            all: false,
            tags: false,
            long_format: false,
            first_parent: false,
            abbrev: -1,
            max_candidates: describe::DEFAULT_CANDIDATES,
            patterns: Vec::new(),
            exclude_patterns: Vec::new(),
            always: false,
        };
        if rest.get(at) == Some(&b':') {
            at += 1;
            loop {
                let typed = &rest[at..];
                let mut found = false;
                for name in [b"tags".as_slice(), b"abbrev", b"exclude", b"match"] {
                    let Some((value, consumed)) = Self::match_arg_value(typed, name) else { continue };
                    if name == b"tags" {
                        match value {
                            None => options.tags = true,
                            Some(text) => {
                                options.tags = crate::config::parse_bool(&text).unwrap_or(true);
                            }
                        }
                        at += consumed;
                        found = true;
                    } else if let Some(text) = value {
                        if text.is_empty() {
                            return Ok(0);
                        }
                        if name == b"abbrev" {
                            match std::str::from_utf8(&text).ok().and_then(|s| s.parse::<i64>().ok()) {
                                Some(value) => options.abbrev = value,
                                None => return Ok(0),
                            }
                        } else if name == b"exclude" {
                            options.exclude_patterns.push(text);
                        } else {
                            options.patterns.push(text);
                        }
                        at += consumed;
                        found = true;
                    } else {
                        return Ok(0);
                    }
                }
                if !found {
                    break;
                }
            }
        }
        if rest.get(at) != Some(&b')') {
            return Ok(0);
        }
        let argument = self.commit.oid.to_string().into_bytes();
        let mut describer = Describe::new(
            self.context.repository,
            self.context.environment,
            self.context.directory,
            self.context.refs,
            self.context.odb,
            self.context.names,
            &options,
        )?;
        if let Ok(text) = describer.describe_one(&argument, None) {
            out.extend_from_slice(&text);
        }
        Ok(b"(describe".len() + at + 1)
    }

    fn expand_decorate(&self, out: &mut Vec<u8>, placeholder: &[u8]) -> Result<usize> {
        let rest = &placeholder[b"(decorate".len()..];
        let mut at = 0usize;
        let mut options = DecorationOptions::default();
        if rest.get(at) == Some(&b':') {
            at += 1;
            loop {
                let typed = &rest[at..];
                let mut matched = false;
                for name in [b"prefix".as_slice(), b"suffix", b"separator", b"pointer", b"tag"] {
                    let Some((value, consumed)) = Self::match_arg_value(typed, name) else { continue };
                    let Some(text) = value else { continue };
                    let expanded = Self::expand_literal_value(&text);
                    match name {
                        b"prefix" => options.prefix = Some(expanded),
                        b"suffix" => options.suffix = Some(expanded),
                        b"separator" => options.separator = Some(expanded),
                        b"pointer" => options.pointer = Some(expanded),
                        _ => options.tag = Some(expanded),
                    }
                    at += consumed;
                    matched = true;
                    break;
                }
                if !matched {
                    break;
                }
            }
        }
        if rest.get(at) != Some(&b')') {
            return Ok(0);
        }
        self.format_decorations(out, &options)?;
        Ok(b"(decorate".len() + at + 1)
    }

    fn expand_trailers(&mut self, out: &mut Vec<u8>, placeholder: &[u8]) -> Result<usize> {
        let rest = &placeholder[b"(trailers".len()..];
        let mut at = 0usize;
        let mut options = crate::pretty::trailers::Options::default();
        if rest.get(at) == Some(&b':') {
            at += 1;
            loop {
                if rest.get(at) == Some(&b')') {
                    break;
                }
                let typed = &rest[at..];
                if let Some((value, consumed)) = Self::match_arg_value(typed, b"key") {
                    let Some(value) = value else { return Ok(0) };
                    let value = if value.last() == Some(&b':') {
                        value[..value.len() - 1].to_vec()
                    } else {
                        value
                    };
                    options.filter_keys.push(value);
                    options.only_trailers = true;
                    at += consumed;
                    continue;
                }
                if let Some((value, consumed)) = Self::match_arg_value(typed, b"separator") {
                    options.separator = Some(Self::expand_literal_value(&value.unwrap_or_default()));
                    at += consumed;
                    continue;
                }
                if let Some((value, consumed)) =
                    Self::match_arg_value(typed, b"key_value_separator")
                {
                    options.key_value_separator =
                        Some(Self::expand_literal_value(&value.unwrap_or_default()));
                    at += consumed;
                    continue;
                }
                let mut matched = false;
                for name in [b"only".as_slice(), b"unfold", b"keyonly", b"valueonly"] {
                    let Some((value, consumed)) = Self::match_arg_value(typed, name) else {
                        continue;
                    };
                    let flag = match &value {
                        None => true,
                        Some(text) => match crate::config::parse_bool(text) {
                            Some(flag) => flag,
                            None => return Ok(0),
                        },
                    };
                    match name {
                        b"only" => options.only_trailers = flag,
                        b"unfold" => options.unfold = flag,
                        b"keyonly" => options.key_only = flag,
                        _ => options.value_only = flag,
                    }
                    at += consumed;
                    matched = true;
                    break;
                }
                if !matched {
                    return Ok(0);
                }
            }
        }
        if rest.get(at) != Some(&b')') {
            return Ok(0);
        }
        self.parse_message();
        let message = self.raw[self.subject_off..].to_vec();
        crate::pretty::trailers::format_trailers_from_commit(&options, &message, out);
        Ok(b"(trailers".len() + at + 1)
    }

    fn expand_one(&mut self, out: &mut Vec<u8>, placeholder: &[u8]) -> Result<usize> {
        if let Some(consumed) = expand_literal(out, placeholder) {
            return Ok(consumed);
        }
        let first = match placeholder.first() {
            Some(&first) => first,
            None => return Ok(0),
        };
        match first {
            b'C' => {
                if placeholder.starts_with(b"C(auto)") {
                    self.auto_color = self.context.use_color;
                    if self.auto_color && !out.is_empty() {
                        out.extend_from_slice(b"\x1b[m");
                    }
                    return Ok(7);
                }
                let consumed = self.parse_color(out, placeholder);
                if consumed != 0 {
                    self.auto_color = false;
                }
                return Ok(consumed);
            }
            b'w' => {
                if placeholder.get(1) != Some(&b'(') {
                    return Ok(0);
                }
                let rest = &placeholder[2..];
                let Some(close) = rest.iter().position(|&byte| byte == b')') else { return Ok(0) };
                let body = &rest[..close];
                let (mut width, mut indent1, mut indent2) = (0i64, 0i64, 0i64);
                if !body.is_empty() {
                    let parts: Vec<&[u8]> = body.split(|&byte| byte == b',').collect();
                    let parse = |part: Option<&&[u8]>| -> Option<i64> {
                        let text = part.and_then(|bytes| std::str::from_utf8(bytes).ok());
                        match text {
                            Some("") | None => Some(0),
                            Some(text) => text.parse::<i64>().ok(),
                        }
                    };
                    let Some(w) = parse(parts.first()) else { return Ok(0) };
                    width = w;
                    if parts.len() > 1 {
                        let Some(v) = parse(parts.get(1)) else { return Ok(0) };
                        indent1 = v;
                    }
                    if parts.len() > 2 {
                        let Some(v) = parse(parts.get(2)) else { return Ok(0) };
                        indent2 = v;
                    }
                    if parts.len() > 3 {
                        return Ok(0);
                    }
                }
                if width > FORMATTING_LIMIT || indent1 > FORMATTING_LIMIT || indent2 > FORMATTING_LIMIT {
                    return Ok(0);
                }
                self.rewrap(out, width as i32, indent1 as i32, indent2 as i32);
                return Ok(2 + close + 1);
            }
            b'<' | b'>' => return Ok(self.parse_padding(placeholder)),
            b'(' => {
                if placeholder.starts_with(b"(describe") {
                    return self.expand_describe(out, placeholder);
                }
                if placeholder.starts_with(b"(decorate") {
                    return self.expand_decorate(out, placeholder);
                }
                if placeholder.starts_with(b"(trailers") {
                    return self.expand_trailers(out, placeholder);
                }
                if placeholder.starts_with(b"(count)") {
                    if let Some((nr, total)) = self.context.rev_nr {
                        let width = total.to_string().len();
                        out.extend_from_slice(format!("{nr:0width$}").as_bytes());
                    }
                    return Ok(7);
                }
                if placeholder.starts_with(b"(total)") {
                    if let Some((_, total)) = self.context.rev_nr {
                        out.extend_from_slice(total.to_string().as_bytes());
                    }
                    return Ok(7);
                }
            }
            _ => {}
        }

        match first {
            b'H' | b'h' => {
                let commit_color = if self.auto_color {
                    log_tree::diff_color(self.context.config, true, b"commit")
                } else {
                    Vec::new()
                };
                out.extend_from_slice(&commit_color);
                if first == b'H' {
                    out.extend_from_slice(self.commit.oid.to_string().as_bytes());
                } else {
                    out.extend_from_slice(&crate::pretty::abbreviate_for(
                        self.context.names,
                        &self.commit.oid,
                        self.context.abbrev,
                    )?);
                }
                if self.auto_color {
                    out.extend_from_slice(&log_tree::diff_color(self.context.config, true, b"reset"));
                }
                return Ok(1);
            }
            b'T' | b't' => {
                if first == b'T' {
                    out.extend_from_slice(self.commit.tree.to_string().as_bytes());
                } else {
                    out.extend_from_slice(&crate::pretty::abbreviate_for(
                        self.context.names,
                        &self.commit.tree,
                        self.context.abbrev,
                    )?);
                }
                return Ok(1);
            }
            b'P' | b'p' => {
                for (index, parent) in self.commit.parents.iter().enumerate() {
                    if index > 0 {
                        out.push(b' ');
                    }
                    if first == b'P' {
                        out.extend_from_slice(parent.to_string().as_bytes());
                    } else {
                        out.extend_from_slice(&crate::pretty::abbreviate_for(
                            self.context.names,
                            parent,
                            self.context.abbrev,
                        )?);
                    }
                }
                return Ok(1);
            }
            b'm' => {
                let mark = crate::pretty::revision_mark(self.commit.flags, false, false, false);
                out.extend_from_slice(mark);
                return Ok(1);
            }
            b'd' | b'D' => {
                let options = if first == b'D' {
                    DecorationOptions {
                        prefix: Some(Vec::new()),
                        suffix: Some(Vec::new()),
                        ..DecorationOptions::default()
                    }
                } else {
                    DecorationOptions::default()
                };
                self.format_decorations(out, &options)?;
                return Ok(1);
            }
            b'S' => {
                let Some(sources) = self.context.sources else { return Ok(0) };
                let Some(source) = sources.get(&self.commit.oid).filter(|source| !source.is_empty()) else {
                    return Ok(0);
                };
                out.extend_from_slice(source);
                return Ok(1);
            }
            b'g' => {
                let second = placeholder.get(1).copied();
                match second {
                    Some(b'd') | Some(b'D') => {
                        if let Some(view) = &self.commit.reflog {
                            let text = self.reflog_selector(view, second == Some(b'd'));
                            out.extend_from_slice(&text);
                        }
                        return Ok(2);
                    }
                    Some(b's') => {
                        if let Some(view) = &self.commit.reflog {
                            let mut msg = view.entry.message.clone();
                            if msg.last() == Some(&b'\n') {
                                msg.pop();
                            }
                            out.extend_from_slice(&msg);
                        }
                        return Ok(2);
                    }
                    Some(part @ (b'n' | b'N' | b'e' | b'E')) => {
                        if let Some(view) = &self.commit.reflog
                            && let Some((_, text)) = format_person_part(
                                self.context,
                                part,
                                &view.entry.committer,
                                &self.context.date_mode,
                            )?
                        {
                            out.extend_from_slice(&text);
                        }
                        return Ok(2);
                    }
                    _ => return Ok(0),
                }
            }
            b'N' => {
                if let Some(notes) = &self.commit.notes_message {
                    out.extend_from_slice(notes);
                    return Ok(1);
                }
                return Ok(0);
            }
            b'G' => {
                let Some(second) = placeholder.get(1).copied() else { return Ok(0) };
                if !matches!(second, b'G' | b'?' | b'S' | b'K' | b'F' | b'P' | b'T') {
                    return Ok(0);
                }
                let check = self.signature_check()?;
                match second {
                    b'G' => {
                        if let Some(output) = &check.output {
                            out.extend_from_slice(output);
                        }
                    }
                    b'?' => match check.result {
                        b'G' => {
                            let grade = if matches!(
                                check.trust_level,
                                crate::gpg::TrustLevel::Undefined | crate::gpg::TrustLevel::Never
                            ) {
                                b'U'
                            } else {
                                b'G'
                            };
                            out.push(grade);
                        }
                        b'B' | b'E' | b'N' | b'X' | b'Y' | b'R' => out.push(check.result),
                        _ => {}
                    },
                    b'S' => {
                        if let Some(signer) = &check.signer {
                            out.extend_from_slice(signer);
                        }
                    }
                    b'K' => {
                        if let Some(key) = &check.key {
                            out.extend_from_slice(key);
                        }
                    }
                    b'F' => {
                        if let Some(fingerprint) = &check.fingerprint {
                            out.extend_from_slice(fingerprint);
                        }
                    }
                    b'P' => {
                        if let Some(fingerprint) = &check.primary_key_fingerprint {
                            out.extend_from_slice(fingerprint);
                        }
                    }
                    b'T' => out.extend_from_slice(check.trust_level.name().as_bytes()),
                    _ => {}
                }
                return Ok(2);
            }
            _ => {}
        }

        if matches!(first, b'a' | b'c') {
            let Some(part) = placeholder.get(1).copied() else { return Ok(0) };
            self.parse_header();
            let (offset, len) = if first == b'a' { self.author } else { self.committer };
            let line = self.raw.get(offset..offset + len).unwrap_or(b"");
            if let Some((consumed, text)) = format_person_part(
                self.context,
                part,
                line,
                &self.context.date_mode,
            )? {
                out.extend_from_slice(&text);
                return Ok(consumed);
            }
            return Ok(0);
        }
        if first == b'e' {
            if let Some(encoding) = &self.encoding {
                out.extend_from_slice(encoding);
            }
            return Ok(1);
        }
        if first == b'B' {
            self.parse_header();
            let start = self.message_off.saturating_add(1).min(self.raw.len());
            out.extend_from_slice(&self.raw[start..]);
            return Ok(1);
        }
        if matches!(first, b's' | b'f' | b'b') {
            self.parse_message();
            match first {
                b's' => {
                    format_subject(out, &self.raw[self.subject_off..], b" ");
                }
                b'f' => {
                    let start = self.subject_off;
                    let end = self.raw[start..]
                        .iter()
                        .position(|&byte| byte == b'\n')
                        .map_or(self.raw.len(), |offset| start + offset);
                    format_sanitized_subject(out, &self.raw[start..end]);
                }
                _ => {
                    out.extend_from_slice(&self.raw[self.body_off..]);
                }
            }
            return Ok(1);
        }
        Ok(0)
    }

    fn format_and_pad(&mut self, out: &mut Vec<u8>, placeholder: &[u8]) -> Result<usize> {
        let mut local = Vec::new();
        let mut total = 0usize;
        let mut padding = self.padding;
        if padding < 0 {
            let start = out.iter().rposition(|&byte| byte == b'\n').map_or(0, |at| at + 1);
            let occupied = utf8_strnwidth(&out[start..], true) as i32 + self.context.graph_width as i32;
            padding = -padding - occupied;
        }
        let mut at = 0usize;
        loop {
            let modifier = placeholder.get(at) == Some(&b'C');
            let consumed = self.expand_one(&mut local, &placeholder[at..])?;
            total += consumed;
            at += consumed;
            if !modifier {
                break;
            }
            if placeholder.get(at) != Some(&b'%') {
                break;
            }
            at += 1;
            total += 1;
        }
        let len = utf8_strnwidth(&local, true) as i32;
        if self.flush == Flush::LeftAndSteal {
            let mut ch = out.len();
            while len > padding && ch > 0 {
                let byte = out[ch - 1];
                if byte == b' ' {
                    ch -= 1;
                    padding += 1;
                    continue;
                }
                if byte != b'm' {
                    break;
                }
                let mut p = ch - 1;
                while p > 0 && ch - p < 10 && out[p - 1] != 0x1b {
                    p -= 1;
                }
                if out.get(p.wrapping_sub(1)).copied() != Some(0x1b)
                    || display_mode_esc_sequence_len_counted(&out[p - 1..ch]) != ch - (p - 1)
                {
                    break;
                }
                let seq = out[p - 1..ch].to_vec();
                local.splice(0..0, seq);
                ch = p.saturating_sub(2);
            }
            out.truncate(ch);
            self.flush = Flush::Left;
        }
        if len > padding {
            let changed = match self.truncate {
                Trunc::Left => strbuf_utf8_replace(&local, 0, (len - (padding - 2)).max(0) as usize, b".."),
                Trunc::Middle => {
                    let start = (padding / 2 - 1).max(0) as usize;
                    strbuf_utf8_replace(&local, start, (len - (padding - 2)).max(0) as usize, b"..")
                }
                Trunc::Right => {
                    let start = (padding - 2).max(0) as usize;
                    strbuf_utf8_replace(&local, start, (len - (padding - 2)).max(0) as usize, b"..")
                }
                Trunc::None => local.clone(),
            };
            local = changed;
            out.extend_from_slice(&local);
        } else {
            let out_len = out.len();
            let offset = match self.flush {
                Flush::Left => (padding - len).max(0) as usize,
                Flush::Both => ((padding - len) / 2).max(0) as usize,
                _ => 0,
            };
            let spaces = (padding - len).max(0) as usize + local.len();
            out.extend(std::iter::repeat_n(b' ', spaces));
            let insert_at = (out_len + offset).min(out.len());
            out[insert_at..insert_at + local.len()].copy_from_slice(&local);
        }
        self.flush = Flush::None;
        Ok(total)
    }

    fn expand_item(&mut self, out: &mut Vec<u8>, placeholder: &[u8]) -> Result<usize> {
        let mut magic = 0u8;
        let mut at = 0usize;
        match placeholder.first() {
            Some(b'-') => {
                magic = b'-';
                at = 1;
            }
            Some(b'+') => {
                magic = b'+';
                at = 1;
            }
            Some(b' ') => {
                magic = b' ';
                at = 1;
            }
            _ => {}
        }
        if magic != 0 && placeholder.get(at) == Some(&b'w') {
            return Ok(0);
        }
        let orig_len = out.len();
        let consumed = if self.flush == Flush::None {
            self.expand_one(out, &placeholder[at..])?
        } else {
            self.format_and_pad(out, &placeholder[at..])?
        };
        if magic == 0 {
            return Ok(consumed + at);
        }
        if orig_len == out.len() && magic == b'-' {
            while !out.is_empty() && out[out.len() - 1] == b'\n' {
                out.pop();
            }
        } else if orig_len != out.len() {
            let insert = if magic == b'+' { b"\n".as_slice() } else { b" ".as_slice() };
            out.splice(orig_len..orig_len, insert.iter().copied());
        }
        Ok(consumed + at)
    }
}

fn columns(context: &PrettyContext<'_>) -> i32 {
    context
        .environment
        .get("COLUMNS")
        .and_then(|value| std::str::from_utf8(value.as_encoded_bytes()).ok()?.parse::<i32>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(80)
}

/// Upstream `repo_format_commit_message`.
pub fn format_commit_message(
    context: &PrettyContext<'_>,
    commit: &PrettyCommit,
    format: &[u8],
    out: &mut Vec<u8>,
) -> Result<()> {
    let mut state = FormatContext::new(context, commit);
    let mut at = 0usize;
    while at < format.len() {
        if format[at] != b'%' {
            out.push(format[at]);
            at += 1;
            continue;
        }
        at += 1;
        if at >= format.len() {
            out.push(b'%');
            break;
        }
        if format[at] == b'%' {
            out.push(b'%');
            at += 1;
            continue;
        }
        let consumed = state.expand_item(out, &format[at..])?;
        if consumed == 0 {
            out.push(b'%');
        } else {
            at += consumed;
        }
    }
    state.rewrap(out, 0, 0, 0);
    let mut output_enc = context.output_encoding.clone();
    if output_enc.is_empty() {
        match state.encoding.as_deref() {
            Some(commit_encoding) if !same_encoding(commit_encoding, b"UTF-8") => {
                output_enc = commit_encoding.to_vec();
            }
            _ => output_enc.clear(),
        }
    }
    if !output_enc.is_empty()
        && !same_encoding(b"UTF-8", &output_enc)
        && let Some(converted) =
            crate::pretty::encode::reencode_string(out, &output_enc, b"UTF-8")
    {
        *out = converted;
    }
    Ok(())
}
