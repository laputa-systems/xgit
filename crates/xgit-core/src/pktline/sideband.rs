//! Remote sideband messages: line display, keyword coloring, control-sequence policy and
//! URL-matched configuration. Ported from upstream `sideband.c`.

use std::cmp::Ordering;
use std::ffi::OsStr;
use std::io::{IsTerminal as _, Write};

use crate::color::{self, ColorBool};
use crate::config::{Config, split_key};
use crate::ctype::is_space;
use crate::environment::Environment;
use crate::url::{
    UrlMatchItem, compare_matches, match_urls, url_normalize, url_normalize_pattern,
};
use crate::{Error, Result};

const NO_CONTROL_CHARACTERS: u8 = 0;
const ANSI_COLOR_SEQUENCES: u8 = 1 << 0;
const ANSI_CURSOR_MOVEMENTS: u8 = 1 << 1;
const ANSI_ERASE: u8 = 1 << 2;
const ALL_CONTROL_CHARACTERS: u8 = 1 << 3;
const DEFAULT_ANSI_SEQUENCES: u8 = ANSI_COLOR_SEQUENCES;

const DISPLAY_PREFIX: &[u8] = b"remote: ";
const ANSI_PREFIX: &[u8] = b"\x1b[Kremote: ";
const DUMB_SUFFIX: &[u8] = b"        ";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ControlCharacters(u8);

impl ControlCharacters {
    fn allows_ansi(self) -> bool {
        self.0 != NO_CONTROL_CHARACTERS
    }

    fn allows(self, mask: u8) -> bool {
        self.0 & mask != 0
    }
}

fn skip_prefix_in_csv(value: &[u8], at: usize, prefix: &[u8]) -> Option<usize> {
    let rest = value.get(at..)?;
    if !rest.starts_with(prefix) {
        return None;
    }
    let after = at + prefix.len();
    if after < value.len() && value[after] != b',' {
        return None;
    }
    Some(if after < value.len() { after + 1 } else { after })
}

fn warn_unrecognized(token: &[u8]) {
    let mut line = b"warning: unrecognized value for 'sideband.allowcontrolcharacters': '".to_vec();
    line.extend_from_slice(token);
    line.extend_from_slice(b"'\n");
    let _ = std::io::stderr().lock().write_all(&line);
}

fn parse_control_value(allow: &mut u8, value: Option<&[u8]>, warn: bool) {
    let boolean = match value {
        None => Some(true),
        Some(value) => crate::config::parse_bool(value),
    };
    match boolean {
        Some(false) => {
            *allow = NO_CONTROL_CHARACTERS;
            return;
        }
        Some(true) => {
            *allow = ALL_CONTROL_CHARACTERS;
            return;
        }
        None => {}
    }
    let Some(value) = value else { return };
    *allow = NO_CONTROL_CHARACTERS;
    let mut at = 0usize;
    while at < value.len() {
        if let Some(next) = skip_prefix_in_csv(value, at, b"color") {
            *allow |= ANSI_COLOR_SEQUENCES;
            at = next;
        } else if let Some(next) = skip_prefix_in_csv(value, at, b"cursor") {
            *allow |= ANSI_CURSOR_MOVEMENTS;
            at = next;
        } else if let Some(next) = skip_prefix_in_csv(value, at, b"erase") {
            *allow |= ANSI_ERASE;
            at = next;
        } else if let Some(next) = skip_prefix_in_csv(value, at, b"true") {
            *allow = ALL_CONTROL_CHARACTERS;
            at = next;
        } else if let Some(next) = skip_prefix_in_csv(value, at, b"false") {
            *allow = NO_CONTROL_CHARACTERS;
            at = next;
        } else {
            let end = value[at..]
                .iter()
                .position(|&byte| byte == b',')
                .map_or(value.len(), |offset| at + offset);
            if warn {
                warn_unrecognized(&value[at..end]);
            }
            at = if end < value.len() { end + 1 } else { end };
        }
    }
}

