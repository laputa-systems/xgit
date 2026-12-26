//! UTF-8 width and wrapping helpers from upstream `utf8.c`.

use crate::ctype::is_space;

/// Length of an ANSI color sequence at the start of `data`, or zero.
pub fn display_mode_esc_sequence_len_counted(data: &[u8]) -> usize {
    if data.first() != Some(&0x1b) || data.get(1) != Some(&b'[') {
        return 0;
    }
    let mut at = 2usize;
    while at < data.len() && (data[at].is_ascii_digit() || data[at] == b';') {
        at += 1;
    }
    if data.get(at) != Some(&b'm') {
        return 0;
    }
    at + 1
}

/// Maps one byte sequence to a code point, following `pick_one_utf8_char`.
/// Returns `None` for malformed input and the number of bytes consumed.
fn pick_one_utf8_char(data: &[u8]) -> Option<(u32, usize)> {
    let first = *data.first()?;
    if first < 0x80 {
        return Some((u32::from(first), 1));
    }
    let mut extra = 0usize;
    let mut value = u32::from(first);
    while value & 0x40 != 0 {
        value = value.wrapping_shl(1);
        extra += 1;
    }
    let _ = value;
    if !(1..=3).contains(&extra) || 1 + extra > data.len() {
        return None;
    }
    for &byte in &data[1..1 + extra] {
        if byte & 0xc0 != 0x80 {
            return None;
        }
    }
    let mut direct = u32::from(first & (0x7f >> extra.max(1)));
    for &byte in &data[1..1 + extra] {
        direct = (direct << 6) | u32::from(byte & 0x3f);
    }
    // Reject overlong encodings and surrogates as Git's utf8_width does not, but keep
    // well-formed text exact.
    Some((direct, 1 + extra))
}

