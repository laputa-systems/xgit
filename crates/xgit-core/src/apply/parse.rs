//! Parsing unified and `git` patches, ported from upstream `apply.c`.


use crate::oid::Oid;

use super::whitespace::{self, WS_CR_AT_EOL, WS_INCOMPLETE_LINE};
use super::{State, WsErrorAction, concat, num};

const S_IFMT: u32 = 0o170_000;
const S_IFREG: u32 = 0o100_000;
const S_IFLNK: u32 = 0o120_000;
const S_IFDIR: u32 = 0o040_000;
const S_IFGITLINK: u32 = 0o160_000;

pub(crate) const BINARY_DELTA_DEFLATED: u32 = 1;
pub(crate) const BINARY_LITERAL_DEFLATED: u32 = 2;

#[derive(Clone, Debug)]
pub(crate) struct Fragment {
    pub(crate) leading: usize,
    pub(crate) trailing: usize,
    pub(crate) oldpos: usize,
    pub(crate) oldlines: usize,
    pub(crate) newpos: usize,
    pub(crate) newlines: usize,
    /// For a text hunk, the raw hunk including its `@@` line. For a binary hunk, the inflated bytes.
    pub(crate) patch: Vec<u8>,
    pub(crate) rejected: bool,
    pub(crate) linenr: usize,
    pub(crate) binary_patch_method: u32,
}

#[derive(Clone, Debug)]
pub(crate) struct Patch {
    pub(crate) new_name: Option<Vec<u8>>,
    pub(crate) old_name: Option<Vec<u8>>,
    pub(crate) def_name: Option<Vec<u8>>,
    pub(crate) old_mode: u32,
    pub(crate) new_mode: u32,
    pub(crate) is_new: i8,
    pub(crate) is_delete: i8,
    pub(crate) rejected: bool,
    pub(crate) ws_rule: u32,
    pub(crate) lines_added: usize,
    pub(crate) lines_deleted: usize,
    pub(crate) score: u32,
    pub(crate) extension_linenr: usize,
    pub(crate) is_toplevel_relative: bool,
    pub(crate) inaccurate_eof: bool,
    pub(crate) is_binary: bool,
    pub(crate) is_copy: bool,
    pub(crate) is_rename: bool,
    pub(crate) recount: bool,
    pub(crate) conflicted_threeway: bool,
    pub(crate) direct_to_threeway: bool,
    pub(crate) crlf_in_old: bool,
    pub(crate) fragments: Vec<Fragment>,
    pub(crate) result: Vec<u8>,
    pub(crate) old_oid_prefix: Vec<u8>,
    pub(crate) new_oid_prefix: Vec<u8>,
    pub(crate) threeway_stage: [Oid; 3],
}

impl Patch {
    pub(crate) fn empty(hash: crate::oid::HashKind) -> Self {
        Self {
            new_name: None,
            old_name: None,
            def_name: None,
            old_mode: 0,
            new_mode: 0,
            is_new: 0,
            is_delete: 0,
            rejected: false,
            ws_rule: 0,
            lines_added: 0,
            lines_deleted: 0,
            score: 0,
            extension_linenr: 0,
            is_toplevel_relative: false,
            inaccurate_eof: false,
            is_binary: false,
            is_copy: false,
            is_rename: false,
            recount: false,
            conflicted_threeway: false,
            direct_to_threeway: false,
            crlf_in_old: false,
            fragments: Vec::new(),
            result: Vec::new(),
            old_oid_prefix: Vec::new(),
            new_oid_prefix: Vec::new(),
            threeway_stage: [Oid::null(hash); 3],
        }
    }
}

fn is_space(byte: u8) -> bool {
    crate::ctype::is_space(byte)
}

pub(crate) fn linelen(buffer: &[u8], size: usize) -> usize {
    let end = size.min(buffer.len());
    match buffer[..end].iter().position(|&byte| byte == b'\n') {
        Some(at) => at + 1,
        None => end,
    }
}

fn is_dev_null(text: &[u8]) -> bool {
    match text.strip_prefix(b"/dev/null") {
        Some(rest) => rest.first().is_some_and(|&byte| is_space(byte)),
        None => false,
    }
}

const TERM_SPACE: i32 = 1;
const TERM_TAB: i32 = 2;

fn name_terminate(c: u8, terminate: i32) -> bool {
    if c == b' ' && terminate & TERM_SPACE == 0 {
        return false;
    }
    if c == b'\t' && terminate & TERM_TAB == 0 {
        return false;
    }
    true
}

fn squash_slash(mut name: Vec<u8>) -> Vec<u8> {
    let mut out = Vec::with_capacity(name.len());
    let mut i = 0usize;
    while i < name.len() {
        let byte = name[i];
        i += 1;
        out.push(byte);
        if byte == b'/' {
            while i < name.len() && name[i] == b'/' {
                i += 1;
            }
        }
    }
    name.clear();
    out
}

fn find_name_gnu(root: &[u8], line: &[u8], mut p_value: usize) -> Option<Vec<u8>> {
    let (name, _) = crate::quote::unquote_c_style(line)?;
    let bytes = name;
    let mut at = 0usize;
    while p_value > 0 {
        let slash = bytes[at..].iter().position(|&byte| byte == b'/')?;
        at += slash + 1;
        p_value -= 1;
    }
    let mut stripped = bytes[at..].to_vec();
    if !root.is_empty() {
        let mut with_root = root.to_vec();
        with_root.extend_from_slice(&stripped);
        stripped = with_root;
    }
    Some(squash_slash(stripped))
}

fn sane_tz_len(line: &[u8]) -> usize {
    const SUFFIX: &[u8] = b" +0500";
    if line.len() < SUFFIX.len() || line[line.len() - SUFFIX.len()] != b' ' {
        return 0;
    }
    let tz = &line[line.len() - SUFFIX.len()..];
    if tz[1] != b'+' && tz[1] != b'-' {
        return 0;
    }
    if !tz[2..].iter().all(|byte| byte.is_ascii_digit()) {
        return 0;
    }
    SUFFIX.len()
}

fn tz_with_colon_len(line: &[u8]) -> usize {
    const SUFFIX_LEN: usize = 7;
    if line.len() < SUFFIX_LEN || line[line.len() - 3] != b':' {
        return 0;
    }
    let tz = &line[line.len() - SUFFIX_LEN..];
    if tz[0] != b' ' || (tz[1] != b'+' && tz[1] != b'-') {
        return 0;
    }
    let p = &tz[2..];
    if !p[0].is_ascii_digit()
        || !p[1].is_ascii_digit()
        || p[2] != b':'
        || !p[3].is_ascii_digit()
        || !p[4].is_ascii_digit()
    {
        return 0;
    }
    SUFFIX_LEN
}