fn control_characters(config: &Config, url: Option<&[u8]>, warn: bool) -> ControlCharacters {
    let normalized = url.and_then(|url| url_normalize(url).ok());
    let mut selected: Option<u8> = None;
    let mut best = UrlMatchItem::default();
    for entry in config.entries() {
        let Some((subsection, name)) = split_key(&entry.key, "sideband") else { continue };
        if name != b"allowcontrolcharacters" {
            continue;
        }
        let specificity = match subsection {
            None => UrlMatchItem::default(),
            Some(pattern) => {
                let Ok(pattern) = url_normalize_pattern(pattern) else { continue };
                let Some(normalized) = normalized.as_ref() else { continue };
                let Some(item) = match_urls(normalized, &pattern) else { continue };
                item
            }
        };
        if selected.is_some() && compare_matches(&specificity, &best) == Ordering::Less {
            continue;
        }
        let mut parsed = NO_CONTROL_CHARACTERS;
        parse_control_value(&mut parsed, entry.value.as_deref(), warn);
        selected = Some(parsed);
        best = specificity;
    }
    ControlCharacters(selected.unwrap_or(DEFAULT_ANSI_SEQUENCES))
}

/// Applies `sideband.<url>.allowControlCharacters` as upstream `sideband_apply_url_config`
/// does when a transport is created, warning about values it skips.
pub(crate) fn apply_url_config(config: &Config, url: &[u8]) {
    let _ = control_characters(config, Some(url), true);
}

fn final_color_bool(config: &Config, key: &[u8]) -> Result<Option<ColorBool>> {
    let mut chosen = None;
    for entry in config.entries() {
        if entry.key == key {
            chosen = Some(ColorBool::from_entry(entry)?);
        }
    }
    Ok(chosen)
}

fn terminal_is_dumb(environment: &Environment) -> bool {
    match environment.get("TERM") {
        None => true,
        Some(term) => term == OsStr::new("dumb"),
    }
}

fn put(out: &mut dyn Write, bytes: &[u8]) -> Result<()> {
    out.write_all(bytes)
        .map_err(|error| Error::fatal(format!("write failure: {}", crate::error::errno_text(&error))))
}