fn combining(codepoint: u32) -> bool {
    matches!(
        codepoint,
        0x0300..=0x036f
            | 0x0483..=0x0489
            | 0x0591..=0x05bd
            | 0x05bf
            | 0x05c1..=0x05c2
            | 0x05c4..=0x05c5
            | 0x05c7
            | 0x0610..=0x061a
            | 0x064b..=0x065f
            | 0x0670
            | 0x06d6..=0x06dc
            | 0x06df..=0x06e4
            | 0x06e7..=0x06e8
            | 0x06ea..=0x06ed
            | 0x0711
            | 0x0730..=0x074a
            | 0x07a6..=0x07b0
            | 0x07eb..=0x07f3
            | 0x0816..=0x0819
            | 0x081b..=0x0823
            | 0x0825..=0x0827
            | 0x0829..=0x082d
            | 0x0859..=0x085b
            | 0x08e3..=0x0902
            | 0x093a
            | 0x093c
            | 0x0941..=0x0948
            | 0x094d
            | 0x0951..=0x0957
            | 0x0962..=0x0963
            | 0x0981
            | 0x09bc
            | 0x09c1..=0x09c4
            | 0x09cd
            | 0x09e2..=0x09e3
            | 0x0a01..=0x0a02
            | 0x0a3c
            | 0x0a41..=0x0a42
            | 0x0a47..=0x0a48
            | 0x0a4b..=0x0a4d
            | 0x0a51
            | 0x0a70..=0x0a71
            | 0x0a75
            | 0x0a81..=0x0a82
            | 0x0abc
            | 0x0ac1..=0x0ac5
            | 0x0ac7..=0x0ac8
            | 0x0acd
            | 0x0ae2..=0x0ae3
            | 0x0b01
            | 0x0b3c
            | 0x0b3f
            | 0x0b41..=0x0b44
            | 0x0b4d
            | 0x0b56
            | 0x0b62..=0x0b63
            | 0x0b82
            | 0x0bc0
            | 0x0bcd
            | 0x0c00
            | 0x0c3e..=0x0c40
            | 0x0c46..=0x0c48
            | 0x0c4a..=0x0c4d
            | 0x0c55..=0x0c56
            | 0x0c62..=0x0c63
            | 0x0c81
            | 0x0cbc
            | 0x0cbf
            | 0x0cc6
            | 0x0ccc..=0x0ccd
            | 0x0ce2..=0x0ce3
            | 0x0d01
            | 0x0d41..=0x0d44
            | 0x0d4d
            | 0x0d62..=0x0d63
            | 0x0dca
            | 0x0dd2..=0x0dd4
            | 0x0dd6
            | 0x0e31
            | 0x0e34..=0x0e3a
            | 0x0e47..=0x0e4e
            | 0x0eb1
            | 0x0eb4..=0x0eb9
            | 0x0ebb..=0x0ebc
            | 0x0ec8..=0x0ecd
            | 0x0f18..=0x0f19
            | 0x0f35
            | 0x0f37
            | 0x0f39
            | 0x0f71..=0x0f7e
            | 0x0f80..=0x0f84
            | 0x0f86..=0x0f87
            | 0x0f8d..=0x0f97
            | 0x0f99..=0x0fbc
            | 0x0fc6
            | 0x102d..=0x1030
            | 0x1032..=0x1037
            | 0x1039..=0x103a
            | 0x103d..=0x103e
            | 0x1058..=0x1059
            | 0x105e..=0x1060
            | 0x1071..=0x1074
            | 0x1082
            | 0x1085..=0x1086
            | 0x108d
            | 0x109d
            | 0x135d..=0x135f
            | 0x1712..=0x1714
            | 0x1732..=0x1734
            | 0x1752..=0x1753
            | 0x1772..=0x1773
            | 0x17b4..=0x17b5
            | 0x17b7..=0x17bd
            | 0x17c6
            | 0x17c9..=0x17d3
            | 0x17dd
            | 0x180b..=0x180d
            | 0x18a9
            | 0x1920..=0x1922
            | 0x1927..=0x1928
            | 0x1932
            | 0x1939..=0x193b
            | 0x1a17..=0x1a18
            | 0x1a1b
            | 0x1a56
            | 0x1a58..=0x1a5e
            | 0x1a60
            | 0x1a62
            | 0x1a65..=0x1a6c
            | 0x1a73..=0x1a7c
            | 0x1a7f
            | 0x1ab0..=0x1abe
            | 0x1b00..=0x1b03
            | 0x1b34
            | 0x1b36..=0x1b3a
            | 0x1b3c
            | 0x1b42
            | 0x1b6b..=0x1b73
            | 0x1b80..=0x1b81
            | 0x1ba2..=0x1ba5
            | 0x1ba8..=0x1ba9
            | 0x1bab..=0x1bad
            | 0x1be6
            | 0x1be8..=0x1be9
            | 0x1bed
            | 0x1bef..=0x1bf1
            | 0x1c2c..=0x1c33
            | 0x1c36..=0x1c37
            | 0x1cd0..=0x1cd2
            | 0x1cd4..=0x1ce0
            | 0x1ce2..=0x1ce8
            | 0x1ced
            | 0x1cf4
            | 0x1cf8..=0x1cf9
            | 0x1dc0..=0x1df5
            | 0x1dfc..=0x1dff
            | 0x200b
            | 0x200c
            | 0x200d
            | 0x2060
            | 0x20d0..=0x20dc
            | 0x20e1
            | 0x20e5..=0x20f0
            | 0x2cef..=0x2cf1
            | 0x2d7f
            | 0x2de0..=0x2dff
            | 0x302a..=0x302d
            | 0x3099..=0x309a
            | 0xa66f
            | 0xa674..=0xa67d
            | 0xa69e..=0xa69f
            | 0xa6f0..=0xa6f1
            | 0xa802
            | 0xa806
            | 0xa80b
            | 0xa825..=0xa826
            | 0xa8c4
            | 0xa8e0..=0xa8f1
            | 0xa926..=0xa92d
            | 0xa947..=0xa951
            | 0xa980..=0xa982
            | 0xa9b3
            | 0xa9b6..=0xa9b9
            | 0xa9bc
            | 0xa9e5
            | 0xaa29..=0xaa2e
            | 0xaa31..=0xaa32
            | 0xaa35..=0xaa36
            | 0xaa43
            | 0xaa4c
            | 0xaa7c
            | 0xaab0
            | 0xaab2..=0xaab4
            | 0xaab7..=0xaab8
            | 0xaabe..=0xaabf
            | 0xaac1
            | 0xaaec..=0xaaed
            | 0xaaf6
            | 0xabe5
            | 0xabe8
            | 0xabed
            | 0xfb1e
            | 0xfe00..=0xfe0f
            | 0xfe20..=0xfe2f
            | 0xfff9..=0xfffb
            | 0x101fd
            | 0x102e0
            | 0x10376..=0x1037a
            | 0x10a01..=0x10a03
            | 0x10a05..=0x10a06
            | 0x10a0c..=0x10a0f
            | 0x10a38..=0x10a3a
            | 0x10a3f
            | 0x10ae5..=0x10ae6
            | 0x11001
            | 0x11038..=0x11046
            | 0x1107f..=0x11081
            | 0x110b3..=0x110b6
            | 0x110b9..=0x110ba
            | 0x11100..=0x11102
            | 0x11127..=0x1112b
            | 0x1112d..=0x11134
            | 0x11173
            | 0x11180..=0x11181
            | 0x111b6..=0x111be
            | 0x111ca..=0x111cc
            | 0x1122f..=0x11231
            | 0x11234
            | 0x11236..=0x11237
            | 0x112df
            | 0x112e3..=0x112ea
            | 0x11300..=0x11301
            | 0x1133c
            | 0x11340
            | 0x11366..=0x1136c
            | 0x11370..=0x11374
            | 0x114b3..=0x114b8
            | 0x114ba
            | 0x114bf..=0x114c0
            | 0x114c2..=0x114c3
            | 0x115b2..=0x115b5
            | 0x115bc..=0x115bd
            | 0x115bf..=0x115c0
            | 0x115dc..=0x115dd
            | 0x11633..=0x1163a
            | 0x1163d
            | 0x1163f..=0x11640
            | 0x116ab
            | 0x116ad
            | 0x116b0..=0x116b5
            | 0x116b7
            | 0x1171d..=0x1171f
            | 0x11722..=0x11725
            | 0x11727..=0x1172b
            | 0x16af0..=0x16af4
            | 0x16b30..=0x16b36
            | 0x16f8f..=0x16f92
            | 0x1bc9d..=0x1bc9e
            | 0x1d167..=0x1d169
            | 0x1d17b..=0x1d182
            | 0x1d185..=0x1d18b
            | 0x1d1aa..=0x1d1ad
            | 0x1d242..=0x1d244
            | 0x1da00..=0x1da36
            | 0x1da3b..=0x1da6c
            | 0x1da75
            | 0x1da84
            | 0x1da9b..=0x1da9f
            | 0x1daa1..=0x1daaf
            | 0x1e8d0..=0x1e8d6
            | 0xe0100..=0xe01ef
    )
}

