//! Diffstat, shortstat, numstat and summary output, ported from upstream `diff.c`.

use crate::quote;
use crate::Result;
use crate::xdiff;

use super::format::pprint_rename;
use super::patch::{driver_algorithm_flags, side_bytes_for};
use super::DiffEnv;
use crate::odb::Odb;
use super::{
    FilePair, Options, STATUS_ADDED, STATUS_COPIED, STATUS_DELETED, STATUS_MODIFIED,
    STATUS_RENAMED, STATUS_UNKNOWN,
};

pub struct DiffstatFile {
    pub from_name: Option<Vec<u8>>,
    pub name: Vec<u8>,
    pub is_renamed: bool,
    pub is_binary: bool,
    pub is_unmerged: bool,
    pub is_interesting: bool,
    pub added: u64,
    pub deleted: u64,
    pub comments: Option<Vec<u8>>,
    pub print_name: Option<Vec<u8>>,
}

fn decimal_width(value: u64) -> usize {
    value.to_string().len()
}

fn compact_summary(pair: &FilePair, is_renamed: bool) -> Option<Vec<u8>> {
    let one = pair.one.mode;
    let two = pair.two.mode;
    let is_lnk = |mode: u16| mode & 0o170_000 == 0o120_000;
    if !is_renamed {
        if pair.status == STATUS_ADDED {
            return Some(if is_lnk(two) {
                b"new +l".to_vec()
            } else if two & 0o777 == 0o755 {
                b"new +x".to_vec()
            } else {
                b"new".to_vec()
            });
        } else if pair.status == STATUS_DELETED {
            return Some(b"gone".to_vec());
        }
    }
    if is_lnk(one) && !is_lnk(two) {
        Some(b"mode -l".to_vec())
    } else if !is_lnk(one) && is_lnk(two) {
        Some(b"mode +l".to_vec())
    } else if one & 0o777 == 0o644 && two & 0o777 == 0o755 {
        Some(b"mode +x".to_vec())
    } else if one & 0o777 == 0o755 && two & 0o777 == 0o644 {
        Some(b"mode -x".to_vec())
    } else {
        None
    }
}

fn count_lines(data: &[u8]) -> u64 {
    if data.is_empty() {
        return 0;
    }
    let mut count = data.iter().filter(|&&byte| byte == b'\n').count() as u64;
    if data.last() != Some(&b'\n') {
        count += 1;
    }
    count
}

pub fn compute_diffstat(
    options: &Options,
    pairs: &[FilePair],
    env: &DiffEnv<'_>,
) -> Result<Vec<DiffstatFile>> {
    let odb = env.odb;
    let loaded;
    let userdiff = match options.runtime() {
        Some(runtime) => &runtime.userdiff,
        None => {
            loaded = crate::userdiff::UserDiff::load(env.config)?;
            &loaded
        }
    };
    let mut files = Vec::new();
    for pair in pairs {
        if pair.status == STATUS_UNKNOWN {
            continue;
        }
        if (pair.one.is_valid() && pair.one.mode & super::patch::S_IFMT == super::patch::DIRECTORY)
            || (pair.two.is_valid()
                && pair.two.mode & super::patch::S_IFMT == super::patch::DIRECTORY)
        {
            continue;
        }
        let one = &pair.one;
        let two = &pair.two;
        let is_renamed = one.path != two.path;
        let mut file = DiffstatFile {
            from_name: if is_renamed { Some(one.path.clone()) } else { None },
            name: if is_renamed { two.path.clone() } else { one.path.clone() },
            is_renamed,
            is_binary: false,
            is_unmerged: pair.is_unmerged,
            is_interesting: pair.status != STATUS_UNKNOWN,
            added: 0,
            deleted: 0,
            comments: if options.compact_summary {
                compact_summary(pair, is_renamed)
            } else {
                None
            },
            print_name: None,
        };
        if pair.is_unmerged {
            files.push(file);
            continue;
        }
        let may_differ = !(one.oid_valid && two.oid_valid && one.oid == two.oid);
        let data1 = side_bytes_for(options, odb, one, pair.one_dirty_submodule)?;
        let data2 = side_bytes_for(options, odb, two, pair.two_dirty_submodule)?;
        let binary = !options.text
            && (super::is_binary_data(env, &data1)? || super::is_binary_data(env, &data2)?);
        if binary {
            file.is_binary = true;
            if may_differ {
                file.added = data2.len() as u64;
                file.deleted = data1.len() as u64;
            }
        } else if pair.status == STATUS_MODIFIED && pair.score != 0 {
            file.deleted = count_lines(&data1);
            file.added = count_lines(&data2);
        } else if may_differ {
            let emit = xdiff::EmitOptions {
                ctxlen: options.context,
                interhunkctxlen: options.interhunkcontext,
                funcnames: false,
                funccontext: false,
                find_func: None,
            };
            let xdl_flags = driver_algorithm_flags(options, env, userdiff, &one.path)?;
            let hunks = xdiff::diff_ignoring(&data1, &data2, xdl_flags, &emit, &options.ignore_regex, &options.anchors);
            let mut added = 0u64;
            let mut deleted = 0u64;
            for hunk in hunks {
                for line in hunk.lines {
                    match line.kind {
                        xdiff::LineKind::Insert => added += 1,
                        xdiff::LineKind::Delete => deleted += 1,
                        xdiff::LineKind::Context => {}
                    }
                }
            }
            file.added = added;
            file.deleted = deleted;
            if pair.status == STATUS_MODIFIED
                && file.added == 0
                && file.deleted == 0
                && one.mode == two.mode
            {
                continue;
            }
        }
        files.push(file);
    }
    Ok(files)
}

