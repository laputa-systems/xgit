use crate::quote;

/// Display columns of a path as upstream `utf8_strwidth` counts them.
pub fn display_width(text: &[u8]) -> usize {
    let Ok(text) = std::str::from_utf8(text) else { return text.len() };
    let mut width = 0usize;
    for ch in text.chars() {
        let code = ch as u32;
        if code == 0 || code < 32 || (0x7f..0xa0).contains(&code) {
            continue;
        }
        width += if is_wide(code) { 2 } else { 1 };
    }
    width
}

fn is_wide(code: u32) -> bool {
    matches!(code,
        0x1100..=0x115f | 0x2e80..=0x303e | 0x3041..=0x33ff | 0x3400..=0x4dbf
        | 0x4e00..=0x9fff | 0xa000..=0xa4cf | 0xac00..=0xd7a3 | 0xf900..=0xfaff
        | 0xfe10..=0xfe19 | 0xfe30..=0xfe6f | 0xff00..=0xff60 | 0xffe0..=0xffe6
        | 0x1f300..=0x1f64f | 0x1f900..=0x1f9ff | 0x20000..=0x2fffd | 0x30000..=0x3fffd)
}

/// Upstream `quote_path` with no prefix: the path, quoted when needed.
pub fn quote_path(path: &[u8], quote_path_fully: bool) -> Vec<u8> {
    let mut out = Vec::new();
    quote::quote_c_style(path, quote_path_fully, &mut out);
    out
}

/// Upstream `write_name_quoted`: quoted when a non-NUL terminator follows.
pub fn write_name_quoted(text: &[u8], terminator: u8, quote_path_fully: bool, out: &mut Vec<u8>) {
    if terminator != 0 {
        quote::quote_c_style(text, quote_path_fully, out);
    } else {
        out.extend_from_slice(text);
    }
    out.push(terminator);
}
