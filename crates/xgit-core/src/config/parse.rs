//! The one parser for config files, ported from the `git_parse_source` family in upstream
//! `config.c`. It reports settings and the spans of the text they came from while it reads,
//! so what stands before a syntax error is still seen. CRLF is read as LF.

use crate::ctype::is_space;
use std::convert::Infallible;

/// Upstream refuses to look at more of a file than this.
const MAX_LEN: usize = i32::MAX as usize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EventType {
    Whitespace,
    Comment,
    Section,
    Entry,
}

/// What the parser reports, in the order upstream calls back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Item<'a> {
    /// A setting, reported as soon as its line has been read.
    Entry { line: usize, key: &'a [u8], value: Option<&'a [u8]> },
    /// The span of one element, reported when the next one starts.
    Span {
        kind: EventType,
        begin: usize,
        end: usize,
        /// The last header, with a final dot.
        section: &'a [u8],
        /// The header is `[section.subsection]`, which compares without case.
        ignore_case: bool,
    },
}

/// Why parsing stopped before the end.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Stop<E> {
    /// Text that is not configuration, with the line number upstream reports.
    Syntax(usize),
    /// The visitor's error for the setting on this line.
    Entry(usize, E),
    /// The visitor's error for a span.
    Span(E),
}

pub(super) fn is_key_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'-'
}

pub(crate) type Visitor<'v, E> = &'v mut dyn FnMut(Item<'_>) -> Result<(), E>;

struct Parser<'a> {
    data: &'a [u8],
    pos: usize,
    push: Option<u8>,
    eof: bool,
    line: usize,
    total_len: usize,
    ignore_case: bool,
    /// The section with its dot, then the variable; upstream `var`.
    name: Vec<u8>,
    previous: Option<(EventType, usize)>,
}

/// C strings end at the first NUL, and upstream passes names and values on as such.
fn until_nul(text: &[u8]) -> &[u8] {
    &text[..text.iter().position(|&byte| byte == 0).unwrap_or(text.len())]
}