fn utf8_width(bytes: &[u8]) -> Option<(usize, i64)> {
    let first = *bytes.first()?;
    let (len, mut ch) = if first < 0x80 {
        (1usize, u32::from(first))
    } else if first & 0xe0 == 0xc0 {
        (2, u32::from(first & 0x1f))
    } else if first & 0xf0 == 0xe0 {
        (3, u32::from(first & 0x0f))
    } else if first & 0xf8 == 0xf0 {
        (4, u32::from(first & 0x07))
    } else {
        return None;
    };
    if bytes.len() < len {
        return None;
    }
    for &byte in &bytes[1..len] {
        if byte & 0xc0 != 0x80 {
            return None;
        }
        ch = (ch << 6) | u32::from(byte & 0x3f);
    }
    let width = if ch == 0 {
        0
    } else if ch < 0x20 || (0x7f..0xa0).contains(&ch) {
        -1
    } else if (0x300..=0x36f).contains(&ch)
        || (0x200b..=0x200f).contains(&ch)
        || (0xfe00..=0xfe0f).contains(&ch)
    {
        0
    } else if (0x1100..=0x115f).contains(&ch)
        || (0x2e80..=0xa4cf).contains(&ch)
        || (0xac00..=0xd7a3).contains(&ch)
        || (0xf900..=0xfaff).contains(&ch)
        || (0xfe10..=0xfe19).contains(&ch)
        || (0xfe30..=0xfe6f).contains(&ch)
        || (0xff00..=0xff60).contains(&ch)
        || (0xffe0..=0xffe6).contains(&ch)
        || (0x1f300..=0x1f64f).contains(&ch)
        || (0x20000..=0x3fffd).contains(&ch)
    {
        2
    } else {
        1
    };
    Some((len, width))
}

fn strwidth(bytes: &[u8]) -> usize {
    let mut width = 0usize;
    let mut at = 0usize;
    while at < bytes.len() {
        let Some((len, w)) = utf8_width(&bytes[at..]) else {
            return bytes.len();
        };
        at += len;
        if w > 0 {
            width += w as usize;
        }
    }
    width
}

fn ish_width(bytes: &[u8]) -> (usize, i64) {
    match utf8_width(bytes) {
        Some((len, w)) => (len, if w < 0 { 0 } else { w }),
        None => (1, 1),
    }
}

fn fill_print_name(file: &mut DiffstatFile, quote_path: bool) {
    if file.print_name.is_some() {
        return;
    }
    let mut out = if file.is_renamed {
        pprint_rename(file.from_name.as_deref().unwrap_or_default(), &file.name, quote_path)
    } else {
        let mut q = Vec::new();
        quote::quote_c_style(&file.name, quote_path, &mut q);
        q
    };
    if let Some(comments) = &file.comments {
        out.extend_from_slice(b" (");
        out.extend_from_slice(comments);
        out.push(b')');
    }
    file.print_name = Some(out);
}

