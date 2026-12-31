//! Combined diffs for merge commits, ported from upstream `combine-diff.c`.

use std::cmp::Ordering;

use crate::number;
use crate::object::ObjectKind;
use crate::odb::Odb;
use crate::oid::{HashKind, Oid};
use crate::tree::{self, Mode};
use crate::xdiff;
use crate::{Error, Result};

use super::format::Formatting;
use super::{DiffEnv, FilePair, FileSpec, Options, DEFAULT_ABBREV};

const COMBINE_MARKER: u8 = b'@';
const GITLINK_TYPE: u16 = 0o160_000;

/// One parent of a combined path, upstream `combine_diff_path.parent[i]`.
#[derive(Clone, Debug)]
pub struct CombinedParent {
    pub oid: Oid,
    pub mode: u16,
    pub status: u8,
    pub path: Option<Vec<u8>>,
}

/// A path in a combined diff, upstream `struct combine_diff_path`.
#[derive(Clone, Debug)]
pub struct CombinedPath {
    pub path: Vec<u8>,
    pub mode: u16,
    pub oid: Oid,
    pub parent: Vec<CombinedParent>,
}

fn status_changes_filename(status: u8) -> bool {
    status == super::STATUS_RENAMED || status == super::STATUS_COPIED
}

fn compare_paths(one: &CombinedPath, two: &FileSpec) -> Ordering {
    if !Mode::from_bits(one.mode).is_directory() && !Mode::from_bits(two.mode).is_directory() {
        return one.path.cmp(&two.path);
    }
    tree::compare_names(
        (&one.path, Mode::from_bits(one.mode)),
        (&two.path, Mode::from_bits(two.mode)),
    )
}

fn parent_of(pair: &FilePair, combined_all_paths: bool) -> CombinedParent {
    CombinedParent {
        oid: pair.one.oid,
        mode: pair.one.mode,
        status: pair.status,
        path: (combined_all_paths && status_changes_filename(pair.status))
            .then(|| pair.one.path.clone()),
    }
}

/// Whether a diffcore pass forces the generic per-parent scan of a combined diff.
///
/// Upstream `diff_tree_combined`'s `need_generic_pathscan`: when false, the multitree paths are
/// intersected first and filtered with [`objfind_paths`].
pub fn needs_generic_pathscan(options: &Options) -> bool {
    options.skip_stat_unmatch
        || options.break_opt != -1
        || options.detect_rename != 0
        || options.pickaxe.is_some()
        || options.filter.is_some()
}

/// Upstream `intersect_paths`: keeps the paths every parent touched so far.
pub fn intersect_paths(
    paths: &mut Vec<CombinedPath>,
    pairs: &[FilePair],
    n: usize,
    num_parent: usize,
    combined_all_paths: bool,
    hash: HashKind,
) {
    if n == 0 {
        for pair in pairs {
            if crate::diffcore::diff_unmodified_pair(pair) {
                continue;
            }
            let mut parent = Vec::with_capacity(num_parent);
            for _ in 0..num_parent {
                parent.push(CombinedParent {
                    oid: Oid::null(hash),
                    mode: 0,
                    status: 0,
                    path: None,
                });
            }
            parent[0] = parent_of(pair, combined_all_paths);
            paths.push(CombinedPath {
                path: pair.two.path.clone(),
                mode: pair.two.mode,
                oid: pair.two.oid,
                parent,
            });
        }
        return;
    }
    let mut kept = Vec::with_capacity(paths.len());
    let mut i = 0usize;
    for mut path in paths.drain(..) {
        while i < pairs.len() {
            match compare_paths(&path, &pairs[i].two) {
                Ordering::Less => break,
                Ordering::Greater => i += 1,
                Ordering::Equal => {
                    path.parent[n] = parent_of(&pairs[i], combined_all_paths);
                    kept.push(path);
                    i += 1;
                    break;
                }
            }
        }
    }
    *paths = kept;
}

fn dump_quoted_path(
    head: &[u8],
    prefix: &[u8],
    path: &[u8],
    line_prefix: &[u8],
    quote_path: bool,
    out: &mut Vec<u8>,
) {
    out.extend_from_slice(line_prefix);
    out.extend_from_slice(head);
    out.extend_from_slice(&super::patch::quote_two(prefix, path, quote_path));
    out.push(b'\n');
}