impl<'a> Parser<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            push: None,
            eof: false,
            line: 1,
            total_len: 0,
            ignore_case: false,
            name: Vec::new(),
            previous: None,
        }
    }

    fn raw(&mut self) -> Option<u8> {
        if let Some(byte) = self.push.take() {
            self.pos += 1;
            return Some(byte);
        }
        let byte = *self.data.get(self.pos)?;
        self.pos += 1;
        Some(byte)
    }

    fn ungetc(&mut self, byte: u8) {
        self.push = Some(byte);
        self.pos = self.pos.saturating_sub(1);
    }

    fn next_char(&mut self) -> u8 {
        let mut byte = self.raw();
        if byte == Some(b'\r') {
            let next = self.raw();
            byte = if next == Some(b'\n') {
                Some(b'\n')
            } else {
                if let Some(next) = next {
                    self.ungetc(next);
                }
                Some(b'\r')
            };
        }
        let Some(byte) = byte else {
            self.eof = true;
            self.line += 1;
            return b'\n';
        };
        self.total_len += 1;
        if self.total_len > MAX_LEN {
            self.eof = true;
            return 0;
        }
        if byte == b'\n' {
            self.line += 1;
        }
        byte
    }

    /// Upstream `do_event`. `None` stands for the end of the file.
    fn start<E>(&mut self, kind: Option<EventType>, visit: Visitor<'_, E>) -> Result<(), Stop<E>> {
        if kind == Some(EventType::Whitespace) && self.previous.is_some_and(|(kind, _)| kind == EventType::Whitespace) {
            return Ok(());
        }
        let end = if kind.is_none() { self.pos } else { self.pos.saturating_sub(1) };
        self.end_previous(end, visit)?;
        self.previous = kind.map(|kind| (kind, end));
        Ok(())
    }

    fn end_previous<E>(&mut self, end: usize, visit: Visitor<'_, E>) -> Result<(), Stop<E>> {
        let Some((kind, begin)) = self.previous.take() else { return Ok(()) };
        visit(Item::Span { kind, begin, end, section: &self.name, ignore_case: self.ignore_case }).map_err(Stop::Span)
    }

    fn parse_value(&mut self) -> Option<Vec<u8>> {
        let mut value = Vec::new();
        let mut quoted = false;
        let mut comment = false;
        let mut trim_len = 0usize;
        loop {
            let byte = self.next_char();
            if byte == b'\n' {
                if quoted {
                    self.line -= 1;
                    return None;
                }
                if trim_len != 0 {
                    value.truncate(trim_len);
                }
                return Some(value);
            }
            if comment {
                continue;
            }
            if is_space(byte) && !quoted {
                if trim_len == 0 {
                    trim_len = value.len();
                }
                if !value.is_empty() {
                    value.push(byte);
                }
                continue;
            }
            if !quoted && (byte == b';' || byte == b'#') {
                comment = true;
                continue;
            }
            if trim_len != 0 {
                trim_len = 0;
            }
            if byte == b'\\' {
                let escaped = self.next_char();
                let decoded = match escaped {
                    b'\n' => continue,
                    b't' => b'\t',
                    b'b' => 0x08,
                    b'n' => b'\n',
                    b'\\' => b'\\',
                    b'"' => b'"',
                    _ => return None,
                };
                value.push(decoded);
                continue;
            }
            if byte == b'"' {
                quoted = !quoted;
                continue;
            }
            value.push(byte);
        }
    }

    fn get_value(&mut self) -> Option<Option<Vec<u8>>> {
        let mut byte;
        loop {
            byte = self.next_char();
            if self.eof {
                break;
            }
            if !is_key_char(byte) {
                break;
            }
            self.name.push(byte.to_ascii_lowercase());
        }
        while byte == b' ' || byte == b'\t' {
            byte = self.next_char();
        }
        match byte {
            b'\n' => Some(None),
            b'=' => self.parse_value().map(Some),
            _ => None,
        }
    }

    fn get_extended_base_var(&mut self, first: u8) -> Option<()> {
        self.ignore_case = false;
        let mut byte = first;
        loop {
            if byte == b'\n' {
                self.line -= 1;
                return None;
            }
            byte = self.next_char();
            if !is_space(byte) {
                break;
            }
        }
        if byte != b'"' {
            return None;
        }
        self.name.push(b'.');
        loop {
            let mut byte = self.next_char();
            if byte == b'\n' {
                self.line -= 1;
                return None;
            }
            if byte == b'"' {
                break;
            }
            if byte == b'\\' {
                byte = self.next_char();
                if byte == b'\n' {
                    self.line -= 1;
                    return None;
                }
            }
            self.name.push(byte);
        }
        if self.next_char() != b']' {
            return None;
        }
        Some(())
    }

    fn get_base_var(&mut self) -> Option<()> {
        self.ignore_case = true;
        loop {
            let byte = self.next_char();
            if self.eof {
                return None;
            }
            if byte == b']' {
                return Some(());
            }
            if is_space(byte) {
                return self.get_extended_base_var(byte);
            }
            if !is_key_char(byte) && byte != b'.' {
                return None;
            }
            self.name.push(byte.to_ascii_lowercase());
        }
    }

    fn parse_source<E>(&mut self, visit: Visitor<'_, E>) -> Result<(), Stop<E>> {
        let mut comment = false;
        let mut baselen = 0usize;
        let bom = [0xefu8, 0xbb, 0xbf];
        let mut bom_at = 0usize;
        let mut bom_done = false;
        loop {
            let byte = self.next_char();
            if !bom_done {
                if byte == bom[bom_at] {
                    bom_at += 1;
                    if bom_at == bom.len() {
                        bom_done = true;
                    }
                    continue;
                }
                if bom_at != 0 {
                    break;
                }
                bom_done = true;
            }
            if byte == b'\n' {
                if self.eof {
                    return self.start(None, visit);
                }
                self.start(Some(EventType::Whitespace), visit)?;
                comment = false;
                continue;
            }
            if comment {
                continue;
            }
            if is_space(byte) {
                self.start(Some(EventType::Whitespace), visit)?;
                continue;
            }
            if byte == b'#' || byte == b';' {
                self.start(Some(EventType::Comment), visit)?;
                comment = true;
                continue;
            }
            if byte == b'[' {
                self.start(Some(EventType::Section), visit)?;
                self.name.clear();
                if self.get_base_var().is_none() || self.name.is_empty() {
                    break;
                }
                self.name.push(b'.');
                baselen = self.name.len();
                continue;
            }
            if !byte.is_ascii_alphabetic() {
                break;
            }
            self.start(Some(EventType::Entry), visit)?;
            self.name.truncate(baselen);
            self.name.push(byte.to_ascii_lowercase());
            let Some(value) = self.get_value() else { break };
            let line = self.line - 1;
            let value = value.as_deref().map(until_nul);
            visit(Item::Entry { line, key: until_nul(&self.name), value }).map_err(|error| Stop::Entry(line, error))?;
        }
        self.end_previous(self.pos.saturating_sub(1), visit)?;
        Err(Stop::Syntax(self.line))
    }
}