fn date_len(line: &[u8]) -> usize {
    const SHORT: &[u8] = b"72-02-05";
    if line.len() < SHORT.len() || line[line.len() - 3] != b'-' {
        return 0;
    }
    let mut p = line.len() - SHORT.len();
    let date = &line[p..];
    if !date[0].is_ascii_digit()
        || !date[1].is_ascii_digit()
        || date[2] != b'-'
        || !date[3].is_ascii_digit()
        || !date[4].is_ascii_digit()
        || date[5] != b'-'
        || !date[6].is_ascii_digit()
        || !date[7].is_ascii_digit()
    {
        return 0;
    }
    if p >= 2 && line[p - 1].is_ascii_digit() && line[p - 2].is_ascii_digit() {
        p -= 2;
    }
    line.len() - p
}

fn short_time_len(line: &[u8]) -> usize {
    const PAT: &[u8] = b" 07:01:32";
    if line.len() < PAT.len() || line[line.len() - 3] != b':' {
        return 0;
    }
    let p = line.len() - PAT.len();
    let time = &line[p..];
    if time[0] != b' '
        || !time[1].is_ascii_digit()
        || !time[2].is_ascii_digit()
        || time[3] != b':'
        || !time[4].is_ascii_digit()
        || !time[5].is_ascii_digit()
        || time[6] != b':'
        || !time[7].is_ascii_digit()
        || !time[8].is_ascii_digit()
    {
        return 0;
    }
    PAT.len()
}

fn fractional_time_len(line: &[u8]) -> usize {
    if line.is_empty() || !line[line.len() - 1].is_ascii_digit() {
        return 0;
    }
    let mut p = line.len() - 1;
    while p > 0 && line[p].is_ascii_digit() {
        p -= 1;
    }
    if line[p] != b'.' {
        return 0;
    }
    let n = short_time_len(&line[..p]);
    if n == 0 {
        return 0;
    }
    line.len() - p + n
}

fn trailing_spaces_len(line: &[u8]) -> usize {
    if line.is_empty() || line[line.len() - 1] != b' ' {
        return 0;
    }
    let mut p = line.len();
    while p > 0 {
        p -= 1;
        if line[p] != b' ' {
            return line.len() - (p + 1);
        }
    }
    line.len()
}

fn diff_timestamp_len(line: &[u8]) -> usize {
    if line.is_empty() || !line[line.len() - 1].is_ascii_digit() {
        return 0;
    }
    let mut end = line.len();
    let mut n = sane_tz_len(&line[..end]);
    if n == 0 {
        n = tz_with_colon_len(&line[..end]);
    }
    end -= n;
    n = short_time_len(&line[..end]);
    if n == 0 {
        n = fractional_time_len(&line[..end]);
    }
    end -= n;
    n = date_len(&line[..end]);
    if n == 0 {
        return 0;
    }
    end -= n;
    if end == 0 {
        return 0;
    }
    if line[end - 1] == b'\t' {
        end -= 1;
        return line.len() - end;
    }
    if line[end - 1] != b' ' {
        return 0;
    }
    end -= trailing_spaces_len(&line[..end]);
    line.len() - end
}

fn find_name_common(
    root: &[u8],
    line: &[u8],
    def: Option<&[u8]>,
    mut p_value: usize,
    end: Option<usize>,
    terminate: i32,
) -> Option<Vec<u8>> {
    let mut start: Option<usize> = if p_value == 0 { Some(0) } else { None };
    let mut i = 0usize;
    let limit = end.unwrap_or(line.len());
    while i < limit {
        let c = line[i];
        if end.is_none() && is_space(c) {
            if c == b'\n' {
                break;
            }
            if name_terminate(c, terminate) {
                break;
            }
        }
        i += 1;
        if c == b'/' && p_value > 0 {
            p_value -= 1;
            if p_value == 0 {
                start = Some(i);
            }
        }
    }
    let Some(start) = start else {
        return def.map(|d| squash_slash(d.to_vec()));
    };
    let len = i.saturating_sub(start);
    if len == 0 {
        return def.map(|d| squash_slash(d.to_vec()));
    }
    let slice = &line[start..start + len];
    if let Some(def) = def
        && def.len() < len
        && slice.starts_with(def)
    {
        return Some(squash_slash(def.to_vec()));
    }
    if !root.is_empty() {
        let mut out = root.to_vec();
        out.extend_from_slice(slice);
        return Some(squash_slash(out));
    }
    Some(squash_slash(slice.to_vec()))
}

fn find_name(
    root: &[u8],
    line: &[u8],
    def: Option<&[u8]>,
    p_value: usize,
    terminate: i32,
) -> Option<Vec<u8>> {
    if line.first() == Some(&b'"')
        && let Some(name) = find_name_gnu(root, line, p_value)
    {
        return Some(name);
    }
    find_name_common(root, line, def, p_value, None, terminate)
}

fn find_name_traditional(
    root: &[u8],
    line: &[u8],
    def: Option<&[u8]>,
    p_value: usize,
) -> Option<Vec<u8>> {
    if line.first() == Some(&b'"')
        && let Some(name) = find_name_gnu(root, line, p_value)
    {
        return Some(name);
    }
    let len = line.iter().position(|&byte| byte == b'\n').unwrap_or(line.len());
    let date_len = diff_timestamp_len(&line[..len]);
    if date_len == 0 {
        return find_name_common(root, line, def, p_value, None, TERM_TAB);
    }
    let name_len = len - date_len;
    find_name_common(root, line, def, p_value, Some(name_len), 0)
}

fn guess_p_value(state: &State<'_>, nameline: &[u8]) -> Option<usize> {
    if is_dev_null(nameline) {
        return None;
    }
    let name = find_name_traditional(&state.root, nameline, None, 0)?;
    let Some(slash) = name.iter().position(|&byte| byte == b'/') else { return Some(0) };
    if state.prefix.is_empty() {
        return None;
    }
    let count = |prefix: &[u8]| prefix.iter().filter(|&&byte| byte == b'/').count();
    if name.starts_with(&state.prefix) {
        return Some(count(&state.prefix));
    }
    let rest = &name[slash + 1..];
    if rest.starts_with(&state.prefix) {
        return Some(count(&state.prefix) + 1);
    }
    None
}