/// Upstream `show_raw_diff`.
pub fn show_raw(
    paths: &[CombinedPath],
    options: &Options,
    env: &DiffEnv<'_>,
    combined_all_paths: bool,
    out: &mut Vec<u8>,
) -> Result<()> {
    let formatting = Formatting::new(options, env.odb, env.quote_path, env.ellipsis);
    let line_termination = options.line_termination;
    let inter_name_termination = if line_termination != 0 { b'\t' } else { 0 };
    for path in paths {
        if options.output_format & super::DIFF_FORMAT_RAW != 0 {
            out.extend_from_slice(&options.line_prefix);
            for _ in 0..path.parent.len() {
                out.push(b':');
            }
            for parent in &path.parent {
                out.extend_from_slice(format!("{:06o} ", parent.mode).as_bytes());
            }
            out.extend_from_slice(format!("{:06o}", path.mode).as_bytes());
            for parent in &path.parent {
                out.push(b' ');
                out.extend_from_slice(&formatting.aligned_abbrev(&parent.oid, options.abbrev)?);
            }
            out.push(b' ');
            out.extend_from_slice(&formatting.aligned_abbrev(&path.oid, options.abbrev)?);
            out.push(b' ');
        }
        if options.output_format & (super::DIFF_FORMAT_RAW | super::DIFF_FORMAT_NAME_STATUS)
            != 0
        {
            for parent in &path.parent {
                out.push(parent.status);
            }
            out.push(inter_name_termination);
        }
        for parent in &path.parent {
            if combined_all_paths {
                let path = parent.path.as_deref().unwrap_or(&path.path);
                formatting.name_quoted(path, inter_name_termination, out);
            }
        }
        formatting.name_quoted(&path.path, line_termination, out);
    }
    Ok(())
}

#[derive(Clone, Debug)]
struct Lline {
    parent_map: u64,
    line: Vec<u8>,
}

#[derive(Clone, Debug, Default)]
struct Sline {
    lost: Vec<Lline>,
    plost: Vec<Lline>,
    content: Vec<u8>,
    flag: u64,
    p_lno: Vec<usize>,
}

fn match_string_spaces(a: &[u8], b: &[u8], flags: u32) -> bool {
    let mut len1 = a.len();
    let mut len2 = b.len();
    if flags & xdiff::XDF_WHITESPACE_FLAGS != 0 {
        while len1 > 0 && xdiff::is_xdl_space(a[len1 - 1]) {
            len1 -= 1;
        }
        while len2 > 0 && xdiff::is_xdl_space(b[len2 - 1]) {
            len2 -= 1;
        }
    }
    if flags & (xdiff::XDF_IGNORE_WHITESPACE | xdiff::XDF_IGNORE_WHITESPACE_CHANGE) == 0 {
        return len1 == len2 && a[..len1] == b[..len2];
    }
    while len1 > 0 && len2 > 0 {
        len1 -= 1;
        len2 -= 1;
        if xdiff::is_xdl_space(a[len1]) || xdiff::is_xdl_space(b[len2]) {
            if flags & xdiff::XDF_IGNORE_WHITESPACE_CHANGE != 0
                && (!xdiff::is_xdl_space(a[len1]) || !xdiff::is_xdl_space(b[len2]))
            {
                return false;
            }
            while len1 > 0 && xdiff::is_xdl_space(a[len1]) {
                len1 -= 1;
            }
            while len2 > 0 && xdiff::is_xdl_space(b[len2]) {
                len2 -= 1;
            }
        }
        if a[len1] != b[len2] {
            return false;
        }
    }
    if flags & xdiff::XDF_IGNORE_WHITESPACE != 0 {
        while len1 > 0 && xdiff::is_xdl_space(a[len1 - 1]) {
            len1 -= 1;
        }
        while len2 > 0 && xdiff::is_xdl_space(b[len2 - 1]) {
            len2 -= 1;
        }
    }
    len1 == 0 && len2 == 0
}