/// One setting in a config text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextEntry {
    pub line: usize,
    /// `section.subsection.name`; only the subsection keeps its case.
    pub key: Vec<u8>,
    /// `None` for a name without `=`, which reads as true.
    pub value: Option<Vec<u8>>,
}

/// The settings in a config text, up to the first syntax error, and the line of that error if
/// there is one. Includes are not followed. Upstream `git_config_from_mem`.
pub fn parse_text(text: &[u8]) -> (Vec<TextEntry>, Option<usize>) {
    let mut entries = Vec::new();
    let result = parse::<Infallible>(text, &mut |item| {
        if let Item::Entry { line, key, value } = item {
            entries.push(TextEntry { line, key: key.to_vec(), value: value.map(<[u8]>::to_vec) });
        }
        Ok(())
    });
    let error = result.err().map(|stop| match stop {
        Stop::Syntax(line) => line,
        Stop::Entry(_, never) | Stop::Span(never) => match never {},
    });
    (entries, error)
}

/// Parses a whole config text, calling `visit` as it goes.
pub(crate) fn parse<E>(data: &[u8], visit: Visitor<'_, E>) -> Result<(), Stop<E>> {
    Parser::new(data).parse_source(visit)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(line: usize, key: &str, value: Option<&str>) -> TextEntry {
        TextEntry { line, key: key.into(), value: value.map(Into::into) }
    }

    fn spans(text: &[u8]) -> Vec<(EventType, usize, usize)> {
        let mut spans = Vec::new();
        parse::<Infallible>(text, &mut |item| {
            if let Item::Span { kind, begin, end, .. } = item {
                spans.push((kind, begin, end));
            }
            Ok(())
        })
        .unwrap();
        spans
    }

    #[test]
    fn text_yields_what_stands_before_the_first_error() {
        let (entries, error) = parse_text(b"\xef\xbb\xbf[a]\r\nb = 1 # x\r\n[A \"C\"] d\ne = \"open\nf = 2\n");
        assert_eq!(entries, [entry(2, "a.b", Some("1")), entry(3, "a.C.d", None)]);
        assert_eq!(error, Some(4));
        assert_eq!(parse_text(b""), (vec![], None));
        assert_eq!(parse_text(b"\xef\xbb[a]"), (vec![], Some(1)));
    }

    #[test]
    fn a_form_feed_is_part_of_a_value() {
        assert_eq!(parse_text(b"[a]\nb = x \x0c\n"), (vec![entry(2, "a.b", Some("x \x0c"))], None));
        assert_eq!(parse_text(b"[a]\n\x0c\n"), (vec![], Some(2)));
    }

    #[test]
    fn names_and_values_end_at_a_nul() {
        let (entries, error) = parse_text(b"[a]\nb = x\0y\nc = 1\n");
        assert_eq!(entries, [entry(2, "a.b", Some("x")), entry(3, "a.c", Some("1"))]);
        assert_eq!(error, None);
    }

    #[test]
    fn spans_join_blanks_and_cover_the_text() {
        use EventType::{Comment, Entry, Section, Whitespace};
        assert_eq!(
            spans(b"[a]\n\n  b = 1\n; c\n"),
            [(Section, 0, 3), (Whitespace, 3, 7), (Entry, 7, 13), (Comment, 13, 16), (Whitespace, 16, 17)]
        );
    }

    #[test]
    fn a_refused_setting_names_its_line() {
        let result = parse(b"[a]\nb\nc\n", &mut |item| match item {
            Item::Entry { key: b"a.c", .. } => Err("no"),
            _ => Ok(()),
        });
        assert_eq!(result, Err(Stop::Entry(3, "no")));
    }
}
