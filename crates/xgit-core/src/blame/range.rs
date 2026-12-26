//! `-L` line ranges, ported from upstream `line-range.c`.

use crate::number;
use crate::regex::{Flags, LineStart, Regex, Syntax};
use crate::userdiff::Funcname;
use crate::Error;

/// The final image as lines, for the callbacks upstream passes to `line-range.c`.
pub struct LineLookup<'a> {
    pub data: &'a [u8],
    /// Where each line starts, with a final entry at `data.len()`.
    pub starts: &'a [usize],
}

impl LineLookup<'_> {
    pub fn line_count(&self) -> i64 {
        self.starts.len().saturating_sub(1) as i64
    }

    /// Upstream `blame_nth_line`: line `index`, with `line_count()` being the end.
    pub fn nth_line(&self, index: i64) -> &[u8] {
        let index = index.max(0) as usize;
        let start = self.starts[index.min(self.starts.len() - 1)];
        if index + 1 >= self.starts.len() {
            return &self.data[start.min(self.data.len())..start.min(self.data.len())];
        }
        &self.data[start..self.starts[index + 1]]
    }

    fn nth_start(&self, index: i64) -> usize {
        self.starts[(index.max(0) as usize).min(self.starts.len() - 1)]
    }
}

/// Upstream `parse_range_arg`. `Ok(None)` means the argument is malformed, which the caller
/// answers with its usage text.
pub fn parse_range_arg(
    arg: &[u8],
    lines: &LineLookup<'_>,
    mut anchor: i64,
    funcname: Option<&Funcname>,
    utf8: bool,
) -> Result<Option<(i64, i64)>, Error> {
    let count = lines.line_count();
    if anchor < 1 {
        anchor = 1;
    }
    if anchor > count {
        anchor = count + 1;
    }
    if arg.first() == Some(&b':')
        || (arg.first() == Some(&b'^') && arg.get(1) == Some(&b':'))
    {
        return parse_range_funcname(arg, lines, anchor, funcname, utf8, count);
    }
    let mut begin = 0i64;
    let mut end = 0i64;
    let rest = match parse_loc(arg, lines, count, -anchor, Some(&mut begin), utf8)? {
        Some(rest) => rest,
        None => return Ok(None),
    };
    let rest = if rest.first() == Some(&b',') {
        match parse_loc(&rest[1..], lines, count, begin + 1, Some(&mut end), utf8)? {
            Some(rest) => rest,
            None => return Ok(None),
        }
    } else {
        rest
    };
    if !rest.is_empty() {
        return Ok(None);
    }
    if begin != 0 && end != 0 && end < begin {
        std::mem::swap(&mut begin, &mut end);
    }
    Ok(Some((begin, end)))
}

fn parse_loc<'a>(
    spec: &'a [u8],
    lines: &LineLookup<'_>,
    line_count: i64,
    begin: i64,
    ret: Option<&mut i64>,
    utf8: bool,
) -> Result<Option<&'a [u8]>, Error> {
    if begin >= 1 && matches!(spec.first(), Some(b'+' | b'-')) {
        let (number, used) = match number::leading_decimal(&spec[1..]) {
            Some((value, used)) if used > 0 => (value, used),
            _ => return Ok(Some(spec)),
        };
        let rest = &spec[1 + used..];
        if let Some(out) = ret {
            if number == 0 {
                return Err(Error::fatal("-L invalid empty range"));
            }
            let num = if spec[0] == b'-' { -number } else { number };
            *out = if num > 0 {
                begin + num - 2
            } else if num == 0 {
                begin
            } else if begin + num > 0 {
                begin + num
            } else {
                1
            };
        }
        return Ok(Some(rest));
    }
    if let Some((number, used)) = number::leading_decimal(spec)
        && used > 0
    {
        if let Some(out) = ret {
            if number <= 0 {
                return Err(Error::fatal(format!("-L invalid line number: {number}").into_bytes()));
            }
            *out = number;
        }
        return Ok(Some(&spec[used..]));
    }

    let mut begin = begin;
    let mut spec = spec;
    if begin < 0 {
        if spec.first() != Some(&b'^') {
            begin = -begin;
        } else {
            begin = 1;
            spec = &spec[1..];
        }
    }
    if spec.first() != Some(&b'/') {
        return Ok(Some(spec));
    }
    let mut term = 1usize;
    while term < spec.len() && spec[term] != b'/' {
        if spec[term] == b'\\' && term + 1 < spec.len() {
            term += 1;
        }
        term += 1;
    }
    if spec.get(term) != Some(&b'/') {
        return Ok(Some(spec));
    }
    if ret.is_none() {
        return Ok(Some(&spec[term + 1..]));
    }
    let pattern = &spec[1..term];
    begin -= 1;
    let flags = Flags { ignore_case: false, newline: true, utf8 };
    let regex = Regex::compile(pattern, Syntax::Basic, flags).map_err(|cause| {
        let reason = match cause {
            crate::regex::CompileError::Invalid(text) => text,
            crate::regex::CompileError::Unsupported(_) => "unsupported expression",
        };
        let mut message = b"-L parameter '".to_vec();
        message.extend_from_slice(pattern);
        message.extend_from_slice(
            format!("' starting at line {}: {reason}", begin + 1).as_bytes(),
        );
        Error::Fatal(message)
    })?;
    let start_byte = lines.nth_start(begin);
    let Some(found) = regex
        .find(&lines.data[start_byte..], LineStart::Yes)
        .map_err(|error| error)?
    else {
        let mut message = b"-L parameter '".to_vec();
        message.extend_from_slice(pattern);
        message.extend_from_slice(
            format!("' starting at line {}: no match", begin + 1).as_bytes(),
        );
        return Err(Error::Fatal(message));
    };
    let cp = start_byte + found.start;
    let mut line_start = start_byte;
    let mut at = begin;
    loop {
        let goes_on = at < line_count;
        at += 1;
        if !goes_on {
            break;
        }
        let next_start = lines.nth_start(at);
        if line_start <= cp && cp < next_start {
            break;
        }
        line_start = next_start;
    }
    if let Some(out) = ret {
        *out = at;
    }
    Ok(Some(&spec[term + 1..]))
}

