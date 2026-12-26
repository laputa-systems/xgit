//! Printing status lines with color, comment prefixes and path quoting.

use crate::path::relative_path;
use crate::quote;

use super::Status;

impl Status<'_> {
    /// The raw color escape for a slot, applying `want_color`.
    pub fn color_of(&self, slot: usize) -> Vec<u8> {
        self.color(slot)
    }

    pub fn color_normal(&self) -> Vec<u8> {
        Vec::new()
    }

    /// Upstream `status_vprintf`: writes text colored, adding the comment prefix at the start
    /// of every line when configured.
    pub fn status_vprintf(
        &self,
        out: &mut Vec<u8>,
        at_bol: bool,
        color: &[u8],
        text: &[u8],
        trail: Option<&[u8]>,
    ) {
        if text.is_empty() {
            let mut line = Vec::new();
            if self.display_comment_prefix {
                line.extend_from_slice(&self.comment_line);
                if trail.is_none() {
                    line.push(b' ');
                }
            }
            color_print(out, color, &line);
            if let Some(trail) = trail {
                out.extend_from_slice(trail);
            }
            return;
        }
        let mut at_bol = at_bol;
        let mut start = 0usize;
        while start < text.len() {
            let end = text[start..].iter().position(|&byte| byte == b'\n').map(|at| start + at);
            let line_end = end.unwrap_or(text.len());
            let line = &text[start..line_end];
            if at_bol && self.display_comment_prefix {
                out.extend_from_slice(&self.comment_line);
                if line.first().is_none_or(|&byte| byte != b'\n' && byte != b'\t') {
                    out.push(b' ');
                }
            }
            color_print(out, color, line);
            if end.is_some() {
                out.push(b'\n');
                at_bol = true;
                start = line_end + 1;
            } else {
                break;
            }
        }
        if let Some(trail) = trail {
            out.extend_from_slice(trail);
        }
    }

    pub fn status_printf(&self, out: &mut Vec<u8>, color: &[u8], text: &[u8]) {
        self.status_vprintf(out, true, color, text, None);
    }

    pub fn status_printf_ln(&self, out: &mut Vec<u8>, color: &[u8], text: &[u8]) {
        self.status_vprintf(out, true, color, text, Some(b"\n"));
    }

    pub fn status_printf_more(&self, out: &mut Vec<u8>, color: &[u8], text: &[u8]) {
        self.status_vprintf(out, false, color, text, None);
    }

    pub fn color_fprintf(&self, out: &mut Vec<u8>, color: &[u8], text: &[u8]) {
        color_print(out, color, text);
    }

    /// Upstream `quote_path` with `flags` zero or [`QUOTE_SP`].
    pub fn quote_path(&self, path: &[u8], flags: QuoteFlags) -> Vec<u8> {
        let relative = relative_path(path, self.prefix.as_deref().unwrap_or_default());
        let mut quoted = Vec::new();
        quote::quote_c_style(&relative, self.quote_path_fully, &mut quoted);
        let force_dq = flags.quote_sp && relative.contains(&b' ') && quoted.first() != Some(&b'"');
        if force_dq {
            let mut out = Vec::with_capacity(relative.len() + 2);
            out.push(b'"');
            out.extend_from_slice(&relative);
            out.push(b'"');
            out
        } else {
            quoted
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuoteFlags {
    pub quote_sp: bool,
}

pub const NO_QUOTE_FLAGS: QuoteFlags = QuoteFlags { quote_sp: false };
pub const QUOTE_SP: QuoteFlags = QuoteFlags { quote_sp: true };

pub fn color_print(out: &mut Vec<u8>, color: &[u8], text: &[u8]) {
    if !color.is_empty() {
        out.extend_from_slice(color);
    }
    out.extend_from_slice(text);
    if !color.is_empty() {
        out.extend_from_slice(b"\x1b[m");
    }
}

/// Width in Unicode columns; only used for labels and ASCII spacing.
pub fn utf8_width(text: &[u8]) -> usize {
    match std::str::from_utf8(text) {
        Ok(text) => {
            let mut width = 0usize;
            for ch in text.chars() {
                width += unicode_width(ch);
            }
            width
        }
        Err(_) => text.len(),
    }
}

fn unicode_width(ch: char) -> usize {
    let code = ch as u32;
    if code == 0 {
        return 0;
    }
    if code < 32 || (0x7f..0xa0).contains(&code) {
        return 0;
    }
    if is_wide(code) {
        2
    } else {
        1
    }
}

fn is_wide(code: u32) -> bool {
    matches!(code,
        0x1100..=0x115f | 0x2e80..=0x303e | 0x3041..=0x33ff | 0x3400..=0x4dbf
        | 0x4e00..=0x9fff | 0xa000..=0xa4cf | 0xac00..=0xd7a3 | 0xf900..=0xfaff
        | 0xfe10..=0xfe19 | 0xfe30..=0xfe6f | 0xff00..=0xff60 | 0xffe0..=0xffe6
        | 0x1f300..=0x1f64f | 0x1f900..=0x1f9ff | 0x20000..=0x2fffd | 0x30000..=0x3fffd)
}