fn scale_linear(it: i64, width: i64, max_change: i64) -> i64 {
    if it == 0 {
        return 0;
    }
    1 + (it * (width - 1) / max_change)
}

fn show_graph(out: &mut Vec<u8>, ch: u8, count: i64) {
    for _ in 0..count {
        out.push(ch);
    }
}

fn print_stat_summary(out: &mut Vec<u8>, line_prefix: &[u8], files: usize, insertions: u64, deletions: u64) {
    if files == 0 {
        out.extend_from_slice(line_prefix);
        out.extend_from_slice(b" 0 files changed\n");
        return;
    }
    let mut text = format!(
        " {} file{} changed",
        files,
        if files == 1 { "" } else { "s" }
    );
    if insertions != 0 || deletions == 0 {
        text.push_str(&format!(
            ", {} insertion{}(+)",
            insertions,
            if insertions == 1 { "" } else { "s" }
        ));
    }
    if deletions != 0 || insertions == 0 {
        text.push_str(&format!(
            ", {} deletion{}(-)",
            deletions,
            if deletions == 1 { "" } else { "s" }
        ));
    }
    text.push('\n');
    out.extend_from_slice(line_prefix);
    out.extend_from_slice(text.as_bytes());
}

pub fn show_stats(
    files: &mut [DiffstatFile],
    options: &Options,
    quote_path: bool,
    out: &mut Vec<u8>,
) {
    if files.is_empty() {
        return;
    }
    let nr = files.len();
    let mut count = options.stat_count.unwrap_or(0);
    if count == 0 {
        count = nr;
    }
    let mut max_change: u64 = 0;
    let mut max_len: usize = 0;
    let mut number_width: usize = 0;
    let mut bin_width: usize = 0;
    let mut i = 0usize;
    while i < count && i < nr {
        let file = &mut files[i];
        let change = file.added + file.deleted;
        if !file.is_interesting && change == 0 {
            count += 1;
            i += 1;
            continue;
        }
        fill_print_name(file, quote_path);
        let len = file.print_name.as_deref().map_or(0, strwidth);
        max_len = max_len.max(len);
        if file.is_unmerged {
            bin_width = bin_width.max(8);
            i += 1;
            continue;
        }
        if file.is_binary {
            let w = 14 + decimal_width(file.added) + decimal_width(file.deleted);
            bin_width = bin_width.max(w);
            number_width = 3;
            i += 1;
            continue;
        }
        max_change = max_change.max(change);
        i += 1;
    }
    count = i;
    let mut width = match options.stat_width {
        Some(w) if w != 0 => w as i64,
        _ => 80i64,
    };
    number_width = number_width.max(decimal_width(max_change));
    let mut graph_width = if max_change + 4 > bin_width as u64 {
        max_change as i64
    } else {
        bin_width as i64 - 4
    };
    let stat_graph_width = options.stat_graph_width.unwrap_or(0) as i64;
    if stat_graph_width != 0 && stat_graph_width < graph_width {
        graph_width = stat_graph_width;
    }
    let stat_name_width = options.stat_name_width.unwrap_or(0) as i64;
    let mut name_width = if stat_name_width > 0 && stat_name_width < max_len as i64 {
        stat_name_width
    } else {
        max_len as i64
    };
    if width < 16 + 6 + number_width as i64 {
        width = 16 + 6 + number_width as i64;
    }
    if name_width + number_width as i64 + 6 + graph_width > width {
        if graph_width > width * 3 / 8 - number_width as i64 - 6 {
            graph_width = width * 3 / 8 - number_width as i64 - 6;
            if graph_width < 6 {
                graph_width = 6;
            }
        }
        if stat_graph_width != 0 && graph_width > stat_graph_width {
            graph_width = stat_graph_width;
        }
        if name_width > width - number_width as i64 - 6 - graph_width {
            name_width = width - number_width as i64 - 6 - graph_width;
        } else {
            graph_width = width - number_width as i64 - 6 - name_width;
        }
    }
    let mut extra_shown = false;
    let mut adds: u64 = 0;
    let mut dels: u64 = 0;
    for file in &mut files[..count] {
        let added = file.added;
        let deleted = file.deleted;
        if !file.is_interesting && added + deleted == 0 {
            continue;
        }
        fill_print_name(file, quote_path);
        let print_name = file.print_name.clone().unwrap_or_default();
        let mut prefix = &b""[..];
        let mut name = print_name.as_slice();
        let mut len = name_width;
        let mut name_len = strwidth(name) as i64;
        if name_width < name_len {
            prefix = b"...";
            len -= 3;
            if len < 0 {
                len = 0;
            }
            while name_len > len && !name.is_empty() {
                let (bytes_used, width) = ish_width(name);
                name = &name[bytes_used..];
                name_len -= width;
            }
            if let Some(slash) = name.iter().position(|&byte| byte == b'/') {
                name = &name[slash..];
            }
        }
        let mut padding = len - strwidth(name) as i64;
        if padding < 0 {
            padding = 0;
        }
        let mut row = Vec::new();
        row.push(b' ');
        row.extend_from_slice(prefix);
        row.extend_from_slice(name);
        row.resize(row.len() + padding as usize, b' ');
        row.extend_from_slice(b" | ");
        if file.is_binary {
            let bin = format!("{:>width$}", "Bin", width = number_width);
            row.extend_from_slice(bin.as_bytes());
            if added == 0 && deleted == 0 {
                row.push(b'\n');
            } else {
                row.extend_from_slice(
                    format!(" {} -> {} bytes\n", deleted, added).as_bytes(),
                );
            }
            out.extend_from_slice(&row);
            continue;
        }
        if file.is_unmerged {
            let unmerged = format!("{:>width$}", "Unmerged", width = number_width);
            row.extend_from_slice(unmerged.as_bytes());
            row.push(b'\n');
            out.extend_from_slice(&row);
            continue;
        }
        let change = added + deleted;
        let count_text = format!("{:>width$}", change, width = number_width);
        row.extend_from_slice(count_text.as_bytes());
        if change != 0 {
            row.push(b' ');
        }
        let mut add = added as i64;
        let mut del = deleted as i64;
        if graph_width <= max_change as i64 && max_change != 0 {
            let mut total = scale_linear(add + del, graph_width, max_change as i64);
            if total < 2 && add > 0 && del > 0 {
                total = 2;
            }
            if add < del {
                add = scale_linear(add, graph_width, max_change as i64);
                del = total - add;
            } else {
                del = scale_linear(del, graph_width, max_change as i64);
                add = total - del;
            }
        }
        show_graph(&mut row, b'+', add);
        show_graph(&mut row, b'-', del);
        row.push(b'\n');
        out.extend_from_slice(&row);
    }
    let mut total_files = nr;
    for (i, file) in files[..nr].iter().enumerate() {
        let added = file.added;
        let deleted = file.deleted;
        if file.is_unmerged || (!file.is_interesting && added + deleted == 0) {
            total_files -= 1;
            continue;
        }
        if !file.is_binary {
            adds += added;
            dels += deleted;
        }
        if i < count {
            continue;
        }
        if !extra_shown {
            out.extend_from_slice(&options.line_prefix);
            out.extend_from_slice(b" ...\n");
            extra_shown = true;
        }
    }
    print_stat_summary(out, &options.line_prefix, total_files, adds, dels);
}

