//! Searching one source and printing matching lines.

use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::attributes::{Attributes, Sources};
use crate::convert::Converter;
use crate::environment::Environment;
use crate::grep::{
    DriverLookup, Drivers, Funcname, GrepContext, GrepOptions, check_hit_marker, clear_hit_marker,
    write_bytes,
};
use crate::odb::Notices;
use crate::oid::{HashKind, Oid};
use crate::regex::LineStart;
use crate::userdiff::{Textconv, UserDiff};
use crate::Result;

use super::pattern::{match_line, next_match_in};

pub struct SearchEnvironment<'a> {
    pub attributes: Option<&'a Attributes>,
    pub sources: Sources<'a>,
    pub converter: Option<&'a Converter>,
    pub userdiff: &'a UserDiff,
    pub drivers: &'a Drivers,
    pub environment: &'a Environment,
    pub notices: &'a Notices,
    pub hash: HashKind,
}

pub enum SourceKind<'a> {
    File { root: Option<&'a std::path::Path>, path: &'a [u8] },
    Oid(Oid),
    Bytes(&'a [u8]),
}

pub struct SearchSource<'a> {
    /// The already formatted output name.
    pub name: &'a [u8],
    /// The path relative to the worktree or tree root, for attributes.
    pub path: Option<&'a [u8]>,
    pub kind: SourceKind<'a>,
}

const FIRST_FEW_BYTES: usize = 8000;

fn buffer_is_binary(data: &[u8]) -> bool {
    let limit = data.len().min(FIRST_FEW_BYTES);
    data[..limit].contains(&0)
}

fn load_data(environment: &SearchEnvironment<'_>, kind: &SourceKind<'_>) -> Result<Option<Vec<u8>>> {
    match kind {
        SourceKind::File { root, path } => {
            let relative = Path::new(std::ffi::OsStr::from_bytes(path));
            let full = match root {
                Some(root) => root.join(relative),
                None => relative.to_path_buf(),
            };
            let Ok(metadata) = fs::symlink_metadata(&full) else { return Ok(None) };
            if !metadata.is_file() {
                return Ok(None);
            }
            match fs::read(&full) {
                Ok(data) => Ok(Some(data)),
                Err(_) => Ok(None),
            }
        }
        SourceKind::Oid(oid) => {
            let Some(odb) = environment.sources.odb else { return Ok(None) };
            let object = odb.read(oid)?;
            Ok(object.map(|object| object.data))
        }
        SourceKind::Bytes(data) => Ok(Some(data.to_vec())),
    }
}

fn source_oid(kind: &SourceKind<'_>, hash: HashKind) -> Oid {
    match kind {
        SourceKind::Oid(oid) => *oid,
        SourceKind::File { .. } | SourceKind::Bytes(_) => Oid::null(hash),
    }
}

fn is_empty_line(line: &[u8]) -> bool {
    line.iter().all(|&byte| crate::ctype::is_space(byte))
}

struct Searcher<'a, 'b> {
    options: &'a mut GrepOptions,
    name: &'b [u8],
    data: &'b [u8],
    funcname: &'b Funcname,
    out: &'a mut dyn Write,
}

impl Searcher<'_, '_> {
    fn output_color(&mut self, bytes: &[u8], color: Option<Vec<u8>>) -> Result<()> {
        if self.options.want_color
            && let Some(color) = color
            && !color.is_empty()
        {
            write_bytes(&mut *self.out, &color)?;
            write_bytes(&mut *self.out, bytes)?;
            write_bytes(&mut *self.out, b"\x1b[m")?;
        } else {
            write_bytes(&mut *self.out, bytes)?;
        }
        Ok(())
    }

    fn slot(&self, slot: super::ColorSlot) -> Vec<u8> {
        if self.options.want_color { self.options.colors[slot.index()].clone() } else { Vec::new() }
    }

