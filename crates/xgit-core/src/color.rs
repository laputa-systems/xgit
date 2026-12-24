//! Git color values: names, numbers, RGB, attributes, and the ANSI escapes they print.
//!
//! Ported from upstream `color.c`, including the exact byte sequence for any combination
//! of reset, foreground, background and attributes.

use crate::Result;
use crate::config::Entry;
use crate::environment::Environment;

/// When to print colors, as settings and `--color` say it. Upstream `enum git_colorbool`,
/// whose unknown value is `None` here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorBool {
    Never,
    Always,
    Auto,
}

impl ColorBool {
    pub fn from_name(name: &[u8]) -> Option<Self> {
        if name.eq_ignore_ascii_case(b"never") {
            Some(Self::Never)
        } else if name.eq_ignore_ascii_case(b"always") {
            Some(Self::Always)
        } else if name.eq_ignore_ascii_case(b"auto") {
            Some(Self::Auto)
        } else {
            None
        }
    }

    /// A name or a boolean. Upstream `git_config_colorbool`.
    pub fn from_entry(entry: &Entry) -> Result<Self> {
        if let Some(named) = entry.value.as_deref().and_then(Self::from_name) {
            return Ok(named);
        }
        Ok(if entry.flag()? { Self::Auto } else { Self::Never })
    }

