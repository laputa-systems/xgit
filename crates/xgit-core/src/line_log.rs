//! Line-level history (`git log -L`), ported from upstream `line-log.c` and `line-range.c`.
//!
//! Range mapping follows upstream's range sets and diff ranges; the CLI output is
//! produced through the normal log and diff pipeline with line-filtered patches.

use std::collections::{HashMap, HashSet};

use crate::blame::{parse_range_arg, LineLookup};
use crate::commit_object::Headers;
use crate::diff::{self, FilePair, FileSpec, Options};
use crate::diffcore;
use crate::number;
use crate::object::ObjectKind;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::path;
use crate::repository::Repository;
use crate::revwalk::RevCommit;
use crate::tree;
use crate::userdiff::Funcname;
use crate::{Error, Result};

/// Half-open line range, 0-based as in upstream `struct range`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Range {
    start: i64,
    end: i64,
}

/// Sorted, disjoint, non-empty ranges. `append_unsafe` keeps upstream's ability to hold
/// temporary empty or unsorted entries while mapping a diff.
#[derive(Clone, Debug, Default)]
struct RangeSet {
    ranges: Vec<Range>,
}

impl RangeSet {
    fn append_unsafe(&mut self, start: i64, end: i64) {
        self.ranges.push(Range { start, end });
    }

    fn append(&mut self, start: i64, end: i64) {
        self.ranges.push(Range { start, end });
    }

    fn is_canonical_empty(&self) -> bool {
        self.ranges.iter().all(|range| range.start >= range.end)
    }

    /// Upstream `sort_and_merge_range_set`.
    fn sort_and_merge(&mut self) {
        self.ranges.sort_by(|a, b| a.start.cmp(&b.start).then(a.end.cmp(&b.end)));
        let mut out: Vec<Range> = Vec::new();
        for range in std::mem::take(&mut self.ranges) {
            if range.start == range.end {
                continue;
            }
            if let Some(last) = out.last_mut()
                && range.start <= last.end
            {
                if last.end < range.end {
                    last.end = range.end;
                }
            } else {
                out.push(range);
            }
        }
        self.ranges = out;
    }

    fn to_tuples(&self) -> Vec<(i64, i64)> {
        self.ranges.iter().map(|range| (range.start, range.end)).collect()
    }
}

/// Parent and target hunk ranges from `collect_diff` or `diff_ranges_filter_touched`,
/// aligned by index as upstream's `struct diff_ranges`.
#[derive(Clone, Debug, Default)]
struct DiffRanges {
    parent: RangeSet,
    target: RangeSet,
}

/// Upstream `collect_diff`: the changed line ranges of `old` to `new`, without context.
fn collect_diff(old: &[u8], new: &[u8]) -> DiffRanges {
    let emit = crate::xdiff::EmitOptions {
        ctxlen: 0,
        interhunkctxlen: 0,
        funcnames: false,
        funccontext: false,
        find_func: None,
    };
    let hunks = crate::xdiff::diff(old, new, 0, &emit);
    let mut out = DiffRanges::default();
    for hunk in hunks {
        let parent_start = if hunk.old_count > 0 {
            hunk.old_start as i64 - 1
        } else {
            hunk.old_start as i64
        };
        let target_start = if hunk.new_count > 0 {
            hunk.new_start as i64 - 1
        } else {
            hunk.new_start as i64
        };
        out.parent.append_unsafe(parent_start, parent_start + hunk.old_count as i64);
        out.target.append_unsafe(target_start, target_start + hunk.new_count as i64);
    }
    out
}

fn ranges_overlap(a: Range, b: Range) -> bool {
    !(a.end <= b.start || b.end <= a.start)
}

/// Upstream `diff_ranges_filter_touched`.
fn diff_ranges_filter_touched(diff: &DiffRanges, rs: &RangeSet) -> DiffRanges {
    let mut out = DiffRanges::default();
    let mut j = 0usize;
    for i in 0..diff.target.ranges.len() {
        while j < rs.ranges.len() && diff.target.ranges[i].start >= rs.ranges[j].end {
            j += 1;
            if j == rs.ranges.len() {
                return out;
            }
        }
        if j < rs.ranges.len() && ranges_overlap(diff.target.ranges[i], rs.ranges[j]) {
            let parent = diff.parent.ranges[i];
            let target = diff.target.ranges[i];
            out.parent.append_unsafe(parent.start, parent.end);
            out.target.append_unsafe(target.start, target.end);
        }
    }
    out
}