fn match_funcname(driver: Option<&Funcname>, line: &[u8]) -> bool {
    if let Some(driver) = driver {
        return driver.find(line).is_some();
    }
    match line.first() {
        Some(&byte) => byte.is_ascii_alphabetic() || byte == b'_' || byte == b'$',
        None => false,
    }
}

fn parse_range_funcname(
    arg: &[u8],
    lines: &LineLookup<'_>,
    mut anchor: i64,
    funcname: Option<&Funcname>,
    utf8: bool,
    line_count: i64,
) -> Result<Option<(i64, i64)>, Error> {
    let mut arg = arg;
    if arg.first() == Some(&b'^') {
        anchor = 1;
        arg = &arg[1..];
    }
    debug_assert_eq!(arg.first(), Some(&b':'));
    let mut term = 1usize;
    while term < arg.len() && arg[term] != b':' {
        if arg[term] == b'\\' && term + 1 < arg.len() {
            term += 1;
        }
        term += 1;
    }
    if term == 1 {
        return Ok(None);
    }
    if !term_is_end(arg, term) {
        return Ok(None);
    }
    let pattern = &arg[1..term];
    anchor -= 1;
    let start = lines.nth_start(anchor);
    let flags = Flags { ignore_case: false, newline: true, utf8 };
    let regex = Regex::compile(pattern, Syntax::Basic, flags).map_err(|cause| {
        let reason = match cause {
            crate::regex::CompileError::Invalid(text) => text,
            crate::regex::CompileError::Unsupported(_) => "unsupported expression",
        };
        let mut message = b"-L parameter '".to_vec();
        message.extend_from_slice(pattern);
        message.extend_from_slice(format!("': {reason}").as_bytes());
        Error::Fatal(message)
    })?;
    let mut search_from = start;
    let matched_line: usize;
    loop {
        if search_from >= lines.data.len() {
            let mut message = b"-L parameter '".to_vec();
            message.extend_from_slice(pattern);
            message.extend_from_slice(
                format!("' starting at line {}: no match", anchor + 1).as_bytes(),
            );
            return Err(Error::Fatal(message));
        }
        let found = regex
            .find(&lines.data[search_from..], LineStart::Yes)
            .map_err(|error| error)?;
        let Some(found) = found else {
            let mut message = b"-L parameter '".to_vec();
            message.extend_from_slice(pattern);
            message.extend_from_slice(
                format!("' starting at line {}: no match", anchor + 1).as_bytes(),
            );
            return Err(Error::Fatal(message));
        };
        let mut bol = search_from + found.start;
        while bol > search_from {
            bol -= 1;
            if lines.data[bol] == b'\n' {
                bol += 1;
                break;
            }
        }
        let mut eol = search_from + found.end;
        while eol < lines.data.len() && lines.data[eol] != b'\n' {
            eol += 1;
        }
        if eol < lines.data.len() {
            eol += 1;
        }
        let line = &lines.data[bol..eol];
        if match_funcname(funcname, line) {
            matched_line = bol;
            break;
        }
        if eol >= lines.data.len() {
            let mut message = b"-L parameter '".to_vec();
            message.extend_from_slice(pattern);
            message.extend_from_slice(
                format!("' starting at line {}: no match", anchor + 1).as_bytes(),
            );
            return Err(Error::Fatal(message));
        }
        search_from = eol;
    }
    let matched = matched_line;
    let mut begin = 0i64;
    while matched > lines.nth_start(begin) {
        begin += 1;
    }
    if begin >= line_count {
        let mut message = b"-L parameter '".to_vec();
        message.extend_from_slice(pattern);
        message.extend_from_slice(b"' matches at EOF");
        return Err(Error::Fatal(message));
    }
    let mut end = begin + 1;
    while end < line_count {
        let line = lines.nth_line(end);
        if match_funcname(funcname, line) {
            break;
        }
        end += 1;
    }
    Ok(Some((begin + 1, end)))
}

fn term_is_end(arg: &[u8], term: usize) -> bool {
    term == arg.len()
}

/// Upstream `sort_and_merge_range_set`: sorted, overlapping and adjacent ranges merged, empty
/// ones dropped.
pub fn merge_ranges(mut ranges: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    ranges.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    let mut out: Vec<(i64, i64)> = Vec::new();
    for (start, end) in ranges {
        if start == end {
            continue;
        }
        if let Some(last) = out.last_mut()
            && start <= last.1
        {
            if last.1 < end {
                last.1 = end;
            }
        } else {
            out.push((start, end));
        }
    }
    out
}