/// Upstream `coalesce_lines`: merge `newline` into `base` by finding their LCS.
fn coalesce_lines(base: Vec<Lline>, newline: Vec<Lline>, parent: usize, flags: u32) -> Vec<Lline> {
    if newline.is_empty() {
        return base;
    }
    if base.is_empty() {
        return newline;
    }
    let origbaselen = base.len();
    let lennew = newline.len();
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Direction {
        Match,
        Base,
        New,
    }
    let mut lcs = vec![vec![0i32; lennew + 1]; origbaselen + 1];
    let mut directions = vec![vec![Direction::Base; lennew + 1]; origbaselen + 1];
    for slot in directions[0].iter_mut().skip(1) {
        *slot = Direction::New;
    }
    for i in 1..origbaselen + 1 {
        for j in 1..lennew + 1 {
            if match_string_spaces(&base[i - 1].line, &newline[j - 1].line, flags) {
                lcs[i][j] = lcs[i - 1][j - 1] + 1;
                directions[i][j] = Direction::Match;
            } else if lcs[i][j - 1] >= lcs[i - 1][j] {
                lcs[i][j] = lcs[i][j - 1];
                directions[i][j] = Direction::New;
            } else {
                lcs[i][j] = lcs[i - 1][j];
                directions[i][j] = Direction::Base;
            }
        }
    }
    let mut base = base;
    let mut newline = newline;
    let blank = || Lline { parent_map: 0, line: Vec::new() };
    let mut merged: Vec<Lline> = Vec::with_capacity(origbaselen + lennew);
    let mut i = origbaselen;
    let mut j = lennew;
    while i != 0 || j != 0 {
        match directions[i][j] {
            Direction::Match => {
                let mut line = std::mem::replace(&mut base[i - 1], blank());
                line.parent_map |= 1 << parent;
                merged.push(line);
                newline[j - 1] = blank();
                i -= 1;
                j -= 1;
            }
            Direction::New => {
                let line = std::mem::replace(&mut newline[j - 1], blank());
                merged.push(line);
                j -= 1;
            }
            Direction::Base => {
                let line = std::mem::replace(&mut base[i - 1], blank());
                merged.push(line);
                i -= 1;
            }
        }
    }
    merged.reverse();
    merged
}

fn combine_diff(
    parent_data: &[u8],
    result: &[u8],
    lines: &mut [Sline],
    cnt: usize,
    n: usize,
    flags: u32,
) {
    let nmask: u64 = 1 << n;
    let emit = xdiff::EmitOptions {
        ctxlen: 0,
        interhunkctxlen: 0,
        funcnames: false,
        funccontext: false,
        find_func: None,
    };
    let hunks = xdiff::diff(parent_data, result, flags, &emit);
    for hunk in &hunks {
        let mut nb = hunk.new_start;
        let lost_bucket = if hunk.new_count == 0 {
            let bucket = nb;
            if nb == 0 {
                nb = 1;
            }
            bucket
        } else {
            nb - 1
        };
        lines[nb - 1].p_lno[n] = hunk.old_start;
        let mut lno = nb;
        for line in &hunk.lines {
            match line.kind {
                xdiff::LineKind::Delete => {
                    let mut body = line.text.as_slice();
                    if body.last() == Some(&b'\n') {
                        body = &body[..body.len() - 1];
                    }
                    lines[lost_bucket]
                        .plost
                        .push(Lline { parent_map: nmask, line: body.to_vec() });
                }
                xdiff::LineKind::Insert => {
                    lines[lno - 1].flag |= nmask;
                    lno += 1;
                }
                xdiff::LineKind::Context => {}
            }
        }
    }
    let mut p_lno = 1usize;
    for (l, line) in lines.iter_mut().enumerate().take(cnt + 1) {
        line.p_lno[n] = p_lno;
        if !line.plost.is_empty() {
            let plost = std::mem::take(&mut line.plost);
            let base = std::mem::take(&mut line.lost);
            line.lost = coalesce_lines(base, plost, n, flags);
        }
        for ll in &line.lost {
            if ll.parent_map & nmask != 0 {
                p_lno += 1;
            }
        }
        if l < cnt && line.flag & nmask == 0 {
            p_lno += 1;
        }
    }
    lines[cnt + 1].p_lno[n] = p_lno;
}

fn reuse_combine_diff(lines: &mut [Sline], cnt: usize, i: usize, j: usize) {
    let imask: u64 = 1 << i;
    let jmask: u64 = 1 << j;
    for l in lines.iter_mut().take(cnt + 1) {
        l.p_lno[i] = l.p_lno[j];
        for ll in l.lost.iter_mut() {
            if ll.parent_map & jmask != 0 {
                ll.parent_map |= imask;
            }
        }
        if l.flag & jmask != 0 {
            l.flag |= imask;
        }
    }
    lines[cnt + 1].p_lno[i] = lines[cnt + 1].p_lno[j];
}