fn has_epoch_timestamp(nameline: &[u8]) -> bool {
    let Some(newline) = nameline.iter().position(|&byte| byte == b'\n') else { return false };
    let mut timestamp: Option<&[u8]> = None;
    for (at, &byte) in nameline[..newline].iter().enumerate() {
        if byte == b'\t' {
            timestamp = Some(&nameline[at + 1..newline + 1]);
        }
    }
    let Some(stamp) = timestamp else { return false };
    let (epoch_hour, rest) = if let Some(rest) = stamp.strip_prefix(b"1969-12-31 ") {
        (24i32, rest)
    } else if let Some(rest) = stamp.strip_prefix(b"1970-01-01 ") {
        (0i32, rest)
    } else {
        return false;
    };
    let Some(&end) = rest.last() else { return false };
    if end != b'\n' {
        return false;
    }
    let stamp = &rest[..rest.len() - 1];
    let parse_digits = |bytes: &[u8]| -> Option<i32> {
        if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(bytes).ok()?.parse().ok()
    };
    if stamp.len() < 10 || stamp[2] != b':' || stamp[5] != b':' || &stamp[6..8] != b"00" {
        return false;
    }
    let hour = parse_digits(&stamp[0..2]);
    let minute = parse_digits(&stamp[3..5]);
    let (Some(hour), Some(minute)) = (hour, minute) else { return false };
    if hour > 29 || minute > 59 {
        return false;
    }
    let mut at = 8usize;
    if stamp.get(at) == Some(&b'.') {
        at += 1;
        let zeros = stamp[at..].iter().take_while(|&&b| b == b'0').count();
        if zeros == 0 {
            return false;
        }
        at += zeros;
    }
    if stamp.get(at) != Some(&b' ') {
        return false;
    }
    at += 1;
    let sign = match stamp.get(at) {
        Some(&b'+') => 1i32,
        Some(&b'-') => -1i32,
        _ => return false,
    };
    at += 1;
    let rest = &stamp[at..];
    if rest.len() < 4 {
        return false;
    }
    let tz_hour = parse_digits(&rest[0..2]);
    let (tz_hour, tz_rest) = match tz_hour {
        Some(value) if value <= 29 => (value, &rest[2..]),
        _ => return false,
    };
    let zoneoffset = if tz_rest.first() == Some(&b':') {
        let min = parse_digits(&tz_rest[1..3]);
        let Some(min) = min.filter(|&value| value <= 59) else { return false };
        if tz_rest.len() != 3 {
            return false;
        }
        tz_hour * 60 + min
    } else {
        let value = tz_hour * 100
            + parse_digits(&tz_rest[0..2]).filter(|&value| value <= 59).unwrap_or(-10000);
        if value < 0 || tz_rest.len() != 2 {
            return false;
        }
        crate::date::tz_to_minutes(value)
    };
    let zoneoffset = sign * zoneoffset;
    hour * 60 + minute - zoneoffset == epoch_hour * 60
}


fn parse_traditional_patch(
    state: &mut State<'_>,
    first: &[u8],
    second: &[u8],
    patch: &mut Patch,
) -> crate::Result<i32> {
    let first = &first[4..];
    let second = &second[4..];
    if !state.p_value_known {
        let p_guess = guess_p_value(state, first);
        let q_guess = guess_p_value(state, second);
        let chosen = match (p_guess, q_guess) {
            (Some(a), Some(b)) if a == b => Some(a),
            (None, Some(b)) => Some(b),
            _ => None,
        };
        if let Some(p) = chosen {
            state.p_value = p;
            state.p_value_known = true;
        }
    }
    let name;
    if is_dev_null(first) {
        patch.is_new = 1;
        patch.is_delete = 0;
        name = find_name_traditional(&state.root, second, None, state.p_value);
        patch.new_name = name.clone();
    } else if is_dev_null(second) {
        patch.is_new = 0;
        patch.is_delete = 1;
        name = find_name_traditional(&state.root, first, None, state.p_value);
        patch.old_name = name.clone();
    } else {
        let first_name = find_name_traditional(&state.root, first, None, state.p_value);
        name = find_name_traditional(
            &state.root,
            second,
            first_name.as_deref(),
            state.p_value,
        );
        if has_epoch_timestamp(first) {
            patch.is_new = 1;
            patch.is_delete = 0;
            patch.new_name = name.clone();
        } else if has_epoch_timestamp(second) {
            patch.is_new = 0;
            patch.is_delete = 1;
            patch.old_name = name.clone();
        } else {
            patch.old_name = name.clone();
            patch.new_name = name.clone();
        }
    }
    if name.is_none() {
        let msg = super::concat(&[
            b"unable to find filename in patch at ",
            &state.patch_input_file,
            b":",
            super::num(state.linenr).as_slice(),
        ]);
        state.error(&msg);
        return Ok(-1);
    }
    Ok(0)
}


fn find_name_wrapper(
    state: &State<'_>,
    line: &[u8],
    p_value: usize,
    terminate: i32,
) -> Option<Vec<u8>> {
    find_name(&state.root, line, None, p_value, terminate)
}

#[allow(clippy::too_many_arguments)]
fn gitdiff_verify_name_slot(
    state: &mut State<'_>,
    line: &[u8],
    isnull: bool,
    slot: &mut Option<Vec<u8>>,
    side_new: bool,
) -> i32 {
    if slot.is_none() && !isnull {
        *slot = find_name_wrapper(state, line, state.p_value, TERM_TAB);
        return 0;
    }
    if let Some(existing) = slot.as_deref() {
        if isnull {
            let msg = concat3(
                b"git apply: bad git-diff - expected /dev/null, got ",
                existing,
                &concat(&[
                    b" at ",
                    &state.patch_input_file,
                    b":",
                    num(state.linenr).as_slice(),
                ]),
            );
            state.error(&msg);
            return -1;
        }
        let another = find_name_wrapper(state, line, state.p_value, TERM_TAB);
        if another.as_deref() != Some(existing) {
            let msg = concat(&[
                if side_new {
                    b"git apply: bad git-diff - inconsistent new filename at ".as_slice()
                } else {
                    b"git apply: bad git-diff - inconsistent old filename at ".as_slice()
                },
                &state.patch_input_file,
                b":",
                num(state.linenr).as_slice(),
            ]);
            state.error(&msg);
            return -1;
        }
    } else if !is_dev_null(line) {
        let msg = concat(&[
            b"git apply: bad git-diff - expected /dev/null at ",
            &state.patch_input_file,
            b":",
            num(state.linenr).as_slice(),
        ]);
        state.error(&msg);
        return -1;
    }
    0
}

fn concat3(a: &[u8], b: &[u8], c: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(a);
    out.extend_from_slice(b);
    out.extend_from_slice(c);
    out
}

fn parse_mode_line(
    state: &mut State<'_>,
    line: &[u8],
    mode: &mut u32,
) -> i32 {
    let (value, rest) = crate::number::strtoul(line, crate::number::Radix::Octal);
    if rest.len() == line.len() || rest.first().is_none_or(|&byte| !is_space(byte)) {
        let msg = concat(&[
            b"invalid mode at ",
            &state.patch_input_file,
            b":",
            num(state.linenr).as_slice(),
            b": ",
            line,
        ]);
        state.error(&msg);
        return -1;
    }
    *mode = canon_mode(value as u32);
    0
}

fn canon_mode(mode: u32) -> u32 {
    match mode & S_IFMT {
        S_IFREG => S_IFREG | if mode & 0o100 != 0 { 0o755 } else { 0o644 },
        S_IFLNK => S_IFLNK,
        S_IFDIR => S_IFDIR,
        _ => S_IFGITLINK,
    }
}

fn skip_tree_prefix(p_value: usize, line: &[u8], llen: usize) -> Option<usize> {
    if p_value == 0 {
        return if llen > 0 && line.first() == Some(&b'/') { None } else { Some(0) };
    }
    let mut nslash = p_value;
    for i in 0..llen.min(line.len()) {
        if line[i] == b'/' {
            nslash -= 1;
            if nslash == 0 {
                return if i == 0 { None } else { Some(i + 1) };
            }
        }
    }
    None
}

