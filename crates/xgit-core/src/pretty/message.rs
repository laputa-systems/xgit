//! The fixed commit formats and the message helpers of upstream `pretty.c`.

use crate::ctype::is_space;
use crate::date::{self, DateMode, DateModeType};
use crate::grep::{self, GrepOptions, HeaderField, PatternToken};
use crate::ident;
use crate::pretty::utf8::{has_non_ascii, utf8_width, wrapped_bytes};
use crate::pretty::{find_header_end, CommitFormat, PrettyCommit, PrettyContext};
use crate::{Error, Result};

/// The name and address half of an identity, separated once.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OwnedIdent {
    pub name: Vec<u8>,
    pub mail: Vec<u8>,
}

/// What the mail formats need from format-patch beyond the pretty context.
#[derive(Clone, Debug)]
pub struct MailRenderOptions {
    pub after_subject: Option<Vec<u8>>,
    pub preserve_subject: bool,
    pub encode_email_headers: bool,
    pub from_ident: Option<OwnedIdent>,
    pub force_in_body_from: bool,
    pub need_8bit_cte: i32,
}

impl Default for MailRenderOptions {
    fn default() -> Self {
        Self {
            after_subject: None,
            preserve_subject: false,
            encode_email_headers: true,
            from_ident: None,
            force_in_body_from: false,
            need_8bit_cte: 0,
        }
    }
}

/// Length of the first line in `text`, including its newline.
pub fn one_line_len(text: &[u8]) -> usize {
    match text.iter().position(|&byte| byte == b'\n') {
        Some(at) => at + 1,
        None => text.len(),
    }
}

fn is_blank_line(line: &[u8]) -> (usize, bool) {
    let mut len = line.len();
    while len > 0 && is_space(line[len - 1]) {
        len -= 1;
    }
    (len, len == 0)
}

/// Skips leading blank lines, returning the byte offset of the first non-blank.
pub fn skip_blank_lines(text: &[u8]) -> usize {
    let mut at = 0usize;
    while at < text.len() {
        let len = one_line_len(&text[at..]);
        if len == 0 {
            break;
        }
        let line = &text[at..at + len];
        let (_, blank) = is_blank_line(line);
        if !blank {
            break;
        }
        at += len;
    }
    at
}

fn non_ascii(byte: u8) -> bool {
    byte >= 0x80 || byte == 0x1b
}

fn is_rfc822_special(byte: u8) -> bool {
    matches!(byte, b'(' | b')' | b'<' | b'>' | b'[' | b']' | b':' | b';' | b'@' | b',' | b'.' | b'"' | b'\\')
}

fn needs_rfc822_quoting(text: &[u8]) -> bool {
    text.iter().any(|&byte| is_rfc822_special(byte))
}

fn last_line_length(text: &[u8]) -> usize {
    match text.iter().rposition(|&byte| byte == b'\n') {
        Some(at) => text.len() - at - 1,
        None => text.len(),
    }
}