/// Upstream `maybe_colorize_sideband` and `strbuf_add_sanitized`.
#[derive(Debug)]
struct Styles {
    colored: bool,
    control: ControlCharacters,
    reset: Vec<u8>,
    /// `(keyword, color)` in upstream's order: hint, warning, success, error.
    keywords: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Styles {
    fn maybe_colorize(&self, src: &[u8], out: &mut Vec<u8>) {
        if !self.colored {
            self.sanitize(src, out);
            return;
        }
        let mut at = 0usize;
        while at < src.len() && is_space(src[at]) {
            out.push(src[at]);
            at += 1;
        }
        for (keyword, color) in &self.keywords {
            let rest = &src[at..];
            if rest.len() >= keyword.len()
                && rest[..keyword.len()].eq_ignore_ascii_case(keyword)
                && (rest.len() == keyword.len() || !rest[keyword.len()].is_ascii_alphanumeric())
            {
                out.extend_from_slice(color);
                out.extend_from_slice(&rest[..keyword.len()]);
                out.extend_from_slice(&self.reset);
                at += keyword.len();
                break;
            }
        }
        self.sanitize(&src[at..], out);
    }

    fn sanitize(&self, src: &[u8], out: &mut Vec<u8>) {
        if self.control.allows(ALL_CONTROL_CHARACTERS) {
            out.extend_from_slice(src);
            return;
        }
        let mut at = 0usize;
        while at < src.len() {
            let byte = src[at];
            if byte == 0 {
                break;
            }
            if !byte.is_ascii_control() || byte == b'\t' || byte == b'\n' {
                out.push(byte);
                at += 1;
            } else if self.control.allows_ansi()
                && let Some(length) = self.ansi_sequence(&src[at..])
            {
                out.extend_from_slice(&src[at..at + length]);
                at += length;
            } else {
                out.push(b'^');
                out.push(if byte == 0x7f { b'?' } else { 0x40 + byte });
                at += 1;
            }
        }
    }

    fn ansi_sequence(&self, text: &[u8]) -> Option<usize> {
        if text.len() < 3 || text[0] != 0x1b || text[1] != b'[' {
            return None;
        }
        for (offset, &byte) in text[2..].iter().enumerate() {
            if (self.control.allows(ANSI_COLOR_SEQUENCES) && byte == b'm')
                || (self.control.allows(ANSI_CURSOR_MOVEMENTS) && b"ABCDEFGHf".contains(&byte))
                || (self.control.allows(ANSI_ERASE) && b"JKMPX".contains(&byte))
            {
                return Some(offset + 3);
            }
            if !(byte.is_ascii_digit() || byte == b':' || byte == b';') {
                break;
            }
        }
        None
    }
}

/// Upstream `demultiplex_sideband` display state for band 2 messages.
#[derive(Debug)]
pub(crate) struct SidebandDisplay {
    prefix: Vec<u8>,
    suffix: Vec<u8>,
    styles: Styles,
}

impl SidebandDisplay {
    /// Builds the display from color settings and the sideband control-sequence policy.
    ///
    /// # Errors
    ///
    /// Returns the error for an invalid color setting or an unvalued keyword color.
    pub(crate) fn new(config: &Config, environment: &Environment, url: Option<&[u8]>) -> Result<Self> {
        let when = match final_color_bool(config, b"color.remote")? {
            Some(when) => when,
            None => final_color_bool(config, b"color.ui")?.unwrap_or(ColorBool::Auto),
        };
        let tty = std::io::stderr().is_terminal() && !terminal_is_dumb(environment);
        let colored = match when {
            ColorBool::Never => false,
            ColorBool::Always => true,
            ColorBool::Auto => tty,
        };
        let mut keywords: Vec<(Vec<u8>, Vec<u8>)> = vec![
            (b"hint".to_vec(), color::parse(b"yellow").unwrap_or_default()),
            (b"warning".to_vec(), color::parse(b"bold yellow").unwrap_or_default()),
            (b"success".to_vec(), color::parse(b"bold green").unwrap_or_default()),
            (b"error".to_vec(), color::parse(b"bold red").unwrap_or_default()),
        ];
        for (keyword, value) in &mut keywords {
            let mut key = b"color.remote.".to_vec();
            key.extend_from_slice(keyword);
            let mut chosen: Option<&[u8]> = None;
            for entry in config.entries() {
                if entry.key == key {
                    chosen = Some(entry.string()?);
                }
            }
            if let Some(value_bytes) = chosen
                && let Some(parsed) = color::parse(value_bytes)
            {
                *value = parsed;
            }
        }
        let (prefix, suffix) = if tty {
            (ANSI_PREFIX.to_vec(), Vec::new())
        } else {
            (DISPLAY_PREFIX.to_vec(), DUMB_SUFFIX.to_vec())
        };
        Ok(Self {
            prefix,
            suffix,
            styles: Styles {
                colored,
                control: control_characters(config, url, false),
                reset: color::parse(b"reset").unwrap_or_default(),
                keywords,
            },
        })
    }

    /// Displays one band 2 packet payload, completing lines through `scratch` and writing
    /// each finished line to `out`.
    ///
    /// # Errors
    ///
    /// Fails if writing a finished line to `out` fails.
    pub(crate) fn show_band2(&self, payload: &[u8], scratch: &mut Vec<u8>, out: &mut dyn Write) -> Result<()> {
        let mut at = 0usize;
        while let Some(offset) = payload[at..].iter().position(|&byte| byte == b'\n' || byte == b'\r') {
            let brk = at + offset;
            let linelen = brk - at;
            if !scratch.is_empty() && linelen == 0 {
                scratch.extend_from_slice(&self.suffix);
            }
            if scratch.is_empty() {
                scratch.extend_from_slice(&self.prefix);
            }
            if linelen > 0 {
                self.styles.maybe_colorize(&payload[at..brk], scratch);
                scratch.extend_from_slice(&self.suffix);
            }
            scratch.push(payload[brk]);
            put(out, scratch)?;
            scratch.clear();
            at = brk + 1;
        }
        if at < payload.len() {
            if scratch.is_empty() {
                scratch.extend_from_slice(&self.prefix);
            }
            self.styles.maybe_colorize(&payload[at..], scratch);
        }
        Ok(())
    }