pub fn show_shortstats(files: &[DiffstatFile], options: &Options, out: &mut Vec<u8>) {
    if files.is_empty() {
        return;
    }
    let mut total_files = files.len();
    let mut adds = 0u64;
    let mut dels = 0u64;
    for file in files {
        let added = file.added;
        let deleted = file.deleted;
        if file.is_unmerged || (!file.is_interesting && added + deleted == 0) {
            total_files -= 1;
        } else if !file.is_binary {
            adds += added;
            dels += deleted;
        }
    }
    print_stat_summary(out, &options.line_prefix, total_files, adds, dels);
}

pub fn show_numstat(
    files: &mut [DiffstatFile],
    options: &Options,
    quote_path: bool,
    out: &mut Vec<u8>,
) {
    if files.is_empty() {
        return;
    }
    for file in files {
        out.extend_from_slice(&options.line_prefix);
        if file.is_binary {
            out.extend_from_slice(b"-\t-\t");
        } else {
            out.extend_from_slice(format!("{}\t{}\t", file.added, file.deleted).as_bytes());
        }
        if options.line_termination != 0 {
            fill_print_name(file, quote_path);
            if !file.is_renamed {
                let mut q = Vec::new();
                quote::quote_c_style(&file.name, quote_path, &mut q);
                out.extend_from_slice(&q);
                out.push(options.line_termination);
            } else {
                out.extend_from_slice(file.print_name.as_deref().unwrap_or_default());
                out.push(options.line_termination);
            }
        } else {
            if file.is_renamed {
                out.push(0);
                let mut q = Vec::new();
                quote::quote_c_style(file.from_name.as_deref().unwrap_or_default(), quote_path, &mut q);
                out.extend_from_slice(&q);
                out.push(0);
            }
            let mut q = Vec::new();
            quote::quote_c_style(&file.name, quote_path, &mut q);
            out.extend_from_slice(&q);
            out.push(0);
        }
    }
}