/// Upstream `range_set_difference`: `out = a \ b`.
fn range_set_difference(out: &mut RangeSet, a: &RangeSet, b: &RangeSet) {
    let mut j = 0usize;
    for range in &a.ranges {
        let mut start = range.start;
        let end = range.end;
        while start < end {
            while j < b.ranges.len() && start >= b.ranges[j].end {
                j += 1;
            }
            if j >= b.ranges.len() || end <= b.ranges[j].start {
                out.append(start, end);
                break;
            }
            if start >= b.ranges[j].start {
                start = b.ranges[j].end;
            } else if end > b.ranges[j].start {
                if start < b.ranges[j].start {
                    out.append(start, b.ranges[j].start);
                }
                start = b.ranges[j].end;
            }
        }
    }
}

/// Upstream `range_set_shift_diff`.
fn range_set_shift_diff(out: &mut RangeSet, rs: &RangeSet, diff: &DiffRanges) {
    let mut j = 0usize;
    let mut offset = 0i64;
    for range in &rs.ranges {
        while j < diff.target.ranges.len() && range.start >= diff.target.ranges[j].start {
            let parent = diff.parent.ranges[j];
            let target = diff.target.ranges[j];
            offset += (parent.end - parent.start) - (target.end - target.start);
            j += 1;
        }
        out.append(range.start + offset, range.end + offset);
    }
}

/// Upstream `range_set_union`.
fn range_set_union(out: &mut RangeSet, a: &RangeSet, b: &RangeSet) {
    let mut i = 0usize;
    let mut j = 0usize;
    while i < a.ranges.len() || j < b.ranges.len() {
        let next = if i < a.ranges.len() && j < b.ranges.len() {
            let ra = a.ranges[i];
            let rb = b.ranges[j];
            if ra.start < rb.start {
                i += 1;
                ra
            } else if ra.start > rb.start {
                j += 1;
                rb
            } else if ra.end < rb.end {
                i += 1;
                ra
            } else {
                j += 1;
                rb
            }
        } else if i < a.ranges.len() {
            let range = a.ranges[i];
            i += 1;
            range
        } else {
            let range = b.ranges[j];
            j += 1;
            range
        };
        if next.start == next.end {
            continue;
        }
        let last = out.ranges.len().saturating_sub(1);
        if out.ranges.is_empty() || out.ranges[last].end < next.start {
            out.append(next.start, next.end);
        } else if out.ranges[last].end < next.end {
            out.ranges[last].end = next.end;
        }
    }
}

/// Upstream `range_set_map_across_diff`.
fn range_set_map_across_diff(
    out: &mut RangeSet,
    rs: &RangeSet,
    diff: &DiffRanges,
    touched_out: &mut DiffRanges,
) {
    let touched = diff_ranges_filter_touched(diff, rs);
    let mut tmp1 = RangeSet::default();
    range_set_difference(&mut tmp1, rs, &touched.target);
    let mut tmp2 = RangeSet::default();
    range_set_shift_diff(&mut tmp2, &tmp1, diff);
    range_set_union(out, &tmp2, &touched.parent);
    *touched_out = touched;
}

/// One tracked file with its current ranges and, before mapping to a parent, the pair
/// and diff ranges that caused the commit to be shown.
#[derive(Clone, Debug)]
struct LineLogData {
    path: Vec<u8>,
    ranges: RangeSet,
    pair: Option<FilePair>,
}

impl LineLogData {
    fn new(path: Vec<u8>, ranges: RangeSet) -> Self {
        Self { path, ranges, pair: None }
    }
}

fn copy_line_log_data(list: &[LineLogData]) -> Vec<LineLogData> {
    list.iter()
        .map(|entry| LineLogData::new(entry.path.clone(), entry.ranges.clone()))
        .collect()
}