fn wide(codepoint: u32) -> bool {
    matches!(
        codepoint,
        0x1100..=0x115f
            | 0x231a..=0x231b
            | 0x2329..=0x232a
            | 0x23e9..=0x23ec
            | 0x23f0
            | 0x23f3
            | 0x25fd..=0x25fe
            | 0x2614..=0x2615
            | 0x2648..=0x2653
            | 0x267f
            | 0x2693
            | 0x26a1
            | 0x26aa..=0x26ab
            | 0x26bd..=0x26be
            | 0x26c4..=0x26c5
            | 0x26ce
            | 0x26d4
            | 0x26ea
            | 0x26f2..=0x26f3
            | 0x26f5
            | 0x26fa
            | 0x26fd
            | 0x2705
            | 0x270a..=0x270b
            | 0x2728
            | 0x274c
            | 0x274e
            | 0x2753..=0x2755
            | 0x2757
            | 0x2795..=0x2797
            | 0x27b0
            | 0x27bf
            | 0x2b1b..=0x2b1c
            | 0x2b50
            | 0x2b55
            | 0x2e80..=0x2e99
            | 0x2e9b..=0x2ef3
            | 0x2f00..=0x2fd5
            | 0x2ff0..=0x2ffb
            | 0x3000..=0x303e
            | 0x3041..=0x3096
            | 0x3099..=0x30ff
            | 0x3105..=0x312d
            | 0x3131..=0x318e
            | 0x3190..=0x31ba
            | 0x31c0..=0x31e3
            | 0x31f0..=0x321e
            | 0x3220..=0x3247
            | 0x3250..=0x32fe
            | 0x3300..=0x4dbf
            | 0x4e00..=0xa48c
            | 0xa490..=0xa4c6
            | 0xa960..=0xa97c
            | 0xac00..=0xd7a3
            | 0xf900..=0xfaff
            | 0xfe10..=0xfe19
            | 0xfe30..=0xfe52
            | 0xfe54..=0xfe66
            | 0xfe68..=0xfe6b
            | 0xff01..=0xffbe
            | 0xffc2..=0xffc7
            | 0xffca..=0xffcf
            | 0xffd2..=0xffd7
            | 0xffda..=0xffdc
            | 0x16fe0..=0x16fe4
            | 0x17000..=0x187f7
            | 0x18800..=0x18cd5
            | 0x18d00..=0x18d08
            | 0x1b000..=0x1b11e
            | 0x1b150..=0x1b152
            | 0x1b164..=0x1b167
            | 0x1b170..=0x1b2fb
            | 0x1f004
            | 0x1f0cf
            | 0x1f18e
            | 0x1f191..=0x1f19a
            | 0x1f200..=0x1f320
            | 0x1f32d..=0x1f335
            | 0x1f337..=0x1f37c
            | 0x1f37e..=0x1f393
            | 0x1f3a0..=0x1f3ca
            | 0x1f3cf..=0x1f3d3
            | 0x1f3e0..=0x1f3f0
            | 0x1f3f4
            | 0x1f3f8..=0x1f43e
            | 0x1f440
            | 0x1f442..=0x1f4fc
            | 0x1f4ff..=0x1f53d
            | 0x1f54b..=0x1f54e
            | 0x1f550..=0x1f567
            | 0x1f57a
            | 0x1f595..=0x1f596
            | 0x1f5a4
            | 0x1f5fb..=0x1f64f
            | 0x1f680..=0x1f6c5
            | 0x1f6cc
            | 0x1f6d0..=0x1f6d2
            | 0x1f6d5..=0x1f6d7
            | 0x1f6eb..=0x1f6ec
            | 0x1f6f4..=0x1f6fc
            | 0x1f7e0..=0x1f7eb
            | 0x1f90c..=0x1f93a
            | 0x1f93c..=0x1f945
            | 0x1f947..=0x1f978
            | 0x1f97a..=0x1f9cb
            | 0x1f9cd..=0x1f9ff
            | 0x1fa70..=0x1fa74
            | 0x1fa78..=0x1fa7a
            | 0x1fa80..=0x1fa86
            | 0x1fa90..=0x1faa8
            | 0x1fab0..=0x1fab6
            | 0x1fac0..=0x1fac2
            | 0x1fad0..=0x1fad6
            | 0x20000..=0x2fffd
            | 0x30000..=0x3fffd
    )
}

