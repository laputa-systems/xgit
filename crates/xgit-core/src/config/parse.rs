//! One parser for config files: entries with their line numbers, and the event spans
//! upstream's writer uses to replace or remove text without disturbing anything else.
//!
//! Ported from the `git_parse_source` family in upstream `config.c`. Input is bytes and
//! CRLF is read as LF; `parse` reports the line number upstream complains about.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EventType {
    Whitespace,
    Comment,
    Section,
    Entry,
    Error,
    Eof,
}

#[derive(Clone, Debug)]
pub(crate) struct Event {
    pub kind: EventType,
    pub begin: usize,
    pub end: usize,
    pub subsection_case_sensitive: bool,
    pub section_name: Vec<u8>,
}

#[derive(Clone, Debug)]
pub(crate) struct ParsedEntry {
    pub line: usize,
    pub key: Vec<u8>,
    pub value: Option<Vec<u8>>,
}

pub(crate) struct Parsed {
    pub entries: Vec<ParsedEntry>,
    pub events: Vec<Event>,
}

fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

fn is_key_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'-'
}

struct Parser<'a> {
    data: &'a [u8],
    pos: usize,
    push: Option<u8>,
    eof: bool,
    line: usize,
    total_len: u64,
    subsection_case_sensitive: bool,
    last_section: Vec<u8>,
    events: Vec<Event>,
    previous: Option<(EventType, usize)>,
    entry_line: usize,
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
            subsection_case_sensitive: true,
            last_section: Vec::new(),
            events: Vec::new(),
            previous: None,
            entry_line: 1,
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
        match byte {
            None => {
                self.eof = true;
                self.line += 1;
                b'\n'
            }
            Some(b'\n') => {
                self.total_len = self.total_len.saturating_add(1);
                self.line += 1;
                b'\n'
            }
            Some(byte) => {
                self.total_len = self.total_len.saturating_add(1);
                byte
            }
        }
    }

    fn do_event(&mut self, kind: EventType) {
        let offset = if kind == EventType::Eof {
            self.pos
        } else {
            self.pos.saturating_sub(1)
        };
        if let Some((previous, begin)) = self.previous {
            self.events.push(Event {
                kind: previous,
                begin,
                end: offset,
                subsection_case_sensitive: self.subsection_case_sensitive,
                section_name: if previous == EventType::Section {
                    self.last_section.clone()
                } else {
                    Vec::new()
                },
            });
        }
        self.previous = Some((kind, offset));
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

    fn get_value(&mut self, name: &mut Vec<u8>) -> Option<Option<Vec<u8>>> {
        let mut byte;
        loop {
            byte = self.next_char();
            if self.eof {
                break;
            }
            if !is_key_char(byte) {
                break;
            }
            name.push(byte.to_ascii_lowercase());
        }
        while byte == b' ' || byte == b'\t' {
            byte = self.next_char();
        }
        let value = if byte != b'\n' {
            if byte != b'=' {
                return None;
            }
            Some(self.parse_value()?)
        } else {
            None
        };
        self.line -= 1;
        self.entry_line = self.line;
        self.line += 1;
        Some(value)
    }

    fn get_extended_base_var(&mut self, name: &mut Vec<u8>, first: u8) -> Option<()> {
        self.subsection_case_sensitive = false;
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
        name.push(b'.');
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
            name.push(byte);
        }
        if self.next_char() != b']' {
            return None;
        }
        Some(())
    }

    fn get_base_var(&mut self, name: &mut Vec<u8>) -> Option<()> {
        self.subsection_case_sensitive = true;
        loop {
            let byte = self.next_char();
            if self.eof {
                return None;
            }
            if byte == b']' {
                return Some(());
            }
            if is_space(byte) {
                return self.get_extended_base_var(name, byte);
            }
            if !is_key_char(byte) && byte != b'.' {
                return None;
            }
            name.push(byte.to_ascii_lowercase());
        }
    }

    fn parse_source(&mut self, data: &'a [u8]) -> Result<Parsed, usize> {
        let mut entries = Vec::new();
        let mut comment = false;
        let mut name = Vec::new();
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
                    self.do_event(EventType::Eof);
                    return Ok(Parsed { entries, events: std::mem::take(&mut self.events) });
                }
                self.do_event(EventType::Whitespace);
                comment = false;
                continue;
            }
            if comment {
                continue;
            }
            if is_space(byte) {
                self.do_event(EventType::Whitespace);
                continue;
            }
            if byte == b'#' || byte == b';' {
                self.do_event(EventType::Comment);
                comment = true;
                continue;
            }
            if byte == b'[' {
                self.do_event(EventType::Section);
                name.clear();
                if self.get_base_var(&mut name).is_none() || name.is_empty() {
                    break;
                }
                name.push(b'.');
                self.last_section = name.clone();
                baselen = name.len();
                continue;
            }
            if !byte.is_ascii_alphabetic() {
                break;
            }
            self.do_event(EventType::Entry);
            name.truncate(baselen);
            name.push(byte.to_ascii_lowercase());
            let Some(value) = self.get_value(&mut name) else { break };
            entries.push(ParsedEntry { line: self.entry_line, key: name.clone(), value });
        }
        self.do_event(EventType::Error);
        let _ = data;
        Err(self.line)
    }
}

/// Parses a whole config text. On failure the error is the line number to report.
pub(crate) fn parse(data: &[u8]) -> Result<Parsed, usize> {
    Parser::new(data).parse_source(data)
}