/// Upstream `line_log_data_merge`: sorted by path, unioning ranges of equal paths.
fn merge_line_log_data(a: &[LineLogData], b: &[LineLogData]) -> Vec<LineLogData> {
    let mut out = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() || j < b.len() {
        let order = if i >= a.len() {
            std::cmp::Ordering::Greater
        } else if j >= b.len() {
            std::cmp::Ordering::Less
        } else {
            a[i].path.cmp(&b[j].path)
        };
        match order {
            std::cmp::Ordering::Less => {
                out.push(LineLogData::new(a[i].path.clone(), a[i].ranges.clone()));
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                out.push(LineLogData::new(b[j].path.clone(), b[j].ranges.clone()));
                j += 1;
            }
            std::cmp::Ordering::Equal => {
                let mut ranges = RangeSet::default();
                range_set_union(&mut ranges, &a[i].ranges, &b[j].ranges);
                out.push(LineLogData::new(a[i].path.clone(), ranges));
                i += 1;
                j += 1;
            }
        }
    }
    out
}

fn insert_line_log_data(list: &mut Vec<LineLogData>, path: Vec<u8>, begin: i64, end: i64) {
    match list.binary_search_by(|entry| entry.path.cmp(&path)) {
        Ok(index) => list[index].ranges.append_unsafe(begin, end),
        Err(index) => {
            let mut ranges = RangeSet::default();
            ranges.append(begin, end);
            list.insert(index, LineLogData::new(path, ranges));
        }
    }
}

/// The initial tracked ranges parsed at the starting commit, before the history walk.
#[derive(Clone, Debug)]
pub struct Initial {
    files: Vec<LineLogData>,
}

/// Output pairs for one commit, with the commit's target line ranges used to filter its patch.
#[derive(Clone, Debug)]
pub struct LineLogPair {
    pub pair: FilePair,
    pub ranges: Vec<(i64, i64)>,
}

pub type Displays = HashMap<Oid, Vec<LineLogPair>>;

/// The filtered history and the diff pairs kept for output.
#[derive(Debug)]
pub struct Processed {
    pub commits: Vec<RevCommit>,
    pub displays: Displays,
}

fn line_starts(data: &[u8]) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut at = 0usize;
    while at < data.len() {
        starts.push(at);
        match data[at..].iter().position(|&byte| byte == b'\n') {
            Some(offset) => at += offset + 1,
            None => at = data.len(),
        }
    }
    starts.push(data.len());
    starts
}

fn argument_not_range(spec: &[u8]) -> Error {
    Error::Fatal(
        [b"-L argument not 'start,end:file' or ':funcname:file': ".as_slice(), spec].concat(),
    )
}

/// Upstream `parse_loc` in its scan-only form: how many bytes of `spec` this location uses.
fn skip_loc(spec: &[u8], begin: i64) -> usize {
    if begin >= 1
        && matches!(spec.first(), Some(b'+' | b'-'))
        && number::leading_decimal(&spec[1..]).is_some()
    {
        let (_, used) = number::leading_decimal(&spec[1..]).unwrap_or((0, 0));
        return 1 + used;
    }
    if let Some((_, used)) = number::leading_decimal(spec) {
        return used;
    }
    let mut offset = 0usize;
    let mut rest = spec;
    if begin < 0 {
        if rest.first() == Some(&b'^') {
            rest = &rest[1..];
            offset += 1;
        }
    }
    if rest.first() != Some(&b'/') {
        return offset;
    }
    let mut at = 1usize;
    while at < rest.len() {
        if rest[at] == b'\\' && at + 1 < rest.len() {
            at += 2;
            continue;
        }
        if rest[at] == b'/' {
            return offset + at + 1;
        }
        at += 1;
    }
    offset
}

/// Splits a `-L` argument into the range part and the path, mirroring upstream
/// `skip_range_arg` followed by `parse_lines`' checks.
fn split_line_arg(spec: &[u8]) -> Result<(&[u8], &[u8])> {
    if spec.starts_with(b":") || spec.starts_with(b"^:") {
        let pattern_start = if spec[0] == b'^' { 2 } else { 1 };
        let mut term = pattern_start;
        while term < spec.len() && spec[term] != b':' {
            if spec[term] == b'\\' && term + 1 < spec.len() {
                term += 1;
            }
            term += 1;
        }
        if term == pattern_start || term >= spec.len() || spec[term] != b':' || term + 1 >= spec.len() {
            return Err(argument_not_range(spec));
        }
        return Ok((&spec[..term], &spec[term + 1..]));
    }
    let mut end = skip_loc(spec, -1);
    if spec.get(end) == Some(&b',') {
        end = end + 1 + skip_loc(&spec[end + 1..], 0);
    }
    if spec.get(end) != Some(&b':') || end + 1 >= spec.len() {
        return Err(argument_not_range(spec));
    }
    Ok((&spec[..end], &spec[end + 1..]))
}