    fn output_sep(&mut self, sign: u8) -> Result<()> {
        if self.options.null_following_name {
            write_bytes(&mut *self.out, b"\0")
        } else {
            let color = self.slot(super::ColorSlot::Separator);
            self.output_color(&[sign], Some(color))
        }
    }

    fn show_name(&mut self) -> Result<()> {
        let color = self.slot(super::ColorSlot::Filename);
        self.output_color(self.name, Some(color))?;
        write_bytes(&mut *self.out, if self.options.null_following_name { b"\0" } else { b"\n" })
    }

    fn show_line_header(&mut self, lno: u32, cno: i64, sign: u8) -> Result<()> {
        if self.options.heading && self.options.last_shown == 0 {
            let color = self.slot(super::ColorSlot::Filename);
            self.output_color(self.name, Some(color))?;
            write_bytes(&mut *self.out, b"\n")?;
        }
        self.options.last_shown = lno;
        if !self.options.heading && self.options.pathname {
            let color = self.slot(super::ColorSlot::Filename);
            self.output_color(self.name, Some(color))?;
            self.output_sep(sign)?;
        }
        if self.options.linenum {
            let buffer = lno.to_string().into_bytes();
            let color = self.slot(super::ColorSlot::LineNo);
            self.output_color(&buffer, Some(color))?;
            self.output_sep(sign)?;
        }
        if self.options.columnnum && cno != 0 {
            let buffer = cno.to_string().into_bytes();
            let color = self.slot(super::ColorSlot::ColumnNo);
            self.output_color(&buffer, Some(color))?;
            self.output_sep(sign)?;
        }
        Ok(())
    }

    fn show_line(&mut self, line: &[u8], lno: u32, cno: i64, sign: u8) -> Result<()> {
        if self.options.file_break && self.options.last_shown == 0 {
            if self.options.show_hunk_mark {
                write_bytes(&mut *self.out, b"\n")?;
            }
        } else if self.options.pre_context > 0
            || self.options.post_context > 0
            || self.options.funcbody
        {
            if self.options.last_shown == 0 {
                if self.options.show_hunk_mark {
                    let color = self.slot(super::ColorSlot::Separator);
                    self.output_color(b"--", Some(color))?;
                    write_bytes(&mut *self.out, b"\n")?;
                }
            } else if lno > self.options.last_shown + 1 {
                let color = self.slot(super::ColorSlot::Separator);
                self.output_color(b"--", Some(color))?;
                write_bytes(&mut *self.out, b"\n")?;
            }
        }
        if !self.options.only_matching {
            self.show_line_header(lno, cno, sign)?;
        }
        let mut line_color: Option<Vec<u8>> = None;
        let mut match_color: Option<Vec<u8>> = None;
        if self.options.want_color {
            match sign {
                b':' => {
                    match_color = Some(self.slot(super::ColorSlot::MatchSelected));
                    line_color = Some(self.slot(super::ColorSlot::Selected));
                }
                b'-' => {
                    match_color = Some(self.slot(super::ColorSlot::MatchContext));
                    line_color = Some(self.slot(super::ColorSlot::Context));
                }
                b'=' => {
                    match_color = Some(self.slot(super::ColorSlot::MatchContext));
                    line_color = Some(self.slot(super::ColorSlot::Function));
                }
                _ => {
                    match_color = Some(self.slot(super::ColorSlot::MatchContext));
                }
            }
        }
        if self.options.want_color || self.options.only_matching {
            let mut matches = Vec::new();
            let mut offset = 0usize;
            let mut line_start = LineStart::Yes;
            loop {
                if offset > line.len() {
                    break;
                }
                let Some(range) = next_match_in(self.options, &line[offset..], GrepContext::Body, line_start)
                else {
                    break;
                };
                if range.start == range.end {
                    break;
                }
                matches.push((offset + range.start, offset + range.end));
                offset += range.end;
                line_start = LineStart::No;
            }
            let mut consumed = 0usize;
            for (start, end) in matches {
                let header_col = (start + 1) as i64;
                if self.options.only_matching {
                    self.show_line_header(lno, header_col, sign)?;
                } else {
                    self.output_color(&line[consumed..start], line_color.clone())?;
                }
                self.output_color(&line[start..end], match_color.clone())?;
                if self.options.only_matching {
                    write_bytes(&mut *self.out, b"\n")?;
                }
                consumed = end;
            }
            if !self.options.only_matching {
                self.output_color(&line[consumed..], line_color)?;
                write_bytes(&mut *self.out, b"\n")?;
            }
        } else {
            write_bytes(&mut *self.out, line)?;
            write_bytes(&mut *self.out, b"\n")?;
        }
        Ok(())
    }