fn interesting(sl: &Sline, all_mask: u64) -> bool {
    (sl.flag & all_mask) != 0 || !sl.lost.is_empty()
}

fn adjust_hunk_tail(lines: &[Sline], all_mask: u64, hunk_begin: usize, mut i: usize) -> usize {
    if hunk_begin < i && lines[i - 1].flag & all_mask == 0 {
        i -= 1;
    }
    i
}

fn find_next(
    lines: &[Sline],
    mark: u64,
    mut i: usize,
    cnt: usize,
    look_for_uninteresting: bool,
) -> usize {
    while i <= cnt {
        let marked = lines[i].flag & mark != 0;
        if look_for_uninteresting != marked {
            return i;
        }
        i += 1;
    }
    i
}

fn give_context(lines: &mut [Sline], cnt: usize, num_parent: usize, context: usize) -> bool {
    let no_pre_delete: u64 = 2 << num_parent;
    let mark: u64 = 1 << num_parent;
    let mut i = find_next(lines, mark, 0, cnt, false);
    if cnt < i {
        return false;
    }
    while i <= cnt {
        let mut j = i.saturating_sub(context);
        while j < i {
            if lines[j].flag & mark == 0 {
                lines[j].flag |= no_pre_delete;
            }
            lines[j].flag |= mark;
            j += 1;
        }
        loop {
            j = find_next(lines, mark, i, cnt, true);
            if cnt < j {
                return true;
            }
            let k = find_next(lines, mark, j, cnt, false);
            j = adjust_hunk_tail(lines, all_mask_of(num_parent), i, j);
            if k < j + context {
                while j < k {
                    lines[j].flag |= mark;
                    j += 1;
                }
                i = k;
                continue;
            }
            i = k;
            let end = if j + context < cnt + 1 { j + context } else { cnt + 1 };
            while j < end {
                lines[j].flag |= mark;
                j += 1;
            }
            break;
        }
    }
    true
}

fn all_mask_of(num_parent: usize) -> u64 {
    (1u64 << num_parent) - 1
}

fn make_hunks(
    lines: &mut [Sline],
    cnt: usize,
    num_parent: usize,
    dense: bool,
    context: usize,
) -> bool {
    let all_mask = all_mask_of(num_parent);
    let mark: u64 = 1 << num_parent;
    for l in lines.iter_mut().take(cnt + 1) {
        if interesting(l, all_mask) {
            l.flag |= mark;
        } else {
            l.flag &= !mark;
        }
    }
    if !dense {
        return give_context(lines, cnt, num_parent, context);
    }
    let mut i = 0usize;
    while i <= cnt {
        while i <= cnt && lines[i].flag & mark == 0 {
            i += 1;
        }
        if cnt < i {
            break;
        }
        let hunk_begin = i;
        let mut j = i + 1;
        while j <= cnt {
            if lines[j].flag & mark == 0 {
                let mut la = adjust_hunk_tail(lines, all_mask, hunk_begin, j);
                la = if la + context < cnt + 1 { la + context } else { cnt + 1 };
                let mut contin = false;
                while la > 0 {
                    la -= 1;
                    if j > la {
                        break;
                    }
                    if lines[la].flag & mark != 0 {
                        contin = true;
                        break;
                    }
                }
                if !contin {
                    break;
                }
                j = la;
            }
            j += 1;
        }
        let hunk_end = j;
        let mut same_diff: u64 = 0;
        let mut has_interesting = false;
        let mut j = i;
        while j < hunk_end && !has_interesting {
            let this_diff = lines[j].flag & all_mask;
            if this_diff != 0 {
                if same_diff == 0 {
                    same_diff = this_diff;
                } else if same_diff != this_diff {
                    has_interesting = true;
                    break;
                }
            }
            for ll in &lines[j].lost {
                let this_diff = ll.parent_map;
                if same_diff == 0 {
                    same_diff = this_diff;
                } else if same_diff != this_diff {
                    has_interesting = true;
                    break;
                }
                if has_interesting {
                    break;
                }
            }
            j += 1;
        }
        if !has_interesting && same_diff != all_mask {
            for l in lines.iter_mut().take(hunk_end).skip(hunk_begin) {
                l.flag &= !mark;
            }
        }
        i = hunk_end;
    }
    give_context(lines, cnt, num_parent, context)
}