fn no_path(path: &[u8]) -> Error {
    Error::Fatal([b"There is no path ".as_slice(), path, b" in the commit"].concat())
}

fn commit_tree_of(odb: &Odb, oid: &Oid) -> Result<Oid> {
    let object = match odb.read(oid)? {
        Some(object) => object,
        None => return Err(Error::Fatal(format!("bad commit {oid}").into_bytes())),
    };
    if object.kind != ObjectKind::Commit {
        return Err(Error::Fatal(format!("bad commit {oid}").into_bytes()));
    }
    Ok(Headers::parse(oid, &object.data)?.tree)
}

fn read_blob_at_path(odb: &Odb, tree_oid: Oid, path: &[u8]) -> Result<Vec<u8>> {
    let parts: Vec<&[u8]> = path.split(|&byte| byte == b'/').filter(|part| !part.is_empty()).collect();
    if parts.is_empty() {
        return Err(no_path(path));
    }
    let mut current = tree_oid;
    for (index, part) in parts.iter().enumerate() {
        let object = match odb.read(&current)? {
            Some(object) => object,
            None => return Err(no_path(path)),
        };
        if object.kind != ObjectKind::Tree {
            return Err(no_path(path));
        }
        let mut found = None;
        for entry in tree::entries(&object.data, current.kind()) {
            let entry = entry?;
            if entry.name == *part {
                found = Some(entry);
                break;
            }
        }
        let Some(entry) = found else { return Err(no_path(path)) };
        if index + 1 == parts.len() {
            if entry.mode.is_directory() || entry.mode.object_kind() != ObjectKind::Blob {
                return Err(no_path(path));
            }
            let blob = match odb.read(&entry.oid)? {
                Some(blob) if blob.kind == ObjectKind::Blob => blob,
                _ => return Err(no_path(path)),
            };
            return Ok(blob.data);
        }
        if !entry.mode.is_directory() {
            return Err(no_path(path));
        }
        current = entry.oid;
    }
    Err(no_path(path))
}

/// Upstream `parse_lines`: parse every `-L` argument against the tip commit's tree.
///
/// # Errors
///
/// Fails when an argument is malformed, a path is missing, or a function pattern has no match.
pub fn parse_lines<F>(
    odb: &Odb,
    repository: &Repository,
    tip: Oid,
    prefix: &[u8],
    specs: &[Vec<u8>],
    mut funcname_for: F,
    utf8: bool,
) -> Result<Initial>
where
    F: FnMut(&[u8]) -> Result<Option<Funcname>>,
{
    let object = match odb.read(&tip)? {
        Some(object) if object.kind == ObjectKind::Commit => object,
        _ => return Err(Error::Fatal(format!("bad commit {tip}").into_bytes())),
    };
    let tree_oid = Headers::parse(&tip, &object.data)?.tree;
    let mut files: Vec<LineLogData> = Vec::new();
    for spec in specs {
        let (range_part, name_part) = split_line_arg(spec)?;
        let full_name = path::prefix_path(repository, prefix, name_part)?;
        let blob = read_blob_at_path(odb, tree_oid, &full_name)?;
        let starts = line_starts(&blob);
        let lines = starts.len() as i64 - 1;
        let lookup = LineLookup { data: &blob, starts: &starts };
        let anchor = files
            .iter()
            .find(|entry| entry.path == full_name)
            .and_then(|entry| entry.ranges.ranges.last().map(|range| range.end + 1))
            .unwrap_or(1);
        let funcname = funcname_for(&full_name)?;
        let Some((begin, end)) = parse_range_arg(
            range_part,
            &lookup,
            anchor,
            funcname.as_ref(),
            utf8,
        )? else {
            return Err(Error::Fatal(
                [b"malformed -L argument '".as_slice(), range_part, b"'"].concat(),
            ));
        };
        if (lines == 0 && (begin != 0 || end != 0)) || lines < begin {
            return Err(Error::Fatal(
                [
                    b"file ".as_slice(),
                    name_part,
                    b" has only ",
                    lines.to_string().as_bytes(),
                    b" lines",
                ]
                .concat(),
            ));
        }
        let mut begin = begin;
        let mut end = end;
        if begin < 1 {
            begin = 1;
        }
        if end < 1 || lines < end {
            end = lines;
        }
        begin -= 1;
        insert_line_log_data(&mut files, full_name, begin, end);
    }
    for entry in &mut files {
        entry.ranges.sort_and_merge();
    }
    Ok(Initial { files })
}