fn add_rfc822_quoted(out: &mut Vec<u8>, text: &[u8]) {
    out.push(b'"');
    for &byte in text {
        if byte == b'"' || byte == b'\\' {
            out.push(b'\\');
        }
        out.push(byte);
    }
    out.push(b'"');
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Rfc2047Type {
    Subject,
    Address,
}

fn is_rfc2047_special(byte: u8, kind: Rfc2047Type) -> bool {
    if non_ascii(byte) || !(0x20..0x7f).contains(&byte) {
        return true;
    }
    if is_space(byte) || matches!(byte, b'=' | b'?' | b'_') {
        return true;
    }
    if kind != Rfc2047Type::Address {
        return false;
    }
    !(byte.is_ascii_alphanumeric() || matches!(byte, b'!' | b'*' | b'+' | b'-' | b'/'))
}

fn needs_rfc2047_encoding(line: &[u8]) -> bool {
    for (at, &byte) in line.iter().enumerate() {
        if non_ascii(byte) || byte == b'\n' {
            return true;
        }
        if at + 1 < line.len() && byte == b'=' && line[at + 1] == b'?' {
            return true;
        }
    }
    false
}

fn utf8_char_len(text: &[u8], single_byte_encoding: bool) -> usize {
    if single_byte_encoding {
        return 1;
    }
    let first = text[0];
    if first < 0x80 {
        1
    } else if first < 0xe0 {
        2.min(text.len())
    } else if first < 0xf0 {
        3.min(text.len())
    } else {
        4.min(text.len())
    }
}

fn add_rfc2047(out: &mut Vec<u8>, line: &[u8], encoding: &[u8], kind: Rfc2047Type) {
    const MAX_ENCODED_LENGTH: usize = 76;
    let mut line_len = last_line_length(out);
    out.extend_from_slice(b"=?");
    out.extend_from_slice(encoding);
    out.extend_from_slice(b"?q?");
    line_len += encoding.len() + 5;
    let single_byte = !crate::pretty::is_utf8_encoding(Some(encoding));
    let mut at = 0usize;
    while at < line.len() {
        let chrlen = utf8_char_len(&line[at..], single_byte);
        let special = chrlen > 1 || is_rfc2047_special(line[at], kind);
        let encoded_len = if special { 3 * chrlen } else { 1 };
        if line_len + encoded_len + 2 > MAX_ENCODED_LENGTH {
            out.extend_from_slice(b"?=\n =?");
            out.extend_from_slice(encoding);
            out.extend_from_slice(b"?q?");
            line_len = encoding.len() + 5 + 1;
        }
        if special {
            for &byte in &line[at..at + chrlen] {
                out.extend_from_slice(format!("={byte:02X}").as_bytes());
            }
        } else {
            out.push(line[at]);
        }
        line_len += encoded_len;
        at += chrlen;
    }
    out.extend_from_slice(b"?=");
}

/// Upstream `format_sanitized_subject` (`%f`).
pub fn format_sanitized_subject(out: &mut Vec<u8>, text: &[u8]) {
    let start_len = out.len();
    let mut space = 2u8;
    let mut at = 0usize;
    while at < text.len() {
        let byte = text[at];
        let title = byte.is_ascii_lowercase()
            || byte.is_ascii_uppercase()
            || byte.is_ascii_digit()
            || byte == b'.'
            || byte == b'_';
        if title {
            if space == 1 {
                out.push(b'-');
            }
            space = 0;
            out.push(byte);
            if byte == b'.' {
                while text.get(at + 1) == Some(&b'.') {
                    at += 1;
                }
            }
        } else {
            space |= 1;
        }
        at += 1;
    }
    let mut trim = 0usize;
    while out.len() - trim > start_len
        && matches!(out[out.len() - 1 - trim], b'.' | b'-')
    {
        trim += 1;
    }
    let new_len = out.len() - trim;
    out.truncate(new_len);
}

/// Upstream `format_subject`: joins the subject lines with `separator`.
pub fn format_subject(out: &mut Vec<u8>, text: &[u8], separator: &[u8]) -> usize {
    let mut at = 0usize;
    let mut first = true;
    loop {
        let len = one_line_len(&text[at..]);
        if len == 0 {
            break;
        }
        let line = &text[at..at + len];
        let (trimmed, blank) = is_blank_line(line);
        at += len;
        if len == 0 || blank {
            break;
        }
        if !first {
            out.extend_from_slice(separator);
        }
        out.extend_from_slice(&line[..trimmed]);
        first = false;
    }
    at
}

fn show_ident_date(part: &ident::IdentSplit<'_>, mode: &DateMode, now: i64) -> Result<Vec<u8>> {
    let mut timestamp: i64 = 0;
    let mut tz: i32 = 0;
    if let (Some(date_bytes), Some(tz_bytes)) = (part.date, part.tz) {
        let text = std::str::from_utf8(date_bytes).unwrap_or("");
        let parsed = text.parse::<u128>().unwrap_or(u128::MAX);
        if parsed > i64::MAX as u128 || date::date_overflows(parsed as i64) {
            timestamp = 0;
        } else {
            timestamp = parsed as i64;
            tz = std::str::from_utf8(tz_bytes).ok().and_then(|text| text.parse::<i32>().ok()).unwrap_or(0);
        }
    }
    date::show_date(timestamp, tz, mode, now)
}

/// Upstream `format_person_part`. Returns `(consumed, bytes)`.
pub(crate) fn format_person_part(
    context: &PrettyContext<'_>,
    part: u8,
    line: &[u8],
    date_mode: &DateMode,
) -> Result<Option<(usize, Vec<u8>)>> {
    let Some(mut ident) = ident::split_ident_line(line) else { return Ok(None) };
    let mut name = ident.name;
    let mut mail = ident.mail;
    if matches!(part, b'N' | b'E' | b'L')
        && let Some(mailmap) = context.mailmap
        && let Some((mapped_name, mapped_mail)) = mailmap.map(name, mail)
    {
        name = mapped_name;
        mail = mapped_mail;
    }
    let mut out = Vec::new();
    match part {
        b'n' | b'N' => {
            out.extend_from_slice(name);
            return Ok(Some((2, out)));
        }
        b'e' | b'E' => {
            out.extend_from_slice(mail);
            return Ok(Some((2, out)));
        }
        b'l' | b'L' => {
            let local = mail.iter().position(|&byte| byte == b'@').unwrap_or(mail.len());
            out.extend_from_slice(&mail[..local]);
            return Ok(Some((2, out)));
        }
        _ => {}
    }
    if ident.date.is_none() {
        return Ok(if matches!(part, b'n' | b'e' | b't' | b'd' | b'D' | b'r' | b'i') {
            Some((2, out))
        } else {
            None
        });
    }
    match part {
        b't' => {
            out.extend_from_slice(ident.date.unwrap_or_default());
            Ok(Some((2, out)))
        }
        b'd' => {
            out.extend_from_slice(&show_ident_date(&ident, date_mode, context.now)?);
            Ok(Some((2, out)))
        }
        b'D' => {
            out.extend_from_slice(&show_ident_date(&ident, &DateMode::from_type(DateModeType::Rfc2822), context.now)?);
            Ok(Some((2, out)))
        }
        b'r' => {
            out.extend_from_slice(&show_ident_date(&ident, &DateMode::from_type(DateModeType::Relative), context.now)?);
            Ok(Some((2, out)))
        }
        b'i' => {
            out.extend_from_slice(&show_ident_date(&ident, &DateMode::from_type(DateModeType::Iso8601), context.now)?);
            Ok(Some((2, out)))
        }
        b'I' => {
            out.extend_from_slice(&show_ident_date(&ident, &DateMode::from_type(DateModeType::Iso8601Strict), context.now)?);
            Ok(Some((2, out)))
        }
        b'h' => {
            out.extend_from_slice(&show_ident_date(&ident, &DateMode::from_type(DateModeType::Human), context.now)?);
            Ok(Some((2, out)))
        }
        b's' => {
            out.extend_from_slice(&show_ident_date(&ident, &DateMode::from_type(DateModeType::Short), context.now)?);
            Ok(Some((2, out)))
        }
        _ => {
            let _ = &mut ident;
            Ok(None)
        }
    }
}

/// A fresh copy of the grep settings restricted to one line context, for coloring.
fn colorize_line(
    options: &GrepOptions,
    line: &[u8],
    header_field: Option<HeaderField>,
) -> Result<Vec<u8>> {
    if options.invert {
        return Ok(line.to_vec());
    }
    let mut fresh = GrepOptions::new(&crate::environment::Environment::default())?;
    fresh.pattern_type = options.pattern_type;
    fresh.extended_regexp = options.extended_regexp;
    fresh.ignore_case = options.ignore_case;
    fresh.word_regexp = options.word_regexp;
    fresh.utf8 = options.utf8;
    fresh.colors = options.colors.clone();
    fresh.want_color = true;
    fresh.pathname = false;
    fresh.relative = false;
    fresh.quote_path = false;
    if let Some(field) = header_field {
        for pattern in &options.header_patterns {
            if pattern.field != field {
                continue;
            }
            let mut copy = crate::grep::Pattern::new(
                PatternToken::Pattern,
                pattern.origin.clone(),
                pattern.no,
                pattern.field,
                pattern.text.clone(),
            );
            copy.word_regexp = pattern.word_regexp;
            copy.ignore_case = pattern.ignore_case;
            copy.fixed = pattern.fixed;
            fresh.patterns.push(copy);
        }
    } else {
        for pattern in &options.patterns {
            if pattern.token == PatternToken::PatternHead {
                continue;
            }
            let mut copy = pattern.clone();
            copy.token = PatternToken::Pattern;
            fresh.patterns.push(copy);
        }
    }
    if fresh.patterns.is_empty() {
        return Ok(line.to_vec());
    }
    grep::compile_patterns(&mut fresh)?;
    let mut out = Vec::new();
    grep::grep_buffer(&mut fresh, line, &mut out)?;
    if out.last() == Some(&b'\n') {
        out.pop();
    }
    Ok(out)
}

fn append_line_with_color(
    context: &PrettyContext<'_>,
    out: &mut Vec<u8>,
    line: &[u8],
    header_field: Option<HeaderField>,
) {
    if !context.use_color {
        out.extend_from_slice(line);
        return;
    }
    let Some(options) = context.grep else {
        out.extend_from_slice(line);
        return;
    };
    match colorize_line(options, line, header_field) {
        Ok(colored) => out.extend_from_slice(&colored),
        Err(_) => out.extend_from_slice(line),
    }
}

fn pp_user_info(
    context: &PrettyContext<'_>,
    what: &str,
    out: &mut Vec<u8>,
    line: &[u8],
    encoding: &[u8],
) -> Result<()> {
    if context.format == CommitFormat::Oneline {
        return Ok(());
    }
    let line_end = line.iter().position(|&byte| byte == b'\n').unwrap_or(line.len());
    let Some(ident) = ident::split_ident_line(&line[..line_end]) else { return Ok(()) };
    let mut name = ident.name;
    let mut mail = ident.mail;
    if let Some(mailmap) = context.mailmap
        && let Some((mapped_name, mapped_mail)) = mailmap.map(name, mail)
    {
        name = mapped_name;
        mail = mapped_mail;
    }
    if context.format.is_mail() {
        out.extend_from_slice(b"From: ");
        let max_length = if needs_rfc2047_encoding(name) {
            add_rfc2047(out, name, encoding, Rfc2047Type::Address);
            76
        } else if needs_rfc822_quoting(name) {
            let mut quoted = Vec::new();
            add_rfc822_quoted(&mut quoted, name);
            wrapped_bytes(out, &quoted, -6, 1, 78);
            78
        } else {
            wrapped_bytes(out, name, -6, 1, 78);
            78
        };
        if max_length < last_line_length(out) + 2 + mail.len() + 1 {
            out.push(b'\n');
        }
        out.extend_from_slice(b" <");
        out.extend_from_slice(mail);
        out.extend_from_slice(b">\n");
    } else {
        let field = match what {
            "Author" => Some(HeaderField::Author),
            "Commit" => Some(HeaderField::Committer),
            _ => None,
        };
        out.extend_from_slice(what.as_bytes());
        out.extend_from_slice(b": ");
        if context.format == CommitFormat::Fuller {
            out.extend_from_slice(b"    ");
        }
        let mut id = Vec::new();
        id.extend_from_slice(name);
        id.extend_from_slice(b" <");
        id.extend_from_slice(mail);
        id.push(b'>');
        append_line_with_color(context, out, &id, field);
        out.push(b'\n');
    }
    match context.format {
        CommitFormat::Medium => {
            out.extend_from_slice(b"Date:   ");
            out.extend_from_slice(&show_ident_date(&ident, &context.date_mode, context.now)?);
            out.push(b'\n');
        }
        CommitFormat::Email | CommitFormat::Mboxrd => {
            out.extend_from_slice(b"Date: ");
            let mode = DateMode::from_type(DateModeType::Rfc2822);
            out.extend_from_slice(&show_ident_date(&ident, &mode, context.now)?);
            out.push(b'\n');
        }
        CommitFormat::Fuller => {
            out.extend_from_slice(what.as_bytes());
            out.extend_from_slice(b"Date: ");
            out.extend_from_slice(&show_ident_date(&ident, &context.date_mode, context.now)?);
            out.push(b'\n');
        }
        _ => {}
    }
    Ok(())
}

fn add_merge_info(context: &PrettyContext<'_>, out: &mut Vec<u8>, commit: &PrettyCommit) -> Result<()> {
    if context.format == CommitFormat::Oneline
        || context.format.is_mail()
        || commit.parents.len() < 2
    {
        return Ok(());
    }
    out.extend_from_slice(b"Merge:");
    for parent in &commit.parents {
        out.push(b' ');
        out.extend_from_slice(&crate::pretty::abbreviate_for(
            context.names,
            parent,
            context.abbrev,
        )?);
    }
    out.push(b'\n');
    Ok(())
}

fn pp_header(
    context: &PrettyContext<'_>,
    encoding: &[u8],
    commit: &PrettyCommit,
    raw: &[u8],
    at: &mut usize,
    out: &mut Vec<u8>,
) -> Result<()> {
    let mut parents_shown = false;
    loop {
        let start = *at;
        let len = one_line_len(&raw[start..]);
        if len == 0 {
            return Ok(());
        }
        *at += len;
        if len == 1 {
            return Ok(());
        }
        let line = &raw[start..start + len];
        if context.format == CommitFormat::Raw {
            out.extend_from_slice(line);
            continue;
        }
        if line.starts_with(b"parent ") {
            if len != commit.oid.kind().hex_len() + 8 {
                return Err(Error::fatal("bad parent line in commit"));
            }
            continue;
        }
        if !parents_shown {
            add_merge_info(context, out, commit)?;
            parents_shown = true;
        }
        if let Some(name) = line.strip_prefix(b"author ") {
            pp_user_info(context, "Author", out, name, encoding)?;
        }
        if let Some(name) = line.strip_prefix(b"committer ")
            && matches!(context.format, CommitFormat::Full | CommitFormat::Fuller)
        {
            pp_user_info(context, "Commit", out, name, encoding)?;
        }
    }
}

fn pp_utf8_width(text: &[u8]) -> Option<i32> {
    let mut width = 0i32;
    let mut at = 0usize;
    while at < text.len() {
        let (glyph_width, used) = utf8_width(&text[at..])?;
        if glyph_width < 0 {
            return None;
        }
        width += glyph_width;
        at += used;
    }
    Some(width)
}

fn strbuf_add_tabexpand(
    context: &PrettyContext<'_>,
    out: &mut Vec<u8>,
    tabwidth: usize,
    line: &[u8],
) {
    let mut rest = line;
    while let Some(tab) = rest.iter().position(|&byte| byte == b'\t') {
        let before = &rest[..tab];
        let Some(width) = pp_utf8_width(before) else { break };
        append_line_with_color(context, out, before, None);
        let spaces = tabwidth - (width as usize % tabwidth);
        out.extend(std::iter::repeat_n(b' ', spaces));
        rest = &rest[tab + 1..];
    }
    append_line_with_color(context, out, rest, None);
}

fn pp_handle_indent(
    context: &PrettyContext<'_>,
    out: &mut Vec<u8>,
    indent: usize,
    line: &[u8],
) {
    out.extend(std::iter::repeat_n(b' ', indent));
    if context.expand_tabs_in_log != 0 {
        strbuf_add_tabexpand(context, out, context.expand_tabs_in_log, line);
    } else {
        append_line_with_color(context, out, line, None);
    }
}

fn is_mboxrd_from(line: &[u8]) -> bool {
    let skip = line.iter().take_while(|&&byte| byte == b'>').count();
    line.len() > 4 && line[skip..].starts_with(b"From ")
}

fn pp_remainder(
    context: &PrettyContext<'_>,
    raw: &[u8],
    at: &mut usize,
    out: &mut Vec<u8>,
    indent: usize,
) {
    let mut first = true;
    loop {
        let start = *at;
        let len = one_line_len(&raw[start..]);
        *at += len;
        if len == 0 {
            break;
        }
        let line = &raw[start..start + len];
        let (trimmed, blank) = is_blank_line(line);
        if blank {
            if first {
                continue;
            }
            if context.format == CommitFormat::Short {
                break;
            }
        }
        first = false;
        if indent != 0 {
            pp_handle_indent(context, out, indent, &line[..trimmed]);
        } else if context.expand_tabs_in_log != 0 {
            strbuf_add_tabexpand(context, out, context.expand_tabs_in_log, &line[..trimmed]);
        } else {
            if context.format == CommitFormat::Mboxrd && is_mboxrd_from(&line[..trimmed]) {
                out.push(b'>');
            }
            append_line_with_color(context, out, &line[..trimmed], None);
        }
        out.push(b'\n');
    }
}

fn decimal_width(mut number: usize) -> usize {
    let mut width = 1usize;
    while number >= 10 {
        number /= 10;
        width += 1;
    }
    width
}

fn pp_user_info_mail(
    context: &PrettyContext<'_>,
    out: &mut Vec<u8>,
    line: &[u8],
    encoding: &[u8],
    options: &MailRenderOptions,
    in_body_headers: &mut Vec<Vec<u8>>,
) -> Result<()> {
    if context.format == CommitFormat::Oneline {
        return Ok(());
    }
    let line_end = line.iter().position(|&byte| byte == b'\n').unwrap_or(line.len());
    let Some(ident) = ident::split_ident_line(&line[..line_end]) else { return Ok(()) };
    let raw_name = ident.name;
    let raw_mail = ident.mail;
    let mut name = ident.name;
    let mut mail = ident.mail;
    if let Some(mailmap) = context.mailmap
        && let Some((mapped_name, mapped_mail)) = mailmap.map(name, mail)
    {
        name = mapped_name;
        mail = mapped_mail;
    }
    if let Some(from) = &options.from_ident {
        let same = from.mail == raw_mail && from.name == raw_name;
        if options.force_in_body_from || !same {
            let mut header = b"From: ".to_vec();
            header.extend_from_slice(name);
            header.extend_from_slice(b" <");
            header.extend_from_slice(mail);
            header.extend_from_slice(b">\n");
            in_body_headers.push(header);
            name = &from.name;
            mail = &from.mail;
        }
    }
    out.extend_from_slice(b"From: ");
    let max_length = if options.encode_email_headers && needs_rfc2047_encoding(name) {
        add_rfc2047(out, name, encoding, Rfc2047Type::Address);
        76
    } else if needs_rfc822_quoting(name) {
        let mut quoted = Vec::new();
        add_rfc822_quoted(&mut quoted, name);
        wrapped_bytes(out, &quoted, -6, 1, 78);
        78
    } else {
        wrapped_bytes(out, name, -6, 1, 78);
        78
    };
    if max_length < last_line_length(out) + 2 + mail.len() + 1 {
        out.push(b'\n');
    }
    out.extend_from_slice(b" <");
    out.extend_from_slice(mail);
    out.extend_from_slice(b">\n");
    out.extend_from_slice(b"Date: ");
    let mode = DateMode::from_type(DateModeType::Rfc2822);
    out.extend_from_slice(&show_ident_date(&ident, &mode, context.now)?);
    out.push(b'\n');
    Ok(())
}

fn write_email_subject(
    context: &PrettyContext<'_>,
    title: &[u8],
    encoding: &[u8],
    need_8bit_cte: i32,
    in_body_headers: &[Vec<u8>],
    options: &MailRenderOptions,
    out: &mut Vec<u8>,
) {
    let (nr, total) = context.rev_nr.unwrap_or((0, 0));
    let prefix = context.subject_prefix.as_slice();
    if !options.preserve_subject && total > 0 {
        let width = decimal_width(total);
        out.extend_from_slice(b"Subject: [");
        out.extend_from_slice(prefix);
        if !prefix.is_empty() {
            out.push(b' ');
        }
        let number = nr.to_string();
        for _ in number.len()..width {
            out.push(b'0');
        }
        out.extend_from_slice(number.as_bytes());
        out.push(b'/');
        out.extend_from_slice(total.to_string().as_bytes());
        out.extend_from_slice(b"] ");
    } else if !options.preserve_subject && total == 0 && !prefix.is_empty() {
        out.extend_from_slice(b"Subject: [");
        out.extend_from_slice(prefix);
        out.extend_from_slice(b"] ");
    } else {
        out.extend_from_slice(b"Subject: ");
    }
    if options.encode_email_headers && needs_rfc2047_encoding(title) {
        add_rfc2047(out, title, encoding, Rfc2047Type::Subject);
    } else {
        wrapped_bytes(out, title, -(last_line_length(out) as i32), 1, 78);
    }
    out.push(b'\n');
    let mut need_8bit_cte = need_8bit_cte;
    if need_8bit_cte == 0 {
        for header in in_body_headers {
            if has_non_ascii(header) {
                need_8bit_cte = 1;
                break;
            }
        }
    }
    if need_8bit_cte > 0 {
        out.extend_from_slice(b"MIME-Version: 1.0\nContent-Type: text/plain; charset=");
        out.extend_from_slice(encoding);
        out.extend_from_slice(b"\nContent-Transfer-Encoding: 8bit\n");
    }
    if let Some(after) = &options.after_subject {
        out.extend_from_slice(after);
    }
    out.push(b'\n');
    for header in in_body_headers {
        out.extend_from_slice(header);
    }
    if !in_body_headers.is_empty() {
        out.push(b'\n');
    }
}

fn pp_email_subject_mail(
    context: &PrettyContext<'_>,
    raw: &[u8],
    at: &mut usize,
    out: &mut Vec<u8>,
    encoding: &[u8],
    need_8bit_cte: i32,
    in_body_headers: &[Vec<u8>],
    options: &MailRenderOptions,
) {
    let mut title = Vec::new();
    *at += format_subject(
        &mut title,
        &raw[*at..],
        if options.preserve_subject { b"\n" } else { b" " },
    );
    write_email_subject(context, &title, encoding, need_8bit_cte, in_body_headers, options, out);
}

/// Renders one commit in an email format with the format-patch options.
pub fn render_mail_commit(
    context: &PrettyContext<'_>,
    commit: &PrettyCommit,
    options: &MailRenderOptions,
    out: &mut Vec<u8>,
) -> Result<()> {
    let encoding = context.output_encoding.clone();
    let (raw, _) = crate::pretty::logmsg_reencode(&commit.raw, Some(&encoding));
    let mut need_8bit_cte = options.need_8bit_cte;
    if need_8bit_cte == 0 {
        let mut at = 0usize;
        let mut in_body = false;
        while at < raw.len() {
            let byte = raw[at];
            if !in_body {
                if byte == b'\n' && raw.get(at + 1) == Some(&b'\n') {
                    in_body = true;
                }
            } else if non_ascii(byte) {
                need_8bit_cte = 1;
                break;
            }
            at += 1;
        }
    }
    let mut in_body_headers: Vec<Vec<u8>> = Vec::new();
    let mut at = 0usize;
    while at < raw.len() {
        let start = at;
        let len = one_line_len(&raw[start..]);
        if len == 0 {
            break;
        }
        at += len;
        if len == 1 {
            break;
        }
        let line = &raw[start..start + len];
        if line.starts_with(b"parent ") {
            if len != commit.oid.kind().hex_len() + 8 {
                return Err(Error::fatal("bad parent line in commit"));
            }
            continue;
        }
        if let Some(name) = line.strip_prefix(b"author ") {
            pp_user_info_mail(context, out, name, &encoding, options, &mut in_body_headers)?;
        }
    }
    at += skip_blank_lines(&raw[at..]);
    pp_email_subject_mail(
        context,
        &raw,
        &mut at,
        out,
        &encoding,
        need_8bit_cte,
        &in_body_headers,
        options,
    );
    let beginning_of_body = out.len();
    pp_remainder(context, &raw, &mut at, out, 0);
    while out.last().is_some_and(|&byte| is_space(byte)) {
        out.pop();
    }
    out.push(b'\n');
    if out.len() <= beginning_of_body {
        out.push(b'\n');
    }
    Ok(())
}

/// Renders a cover letter: identity headers, subject, then the free-form body.
pub fn render_cover_letter(
    context: &PrettyContext<'_>,
    from_line: &[u8],
    subject: &[u8],
    body: &[u8],
    options: &MailRenderOptions,
    out: &mut Vec<u8>,
) -> Result<()> {
    let encoding = context.output_encoding.clone();
    let in_body_headers: Vec<Vec<u8>> = Vec::new();
    pp_user_info_mail(context, out, from_line, &encoding, options, &mut Vec::new())?;
    let mut title = Vec::new();
    format_subject(
        &mut title,
        subject,
        if options.preserve_subject { b"\n" } else { b" " },
    );
    write_email_subject(
        context,
        &title,
        &encoding,
        options.need_8bit_cte,
        &in_body_headers,
        options,
        out,
    );
    let mut at = 0usize;
    pp_remainder(context, body, &mut at, out, 0);
    out.push(b'\n');
    Ok(())
}

/// Upstream `pretty_print_commit` for the formats that are not user formats.
pub fn pretty_print_commit(
    context: &PrettyContext<'_>,
    commit: &PrettyCommit,
    out: &mut Vec<u8>,
) -> Result<()> {
    if context.format.is_mail() {
        return render_mail_commit(context, commit, &MailRenderOptions::default(), out);
    }
    let encoding = context.output_encoding.clone();
    let (raw, _) = crate::pretty::logmsg_reencode(&commit.raw, Some(&encoding));
    let fmt = context.format;
    let indent = if fmt == CommitFormat::Oneline { 0 } else { 4 };
    let mut at = 0usize;
    pp_header(context, &encoding, commit, &raw, &mut at, out)?;
    if fmt != CommitFormat::Oneline {
        out.push(b'\n');
    }
    at += skip_blank_lines(&raw[at..]);
    if fmt == CommitFormat::Oneline {
        at += format_subject(out, &raw[at..], b" ");
        out.push(b'\n');
    }
    let beginning_of_body = out.len();
    if fmt != CommitFormat::Oneline {
        pp_remainder(context, &raw, &mut at, out, indent);
    }
    while out.last().is_some_and(|&byte| is_space(byte)) {
        out.pop();
    }
    if fmt != CommitFormat::Oneline {
        out.push(b'\n');
    }
    let _ = beginning_of_body;
    let _ = find_header_end;
    Ok(())
}