fn hunk_comment_line(content: &[u8]) -> bool {
    let Some(&first) = content.first() else { return false };
    first.is_ascii_alphabetic() || first == b'_' || first == b'$'
}

fn show_parent_lno(
    lines: &[Sline],
    l0: usize,
    l1: usize,
    n: usize,
    null_context: usize,
    out: &mut Vec<u8>,
) {
    let from = lines[l0].p_lno[n];
    let to = lines[l1].p_lno[n];
    out.extend_from_slice(format!(" -{from},{}", to - from - null_context).as_bytes());
}

fn dump_sline(
    lines: &[Sline],
    cnt: usize,
    num_parent: usize,
    context: usize,
    line_prefix: &[u8],
    result_deleted: bool,
    out: &mut Vec<u8>,
) {
    if result_deleted {
        return;
    }
    let mark: u64 = 1 << num_parent;
    let no_pre_delete: u64 = 2 << num_parent;
    let mut lno = 0usize;
    loop {
        let mut hunk_comment: Option<&[u8]> = None;
        while lno <= cnt && lines[lno].flag & mark == 0 {
            if hunk_comment_line(&lines[lno].content) {
                hunk_comment = Some(&lines[lno].content);
            }
            lno += 1;
        }
        if cnt < lno {
            break;
        }
        let mut hunk_end = lno + 1;
        while hunk_end <= cnt && lines[hunk_end].flag & mark != 0 {
            hunk_end += 1;
        }
        let mut rlines = hunk_end - lno;
        if cnt < hunk_end {
            rlines -= 1;
        }
        let mut null_context = 0usize;
        if context == 0 {
            for l in lines.iter().take(hunk_end).skip(lno) {
                if l.flag & (mark - 1) == 0 {
                    null_context += 1;
                }
            }
            rlines -= null_context;
        }
        out.extend_from_slice(line_prefix);
        for _ in 0..=num_parent {
            out.push(COMBINE_MARKER);
        }
        for n in 0..num_parent {
            show_parent_lno(lines, lno, hunk_end, n, null_context, out);
        }
        out.extend_from_slice(format!(" +{},{} ", lno + 1, rlines).as_bytes());
        for _ in 0..=num_parent {
            out.push(COMBINE_MARKER);
        }
        if let Some(comment) = hunk_comment {
            let mut comment_end = 0usize;
            for (i, &ch) in comment.iter().take(40).enumerate() {
                if !number::is_blank(ch) {
                    comment_end = i + 1;
                }
            }
            if comment_end > 0 {
                out.push(b' ');
                out.extend_from_slice(&comment[..comment_end]);
            }
        }
        out.push(b'\n');
        while lno < hunk_end {
            let sl = &lines[lno];
            lno += 1;
            if sl.flag & no_pre_delete == 0 {
                for ll in &sl.lost {
                    out.extend_from_slice(line_prefix);
                    let mut mask: u64 = 1;
                    for _ in 0..num_parent {
                        out.push(if ll.parent_map & mask != 0 { b'-' } else { b' ' });
                        mask <<= 1;
                    }
                    out.extend_from_slice(&ll.line);
                    out.push(b'\n');
                }
            }
            if cnt < lno {
                break;
            }
            out.extend_from_slice(line_prefix);
            if sl.flag & (mark - 1) == 0 && context == 0 {
                continue;
            }
            let mut p_mask: u64 = 1;
            for _ in 0..num_parent {
                out.push(if p_mask & sl.flag != 0 { b'+' } else { b' ' });
                p_mask <<= 1;
            }
            out.extend_from_slice(&sl.content);
            out.push(b'\n');
        }
    }
}

fn grab_blob(odb: &Odb, oid: &Oid, mode: u16) -> Result<Vec<u8>> {
    if mode & 0o170_000 == GITLINK_TYPE {
        let mut text = b"Subproject commit ".to_vec();
        text.extend_from_slice(oid.to_string().as_bytes());
        text.push(b'\n');
        return Ok(text);
    }
    if oid.is_null() {
        return Ok(Vec::new());
    }
    let Some(object) = odb.read(oid)? else {
        return Err(Error::fatal(format!("unable to read {oid}")));
    };
    if object.kind != ObjectKind::Blob {
        return Err(Error::fatal(format!("object '{oid}' is not a blob!")));
    }
    Ok(object.data)
}