struct Processor<'a> {
    odb: &'a Odb,
    options: &'a Options,
    max_depth: i64,
    state: HashMap<Oid, Vec<LineLogData>>,
    collapsed: HashMap<Oid, Oid>,
    displays: Displays,
    trees: HashMap<Oid, Oid>,
}

impl<'a> Processor<'a> {
    fn tree_of(&mut self, oid: Oid) -> Result<Oid> {
        if let Some(&tree) = self.trees.get(&oid) {
            return Ok(tree);
        }
        let tree = commit_tree_of(self.odb, &oid)?;
        self.trees.insert(oid, tree);
        Ok(tree)
    }

    fn read_blob(&self, spec: &FileSpec) -> Result<Vec<u8>> {
        if !spec.is_valid() || !spec.oid_valid || spec.oid.is_null() {
            return Ok(Vec::new());
        }
        match self.odb.read(&spec.oid)? {
            Some(object) => Ok(object.data),
            None => Err(Error::Fatal(
                [b"unable to read blob for ".as_slice(), &spec.path].concat(),
            )),
        }
    }

    fn filter_pairs(pairs: &mut Vec<FilePair>, range: &[LineLogData], keep_deletions: bool) {
        pairs.retain(|pair| {
            if !pair.two.is_valid() {
                return keep_deletions;
            }
            range.iter().any(|entry| entry.path == pair.two.path)
        });
    }

    /// Upstream `queue_diffs`: collect the tracked paths' pairs between `parent_tree` and
    /// `commit_tree`, using rename detection when a tracked path is newly created.
    fn queue_diffs(
        &self,
        range: &[LineLogData],
        commit_tree: Oid,
        parent_tree: Option<Oid>,
    ) -> Result<Vec<FilePair>> {
        let mut opts = self.options.clone();
        opts.pathspec = Default::default();
        opts.output_format = diff::DIFF_FORMAT_NO_OUTPUT;
        let mut pairs = Vec::new();
        diff::diff_trees(
            self.odb,
            &mut pairs,
            parent_tree,
            Some(commit_tree),
            b"",
            &mut opts,
            self.max_depth,
        )?;
        Self::filter_pairs(&mut pairs, range, false);
        if opts.detect_rename != 0
            && pairs.iter().any(|pair| !pair.one.is_valid() && pair.two.is_valid())
        {
            let mut rename_opts = diff::Options::new();
            rename_opts.recursive = true;
            rename_opts.detect_rename = self.options.detect_rename;
            rename_opts.rename_score = self.options.rename_score;
            rename_opts.rename_limit = self.options.rename_limit;
            rename_opts.output_format = diff::DIFF_FORMAT_NO_OUTPUT;
            let mut all = Vec::new();
            diff::diff_trees(
                self.odb,
                &mut all,
                parent_tree,
                Some(commit_tree),
                b"",
                &mut rename_opts,
                self.max_depth,
            )?;
            Self::filter_pairs(&mut all, range, true);
            diffcore::standard(&mut rename_opts, &mut all, self.odb)?;
            Self::filter_pairs(&mut all, range, false);
            return Ok(all);
        }
        Ok(pairs)
    }

    /// Upstream `process_diff_filepair`: map `range`'s ranges across one pair's line diff.
    /// Returns whether the pair touched any tracked range.
    fn process_diff_filepair(&self, pair: &FilePair, range: &mut [LineLogData]) -> Result<bool> {
        let Some(index) = range.iter().position(|entry| entry.path == pair.two.path) else {
            return Ok(false);
        };
        if range[index].ranges.is_canonical_empty() {
            return Ok(false);
        }
        if !pair.two.is_valid() {
            return Ok(false);
        }
        let target = self.read_blob(&pair.two)?;
        let parent = if pair.one.is_valid() { self.read_blob(&pair.one)? } else { Vec::new() };
        let diff = collect_diff(&parent, &target);
        let mapped_path = if pair.one.path.is_empty() {
            pair.two.path.clone()
        } else {
            pair.one.path.clone()
        };
        let mut touched = DiffRanges::default();
        let mut mapped = RangeSet::default();
        range_set_map_across_diff(&mut mapped, &range[index].ranges, &diff, &mut touched);
        range[index].path = mapped_path;
        range[index].ranges = mapped;
        Ok(!touched.parent.ranges.is_empty())
    }