    /// Whether standard output gets colors. Upstream `want_color`, for a command that has not
    /// read `color.pager`.
    pub fn wants_color(self, environment: &Environment, stdout_is_terminal: bool) -> Result<bool> {
        Ok(match self {
            Self::Never => false,
            Self::Always => true,
            Self::Auto => {
                let is_dumb = environment.get("TERM").is_none_or(|term| term == "dumb");
                (stdout_is_terminal || environment.flag("GIT_PAGER_IN_USE", false)?) && !is_dumb
            }
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Unspecified,
    Normal,
    Ansi(u8),
    Color256(u8),
    Rgb(u8, u8, u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Color {
    kind: Kind,
}

impl Color {
    const UNSPECIFIED: Self = Self { kind: Kind::Unspecified };

    fn is_empty(self) -> bool {
        matches!(self.kind, Kind::Unspecified | Kind::Normal)
    }

    fn output(self, out: &mut Vec<u8>, background: bool) {
        let offset = if background { 10 } else { 0 };
        match self.kind {
            Kind::Unspecified | Kind::Normal => {}
            Kind::Ansi(value) => out.extend_from_slice((u16::from(value) + offset).to_string().as_bytes()),
            Kind::Color256(value) => {
                out.extend_from_slice(format!("{};5;{}", 38 + offset, value).as_bytes());
            }
            Kind::Rgb(red, green, blue) => {
                out.extend_from_slice(format!("{};2;{};{};{}", 38 + offset, red, green, blue).as_bytes());
            }
        }
    }
}

const COLOR_NAMES: [&[u8]; 8] =
    [b"black", b"red", b"green", b"yellow", b"blue", b"magenta", b"cyan", b"white"];

/// `whitespace` as C `isspace` defines it.
fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn parse_ansi_color(word: &[u8]) -> Option<Kind> {
    let mut color_offset = 30u8;
    let mut name = word;
    if name.eq_ignore_ascii_case(b"default") {
        return Some(Kind::Ansi(9 + color_offset));
    }
    if name.len() >= 6 && name[..6].eq_ignore_ascii_case(b"bright") {
        color_offset = 90;
        name = &name[6..];
    }
    for (index, color) in COLOR_NAMES.iter().enumerate() {
        if name.eq_ignore_ascii_case(color) {
            return Some(Kind::Ansi(index as u8 + color_offset));
        }
    }
    None
}

fn parse_color(word: &[u8]) -> Option<Kind> {
    if word.eq_ignore_ascii_case(b"normal") {
        return Some(Kind::Normal);
    }
    if (word.len() == 7 || word.len() == 4) && word[0] == b'#' {
        let width = if word.len() == 7 { 2 } else { 1 };
        let mut at = 1;
        let mut channels = [0u8; 3];
        for channel in &mut channels {
            if width == 2 {
                let hi = hex_value(word[at])?;
                let lo = hex_value(word[at + 1])?;
                *channel = (hi << 4) | lo;
                at += 2;
            } else {
                let value = hex_value(word[at])?;
                *channel = (value << 4) | value;
                at += 1;
            }
        }
        return Some(Kind::Rgb(channels[0], channels[1], channels[2]));
    }
    if let Some(kind) = parse_ansi_color(word) {
        return Some(kind);
    }
    let text = std::str::from_utf8(word).ok()?;
    if text.is_empty() {
        return None;
    }
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let value: i64 = text.parse().ok()?;
    if value < -1 {
        return None;
    }
    if value < 0 {
        return Some(Kind::Normal);
    }
    if value < 8 {
        Some(Kind::Ansi(value as u8 + 30))
    } else if value < 16 {
        Some(Kind::Ansi(value as u8 - 8 + 90))
    } else if value < 256 {
        Some(Kind::Color256(value as u8))
    } else {
        None
    }
}

fn parse_attr(word: &[u8]) -> Option<u32> {
    let attrs: [(&[u8], u32, u32); 7] = [
        (b"bold", 1, 22),
        (b"dim", 2, 22),
        (b"italic", 3, 23),
        (b"ul", 4, 24),
        (b"blink", 5, 25),
        (b"reverse", 7, 27),
        (b"strike", 9, 29),
    ];
    let mut negate = false;
    let mut name = word;
    if name.starts_with(b"no") {
        name = &name[2..];
        if name.starts_with(b"-") {
            name = &name[1..];
        }
        negate = true;
    }
    for (attr, value, negative) in attrs {
        if name == attr {
            return Some(if negate { negative } else { value });
        }
    }
    None
}

/// Parses a color specification into the ANSI escape sequence Git prints. `None` is an
/// invalid specification.
pub fn parse(value: &[u8]) -> Option<Vec<u8>> {
    let mut at = 0;
    while at < value.len() && is_space(value[at]) {
        at += 1;
    }
    if at == value.len() {
        return Some(Vec::new());
    }
    let mut has_reset = false;
    let mut attrs: u32 = 0;
    let mut fg = Color::UNSPECIFIED;
    let mut bg = Color::UNSPECIFIED;
    while at < value.len() {
        let start = at;
        while at < value.len() && !is_space(value[at]) {
            at += 1;
        }
        let word = &value[start..at];
        while at < value.len() && is_space(value[at]) {
            at += 1;
        }
        if word.eq_ignore_ascii_case(b"reset") {
            has_reset = true;
            continue;
        }
        if let Some(kind) = parse_color(word) {
            if fg.kind == Kind::Unspecified {
                fg = Color { kind };
                continue;
            }
            if bg.kind == Kind::Unspecified {
                bg = Color { kind };
                continue;
            }
            return None;
        }
        let attr = parse_attr(word).filter(|&attr| attr < 32)?;
        attrs |= 1 << attr;
    }
    let mut out = Vec::new();
    if has_reset || attrs != 0 || !fg.is_empty() || !bg.is_empty() {
        out.extend_from_slice(b"\x1b[");
        let mut sep = 0usize;
        if has_reset {
            sep += 1;
        }
        let mut index = 0u8;
        let mut remaining = attrs;
        while remaining != 0 {
            let bit = 1u32 << index;
            index += 1;
            if remaining & bit == 0 {
                continue;
            }
            remaining &= !bit;
            if sep > 0 {
                out.push(b';');
            }
            sep += 1;
            out.extend_from_slice((index - 1).to_string().as_bytes());
        }
        if !fg.is_empty() {
            if sep > 0 {
                out.push(b';');
            }
            sep += 1;
            fg.output(&mut out, false);
        }
        if !bg.is_empty() {
            if sep > 0 {
                out.push(b';');
            }
            bg.output(&mut out, true);
        }
        out.push(b'm');
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(spec: &str) -> Option<String> {
        let esc = b"\x1b";
        parse(spec.as_bytes()).map(|bytes| {
            let text = String::from_utf8(bytes).expect("ascii");
            text.replace(std::str::from_utf8(esc).expect("ascii"), "<ESC>")
        })
    }

    #[test]
    fn attributes_colors_and_reset_print_like_git() {
        assert_eq!(render("reset").as_deref(), Some("<ESC>[m"));
        assert_eq!(render("").as_deref(), Some(""));
        assert_eq!(render("bold red").as_deref(), Some("<ESC>[1;31m"));
        assert_eq!(render("brightred").as_deref(), Some("<ESC>[91m"));
        assert_eq!(render("green brightblue").as_deref(), Some("<ESC>[32;104m"));
        assert_eq!(render("ul blue red").as_deref(), Some("<ESC>[4;34;41m"));
        assert_eq!(render("reset blue bold").as_deref(), Some("<ESC>[;1;34m"));
        assert_eq!(render("nobold nodim noul noblink noreverse").as_deref(), Some("<ESC>[22;24;25;27m"));
        assert_eq!(render("no-bold no-blink").as_deref(), Some("<ESC>[22;25m"));
        assert_eq!(render("254 255 bold").as_deref(), Some("<ESC>[1;38;5;254;48;5;255m"));
        assert_eq!(render("#ff00ff #0f0").as_deref(), Some("<ESC>[38;2;255;0;255;48;2;0;255;0m"));
        assert_eq!(render("default").as_deref(), Some("<ESC>[39m"));
        assert_eq!(render("normal default").as_deref(), Some("<ESC>[49m"));
        assert_eq!(render("default default no-reverse bold").as_deref(), Some("<ESC>[1;27;39;49m"));
        assert_eq!(render("normal black").as_deref(), Some("<ESC>[40m"));
        assert_eq!(render("-1 black").as_deref(), Some("<ESC>[40m"));
    }

    #[test]
    fn invalid_specifications_are_refused() {
        for spec in [
            "-2", "256", "3X", "redX", "dimX", "#x23456", "#1x3456", "#12x456", "#123x56",
            "#1234x6", "#12345x", "#x23", "#1x3", "#12x", "#1", "#23", "#789a", "#bcdef",
            "#1234567",
        ] {
            assert_eq!(parse(spec.as_bytes()), None, "{spec}");
        }
    }

    #[test]
    fn colorbool_reads_names_and_booleans() {
        let read = |value: Option<&str>| {
            let mut environment = Environment::default();
            environment.set("GIT_CONFIG_NOSYSTEM", "1");
            environment.push_config(b"color.ui", value.map(str::as_bytes));
            let config = crate::config::Config::load(&environment, None).unwrap();
            ColorBool::from_entry(config.get("color.ui").unwrap())
        };
        assert_eq!(read(Some("never")).unwrap(), ColorBool::Never);
        assert_eq!(read(Some("ALWAYS")).unwrap(), ColorBool::Always);
        assert_eq!(read(Some("auto")).unwrap(), ColorBool::Auto);
        assert_eq!(read(None).unwrap(), ColorBool::Auto);
        assert_eq!(read(Some("false")).unwrap(), ColorBool::Never);
        assert!(read(Some("maybe")).is_err());
    }
}