fn show_combined_header(
    elem: &CombinedPath,
    options: &Options,
    env: &DiffEnv<'_>,
    dense: bool,
    combined_all_paths: bool,
    mode_differs: bool,
    show_file_header: bool,
    out: &mut Vec<u8>,
) -> Result<()> {
    let line_prefix = options.line_prefix.as_slice();
    let hex_len = elem.oid.kind().hex_len();
    let abbrev = if options.full_index { hex_len } else { DEFAULT_ABBREV };
    let formatting = Formatting::new(options, env.odb, env.quote_path, false);
    dump_quoted_path(
        if dense { b"diff --cc " } else { b"diff --combined " },
        b"",
        &elem.path,
        line_prefix,
        env.quote_path,
        out,
    );
    out.extend_from_slice(line_prefix);
    out.extend_from_slice(b"index ");
    for (i, parent) in elem.parent.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        out.extend_from_slice(&formatting.abbrev_oid(&parent.oid, abbrev)?);
    }
    out.extend_from_slice(b"..");
    out.extend_from_slice(&formatting.abbrev_oid(&elem.oid, abbrev)?);
    out.push(b'\n');

    let mut added = false;
    let mut deleted = false;
    if mode_differs {
        deleted = elem.mode == 0;
        added = !deleted;
        for parent in &elem.parent {
            if parent.status != super::STATUS_ADDED {
                added = false;
                break;
            }
        }
        if added {
            out.extend_from_slice(line_prefix);
            out.extend_from_slice(format!("new file mode {:06o}", elem.mode).as_bytes());
        } else {
            if deleted {
                out.extend_from_slice(line_prefix);
                out.extend_from_slice(b"deleted file ");
            }
            out.extend_from_slice(b"mode ");
            for (i, parent) in elem.parent.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                out.extend_from_slice(format!("{:06o}", parent.mode).as_bytes());
            }
            if elem.mode != 0 {
                out.extend_from_slice(format!("..{:06o}", elem.mode).as_bytes());
            }
        }
        out.push(b'\n');
    }
    if !show_file_header {
        return Ok(());
    }
    let a_prefix = options.src_prefix.as_slice();
    let b_prefix = options.dst_prefix.as_slice();
    if combined_all_paths {
        for parent in &elem.parent {
            let path = parent.path.as_deref().unwrap_or(&elem.path);
            if parent.status == super::STATUS_ADDED {
                dump_quoted_path(b"--- ", b"", b"/dev/null", line_prefix, env.quote_path, out);
            } else {
                dump_quoted_path(b"--- ", a_prefix, path, line_prefix, env.quote_path, out);
            }
        }
    } else if added {
        dump_quoted_path(b"--- ", b"", b"/dev/null", line_prefix, env.quote_path, out);
    } else {
        dump_quoted_path(b"--- ", a_prefix, &elem.path, line_prefix, env.quote_path, out);
    }
    if deleted {
        dump_quoted_path(b"+++ ", b"", b"/dev/null", line_prefix, env.quote_path, out);
    } else {
        dump_quoted_path(b"+++ ", b_prefix, &elem.path, line_prefix, env.quote_path, out);
    }
    Ok(())
}

/// Upstream `show_patch_diff` for a tree-to-tree combined diff.
fn textconv_side(
    options: &Options,
    env: &DiffEnv<'_>,
    userdiff: &crate::userdiff::UserDiff,
    path: &[u8],
    oid: &Oid,
    mode: u16,
    data: Vec<u8>,
) -> Result<Vec<u8>> {
    if !options.allow_textconv || oid.is_null() || mode & 0o170_000 != 0o100_000 {
        return Ok(data);
    }
    let (Some(attributes), Some(environment)) = (env.attributes, options.environment()) else {
        return Ok(data);
    };
    if !userdiff.has_textconv(attributes, env.sources, path)? {
        return Ok(data);
    }
    let notices = env.odb.notices();
    let converter =
        crate::convert::Converter::load(environment, env.config, env.sources.repository, notices)?;
    let context = crate::userdiff::Textconv {
        attributes,
        sources: env.sources,
        environment,
        converter: &converter,
        notices,
    };
    Ok(userdiff
        .textconv_oid_valid(&context, path, *oid, true, &data)?
        .unwrap_or(data))
}