fn git_header_name(p_value: usize, line: &[u8], llen: usize) -> Option<Vec<u8>> {
    let prefix = b"diff --git ";
    let line = &line[prefix.len()..llen.min(line.len())];
    let llen = llen.saturating_sub(prefix.len());
    if line.first() == Some(&b'"') {
        let (first, used) = crate::quote::unquote_c_style(line)?;
        let mut first = first;
        let offset = skip_tree_prefix(p_value, &first, first.len())?;
        first.drain(..offset);
        let mut second_at = used;
        while second_at < llen && is_space(line[second_at]) {
            second_at += 1;
        }
        if second_at >= llen {
            return None;
        }
        if line[second_at] == b'"' {
            let (second, _) = crate::quote::unquote_c_style(&line[second_at..])?;
            let offset = skip_tree_prefix(p_value, &second, second.len())?;
            if second[offset..] != first[..] {
                return None;
            }
            return Some(first);
        }
        let second = &line[second_at..];
        let offset = skip_tree_prefix(p_value, second, llen - second_at)?;
        let rest = &second[offset..];
        if rest != first.as_slice() {
            return None;
        }
        return Some(first);
    }

    let first_offset = skip_tree_prefix(p_value, line, llen)?;
    let name = &line[first_offset..];
    for quote_at in 0..name.len() {
        if name[quote_at] == b'"' {
            let (sp, _) = crate::quote::unquote_c_style(&name[quote_at..])?;
            let np_offset = skip_tree_prefix(p_value, &sp, sp.len())?;
            let np = &sp[np_offset..];
            if np.len() < quote_at
                && name.starts_with(np)
                && name.get(np.len()).is_some_and(|&byte| is_space(byte))
            {
                return Some(np.to_vec());
            }
            return None;
        }
    }

    let newline = name.iter().position(|&byte| byte == b'\n')?;
    let line_len = newline;
    for len in 0..name.len() {
        match name[len] {
            b'\n' => return None,
            b'\t' | b' ' => {
                if name.get(len + 1).is_none_or(|&byte| byte == 0) {
                    return None;
                }
                let Some(second_offset) =
                    skip_tree_prefix(p_value, &name[len + 1..], line_len.saturating_sub(len + 1))
                else {
                    continue;
                };
                let second = &name[len + 1 + second_offset..];
                if second.get(len) == Some(&b'\n') && &name[..len] == &second[..len] {
                    return Some(name[..len].to_vec());
                }
            }
            _ => {}
        }
    }
    None
}

fn check_header_line(state: &mut State<'_>, patch: &mut Patch) -> i32 {
    let extensions = i32::from(patch.is_delete == 1)
        + i32::from(patch.is_new == 1)
        + i32::from(patch.is_rename)
        + i32::from(patch.is_copy);
    if extensions > 1 {
        let msg = concat(&[
            b"inconsistent header lines ",
            num(patch.extension_linenr).as_slice(),
            b" and ",
            num(state.linenr).as_slice(),
        ]);
        state.error(&msg);
        return -1;
    }
    if extensions != 0 && patch.extension_linenr == 0 {
        patch.extension_linenr = state.linenr;
    }
    0
}

fn gitdiff_index(state: &mut State<'_>, line: &[u8], patch: &mut Patch) -> i32 {
    let hexsz = state.hash.hex_len();
    let Some(dots) = line.iter().position(|&byte| byte == b'.') else { return 0 };
    if line.get(dots + 1) != Some(&b'.') || dots > hexsz {
        return 0;
    }
    patch.old_oid_prefix = line[..dots].to_vec();
    let after = &line[dots + 2..];
    let space = after.iter().position(|&byte| byte == b' ');
    let eol = after.iter().position(|&byte| byte == b'\n').unwrap_or(after.len());
    let end = match space {
        Some(space) if space <= eol => space,
        _ => eol,
    };
    if hexsz < end {
        return 0;
    }
    patch.new_oid_prefix = after[..end].to_vec();
    if after.get(end) == Some(&b' ') {
        return parse_mode_line(state, &after[end + 1..], &mut patch.old_mode);
    }
    0
}