    /// Upstream `process_all_files`: map the commit's ranges to the parent, and remember the
    /// pair of every file whose tracked ranges were touched.
    fn process_all_files(
        &mut self,
        range: &mut [LineLogData],
        queue: &[FilePair],
    ) -> Result<(Vec<LineLogData>, bool)> {
        let mut out = copy_line_log_data(range);
        let mut changed = false;
        for pair in queue {
            if self.process_diff_filepair(pair, &mut out)? {
                changed = true;
                if let Some(entry) = range.iter_mut().find(|entry| entry.path == pair.two.path) {
                    entry.pair = Some(pair.clone());
                }
            }
        }
        Ok((out, changed))
    }

    fn add_line_range(&mut self, commit: Oid, range: Vec<LineLogData>) {
        if range.is_empty() {
            return;
        }
        match self.state.get_mut(&commit) {
            Some(existing) => {
                let merged = merge_line_log_data(existing, &range);
                *existing = merged;
            }
            None => {
                self.state.insert(commit, copy_line_log_data(&range));
            }
        }
    }

    fn collect_display(&mut self, commit: Oid, range: &[LineLogData]) {
        let pairs: Vec<LineLogPair> = range
            .iter()
            .filter_map(|entry| {
                entry.pair.as_ref().map(|pair| LineLogPair {
                    pair: pair.clone(),
                    ranges: entry.ranges.to_tuples(),
                })
            })
            .collect();
        if !pairs.is_empty() {
            self.displays.insert(commit, pairs);
        }
    }

    fn process_ordinary(&mut self, commit: &RevCommit, mut range: Vec<LineLogData>) -> Result<bool> {
        let parent = commit.orig_parents.first().copied();
        let parent_tree = match parent {
            Some(parent) => Some(self.tree_of(parent)?),
            None => None,
        };
        let commit_tree = self.tree_of(commit.oid)?;
        let queue = self.queue_diffs(&range, commit_tree, parent_tree)?;
        let (parent_range, changed) = self.process_all_files(&mut range, &queue)?;
        self.collect_display(commit.oid, &range);
        if let Some(parent) = parent {
            self.add_line_range(parent, parent_range);
        }
        Ok(changed)
    }

    fn process_merge(
        &mut self,
        commit: &RevCommit,
        mut range: Vec<LineLogData>,
        first_parent_only: bool,
    ) -> Result<bool> {
        let nparents = if first_parent_only {
            1
        } else {
            commit.orig_parents.len()
        };
        let commit_tree = self.tree_of(commit.oid)?;
        let mut candidates: Vec<Vec<LineLogData>> = Vec::with_capacity(nparents);
        for index in 0..nparents {
            let parent = commit.orig_parents[index];
            let parent_tree = self.tree_of(parent)?;
            let queue = self.queue_diffs(&range, commit_tree, Some(parent_tree))?;
            let (parent_range, changed) = self.process_all_files(&mut range, &queue)?;
            if !changed {
                self.add_line_range(parent, parent_range);
                self.collapsed.insert(commit.oid, parent);
                return Ok(false);
            }
            candidates.push(parent_range);
        }
        for index in 0..nparents {
            let parent = commit.orig_parents[index];
            self.add_line_range(parent, candidates[index].clone());
        }
        Ok(true)
    }
}

fn rewrite_one(
    start: Oid,
    info: &HashMap<Oid, (Vec<Oid>, u32)>,
    kept: &HashSet<Oid>,
    collapsed: &HashMap<Oid, Oid>,
) -> Option<Oid> {
    let mut current = start;
    loop {
        let (parents, flags): (&[Oid], u32) = match info.get(&current) {
            Some((parents, flags)) => (parents.as_slice(), *flags),
            None => (&[], 0),
        };
        let collapsed_parent = collapsed.get(&current).copied();
        if collapsed_parent.is_none() && parents.len() > 1 {
            return Some(current);
        }
        if flags & crate::revwalk::UNINTERESTING != 0 {
            return Some(current);
        }
        if kept.contains(&current) {
            return Some(current);
        }
        if let Some(parent) = collapsed_parent {
            current = parent;
            continue;
        }
        if parents.is_empty() {
            return None;
        }
        current = parents[0];
    }
}