pub fn summary_is_empty(pairs: &[FilePair]) -> bool {
    for pair in pairs {
        match pair.status {
            STATUS_DELETED | STATUS_ADDED | STATUS_COPIED | STATUS_RENAMED => return false,
            _ => {
                if pair.score != 0 {
                    return false;
                }
                if pair.one.mode != 0
                    && pair.two.mode != 0
                    && pair.one.mode != pair.two.mode
                {
                    return false;
                }
            }
        }
    }
    true
}

fn summary_quote(name: &[u8], quote_path: bool, out: &mut Vec<u8>) {
    quote::quote_c_style(name, quote_path, out);
}

fn show_file_mode_name(options: &Options, verb: &[u8], mode: u16, path: &[u8], quote_path: bool, out: &mut Vec<u8>) {
    out.extend_from_slice(&options.line_prefix);
    out.push(b' ');
    out.extend_from_slice(verb);
    if mode != 0 {
        out.extend_from_slice(b" mode ");
        out.extend_from_slice(format!("{:06o}", mode).as_bytes());
        out.push(b' ');
    } else {
        out.push(b' ');
    }
    summary_quote(path, quote_path, out);
    out.push(b'\n');
}

fn show_mode_change(options: &Options, pair: &FilePair, show_name: bool, quote_path: bool, out: &mut Vec<u8>) {
    if pair.one.mode != 0 && pair.two.mode != 0 && pair.one.mode != pair.two.mode {
        out.extend_from_slice(&options.line_prefix);
        out.extend_from_slice(b" mode change ");
        out.extend_from_slice(format!("{:06o}", pair.one.mode).as_bytes());
        out.extend_from_slice(b" => ");
        out.extend_from_slice(format!("{:06o}", pair.two.mode).as_bytes());
        if show_name {
            out.push(b' ');
            summary_quote(&pair.two.path, quote_path, out);
        }
        out.push(b'\n');
    }
}

fn show_rename_copy(options: &Options, verb: &[u8], pair: &FilePair, quote_path: bool, out: &mut Vec<u8>) {
    out.extend_from_slice(&options.line_prefix);
    out.push(b' ');
    out.extend_from_slice(verb);
    out.push(b' ');
    out.extend_from_slice(&pprint_rename(&pair.one.path, &pair.two.path, quote_path));
    out.extend_from_slice(format!(" ({}%)\n", pair.similarity_index()).as_bytes());
    show_mode_change(options, pair, false, quote_path, out);
}

pub fn show_summary(options: &Options, pairs: &[FilePair], quote_path: bool, out: &mut Vec<u8>) {
    for pair in pairs {
        match pair.status {
            STATUS_DELETED => {
                show_file_mode_name(options, b"delete", pair.one.mode, &pair.one.path, quote_path, out)
            }
            STATUS_ADDED => {
                show_file_mode_name(options, b"create", pair.two.mode, &pair.two.path, quote_path, out)
            }
            STATUS_COPIED => show_rename_copy(options, b"copy", pair, quote_path, out),
            STATUS_RENAMED => show_rename_copy(options, b"rename", pair, quote_path, out),
            _ => {
                if pair.score != 0 {
                    out.extend_from_slice(&options.line_prefix);
                    out.extend_from_slice(b" rewrite ");
                    summary_quote(&pair.two.path, quote_path, out);
                    out.extend_from_slice(format!(" ({}%)\n", pair.similarity_index()).as_bytes());
                }
                show_mode_change(options, pair, pair.score == 0, quote_path, out);
            }
        }
    }
}