fn parse_git_diff_header(
    state: &mut State<'_>,
    data: &[u8],
    line_len: usize,
    patch: &mut Patch,
) -> crate::Result<i32> {
    patch.is_new = 0;
    patch.is_delete = 0;
    patch.def_name = git_header_name(state.p_value, &data[..line_len], line_len);
    if let Some(def) = patch.def_name.as_mut()
        && !state.root.is_empty()
    {
        let mut with_root = state.root.clone();
        with_root.extend_from_slice(def);
        *def = with_root;
    }
    state.linenr += 1;
    let mut pos = line_len;
    while pos < data.len() {
        let remaining = &data[pos..];
        let len = linelen(remaining, data.len() - pos);
        if len == 0 || remaining[len - 1] != b'\n' {
            break;
        }
        let line = &data[pos..pos + len];
        let mut result: i32 = 0;
        let mut matched = true;
        if line.starts_with(b"@@ -") {
            result = 1;
        } else if line.starts_with(b"--- ") {
            let isnull = patch.is_new > 0;
            result = gitdiff_verify_name_slot(state, &line[4..], isnull, &mut patch.old_name, false);
            if result == 0 && patch.is_new > 0 && patch.old_name.is_some() {
                // verified: a new file's old side must be /dev/null
            }
        } else if line.starts_with(b"+++ ") {
            let isnull = patch.is_delete > 0;
            result = gitdiff_verify_name_slot(state, &line[4..], isnull, &mut patch.new_name, true);
        } else if line.starts_with(b"old mode ") {
            result = parse_mode_line(state, &line[9..], &mut patch.old_mode);
        } else if line.starts_with(b"new mode ") {
            result = parse_mode_line(state, &line[9..], &mut patch.new_mode);
        } else if line.starts_with(b"deleted file mode ") {
            patch.is_delete = 1;
            patch.old_name = patch.def_name.clone();
            result = parse_mode_line(state, &line[18..], &mut patch.old_mode);
        } else if line.starts_with(b"new file mode ") {
            patch.is_new = 1;
            patch.new_name = patch.def_name.clone();
            result = parse_mode_line(state, &line[14..], &mut patch.new_mode);
        } else if line.starts_with(b"copy from ") {
            patch.is_copy = true;
            let p = if state.p_value > 0 { state.p_value - 1 } else { 0 };
            patch.old_name = find_name(&state.root, &line[10..], None, p, 0);
        } else if line.starts_with(b"copy to ") {
            patch.is_copy = true;
            let p = if state.p_value > 0 { state.p_value - 1 } else { 0 };
            patch.new_name = find_name(&state.root, &line[8..], None, p, 0);
        } else if line.starts_with(b"rename old ") {
            patch.is_rename = true;
            let p = if state.p_value > 0 { state.p_value - 1 } else { 0 };
            patch.old_name = find_name(&state.root, &line[11..], None, p, 0);
        } else if line.starts_with(b"rename new ") {
            patch.is_rename = true;
            let p = if state.p_value > 0 { state.p_value - 1 } else { 0 };
            patch.new_name = find_name(&state.root, &line[11..], None, p, 0);
        } else if line.starts_with(b"rename from ") {
            patch.is_rename = true;
            let p = if state.p_value > 0 { state.p_value - 1 } else { 0 };
            patch.old_name = find_name(&state.root, &line[12..], None, p, 0);
        } else if line.starts_with(b"rename to ") {
            patch.is_rename = true;
            let p = if state.p_value > 0 { state.p_value - 1 } else { 0 };
            patch.new_name = find_name(&state.root, &line[10..], None, p, 0);
        } else if line.starts_with(b"similarity index ") {
            let (value, _) = crate::number::strtoul(&line[17..], crate::number::Radix::Decimal);
            if value <= 100 {
                patch.score = value as u32;
            }
        } else if line.starts_with(b"dissimilarity index ") {
            let (value, _) = crate::number::strtoul(&line[20..], crate::number::Radix::Decimal);
            if value <= 100 {
                patch.score = value as u32;
            }
        } else if line.starts_with(b"index ") {
            result = gitdiff_index(state, &line[6..], patch);
        } else {
            matched = false;
            result = 1;
        }
        let _ = matched;
        if result < 0 {
            return Ok(-1);
        }
        if check_header_line(state, patch) != 0 {
            return Ok(-1);
        }
        if result > 0 {
            break;
        }
        pos += len;
        state.linenr += 1;
    }

    if patch.old_name.is_none() && patch.new_name.is_none() {
        let Some(def) = patch.def_name.clone() else {
            let plural = if state.p_value == 1 { "" } else { "s" };
            let msg = concat(&[
                b"git diff header lacks filename information when removing ",
                num(state.p_value).as_slice(),
                b" leading pathname component",
                plural.as_bytes(),
                b" at ",
                &state.patch_input_file,
                b":",
                num(state.linenr).as_slice(),
            ]);
            state.error(&msg);
            return Ok(-128);
        };
        patch.old_name = Some(def.clone());
        patch.new_name = Some(def);
    }
    if (patch.new_name.is_none() && patch.is_delete == 0)
        || (patch.old_name.is_none() && patch.is_new == 0)
    {
        let msg = concat(&[
            b"git diff header lacks filename information at ",
            &state.patch_input_file,
            b":",
            num(state.linenr).as_slice(),
        ]);
        state.error(&msg);
        return Ok(-128);
    }
    if patch.is_new > 0 && patch.old_name.is_some() {
        let msg = concat(&[
            b"git diff header has \"---\" before \"new file mode\" at ",
            &state.patch_input_file,
            b":",
            num(patch.extension_linenr).as_slice(),
        ]);
        state.error(&msg);
        return Ok(-128);
    }
    if patch.is_delete > 0 && patch.new_name.is_some() {
        let msg = concat(&[
            b"git diff header has \"+++\" before \"deleted file mode\" at ",
            &state.patch_input_file,
            b":",
            num(patch.extension_linenr).as_slice(),
        ]);
        state.error(&msg);
        return Ok(-128);
    }
    patch.is_toplevel_relative = true;
    Ok(pos as i32)
}

fn parse_num(line: &[u8]) -> Option<(u64, usize)> {
    if line.first().is_none_or(|byte| !byte.is_ascii_digit()) {
        return None;
    }
    let digits = line.iter().take_while(|byte| byte.is_ascii_digit()).count();
    let mut value = 0u64;
    for &byte in &line[..digits] {
        value = value.checked_mul(10)?.checked_add(u64::from(byte - b'0'))?;
    }
    Some((value, digits))
}

fn parse_range(
    line: &[u8],
    offset: usize,
    expect: &[u8],
    p1: &mut u64,
    p2: &mut u64,
) -> Option<usize> {
    if offset >= line.len() {
        return None;
    }
    let mut pos = offset;
    let (v1, digits) = parse_num(&line[pos..])?;
    *p1 = v1;
    pos += digits;
    *p2 = 1;
    if line.get(pos) == Some(&b',') {
        let (v2, digits2) = parse_num(&line[pos + 1..])?;
        *p2 = v2;
        pos += 1 + digits2;
    }
    if !line[pos..].starts_with(expect) {
        return None;
    }
    Some(pos + expect.len())
}

fn recount_diff(data: &[u8], fragment: &mut Fragment) {
    let mut oldlines = 0i64;
    let mut newlines = 0i64;
    let mut size = data.len();
    if size < 1 {
        return;
    }
    let mut pos = 0usize;
    loop {
        let len = linelen(&data[pos..pos + size], size);
        size = size.saturating_sub(len);
        pos += len;
        if size < 1 {
            break;
        }
        let next = &data[pos..pos + size];
        match next[0] {
            b' ' | b'\n' => {
                newlines += 1;
                oldlines += 1;
                continue;
            }
            b'-' => {
                oldlines += 1;
                continue;
            }
            b'+' => {
                newlines += 1;
                continue;
            }
            b'\\' => continue,
            _ => {}
        }
        // Upstream warns on unexpected lines; the internal `break` keeps the counts.
        break;
    }
    fragment.oldlines = oldlines.max(0) as usize;
    fragment.newlines = newlines.max(0) as usize;
}

fn parse_fragment_header(line: &[u8], fragment: &mut Fragment) -> Option<usize> {
    if line.is_empty() || line[line.len() - 1] != b'\n' {
        return None;
    }
    let mut oldpos = 0u64;
    let mut oldlines = 0u64;
    let mut newpos = 0u64;
    let mut newlines = 0u64;
    let offset = parse_range(line, 4, b" +", &mut oldpos, &mut oldlines)?;
    let offset = parse_range(line, offset, b" @@", &mut newpos, &mut newlines)?;
    fragment.oldpos = oldpos as usize;
    fragment.oldlines = oldlines as usize;
    fragment.newpos = newpos as usize;
    fragment.newlines = newlines as usize;
    Some(offset)
}

fn record_ws_error(
    state: &mut State<'_>,
    result: u32,
    line: &[u8],
    len: i64,
    linenr: usize,
) {
    if result == 0 {
        return;
    }
    state.whitespace_error += 1;
    if state.squelch_whitespace_errors != 0
        && state.squelch_whitespace_errors < state.whitespace_error
    {
        return;
    }
    let mut show_len = len;
    if result & WS_INCOMPLETE_LINE != 0 {
        show_len += 1;
    }
    let message = whitespace::error_string(result);
    if state.verbosity > -1 {
        let header = concat(&[
            &state.patch_input_file,
            b":",
            num(linenr).as_slice(),
            b": ",
            &message,
            b".\n",
        ]);
        let end = show_len.max(0) as usize;
        let shown = &line[..end.min(line.len())];
        let mut text = header;
        text.extend_from_slice(shown);
        text.push(b'\n');
        state.plain_err(&text);
    }
}