fn show_patch_diff(
    elem: &CombinedPath,
    options: &Options,
    env: &DiffEnv<'_>,
    dense: bool,
    combined_all_paths: bool,
    out: &mut Vec<u8>,
) -> Result<()> {
    let num_parent = elem.parent.len();
    let context = options.context;
    let loaded;
    let userdiff = match options.runtime() {
        Some(runtime) => &runtime.userdiff,
        None => {
            loaded = crate::userdiff::UserDiff::load(env.config)?;
            &loaded
        }
    };
    let driver_binary: Option<bool> = match env.attributes {
        Some(attributes) => userdiff
            .find_by_path(attributes, env.sources, &elem.path)?
            .and_then(|driver| driver.binary),
        None => None,
    };
    let has_textconv = match (options.allow_textconv, env.attributes) {
        (true, Some(attributes)) => userdiff.has_textconv(attributes, env.sources, &elem.path)?,
        _ => false,
    };
    let raw_result = grab_blob(env.odb, &elem.oid, elem.mode)?;
    let result = if has_textconv {
        textconv_side(options, env, userdiff, &elem.path, &elem.oid, elem.mode, raw_result)?
    } else {
        raw_result
    };
    let mut mode_differs = false;
    for parent in &elem.parent {
        if parent.mode != elem.mode {
            mode_differs = true;
            break;
        }
    }
    let mut parent_data: Vec<Vec<u8>> = Vec::with_capacity(num_parent);
    for parent in &elem.parent {
        let raw = grab_blob(env.odb, &parent.oid, parent.mode)?;
        let data = if has_textconv {
            textconv_side(options, env, userdiff, &elem.path, &parent.oid, parent.mode, raw)?
        } else {
            raw
        };
        parent_data.push(data);
    }
    let is_binary = if has_textconv {
        false
    } else if let Some(binary) = driver_binary {
        binary
    } else if super::is_binary_data(env, &result)? {
        true
    } else {
        let mut binary = false;
        for data in &parent_data {
            if super::is_binary_data(env, data)? {
                binary = true;
                break;
            }
        }
        binary
    };
    if is_binary {
        show_combined_header(
            elem,
            options,
            env,
            dense,
            combined_all_paths,
            mode_differs,
            false,
            out,
        )?;
        out.extend_from_slice(b"Binary files differ\n");
        return Ok(());
    }

    let mut cnt = result.iter().filter(|&&byte| byte == b'\n').count();
    if !result.is_empty() && result.last() != Some(&b'\n') {
        cnt += 1;
    }
    let mut lines: Vec<Sline> = (0..cnt + 2)
        .map(|_| Sline { p_lno: vec![0; num_parent], ..Sline::default() })
        .collect();
    let mut lno = 0usize;
    let mut start = 0usize;
    for (at, &byte) in result.iter().enumerate() {
        if byte == b'\n' {
            lines[lno].content = result[start..at].to_vec();
            lno += 1;
            start = at + 1;
        }
    }
    if !result.is_empty() && result.last() != Some(&b'\n') {
        lines[cnt - 1].content = result[start..].to_vec();
    }

    for i in 0..num_parent {
        let mut reused = false;
        for j in 0..i {
            if elem.parent[i].oid == elem.parent[j].oid {
                reuse_combine_diff(&mut lines, cnt, i, j);
                reused = true;
                break;
            }
        }
        if !reused {
            combine_diff(&parent_data[i], &result, &mut lines, cnt, i, options.xdl_flags);
        }
    }

    let show_hunks = make_hunks(&mut lines, cnt, num_parent, dense, context);
    if show_hunks || mode_differs {
        show_combined_header(
            elem,
            options,
            env,
            dense,
            combined_all_paths,
            mode_differs,
            true,
            out,
        )?;
        dump_sline(
            &lines,
            cnt,
            num_parent,
            context,
            &options.line_prefix,
            false,
            out,
        );
    }
    Ok(())
}

/// Upstream `show_patch_diff` over every combined path.
pub fn show_patch(
    paths: &[CombinedPath],
    options: &Options,
    env: &DiffEnv<'_>,
    dense: bool,
    combined_all_paths: bool,
    out: &mut Vec<u8>,
) -> Result<()> {
    for path in paths {
        show_patch_diff(path, options, env, dense, combined_all_paths, out)?;
    }
    Ok(())
}

/// Upstream `combined_objfind`.
pub fn objfind_paths(paths: Vec<CombinedPath>, oid: &Oid) -> Vec<CombinedPath> {
    paths
        .into_iter()
        .filter(|path| {
            path.oid == *oid || path.parent.iter().any(|parent| parent.oid == *oid)
        })
        .collect()
}