    fn match_funcname(&self, line: &[u8]) -> bool {
        self.funcname.matches(line)
    }

    fn show_funcname_line(&mut self, bol: usize, lno: u32) -> Result<()> {
        let data = self.data;
        let mut start = bol;
        let mut line_no = lno;
        while start > 0 {
            let mut end = start - 1;
            while end > 0 && data[end - 1] != b'\n' {
                end -= 1;
            }
            line_no = line_no.saturating_sub(1);
            if line_no <= self.options.last_shown {
                break;
            }
            if self.match_funcname(&data[end..start - 1]) {
                self.show_line(&data[end..start - 1], line_no, 0, b'=')?;
                break;
            }
            start = end;
        }
        Ok(())
    }

    fn show_pre_context(&mut self, bol: usize, end: usize, lno: u32) -> Result<()> {
        let data = self.data;
        let mut cur = lno;
        let mut from = 1u32;
        let mut funcname_lno = 0u32;
        let mut funcname_needed = self.options.funcname;
        let mut comment_needed = false;
        if self.options.pre_context < lno {
            from = lno - self.options.pre_context;
        }
        if from <= self.options.last_shown {
            from = self.options.last_shown + 1;
        }
        let orig_from = from;
        if self.options.funcbody {
            if self.match_funcname(&data[bol..end]) {
                comment_needed = true;
            } else {
                funcname_needed = true;
            }
            from = self.options.last_shown + 1;
        }
        let mut start = bol;
        while start > 0 && cur > from {
            let next_bol = start;
            let prev_eol = start - 1;
            let mut prev_start = prev_eol;
            while prev_start > 0 && data[prev_start - 1] != b'\n' {
                prev_start -= 1;
            }
            cur -= 1;
            if comment_needed
                && (is_empty_line(&data[prev_start..prev_eol])
                    || self.match_funcname(&data[prev_start..prev_eol]))
            {
                comment_needed = false;
                from = orig_from;
                if cur < from {
                    cur += 1;
                    start = next_bol;
                    break;
                }
            }
            if funcname_needed && self.match_funcname(&data[prev_start..prev_eol]) {
                funcname_lno = cur;
                funcname_needed = false;
                if self.options.funcbody {
                    comment_needed = true;
                } else {
                    from = orig_from;
                }
            }
            start = prev_start;
        }
        if self.options.funcname && funcname_needed {
            self.show_funcname_line(start, cur)?;
        }
        let mut cursor_start = start;
        let mut cursor_cur = cur;
        while cursor_cur < lno {
            let mut cursor_end = cursor_start;
            while cursor_end < data.len() && data[cursor_end] != b'\n' {
                cursor_end += 1;
            }
            let sign = if cursor_cur == funcname_lno { b'=' } else { b'-' };
            self.show_line(&data[cursor_start..cursor_end], cursor_cur, 0, sign)?;
            cursor_start = cursor_end + 1;
            cursor_cur += 1;
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn grep_source_1(
    options: &mut GrepOptions,
    _environment: &SearchEnvironment<'_>,
    source: &SearchSource<'_>,
    funcname: &Funcname,
    data: &[u8],
    binary_match_only: bool,
    collect_hits: bool,
    out: &mut dyn Write,
) -> Result<bool> {
    if (options.pre_context > 0
        || options.post_context > 0
        || options.file_break
        || options.funcbody)
        && options.last_shown != 0
    {
        options.show_hunk_mark = true;
    }
    options.last_shown = 0;
    let mut searcher =
        Searcher { options, name: source.name, data, funcname, out };

    let mut lno = 1u32;
    let mut last_hit = 0u32;
    let mut count = 0u32;
    let mut show_function = false;
    let mut peek_bol: Option<usize> = None;
    let mut ctx = GrepContext::Head;
    let mut bol = 0usize;
    let mut left = data.len();
    while left > 0 {
        let mut eol = bol;
        let mut remaining = left;
        while remaining > 0 && data[eol] != b'\n' {
            eol += 1;
            remaining -= 1;
        }
        left = remaining;
        if ctx == GrepContext::Head && eol == bol {
            ctx = GrepContext::Body;
        }
        let mut col = -1i64;
        let mut icol = -1i64;
        let hit = match_line(searcher.options, &data[bol..eol], ctx, &mut col, &mut icol, collect_hits);
        if collect_hits {
            bol = eol + 1;
            if left == 0 {
                break;
            }
            left -= 1;
            lno += 1;
            continue;
        }
        let hit = if searcher.options.invert { !hit } else { hit };
        if searcher.options.unmatch_name_only {
            if hit {
                return Ok(false);
            }
            bol = eol + 1;
            if left == 0 {
                break;
            }
            left -= 1;
            lno += 1;
            continue;
        }
        if hit && (searcher.options.max_count < 0 || i64::from(count) < searcher.options.max_count) {
            count += 1;
            if searcher.options.status_only {
                return Ok(true);
            }
            if searcher.options.name_only {
                searcher.show_name()?;
                return Ok(true);
            }
            if searcher.options.count {
                bol = eol + 1;
                if left == 0 {
                    break;
                }
                left -= 1;
                lno += 1;
                continue;
            }
            if binary_match_only {
                write_bytes(&mut *searcher.out, b"Binary file ")?;
                let color = searcher.slot(super::ColorSlot::Filename);
                searcher.output_color(searcher.name, Some(color))?;
                write_bytes(&mut *searcher.out, b" matches\n")?;
                return Ok(true);
            }
            if searcher.options.pre_context > 0 || searcher.options.funcbody {
                searcher.show_pre_context(bol, eol, lno)?;
            } else if searcher.options.funcname {
                searcher.show_funcname_line(bol, lno)?;
            }
            let mut cno = if searcher.options.invert { icol } else { col };
            if cno < 0 {
                cno = 0;
            }
            let line = &data[bol..eol];
            searcher.show_line(line, lno, cno + 1, b':')?;
            last_hit = lno;
            if searcher.options.funcbody {
                show_function = true;
            }
            bol = eol + 1;
            if left == 0 {
                break;
            }
            left -= 1;
            lno += 1;
            continue;
        } else if show_function && peek_bol.is_none_or(|peek| peek < bol) {
            peek_bol = Some(bol);
            let mut probe_start = bol;
            let mut probe_end = eol;
            let mut stop = false;
            loop {
                let candidate = &data[probe_start..probe_end];
                if !is_empty_line(candidate) {
                    if searcher.match_funcname(candidate) {
                        stop = true;
                    }
                    break;
                }
                if probe_end >= data.len() {
                    stop = true;
                    break;
                }
                probe_start = probe_end + 1;
                probe_end = probe_start;
                while probe_end < data.len() && data[probe_end] != b'\n' {
                    probe_end += 1;
                }
            }
            if stop {
                show_function = false;
            }
        }
        if show_function || (last_hit != 0 && lno <= last_hit + searcher.options.post_context) {
            let line = &data[bol..eol];
            let cno = if col < 0 { 0 } else { col + 1 };
            searcher.show_line(line, lno, cno, b'-')?;
        }
        bol = eol + 1;
        if left == 0 {
            break;
        }
        left -= 1;
        lno += 1;
    }

    if collect_hits {
        return Ok(false);
    }
    if searcher.options.status_only {
        return Ok(searcher.options.unmatch_name_only);
    }
    if searcher.options.unmatch_name_only {
        searcher.show_name()?;
        return Ok(true);
    }
    if searcher.options.count && count > 0 {
        if searcher.options.pathname {
            let color = searcher.slot(super::ColorSlot::Filename);
            searcher.output_color(searcher.name, Some(color))?;
            searcher.output_sep(b':')?;
        }
        let buffer = format!("{count}\n").into_bytes();
        write_bytes(&mut *searcher.out, &buffer)?;
        return Ok(true);
    }
    Ok(last_hit != 0)
}

pub fn search_source(
    options: &mut GrepOptions,
    environment: &SearchEnvironment<'_>,
    source: &SearchSource<'_>,
    out: &mut dyn Write,
) -> Result<bool> {
    let Some(mut data) = load_data(environment, &source.kind)? else { return Ok(false) };
    let driver: DriverLookup = match (source.path, environment.attributes) {
        (Some(path), Some(attributes)) => {
            environment.drivers.lookup(attributes, environment.sources, path)?
        }
        _ => DriverLookup::default(),
    };
    let mut textconv_applied = false;
    if options.allow_textconv
        && let (Some(path), Some(attributes), Some(converter)) =
            (source.path, environment.attributes, environment.converter)
        && environment.userdiff.has_textconv(attributes, environment.sources, path)?
    {
        let context = Textconv {
            attributes,
            sources: environment.sources,
            environment: environment.environment,
            converter,
            notices: environment.notices,
        };
        let oid = source_oid(&source.kind, environment.hash);
        if let Some(converted) = environment.userdiff.textconv(&context, path, oid, &data)? {
            data = converted;
            textconv_applied = true;
        }
    }
    let mut binary_match_only = false;
    if !textconv_applied {
        let binary = if driver.binary != -1 { driver.binary != 0 } else { buffer_is_binary(&data) };
        match options.binary {
            super::BinaryMode::Default => {
                if binary {
                    binary_match_only = true;
                }
            }
            super::BinaryMode::Nomatch => {
                if binary {
                    return Ok(false);
                }
            }
            super::BinaryMode::Text => {}
        }
    }
    let funcname = if options.funcname || options.funcbody {
        driver.funcname(options.utf8)?
    } else {
        Funcname::Heuristic
    };
    if !options.all_match && !options.no_body_match {
        return grep_source_1(
            options,
            environment,
            source,
            &funcname,
            &data,
            binary_match_only,
            false,
            out,
        );
    }
    if let Some(expression) = options.expression.as_mut() {
        clear_hit_marker(expression);
    }
    options.body_hit = false;
    grep_source_1(options, environment, source, &funcname, &data, binary_match_only, true, out)?;
    if options.all_match {
        match options.expression.as_ref() {
            Some(expression) if check_hit_marker(expression) => {}
            _ => return Ok(false),
        }
    }
    if options.no_body_match && options.body_hit {
        return Ok(false);
    }
    grep_source_1(options, environment, source, &funcname, &data, binary_match_only, false, out)
}

pub fn grep_buffer(options: &mut GrepOptions, data: &[u8], out: &mut dyn Write) -> Result<bool> {
    let environment = SearchEnvironment {
        attributes: None,
        sources: Sources::default(),
        converter: None,
        userdiff: &UserDiff::default(),
        drivers: &Drivers::default(),
        environment: &Environment::default(),
        notices: &Notices::default(),
        hash: HashKind::Sha1,
    };
    let source = SearchSource { name: b"", path: None, kind: SourceKind::Bytes(data) };
    search_source(options, &environment, &source, out)
}