fn check_whitespace(state: &mut State<'_>, line: &[u8], len: usize, ws_rule: u32) {
    if len < 1 {
        return;
    }
    let content = &line[1..len.min(line.len())];
    let result = whitespace::ws_check(content, ws_rule);
    let show_len = (len as i64) - 2;
    let shown = if len > 1 { &line[1..] } else { &line[line.len()..] };
    let linenr = state.linenr;
    record_ws_error(state, result, shown, show_len, linenr);
}

fn check_old_for_crlf(patch: &mut Patch, line: &[u8], len: usize) {
    if len >= 2
        && len <= line.len()
        && line[len - 1] == b'\n'
        && line[len - 2] == b'\r'
    {
        patch.ws_rule |= WS_CR_AT_EOL;
        patch.crlf_in_old = true;
    }
}

fn adjust_incomplete(line: &[u8], len: usize, size: usize) -> usize {
    let first = match line.first() {
        Some(&byte) => byte,
        None => return 0,
    };
    if !matches!(first, b'\n' | b' ' | b'+' | b'-') {
        return 0;
    }
    if size < len.saturating_add(12) || line.get(len) != Some(&b'\\') || line.get(len + 1) != Some(&b' ') {
        return 0;
    }
    let nextlen = linelen(&line[len..], size - len);
    if nextlen < 12 {
        return 0;
    }
    nextlen
}

fn parse_fragment(
    state: &mut State<'_>,
    data: &[u8],
    patch: &mut Patch,
    fragment: &mut Fragment,
) -> crate::Result<i32> {
    let size = data.len();
    let header_len = linelen(data, size);
    if header_len == 0 || data.get(header_len.wrapping_sub(1)) != Some(&b'\n') {
        return Ok(-1);
    }
    let header = &data[..header_len];
    if patch.ws_rule & WS_INCOMPLETE_LINE != 0 {
        let mode = if state.apply_in_reverse {
            patch.old_mode
        } else if patch.new_mode != 0 {
            patch.new_mode
        } else {
            patch.old_mode
        };
        if mode & S_IFMT == S_IFLNK {
            patch.ws_rule &= !WS_INCOMPLETE_LINE;
        }
    }
    let Some(header_offset) = parse_fragment_header(header, fragment) else {
        return Ok(-1);
    };
    if header_offset > 0 && patch.recount {
        recount_diff(&data[header_offset..], fragment);
    }
    let mut oldlines = fragment.oldlines as i64;
    let mut newlines = fragment.newlines as i64;
    let mut leading = 0usize;
    let mut trailing = 0usize;
    let mut added = 0usize;
    let mut deleted = 0usize;
    let mut pos = header_len;
    let mut offset = header_len;
    state.linenr += 1;
    while pos < data.len() {
        if oldlines == 0 && newlines == 0 {
            break;
        }
        let remaining = &data[pos..];
        let orig_len = linelen(remaining, remaining.len());
        if orig_len == 0 || remaining[orig_len - 1] != b'\n' {
            return Ok(-1);
        }
        let line = &data[pos..pos + orig_len];
        let full_line = &data[pos..];
        let mut skip_len = adjust_incomplete(full_line, orig_len, data.len() - pos);
        let mut len = orig_len;
        if skip_len != 0 {
            len -= 1;
            skip_len += 1;
        }
        match line[0] {
            b'\n' | b' ' => {
                oldlines -= 1;
                newlines -= 1;
                if deleted == 0 && added == 0 {
                    leading += 1;
                }
                trailing += 1;
                check_old_for_crlf(patch, line, len);
                if !state.apply_in_reverse && state.ws_error_action == WsErrorAction::Correct {
                    if line[0] == b'\n' {
                        check_whitespace(state, b" \n", 2, patch.ws_rule);
                    } else {
                        check_whitespace(state, line, len, patch.ws_rule);
                    }
                }
            }
            b'-' => {
                if !state.apply_in_reverse {
                    check_old_for_crlf(patch, line, len);
                }
                if state.apply_in_reverse && state.ws_error_action != WsErrorAction::NoWarn {
                    check_whitespace(state, line, len, patch.ws_rule);
                }
                deleted += 1;
                oldlines -= 1;
                trailing = 0;
            }
            b'+' => {
                if state.apply_in_reverse {
                    check_old_for_crlf(patch, line, len);
                }
                if !state.apply_in_reverse && state.ws_error_action != WsErrorAction::NoWarn {
                    check_whitespace(state, line, len, patch.ws_rule);
                }
                added += 1;
                newlines -= 1;
                trailing = 0;
            }
            _ => return Ok(-1),
        }
        if skip_len != 0 {
            len += skip_len;
            state.linenr += 1;
        }
        pos += len;
        offset += len;
        state.linenr += 1;
    }
    if oldlines != 0 || newlines != 0 {
        return Ok(-1);
    }
    if !patch.recount && deleted == 0 && added == 0 {
        return Ok(-1);
    }
    fragment.leading = leading;
    fragment.trailing = trailing;
    patch.lines_added += added;
    patch.lines_deleted += deleted;
    if patch.is_new > 0 && oldlines != 0 {
        state.error(b"new file depends on old contents");
        return Ok(-1);
    }
    if patch.is_delete > 0 && newlines != 0 {
        state.error(b"deleted file still has contents");
        return Ok(-1);
    }
    Ok(offset as i32)
}

fn parse_single_patch(
    state: &mut State<'_>,
    data: &[u8],
    patch: &mut Patch,
) -> crate::Result<i32> {
    let mut offset = 0usize;
    let mut oldlines = 0usize;
    let mut newlines = 0usize;
    let mut context = 0usize;
    while data.len() - offset > 4 && data[offset..].starts_with(b"@@ -") {
        let mut fragment = Fragment {
            leading: 0,
            trailing: 0,
            oldpos: 0,
            oldlines: 0,
            newpos: 0,
            newlines: 0,
            patch: Vec::new(),
            rejected: false,
            linenr: state.linenr,
            binary_patch_method: 0,
        };
        let len = parse_fragment(state, &data[offset..], patch, &mut fragment)?;
        if len <= 0 {
            let msg = concat(&[
                b"corrupt patch at ",
                &state.patch_input_file,
                b":",
                num(state.linenr).as_slice(),
            ]);
            state.error(&msg);
            return Ok(-1);
        }
        let len = len as usize;
        fragment.patch = data[offset..offset + len].to_vec();
        oldlines += fragment.oldlines;
        newlines += fragment.newlines;
        context += fragment.leading + fragment.trailing;
        patch.fragments.push(fragment);
        offset += len;
    }
    let many_fragments = patch.fragments.len() > 1;
    if patch.is_new < 0 && (oldlines != 0 || many_fragments) {
        patch.is_new = 0;
    }
    if patch.is_delete < 0 && (newlines != 0 || many_fragments) {
        patch.is_delete = 0;
    }
    if patch.is_new > 0 && oldlines != 0 {
        let msg = concat(&[
            b"new file ",
            patch.new_name.as_deref().unwrap_or(b""),
            b" depends on old contents",
        ]);
        state.error(&msg);
        return Ok(-1);
    }
    if patch.is_delete > 0 && newlines != 0 {
        let msg = concat(&[
            b"deleted file ",
            patch.old_name.as_deref().unwrap_or(b""),
            b" still has contents",
        ]);
        state.error(&msg);
        return Ok(-1);
    }
    if patch.is_delete == 0 && newlines == 0 && context != 0 && state.verbosity > -1 {
        let msg = concat(&[
            b"** warning: file ",
            patch.new_name.as_deref().unwrap_or(b""),
            b" becomes empty but is not deleted\n",
        ]);
        state.plain_err(&msg);
    }
    Ok(offset as i32)
}