/// Upstream `line_log_filter` plus the parent rewriting of `--parents` and `--graph`.
///
/// # Errors
///
/// Fails when a commit or blob cannot be read while mapping the tracked ranges.
pub fn process(
    odb: &Odb,
    commits: Vec<RevCommit>,
    tip: Oid,
    initial: Initial,
    options: &Options,
    max_depth: i64,
    first_parent_only: bool,
    rewrite: bool,
) -> Result<Processed> {
    let mut info: HashMap<Oid, (Vec<Oid>, u32)> = HashMap::new();
    let mut trees: HashMap<Oid, Oid> = HashMap::new();
    for commit in &commits {
        info.insert(commit.oid, (commit.orig_parents.clone(), commit.flags));
        trees.insert(commit.oid, commit.tree);
    }
    let mut processor = Processor {
        odb,
        options,
        max_depth,
        state: HashMap::new(),
        collapsed: HashMap::new(),
        displays: HashMap::new(),
        trees,
    };
    processor.state.insert(tip, initial.files);
    let mut kept: HashSet<Oid> = HashSet::new();
    for commit in &commits {
        let Some(range) = processor.state.remove(&commit.oid) else {
            continue;
        };
        if range.iter().all(|entry| entry.ranges.is_canonical_empty()) {
            continue;
        }
        let changed = if commit.orig_parents.len() > 1 {
            processor.process_merge(commit, range, first_parent_only)?
        } else {
            processor.process_ordinary(commit, range)?
        };
        if changed {
            kept.insert(commit.oid);
        }
    }
    let mut out = Vec::new();
    for mut commit in commits {
        if !kept.contains(&commit.oid) {
            continue;
        }
        if rewrite {
            let original = info
                .get(&commit.oid)
                .map(|(parents, _)| parents.clone())
                .unwrap_or_default();
            let mut parents = Vec::new();
            for parent in original {
                if let Some(rewritten) = rewrite_one(parent, &info, &kept, &processor.collapsed)
                    && !parents.contains(&rewritten)
                {
                    parents.push(rewritten);
                }
            }
            commit.parents = parents;
        }
        out.push(commit);
    }
    Ok(Processed { commits: out, displays: processor.displays })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canonical(set: &RangeSet) -> Vec<(i64, i64)> {
        set.to_tuples()
    }

    #[test]
    fn sort_and_merge_merges_adjacent_and_drops_empty() {
        let mut set = RangeSet::default();
        set.append_unsafe(5, 7);
        set.append_unsafe(2, 2);
        set.append_unsafe(0, 2);
        set.append_unsafe(6, 9);
        set.sort_and_merge();
        assert_eq!(canonical(&set), vec![(0, 2), (5, 9)]);
    }

    #[test]
    fn maps_ranges_across_insertion() {
        let diff = collect_diff(b"a\nb\nc\n", b"a\nX\nb\nc\n");
        let mut rs = RangeSet::default();
        rs.append_unsafe(0, 3);
        let mut out = RangeSet::default();
        let mut touched = DiffRanges::default();
        range_set_map_across_diff(&mut out, &rs, &diff, &mut touched);
        assert_eq!(canonical(&out), vec![(0, 2)]);
        assert_eq!(touched.parent.ranges, vec![Range { start: 1, end: 1 }]);
        assert_eq!(touched.target.ranges, vec![Range { start: 1, end: 2 }]);
    }

    #[test]
    fn maps_ranges_across_deletion_with_empty_target_hunk() {
        let diff = collect_diff(b"a\nX\nb\nc\n", b"a\nb\nc\n");
        let mut rs = RangeSet::default();
        rs.append_unsafe(0, 2);
        let mut out = RangeSet::default();
        let mut touched = DiffRanges::default();
        range_set_map_across_diff(&mut out, &rs, &diff, &mut touched);
        assert_eq!(canonical(&out), vec![(0, 3)]);
        assert_eq!(touched.parent.ranges, vec![Range { start: 1, end: 2 }]);
        assert_eq!(touched.target.ranges, vec![Range { start: 1, end: 1 }]);
    }
}