/// Column width of a Unicode scalar as upstream `git_wcwidth`.
pub fn wcwidth(codepoint: u32) -> i32 {
    if codepoint == 0 {
        return 0;
    }
    if codepoint < 32 || (0x7f..=0x9f).contains(&codepoint) {
        return -1;
    }
    if combining(codepoint) {
        return 0;
    }
    if wide(codepoint) {
        return 2;
    }
    1
}

/// Decodes one glyph and returns its width, or `None` on malformed UTF-8.
pub fn utf8_width(data: &[u8]) -> Option<(i32, usize)> {
    let (codepoint, used) = pick_one_utf8_char(data)?;
    Some((wcwidth(codepoint), used))
}

/// Total columns of `data`, optionally skipping ANSI sequences. Upstream
/// `utf8_strnwidth` returns the byte length when the text is malformed.
pub fn utf8_strnwidth(data: &[u8], skip_ansi: bool) -> usize {
    let mut width = 0usize;
    let mut at = 0usize;
    while at < data.len() {
        if skip_ansi {
            let skip = display_mode_esc_sequence_len_counted(&data[at..]);
            if skip > 0 {
                at += skip;
                continue;
            }
        }
        match utf8_width(&data[at..]) {
            Some((glyph_width, used)) => {
                if glyph_width > 0 {
                    width += glyph_width as usize;
                }
                at += used;
            }
            None => return data.len(),
        }
    }
    width
}

/// Upstream `strbuf_utf8_replace`: replaces the glyphs between columns `pos`
/// and `pos + width` with `replacement`.
pub fn strbuf_utf8_replace(data: &[u8], pos: usize, width: usize, replacement: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut at = 0usize;
    let mut column = 0usize;
    let mut insert: Option<&[u8]> = Some(replacement);
    while at < data.len() {
        let skip = display_mode_esc_sequence_len_counted(&data[at..]);
        if skip > 0 {
            out.extend_from_slice(&data[at..at + skip]);
            at += skip;
            continue;
        }
        let Some((glyph_width, used)) = utf8_width(&data[at..]) else {
            return data.to_vec();
        };
        let glyph_width = glyph_width.max(0) as usize;
        if glyph_width > 0 && column >= pos && column < pos + width {
            if let Some(text) = insert.take() {
                out.extend_from_slice(text);
            }
        } else {
            out.extend_from_slice(&data[at..at + used]);
        }
        column += glyph_width;
        at += used;
    }
    out
}