fn metadata_changes(patch: &Patch) -> bool {
    patch.is_rename
        || patch.is_copy
        || patch.is_new > 0
        || patch.is_delete > 0
        || (patch.old_mode != 0 && patch.new_mode != 0 && patch.old_mode != patch.new_mode)
}

const EN85: &[u8; 85] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";

fn de85(byte: u8) -> i32 {
    EN85.iter().position(|&b| b == byte).map_or(-1, |at| at as i32 + 1)
}

fn decode_85(dst: &mut Vec<u8>, buffer: &[u8], mut len: usize) -> bool {
    let mut at = 0usize;
    while len > 0 {
        let mut acc: u32 = 0;
        let mut count = 4;
        loop {
            let Some(&ch) = buffer.get(at) else { return false };
            at += 1;
            let de = de85(ch);
            let de = if de > 0 { de - 1 } else { return false };
            acc = acc.wrapping_mul(85).wrapping_add(de as u32);
            count -= 1;
            if count == 0 {
                break;
            }
        }
        let Some(&ch) = buffer.get(at) else { return false };
        at += 1;
        let de = de85(ch);
        if de <= 0 {
            return false;
        }
        let de = (de - 1) as u32;
        if u32::MAX / 85 < acc {
            return false;
        }
        acc *= 85;
        if u32::MAX - de < acc {
            return false;
        }
        acc += de;
        let mut out_count = len.min(4);
        len -= out_count;
        while out_count > 0 {
            acc = acc.rotate_left(8);
            dst.push((acc & 0xff) as u8);
            out_count -= 1;
        }
    }
    true
}

fn inflate_it(data: &[u8], inflated_size: usize) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let mut reader = crate::zlib::Reader::new(data);
    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => {
                if out.len() + count > inflated_size {
                    return None;
                }
                out.extend_from_slice(&chunk[..count]);
            }
            Err(_) => return None,
        }
    }
    if !reader.finished() || out.len() != inflated_size {
        return None;
    }
    Some(out)
}

struct BinaryHunk {
    fragment: Option<Fragment>,
    status: i32,
    used: usize,
}

fn binary_corrupt(
    state: &mut State<'_>,
    error_msg: Option<&[u8]>,
    data: &[u8],
    pos: usize,
    llen: usize,
    used: usize,
) -> BinaryHunk {
    let msg = if let Some(msg) = error_msg {
        msg.to_vec()
    } else {
        let content_len = llen.saturating_sub(1);
        let line = &data[pos.min(data.len())..];
        concat(&[
            b"corrupt binary patch at ",
            &state.patch_input_file,
            b":",
            num(state.linenr.saturating_sub(1)).as_slice(),
            b": ",
            &line[..content_len.min(line.len())],
        ])
    };
    state.error(&msg);
    BinaryHunk { fragment: None, status: -1, used }
}

fn parse_binary_hunk(state: &mut State<'_>, data: &[u8]) -> BinaryHunk {
    let size = data.len();
    let llen = linelen(data, size);
    let mut used = llen;
    let header = &data[..llen.min(data.len())];
    let (method, origlen) = if header.starts_with(b"delta ") {
        let (value, _) = crate::number::strtoul(&header[6..], crate::number::Radix::Decimal);
        (BINARY_DELTA_DEFLATED, value)
    } else if header.starts_with(b"literal ") {
        let (value, _) = crate::number::strtoul(&header[8..], crate::number::Radix::Decimal);
        (BINARY_LITERAL_DEFLATED, value)
    } else {
        return BinaryHunk { fragment: None, status: 0, used };
    };
    if origlen >= super::MAX_APPLY_SIZE as u64 {
        state.error(b"patch too large");
        return BinaryHunk { fragment: None, status: -1, used };
    }
    let mut pos = llen;
    state.linenr += 1;
    let mut compressed = Vec::new();
    loop {
        let remaining = &data[pos.min(data.len())..];
        let line_len = linelen(remaining, remaining.len());
        used += line_len;
        let line_start = pos;
        let line = &remaining[..line_len.min(remaining.len())];
        state.linenr += 1;
        if line_len == 1 {
            pos += 1;
            break;
        }
        if line_len < 7 || (line_len - 2) % 5 != 0 {
            return binary_corrupt(state, None, data, line_start, line_len, used);
        }
        let max_byte_length = (line_len - 2) / 5 * 4;
        let first = match line.first() {
            Some(&byte) => byte,
            None => return binary_corrupt(state, None, data, line_start, line_len, used),
        };
        let byte_length = if first.is_ascii_uppercase() {
            (first - b'A' + 1) as usize
        } else if first.is_ascii_lowercase() {
            (first - b'a' + 27) as usize
        } else {
            return binary_corrupt(state, None, data, line_start, line_len, used);
        };
        if max_byte_length < byte_length || byte_length <= max_byte_length.saturating_sub(4) {
            return binary_corrupt(state, None, data, line_start, line_len, used);
        }
        let mut decoded = Vec::with_capacity(byte_length);
        if !decode_85(&mut decoded, &line[1..], byte_length) {
            return binary_corrupt(state, None, data, line_start, line_len, used);
        }
        compressed.extend_from_slice(&decoded);
        pos += line_len;
    }
    let origlen = origlen as usize;
    let Some(inflated) = inflate_it(&compressed, origlen) else {
        return binary_corrupt(state, None, data, pos, 1, used);
    };
    let fragment = Fragment {
        leading: 0,
        trailing: 0,
        oldpos: 0,
        oldlines: 0,
        newpos: 0,
        newlines: 0,
        patch: inflated,
        rejected: false,
        linenr: 0,
        binary_patch_method: method,
    };
    BinaryHunk { fragment: Some(fragment), status: 0, used }
}

fn parse_binary_into(
    state: &mut State<'_>,
    data: &[u8],
    patch: &mut Patch,
) -> crate::Result<i32> {
    let forward = parse_binary_hunk(state, data);
    if forward.fragment.is_none() && forward.status == 0 {
        let msg = concat(&[
            b"unrecognized binary patch at ",
            &state.patch_input_file,
            b":",
            num(state.linenr.saturating_sub(1)).as_slice(),
        ]);
        state.error(&msg);
        return Ok(-1);
    }
    if forward.status != 0 {
        return Ok(forward.status);
    }
    let forward_fragment = forward.fragment.unwrap();
    let reverse = parse_binary_hunk(state, &data[forward.used..]);
    if reverse.fragment.is_none() && reverse.status != 0 {
        return Ok(reverse.status);
    }
    let mut used = forward.used;
    patch.fragments = vec![forward_fragment];
    if let Some(reverse_fragment) = reverse.fragment {
        used += reverse.used;
        patch.fragments.push(reverse_fragment);
    }
    patch.is_binary = true;
    Ok(used as i32)
}