struct DirstatFile {
    name: Vec<u8>,
    changed: u64,
}

struct Dirstat<'a> {
    options: &'a Options,
    out: &'a mut Vec<u8>,
}

impl Dirstat<'_> {
    /// Upstream `gather_dirstat`.
    fn gather(
        &mut self,
        files: &[DirstatFile],
        pos: &mut usize,
        changed: u64,
        base: &[u8],
    ) -> u64 {
        let mut sum_changes = 0u64;
        let mut sources = 0u32;
        while *pos < files.len() {
            let file = &files[*pos];
            if file.name.len() < base.len() || &file.name[..base.len()] != base {
                break;
            }
            let rest = &file.name[base.len()..];
            let changes = match rest.iter().position(|&byte| byte == b'/') {
                Some(slash) => {
                    let newbase = &file.name[..base.len() + slash + 1];
                    let inner = self.gather(files, pos, changed, newbase);
                    sources += 1;
                    inner
                }
                None => {
                    let value = file.changed;
                    *pos += 1;
                    sources += 2;
                    value
                }
            };
            sum_changes += changes;
        }
        if !base.is_empty() && sources != 1 && sum_changes != 0 {
            let permille = sum_changes * 1000 / changed;
            if permille >= self.options.dirstat_permille as u64 {
                self.out.extend_from_slice(&self.options.line_prefix);
                self.out.extend_from_slice(
                    format!("{:4}.{}% ", permille / 10, permille % 10).as_bytes(),
                );
                self.out.extend_from_slice(base);
                self.out.push(b'\n');
                if !self.options.dirstat_cumulative {
                    return 0;
                }
            }
        }
        sum_changes
    }

    fn conclude(&mut self, mut files: Vec<DirstatFile>, changed: u64) {
        if changed == 0 {
            return;
        }
        files.sort_by(|a, b| a.name.cmp(&b.name));
        let mut pos = 0usize;
        self.gather(&files, &mut pos, changed, b"");
    }
}

/// Upstream `show_dirstat`.
pub fn show_dirstat(
    options: &Options,
    pairs: &[FilePair],
    odb: &Odb,
    out: &mut Vec<u8>,
) -> Result<()> {
    let mut files = Vec::new();
    let mut changed = 0u64;
    for pair in pairs {
        let name = if !pair.two.path.is_empty() {
            pair.two.path.clone()
        } else {
            pair.one.path.clone()
        };
        let damage;
        if pair.one.oid_valid && pair.two.oid_valid && pair.one.oid == pair.two.oid {
            damage = 0;
        } else if options.dirstat_by_file {
            damage = 1;
        } else if pair.one.is_valid() && pair.two.is_valid() {
            let data1 = side_bytes_for(options, odb, &pair.one, pair.one_dirty_submodule)?;
            let data2 = side_bytes_for(options, odb, &pair.two, pair.two_dirty_submodule)?;
            let (copied, added) = crate::diffcore::count_changes(&data1, &data2);
            let mut value = (data1.len() as u64).saturating_sub(copied) + added;
            if value == 0 {
                value = 1;
            }
            damage = value;
        } else if pair.one.is_valid() {
            let data = side_bytes_for(options, odb, &pair.one, pair.one_dirty_submodule)?;
            damage = data.len() as u64;
        } else if pair.two.is_valid() {
            let data = side_bytes_for(options, odb, &pair.two, pair.two_dirty_submodule)?;
            damage = data.len() as u64;
        } else {
            continue;
        }
        changed += damage;
        files.push(DirstatFile { name, changed: damage });
    }
    let mut dirstat = Dirstat { options, out };
    dirstat.conclude(files, changed);
    Ok(())
}

/// Upstream `show_dirstat_by_line`.
pub fn show_dirstat_by_line(files: &[DiffstatFile], options: &Options, out: &mut Vec<u8>) {
    if files.is_empty() {
        return;
    }
    let mut entries = Vec::new();
    let mut changed = 0u64;
    for file in files {
        let mut damage = file.added + file.deleted;
        if file.is_binary {
            damage = damage.div_ceil(64);
        }
        changed += damage;
        entries.push(DirstatFile { name: file.name.clone(), changed: damage });
    }
    let mut dirstat = Dirstat { options, out };
    dirstat.conclude(entries, changed);
}