/// Upstream `has_non_ascii`: a high-bit byte or ESC.
pub fn has_non_ascii(text: &[u8]) -> bool {
    text.iter().any(|&byte| byte >= 0x80 || byte == 0x1b)
}

/// Upstream `strbuf_add_indented_text`.
pub fn indented_text(out: &mut Vec<u8>, text: &[u8], mut indent: i32, indent2: i32) {
    if indent < 0 {
        indent = 0;
    }
    let mut at = 0usize;
    while at < text.len() {
        let end = text[at..].iter().position(|&byte| byte == b'\n').map_or(text.len(), |offset| at + offset);
        let end = if end < text.len() { end + 1 } else { end };
        out.extend(std::iter::repeat_n(b' ', indent as usize));
        out.extend_from_slice(&text[at..end]);
        at = end;
        indent = indent2;
    }
}

/// Upstream `strbuf_add_wrapped_text`.
pub fn wrapped_text(out: &mut Vec<u8>, text: &[u8], indent1: i32, indent2: i32, width: i32) {
    if width <= 0 {
        indented_text(out, text, indent1, indent2);
        return;
    }
    let mut assume_utf8 = true;
    let start = 0usize;
    let original_len = out.len();
    'retry: loop {
        let mut text_at = start;
        let mut bol = start;
        let mut indent = indent1;
        let mut w = indent1;
        let mut space: Option<usize> = None;
        if indent < 0 {
            w = -indent;
            space = Some(start);
        }
        loop {
            while text_at < text.len() {
                let skip = display_mode_esc_sequence_len_counted(&text[text_at..]);
                if skip == 0 {
                    break;
                }
                text_at += skip;
            }
            let c = text.get(text_at).copied().unwrap_or(0);
            if c == 0 || is_space(c) {
                if w <= width || space.is_none() {
                    let start_pos = match space {
                        Some(space_pos) => space_pos,
                        None => {
                            out.extend(std::iter::repeat_n(b' ', indent.max(0) as usize));
                            bol
                        }
                    };
                    if c == 0 && text_at == start_pos {
                        return;
                    }
                    out.extend_from_slice(&text[start_pos..text_at]);
                    if c == 0 {
                        return;
                    }
                    space = Some(text_at);
                    if c == b'\t' {
                        w |= 0x07;
                    } else if c == b'\n' {
                        let next = text_at + 1;
                        let next_byte = text.get(next).copied().unwrap_or(0);
                        if next_byte == b'\n' {
                            out.push(b'\n');
                            out.push(b'\n');
                            text_at = next + 1;
                            bol = text_at;
                            space = None;
                            indent = indent2;
                            w = indent;
                            continue;
                        } else if !next_byte.is_ascii_alphanumeric() {
                            out.push(b'\n');
                            text_at = next + usize::from(is_space(next_byte));
                            bol = text_at;
                            space = None;
                            indent = indent2;
                            w = indent;
                            continue;
                        } else {
                            out.push(b' ');
                        }
                    }
                    w += 1;
                    text_at += 1;
                } else {
                    out.push(b'\n');
                    let space_pos = space.unwrap_or(text_at);
                    let skip_space = usize::from(is_space(text.get(space_pos).copied().unwrap_or(0)));
                    text_at = space_pos + skip_space;
                    bol = text_at;
                    space = None;
                    indent = indent2;
                    w = indent;
                }
                continue;
            }
            if assume_utf8 {
                match utf8_width(&text[text_at..]) {
                    Some((glyph_width, used)) => {
                        w += glyph_width;
                        if w < 0 && glyph_width == -1 {
                            // keep going like the C code
                        }
                        text_at += used;
                    }
                    None => {
                        assume_utf8 = false;
                        out.truncate(original_len);
                        continue 'retry;
                    }
                }
            } else {
                w += 1;
                text_at += 1;
            }
        }
    }
}

/// Upstream `strbuf_add_wrapped_bytes`.
pub fn wrapped_bytes(out: &mut Vec<u8>, data: &[u8], indent1: i32, indent2: i32, width: i32) {
    wrapped_text(out, data, indent1, indent2, width);
}