fn prefix_patch(state: &State<'_>, patch: &mut Patch) {
    if state.prefix.is_empty() || patch.is_toplevel_relative {
        return;
    }
    for name in [&mut patch.new_name, &mut patch.old_name] {
        if let Some(value) = name.as_mut() {
            *value = super::prefix_filename(&state.prefix, value);
        }
    }
}

pub(crate) fn use_patch(state: &State<'_>, patch: &Patch) -> bool {
    let Some(pathname) = patch.new_name.as_deref().or(patch.old_name.as_deref()) else { return false };
    if !state.prefix.is_empty() {
        let Some(rest) = pathname.strip_prefix(&state.prefix[..]) else { return false };
        if rest.is_empty() {
            return false;
        }
    }
    for (pattern, exclude) in &state.limits {
        if crate::wildmatch::matches(pattern, pathname, crate::wildmatch::Flags::default()) {
            return !*exclude;
        }
    }
    !state.has_include
}

pub(crate) fn reverse_patches(patch: &mut Patch) {
    std::mem::swap(&mut patch.new_name, &mut patch.old_name);
    if patch.new_mode != 0 || patch.is_delete != 0 {
        std::mem::swap(&mut patch.new_mode, &mut patch.old_mode);
    }
    std::mem::swap(&mut patch.is_new, &mut patch.is_delete);
    std::mem::swap(&mut patch.lines_added, &mut patch.lines_deleted);
    std::mem::swap(&mut patch.old_oid_prefix, &mut patch.new_oid_prefix);
    for fragment in &mut patch.fragments {
        std::mem::swap(&mut fragment.newpos, &mut fragment.oldpos);
        std::mem::swap(&mut fragment.newlines, &mut fragment.oldlines);
    }
}

pub(crate) fn parse_chunk(
    state: &mut State<'_>,
    data: &[u8],
    patch: &mut Patch,
) -> crate::Result<i32> {
    let mut hdrsize = 0usize;
    let offset = find_header_into(state, data, &mut hdrsize, patch)?;
    if offset < 0 {
        return Ok(offset);
    }
    let offset = offset as usize;
    prefix_patch(state, patch);
    if !use_patch(state, patch) {
        patch.ws_rule = 0;
    } else {
        let name = patch.new_name.as_deref().or(patch.old_name.as_deref()).unwrap_or(b"");
        let rule = state.whitespace_rule(name)?;
        patch.ws_rule = rule;
    }
    let rest = &data[offset + hdrsize..];
    let patchsize = parse_single_patch(state, rest, patch)?;
    if patchsize < 0 {
        return Ok(-128);
    }
    let mut patchsize = patchsize as usize;
    if patchsize == 0 {
        let hd = offset + hdrsize;
        let remaining = &data[hd..];
        let llen = linelen(remaining, remaining.len());
        if llen == b"GIT binary patch\n".len()
            && &remaining[..llen] == b"GIT binary patch\n"
        {
            state.linenr += 1;
            let used = parse_binary_into(state, &remaining[llen..], patch)?;
            if used < 0 {
                return Ok(-1);
            }
            patchsize = if used > 0 { used as usize + llen } else { 0 };
        } else if hd + llen >= 8
            && &data[hd + llen - 8..hd + llen] == b" differ\n"
        {
            for header in [b"Binary files ".as_slice(), b"Files ".as_slice()] {
                if header.len() < data.len() - hd && data[hd..].starts_with(header) {
                    state.linenr += 1;
                    patch.is_binary = true;
                    patchsize = llen;
                    break;
                }
            }
        }
        if (state.apply || state.check) && !patch.is_binary && !metadata_changes(patch) {
            let msg = concat(&[
                b"patch with only garbage at ",
                &state.patch_input_file,
                b":",
                num(state.linenr).as_slice(),
            ]);
            state.error(&msg);
            return Ok(-128);
        }
    }
    Ok((offset + hdrsize + patchsize) as i32)
}

fn find_header_into(
    state: &mut State<'_>,
    data: &[u8],
    hdrsize: &mut usize,
    patch: &mut Patch,
) -> crate::Result<i32> {
    patch.is_toplevel_relative = false;
    patch.is_rename = false;
    patch.is_copy = false;
    patch.is_new = -1;
    patch.is_delete = -1;
    patch.old_mode = 0;
    patch.new_mode = 0;
    patch.old_name = None;
    patch.new_name = None;
    let size = data.len();
    let mut pos = 0usize;
    while pos < size {
        let remaining = size - pos;
        let len = linelen(&data[pos..], remaining);
        if len == 0 {
            break;
        }
        let line = &data[pos..pos + len];
        if len >= 6 && line.starts_with(b"@@ -") {
            let mut dummy = Fragment {
                leading: 0,
                trailing: 0,
                oldpos: 0,
                oldlines: 0,
                newpos: 0,
                newlines: 0,
                patch: Vec::new(),
                rejected: false,
                linenr: 0,
                binary_patch_method: 0,
            };
            if parse_fragment_header(line, &mut dummy).is_none() {
                pos += len;
                state.linenr += 1;
                continue;
            }
            let msg = concat(&[
                b"patch fragment without header at ",
                &state.patch_input_file,
                b":",
                num(state.linenr).as_slice(),
                b": ",
                &line[..len.saturating_sub(1)],
            ]);
            state.error(&msg);
            return Ok(-128);
        }
        if len > 11 && line.starts_with(b"diff --git ") {
            let linenr = state.linenr;
            let git_hdr_len = parse_git_diff_header(state, &data[pos..], len, patch)?;
            if git_hdr_len < 0 {
                return Ok(-128);
            }
            if git_hdr_len as usize <= len {
                let msg = concat(&[
                    b"corrupt patch: empty \"diff --git\" header at ",
                    &state.patch_input_file,
                    b":",
                    num(linenr).as_slice(),
                ]);
                state.error(&msg);
                return Ok(-128);
            }
            *hdrsize = git_hdr_len as usize;
            return Ok(pos as i32);
        }
        if remaining < len + 6 {
            break;
        }
        if line.starts_with(b"--- ") && data[pos + len..].starts_with(b"+++ ") {
            let nextlen = linelen(&data[pos + len..], remaining - len);
            if remaining >= nextlen + 14
                && data[pos + len + nextlen..].starts_with(b"@@ -")
            {
                let second = &data[pos + len..pos + len + nextlen];
                parse_traditional_patch(state, line, second, patch)?;
                *hdrsize = len + nextlen;
                state.linenr += 2;
                return Ok(pos as i32);
            }
        }
        pos += len;
        state.linenr += 1;
    }
    Ok(-1)
}

pub(crate) fn record_blank_at_eof(state: &mut State<'_>, linenr: usize) {
    record_ws_error(state, whitespace::WS_BLANK_AT_EOF, b"+", 1, linenr);
}