    /// Writes an unfinished trailing line, as upstream `demultiplex_sideband` does when a
    /// sideband stream ends.
    ///
    /// # Errors
    ///
    /// Fails if writing the trailing line to `out` fails.
    pub(crate) fn finish(&self, scratch: &mut Vec<u8>, out: &mut dyn Write) -> Result<()> {
        if !scratch.is_empty() {
            scratch.push(b'\n');
            put(out, scratch)?;
            scratch.clear();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(pairs: &[(&str, Option<&str>)]) -> Config {
        let mut environment = Environment::default();
        environment.set("GIT_CONFIG_NOSYSTEM", "1");
        for (key, value) in pairs {
            environment.push_config(key.as_bytes(), value.map(str::as_bytes));
        }
        Config::load(&environment, None).expect("config loads")
    }

    #[test]
    fn control_characters_follow_keywords_and_booleans() {
        let read = |value: Option<&str>| {
            control_characters(&config(&[("sideband.allowControlCharacters", value)]), None, false)
        };
        assert_eq!(read(None), ControlCharacters(ALL_CONTROL_CHARACTERS));
        assert_eq!(read(Some("false")), ControlCharacters(NO_CONTROL_CHARACTERS));
        assert_eq!(read(Some("color")), ControlCharacters(ANSI_COLOR_SEQUENCES));
        assert_eq!(
            read(Some("erase,cursor,color")),
            ControlCharacters(ANSI_COLOR_SEQUENCES | ANSI_CURSOR_MOVEMENTS | ANSI_ERASE)
        );
        assert_eq!(read(Some("bogus,erase")), ControlCharacters(ANSI_ERASE));
        assert_eq!(
            control_characters(&config(&[]), None, false),
            ControlCharacters(DEFAULT_ANSI_SEQUENCES)
        );
    }

    #[test]
    fn control_characters_match_the_most_specific_url() {
        let entries = config(&[
            ("sideband.allowControlCharacters", Some("color")),
            ("sideband.file://.allowControlCharacters", Some("true")),
            ("sideband.file://example.com/.allowControlCharacters", Some("erase")),
        ]);
        assert_eq!(
            control_characters(&entries, Some(b"file://example.com/repo"), false),
            ControlCharacters(ANSI_ERASE)
        );
        assert_eq!(
            control_characters(&entries, Some(b"file:///tmp/repo"), false),
            ControlCharacters(ALL_CONTROL_CHARACTERS)
        );
        assert_eq!(
            control_characters(&entries, Some(b"."), false),
            ControlCharacters(ANSI_COLOR_SEQUENCES)
        );
    }

    #[test]
    fn display_sanitizes_by_policy_and_colorizes_keywords() {
        let display = SidebandDisplay::new(&config(&[("color.remote", Some("always"))]), &Environment::default(), None)
            .expect("display");
        let mut scratch = Vec::new();
        let mut out = Vec::new();
        display
            .show_band2(b"error: \x1b[31mread\x1b[m?\x07\n", &mut scratch, &mut out)
            .expect("show");
        assert_eq!(
            out,
            b"remote: \x1b[1;31merror\x1b[m: \x1b[31mread\x1b[m?^G        \n"
        );

        let display = SidebandDisplay::new(
            &config(&[("sideband.allowControlCharacters", Some("false"))]),
            &Environment::default(),
            None,
        )
        .expect("display");
        let mut scratch = Vec::new();
        let mut out = Vec::new();
        display.show_band2(b"error: \x1b[31mread\x07", &mut scratch, &mut out).expect("show");
        display.finish(&mut scratch, &mut out).expect("finish");
        assert_eq!(out, b"remote: error: ^[[31mread^G\n");
    }
}
