//! Line origins: the scoreboard and history walk behind `git blame`.
//!
//! Ported from upstream `blame.c` and the parts of `line-range.c` it uses.

mod fuzzy;
mod ignore;
mod range;

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::attributes::Attributes;
use crate::diff;
use crate::environment::Environment;
use crate::error::message;
use crate::object::{self, ObjectKind};
use crate::object_name::{ObjectNames, Options as NameOptions};
use crate::odb::{Odb, ReadError};
use crate::oid::{HashKind, Oid};
use crate::refs::Refs;
use crate::repository::Repository;
use crate::tree;
use crate::userdiff::{Textconv, UserDiff};
use crate::xdiff::{self, EmitOptions};
use crate::{Error, Result};

pub use ignore::IgnoreList;
pub use range::{merge_ranges, parse_range_arg, LineLookup};

/// Upstream `PICKAXE_BLAME_*`.
pub const PICKAXE_BLAME_MOVE: u32 = 0o1;
pub const PICKAXE_BLAME_COPY: u32 = 0o2;
pub const PICKAXE_BLAME_COPY_HARDER: u32 = 0o4;
pub const PICKAXE_BLAME_COPY_HARDEST: u32 = 0o10;

pub const BLAME_DEFAULT_MOVE_SCORE: u32 = 20;
pub const BLAME_DEFAULT_COPY_SCORE: u32 = 40;

/// Commit flag bits the output uses, from upstream `object.h`.
pub const METAINFO_SHOWN: u32 = 1 << 12;
pub const MORE_THAN_ONE_PATH: u32 = 1 << 13;

/// The parts of the invocation that reading blobs, attributes and trees needs.
pub struct World<'a> {
    pub repository: &'a Repository,
    pub environment: &'a Environment,
    pub directory: &'a Path,
    pub odb: &'a Odb,
    pub refs: &'a Refs,
    pub attributes: &'a Attributes,
    pub userdiff: &'a UserDiff,
    pub index: &'a crate::index::Index,
    pub names: &'a ObjectNames<'a>,
}

impl World<'_> {
    pub fn hash(&self) -> HashKind {
        self.odb.hash()
    }
}

/// One range of lines attributed to one origin. Line numbers are 0-based.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub lno: i64,
    pub num_lines: i64,
    pub suspect: usize,
    pub s_lno: i64,
    pub score: u32,
    pub ignored: bool,
    pub unblamable: bool,
}

impl Entry {
    fn new(lno: i64, num_lines: i64, suspect: usize, s_lno: i64) -> Self {
        Self { lno, num_lines, suspect, s_lno, score: 0, ignored: false, unblamable: false }
    }
}

/// One blob in a commit that is being suspected.
#[derive(Debug)]
pub struct Origin {
    pub commit: Oid,
    pub path: Vec<u8>,
    pub previous: Option<usize>,
    pub suspects: Vec<Entry>,
    pub file: Option<Vec<u8>>,
    pub num_lines: usize,
    fingerprints: Option<Vec<fuzzy::Fingerprint>>,
    pub blob_oid: Option<Oid>,
    pub mode: u16,
    pub guilty: bool,
}

impl Origin {
    pub fn blob(&self) -> Option<Oid> {
        self.blob_oid
    }
}

struct QueueItem {
    date: i64,
    serial: u64,
    oid: Oid,
}

impl PartialEq for QueueItem {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for QueueItem {}

impl PartialOrd for QueueItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for QueueItem {
    fn cmp(&self, other: &Self) -> Ordering {
        other.date.cmp(&self.date).then_with(|| self.serial.cmp(&other.serial))
    }
}

/// The blame scoreboard, upstream `struct blame_scoreboard`.
pub struct Scoreboard<'a> {
    pub world: World<'a>,
    pub origins: Vec<Origin>,
    by_commit: HashMap<Oid, Vec<usize>>,
    pub ent: Vec<Entry>,
    pub final_buf: Vec<u8>,
    pub final_path: Vec<u8>,
    pub final_commit: Oid,
    pub lineno: Vec<usize>,
    pub ignore_list: IgnoreList,
    pub reverse: bool,
    pub show_root: bool,
    pub no_whole_file_rename: bool,
    pub xdl_opts: u32,
    pub move_score: u32,
    pub copy_score: u32,
    pub num_read_blob: i32,
    pub num_get_patch: i32,
    pub num_commits: i32,
    commit_flags: HashMap<Oid, u32>,
    commit_dates: HashMap<Oid, i64>,
    synthetic: HashMap<Oid, SyntheticCommit>,
    pub parents: HashMap<Oid, Vec<Oid>>,
    pub children: HashMap<Oid, Vec<Oid>>,
    pub first_parent_only: bool,
    pub max_age: i64,
    pub allow_textconv: bool,
    commits: BinaryHeap<QueueItem>,
    queued: HashSet<Oid>,
    serial: u64,
    pub uninteresting: HashSet<Oid>,
    pub warnings: Vec<Vec<u8>>,
    pub guilty_log: Vec<Entry>,
}

pub struct SyntheticCommit {
    pub buffer: Vec<u8>,
    pub parents: Vec<Oid>,
    pub date: i64,
}

impl<'a> Scoreboard<'a> {
    pub fn new(world: World<'a>) -> Self {
        Self {
            world,
            origins: Vec::new(),
            by_commit: HashMap::new(),
            ent: Vec::new(),
            final_buf: Vec::new(),
            final_path: Vec::new(),
            final_commit: Oid::null(HashKind::Sha1),
            lineno: Vec::new(),
            ignore_list: IgnoreList::new(),
            reverse: false,
            show_root: false,
            no_whole_file_rename: false,
            xdl_opts: xdiff::XDF_INDENT_HEURISTIC,
            move_score: BLAME_DEFAULT_MOVE_SCORE,
            copy_score: BLAME_DEFAULT_COPY_SCORE,
            num_read_blob: 0,
            num_get_patch: 0,
            num_commits: 0,
            commit_flags: HashMap::new(),
            commit_dates: HashMap::new(),
            synthetic: HashMap::new(),
            parents: HashMap::new(),
            children: HashMap::new(),
            first_parent_only: false,
            max_age: -1,
            allow_textconv: true,
            commits: BinaryHeap::new(),
            queued: HashSet::new(),
            serial: 0,
            uninteresting: HashSet::new(),
            warnings: Vec::new(),
            guilty_log: Vec::new(),
        }
    }

    pub fn hash(&self) -> HashKind {
        self.world.hash()
    }

    pub fn null_oid(&self) -> Oid {
        Oid::null(self.hash())
    }

    pub fn origin(&self, index: usize) -> &Origin {
        &self.origins[index]
    }

    pub fn origin_mut(&mut self, index: usize) -> &mut Origin {
        &mut self.origins[index]
    }

    pub fn origins_of_commit(&self, commit: &Oid) -> &[usize] {
        self.by_commit.get(commit).map_or(&[], Vec::as_slice)
    }

    pub fn commit_flags(&self, commit: &Oid) -> u32 {
        self.commit_flags.get(commit).copied().unwrap_or(0)
    }

    pub fn set_commit_flags(&mut self, commit: Oid, bits: u32) {
        *self.commit_flags.entry(commit).or_insert(0) |= bits;
    }

    pub fn clear_commit_flags(&mut self, commit: &Oid, bits: u32) {
        if let Some(flags) = self.commit_flags.get_mut(commit) {
            *flags &= !bits;
        }
    }

    pub fn commit_date(&self, commit: &Oid) -> i64 {
        self.commit_dates.get(commit).copied().unwrap_or(0)
    }

    pub fn synthetic_buffer(&self, commit: &Oid) -> Option<&[u8]> {
        self.synthetic.get(commit).map(|entry| entry.buffer.as_slice())
    }

    pub fn add_synthetic(&mut self, oid: Oid, buffer: Vec<u8>, parents: Vec<Oid>, date: i64) {
        self.synthetic.insert(oid, SyntheticCommit { buffer, parents, date });
        self.commit_dates.insert(oid, date);
    }

    pub fn make_origin(&mut self, commit: Oid, path: Vec<u8>) -> usize {
        let index = self.origins.len();
        self.origins.push(Origin {
            commit,
            path,
            previous: None,
            suspects: Vec::new(),
            file: None,
            num_lines: 0,
            fingerprints: None,
            blob_oid: None,
            mode: 0,
            guilty: false,
        });
        self.by_commit.entry(commit).or_default().insert(0, index);
        index
    }

    pub fn get_origin(&mut self, commit: Oid, path: &[u8]) -> usize {
        if let Some(list) = self.by_commit.get(&commit)
            && let Some(&index) = list.iter().find(|&&index| self.origins[index].path == path)
        {
            return index;
        }
        self.make_origin(commit, path.to_vec())
    }

    /// Upstream `queue_blames`: merge sorted entries into an origin and wake its commit.
    fn queue_blames(&mut self, origin: usize, entries: Vec<Entry>) {
        if self.origins[origin].suspects.is_empty() {
            let commit = self.origins[origin].commit;
            let has_suspects = self.origins_of_commit(&commit).iter().any(|&other| {
                !self.origins[other].suspects.is_empty()
            });
            self.origins[origin].suspects = entries;
            if !has_suspects {
                self.put_commit(commit);
            }
        } else {
            let existing = std::mem::take(&mut self.origins[origin].suspects);
            self.origins[origin].suspects = merge_entries(existing, entries);
        }
    }

    fn put_commit(&mut self, commit: Oid) {
        if !self.queued.insert(commit) {
            return;
        }
        let date = self.commit_date(&commit);
        let serial = self.serial;
        self.serial += 1;
        let date = if self.reverse { -date } else { date };
        self.commits.push(QueueItem { date, serial, oid: commit });
    }

    fn pop_commit(&mut self) -> Option<Oid> {
        let item = self.commits.pop()?;
        self.queued.remove(&item.oid);
        Some(item.oid)
    }
}

/// Upstream `blame_merge`, with entries in a vector instead of a list.
fn merge_entries(list1: Vec<Entry>, list2: Vec<Entry>) -> Vec<Entry> {
    let mut out = Vec::with_capacity(list1.len() + list2.len());
    let mut left = list1.into_iter().peekable();
    let mut right = list2.into_iter().peekable();
    loop {
        match (left.peek(), right.peek()) {
            (Some(a), Some(b)) if a.s_lno <= b.s_lno => out.push(left.next().unwrap()),
            (Some(_), Some(_)) => out.push(right.next().unwrap()),
            (Some(_), None) => out.push(left.next().unwrap()),
            (None, Some(_)) => out.push(right.next().unwrap()),
            (None, None) => break,
        }
    }
    out
}

impl World<'_> {
    fn sources(&self) -> crate::attributes::Sources<'_> {
        crate::attributes::Sources {
            repository: Some(self.repository),
            odb: Some(self.odb),
            index: Some(self.index),
        }
    }

    fn textconv(&self, path: &[u8], mode: u16, oid: Oid, data: &[u8]) -> Result<Option<Vec<u8>>> {
        if mode & 0o170_000 != 0o100_000 {
            return Ok(None);
        }
        let sources = self.sources();
        let Some(command) = self.userdiff.textconv_driver(self.attributes, sources, path, mode)? else {
            return Ok(None);
        };
        let converter = crate::convert::Converter::load(
            self.environment,
            &self.repository.config,
            Some(self.repository),
            self.odb.notices(),
        )?;
        let context = Textconv {
            attributes: self.attributes,
            sources,
            environment: self.environment,
            converter: &converter,
            notices: self.odb.notices(),
        };
        let converted = self.userdiff.run_command(&context, &command, path, oid, data)?;
        Ok(Some(converted))
    }

    fn blob_data(&self, oid: &Oid, path: &[u8], mode: u16, allow_textconv: bool) -> Result<Vec<u8>> {
        let object = match self.odb.read(oid) {
            Ok(Some(object)) => object,
            Ok(None) => {
                return Err(Error::fatal(message([
                    &"Cannot read blob " as _,
                    &oid.to_string() as _,
                    &" for path " as _,
                    &path as _,
                ])));
            }
            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => return Err(error),
        };
        if allow_textconv
            && let Some(converted) = self.textconv(path, mode, *oid, &object.data)?
        {
            return Ok(converted);
        }
        Ok(object.data)
    }

    fn commit_tree(&self, commit: &Oid) -> Result<Oid> {
        match self.odb.commit(commit) {
            Ok(Some(parsed)) => Ok(parsed.tree),
            Ok(None) => Err(Error::fatal(format!("unable to read commit {commit}").into_bytes())),
            Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => Err(error),
        }
    }

    fn tree_entry(&self, commit: &Oid, path: &[u8]) -> Result<Option<(Oid, u16)>> {
        let tree = self.commit_tree(commit)?;
        let found = tree::find(self.odb, &tree, path).map_err(Error::from)?;
        Ok(found.and_then(|located| located.mode.map(|mode| (located.oid, mode.bits()))))
    }

    fn is_blob(&self, oid: &Oid) -> Result<bool> {
        match self.odb.info(oid) {
            Ok(Some(info)) => Ok(info.kind == ObjectKind::Blob),
            Ok(None) => Ok(false),
            Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => Err(error),
        }
    }
}

impl<'a> Scoreboard<'a> {
    /// Upstream `fill_blob_sha1_and_mode`: the blob and mode of an origin's path in its commit.
    fn fill_blob_and_mode(&mut self, origin: usize) -> Result<bool> {
        if self.origins[origin].blob_oid.is_some() {
            return Ok(true);
        }
        let commit = self.origins[origin].commit;
        let path = self.origins[origin].path.clone();
        if self.synthetic.contains_key(&commit) {
            return Ok(self.origins[origin].blob_oid.is_some());
        }
        let found = self.world.tree_entry(&commit, &path)?;
        if let Some((oid, mode)) = found
            && self.world.is_blob(&oid)?
        {
            self.origins[origin].blob_oid = Some(oid);
            self.origins[origin].mode = mode;
            return Ok(true);
        }
        Ok(false)
    }

    fn fill_origin_blob(&mut self, origin: usize, fill_fingerprints: bool, allow_textconv: bool) -> Result<()> {
        if self.origins[origin].file.is_some() {
            if fill_fingerprints && self.origins[origin].fingerprints.is_none() {
                self.fill_origin_fingerprints(origin);
            }
            return Ok(());
        }
        let blob = self.origins[origin].blob_oid.expect("origin blob is always known");
        let path = self.origins[origin].path.clone();
        let mode = self.origins[origin].mode;
        self.num_read_blob += 1;
        let data = self.world.blob_data(&blob, &path, mode, allow_textconv)?;
        self.origins[origin].file = Some(data);
        if fill_fingerprints {
            self.fill_origin_fingerprints(origin);
        }
        Ok(())
    }

    fn fill_origin_fingerprints(&mut self, origin: usize) {
        if self.origins[origin].fingerprints.is_some() {
            return;
        }
        let (num_lines, fingerprints) = {
            let data = self.origins[origin].file.as_deref().unwrap_or_default();
            let starts = fuzzy::line_starts(data);
            (starts.len().saturating_sub(1), fuzzy::build(data))
        };
        self.origins[origin].num_lines = num_lines;
        self.origins[origin].fingerprints = Some(fingerprints);
    }

    fn drop_origin_blob(&mut self, origin: usize) {
        self.origins[origin].file = None;
        self.origins[origin].fingerprints = None;
        self.origins[origin].num_lines = 0;
    }

    /// Upstream `find_origin`: the same path in the parent commit, if it is still there.
    fn find_origin(&mut self, parent: Oid, origin: usize) -> Result<Option<usize>> {
        let path = self.origins[origin].path.clone();
        if let Some(&existing) = self.by_commit.get(&parent).and_then(|list| {
            list.iter().find(|&&other| self.origins[other].path == path)
        }) {
            return Ok(Some(existing));
        }
        let blob = self.origins[origin].blob_oid;
        let mode = self.origins[origin].mode;
        let Some((parent_blob, parent_mode)) = self.world.tree_entry(&parent, &path)? else {
            return Ok(None);
        };
        let kind = parent_mode & 0o170_000;
        if kind == 0o040_000 {
            return Ok(None);
        }
        if kind != (mode & 0o170_000) {
            return Ok(None);
        }
        if !self.world.is_blob(&parent_blob)? {
            return Ok(None);
        }
        let same = Some(parent_blob) == blob && parent_mode == mode;
        let porigin = self.get_origin(parent, &path);
        if same {
            self.origins[porigin].blob_oid = blob;
            self.origins[porigin].mode = mode;
        } else {
            self.origins[porigin].blob_oid = Some(parent_blob);
            self.origins[porigin].mode = parent_mode;
        }
        Ok(Some(porigin))
    }

    /// Upstream `find_rename`: a file in the parent that the origin's path was renamed from.
    fn find_rename(&mut self, parent: Oid, origin: usize) -> Result<Option<usize>> {
        let path = self.origins[origin].path.clone();
        let origin_commit = self.origins[origin].commit;
        if origin_commit.is_null() {
            return Ok(None);
        }
        let parent_tree = self.world.commit_tree(&parent)?;
        let origin_tree = self.world.commit_tree(&origin_commit)?;
        let mut options = diff::Options::new();
        options.output_format = diff::DIFF_FORMAT_NO_OUTPUT;
        options.recursive = true;
        options.detect_rename = 1;
        options.rename_empty = true;
        let mut pairs = Vec::new();
        diff::diff_trees(
            self.world.odb,
            &mut pairs,
            Some(parent_tree),
            Some(origin_tree),
            b"",
            &mut options,
            diff::DEFAULT_MAX_TREE_DEPTH,
        )?;
        pairs.retain(|pair| pair.one.is_valid() || pair.two.path == path);
        crate::diffcore::standard(&mut options, &mut pairs, self.world.odb)?;
        for pair in &pairs {
            if (pair.status == diff::STATUS_RENAMED || pair.status == diff::STATUS_COPIED)
                && pair.two.path == path
            {
                let source_path = pair.one.path.clone();
                let porigin = self.get_origin(parent, &source_path);
                self.origins[porigin].blob_oid = Some(pair.one.oid);
                self.origins[porigin].mode = pair.one.mode;
                return Ok(Some(porigin));
            }
        }
        Ok(None)
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct SplitEntry {
    suspect: Option<usize>,
    lno: i64,
    num_lines: i64,
    s_lno: i64,
    score: u32,
    ignored: bool,
    unblamable: bool,
}

impl SplitEntry {
    fn to_entry(self) -> Entry {
        Entry {
            lno: self.lno,
            num_lines: self.num_lines,
            suspect: self.suspect.unwrap_or(0),
            s_lno: self.s_lno,
            score: self.score,
            ignored: self.ignored,
            unblamable: self.unblamable,
        }
    }
}

impl<'a> Scoreboard<'a> {
    pub fn line_count(&self) -> i64 {
        self.lineno.len().saturating_sub(1) as i64
    }

    /// Upstream `blame_nth_line`.
    pub fn nth_line(&self, lno: i64) -> &[u8] {
        let count = self.line_count();
        let lno = lno.clamp(0, count) as usize;
        let start = self.lineno[lno.min(self.lineno.len() - 1)];
        if lno + 1 >= self.lineno.len() {
            return &self.final_buf[start.min(self.final_buf.len())..start.min(self.final_buf.len())];
        }
        &self.final_buf[start..self.lineno[lno + 1]]
    }

    fn line_slice(&self, lno: i64, num_lines: i64) -> &[u8] {
        let count = self.line_count();
        let start_line = lno.clamp(0, count) as usize;
        let end_line = (lno + num_lines).clamp(0, count) as usize;
        let start = self.lineno[start_line.min(self.lineno.len() - 1)];
        let end = self.lineno[end_line.min(self.lineno.len() - 1)];
        &self.final_buf[start.min(self.final_buf.len())..end.min(self.final_buf.len())]
    }

    fn score_lines(&self, lno: i64, num_lines: i64) -> u32 {
        let mut score = 1u32;
        for &byte in self.line_slice(lno, num_lines) {
            if byte.is_ascii_alphanumeric() {
                score += 1;
            }
        }
        score
    }

    fn entry_score(&self, entry: &mut Entry) -> u32 {
        if entry.score == 0 {
            entry.score = self.score_lines(entry.lno, entry.num_lines);
        }
        entry.score
    }

    fn split_score(&self, split: &mut SplitEntry) -> u32 {
        if split.score == 0 {
            split.score = self.score_lines(split.lno, split.num_lines);
        }
        split.score
    }

    /// Upstream `split_overlap`: split e around a parent chunk.
    fn split_overlap(
        &self,
        e: &Entry,
        tlno: i64,
        plno: i64,
        same: i64,
        parent: usize,
    ) -> [SplitEntry; 3] {
        let mut split = [SplitEntry::default(); 3];
        for slot in &mut split {
            slot.ignored = e.ignored;
            slot.unblamable = e.unblamable;
        }
        if e.s_lno < tlno {
            split[0].suspect = Some(e.suspect);
            split[0].lno = e.lno;
            split[0].s_lno = e.s_lno;
            split[0].num_lines = tlno - e.s_lno;
            split[1].lno = e.lno + tlno - e.s_lno;
            split[1].s_lno = plno;
        } else {
            split[1].lno = e.lno;
            split[1].s_lno = plno + (e.s_lno - tlno);
        }
        let chunk_end_lno;
        if same < e.s_lno + e.num_lines {
            split[2].suspect = Some(e.suspect);
            split[2].lno = e.lno + (same - e.s_lno);
            split[2].s_lno = e.s_lno + (same - e.s_lno);
            split[2].num_lines = e.s_lno + e.num_lines - same;
            chunk_end_lno = split[2].lno;
        } else {
            chunk_end_lno = e.lno + e.num_lines;
        }
        split[1].num_lines = chunk_end_lno - split[1].lno;
        if split[1].num_lines < 1 {
            return split;
        }
        split[1].suspect = Some(parent);
        split
    }

    /// Upstream `copy_split_if_better`.
    fn copy_split_if_better(&self, best: &mut [SplitEntry; 3], potential: &mut [SplitEntry; 3]) {
        if potential[1].suspect.is_none() {
            return;
        }
        if best[1].suspect.is_some() {
            let potential_score = self.split_score(&mut potential[1]);
            let best_score = self.split_score(&mut best[1]);
            if potential_score < best_score {
                return;
            }
        } else {
            let _ = self.split_score(&mut potential[1]);
        }
        *best = *potential;
    }

    /// Upstream `handle_split`.
    fn handle_split(
        &self,
        ent: &Entry,
        tlno: i64,
        plno: i64,
        same: i64,
        parent: usize,
        split: &mut [SplitEntry; 3],
    ) {
        if ent.num_lines <= tlno {
            return;
        }
        if tlno < same {
            let tlno = tlno + ent.s_lno;
            let same = same + ent.s_lno;
            let mut potential = self.split_overlap(ent, tlno, plno, same, parent);
            self.copy_split_if_better(split, &mut potential);
        }
    }

    /// Upstream `find_copy_in_blob`.
    fn find_copy_in_blob(
        &self,
        ent: &Entry,
        parent: usize,
        file_p: &[u8],
        split: &mut [SplitEntry; 3],
    ) {
        let file_o = self.line_slice(ent.lno, ent.num_lines);
        let hunks = xdiff_hunks(file_p, file_o, self.xdl_opts);
        let mut plno = 0i64;
        let mut tlno = 0i64;
        for (start_a, count_a, start_b, count_b) in hunks {
            self.handle_split(ent, tlno, plno, start_b, parent, split);
            plno = start_a + count_a;
            tlno = start_b + count_b;
        }
        self.handle_split(ent, tlno, plno, ent.num_lines, parent, split);
    }

    fn split_pieces(
        &self,
        e: &Entry,
        split: &[SplitEntry; 3],
    ) -> (Vec<Entry>, Option<Entry>) {
        let mut unblamed = Vec::new();
        if split[0].suspect.is_some() {
            unblamed.push(split[0].to_entry());
        }
        if split[2].suspect.is_some() {
            unblamed.push(split[2].to_entry());
        }
        let blamed = if split[1].suspect.is_some() {
            let mut entry = split[1].to_entry();
            entry.score = 0;
            Some(entry)
        } else {
            None
        };
        let _ = e;
        (unblamed, blamed)
    }

    fn guess_line_blames(
        &mut self,
        parent: usize,
        target: usize,
        tlno: i64,
        offset: i64,
        same: i64,
        parent_len: i64,
    ) -> Vec<LineTracker> {
        let count = (same - tlno).max(0) as usize;
        let parent_slno = (tlno + offset).max(0) as usize;
        let parent_len = parent_len.max(0) as usize;
        let parent_num_lines = self.origins[parent].num_lines;
        let target_fps = self.origins[target].fingerprints.clone().unwrap_or_default();
        let mut parent_fps = self.origins[parent].fingerprints.take().unwrap_or_default();
        let fuzzy = fuzzy::fuzzy_find_matching_lines(
            &mut parent_fps,
            &target_fps,
            parent_slno,
            parent_len,
            tlno.max(0) as usize,
            same.max(0) as usize,
        );
        let mut line_blames = Vec::with_capacity(count);
        for i in 0..count {
            let target_idx = tlno as usize + i;
            let fuzzy_match = fuzzy.as_ref().and_then(|matches| matches.get(i)).copied();
            let best = match fuzzy_match {
                Some(index) if index >= 0 => Some(index as usize),
                _ => {
                    if target_idx < target_fps.len() {
                        fuzzy::scan_parent_range(
                            &parent_fps,
                            &target_fps,
                            target_idx,
                            0,
                            parent_num_lines,
                        )
                    } else {
                        None
                    }
                }
            };
            match best {
                Some(parent_idx) => line_blames.push(LineTracker {
                    is_parent: true,
                    s_lno: parent_idx as i64,
                }),
                None => line_blames.push(LineTracker {
                    is_parent: false,
                    s_lno: target_idx as i64,
                }),
            }
        }
        self.origins[parent].fingerprints = Some(parent_fps);
        line_blames
    }

    /// Upstream `blame_chunk`, over the pending entries still to be decided.
    #[allow(clippy::too_many_arguments)]
    fn blame_chunk(
        &mut self,
        dst: &mut Vec<Entry>,
        pending: &mut Vec<Entry>,
        target_result: &mut Vec<Entry>,
        tlno: i64,
        offset: i64,
        same: i64,
        parent_len: i64,
        parent: usize,
        target: usize,
        ignore_diffs: bool,
    ) -> Result<()> {
        let old = std::mem::take(pending);
        let mut tail: Vec<Entry> = Vec::with_capacity(old.len());
        let mut iter = old.into_iter();
        while let Some(mut entry) = iter.next() {
            if entry.s_lno < tlno {
                if entry.s_lno + entry.num_lines > tlno {
                    let len = tlno - entry.s_lno;
                    let mut suffix = Entry::new(
                        entry.lno + len,
                        entry.num_lines - len,
                        entry.suspect,
                        tlno,
                    );
                    suffix.ignored = entry.ignored;
                    suffix.unblamable = entry.unblamable;
                    entry.num_lines = len;
                    entry.score = 0;
                    entry.suspect = parent;
                    entry.s_lno += offset;
                    dst.push(entry);
                    tail.push(suffix);
                } else {
                    entry.suspect = parent;
                    entry.s_lno += offset;
                    dst.push(entry);
                }
            } else {
                tail.push(entry);
                tail.extend(iter);
                break;
            }
        }

        let line_blames = if ignore_diffs && same > tlno {
            Some(self.guess_line_blames(parent, target, tlno, offset, same, parent_len))
        } else {
            None
        };
        let mut new_pending: Vec<Entry> = Vec::new();
        let mut suffixes: Vec<Entry> = Vec::new();
        for mut entry in tail {
            if entry.s_lno >= same {
                new_pending.push(entry);
                continue;
            }
            if entry.s_lno + entry.num_lines > same {
                let len = same - entry.s_lno;
                let mut suffix = Entry::new(
                    entry.lno + len,
                    entry.num_lines - len,
                    entry.suspect,
                    same,
                );
                suffix.ignored = entry.ignored;
                suffix.unblamable = entry.unblamable;
                suffixes.push(suffix);
                entry.num_lines = len;
                entry.score = 0;
            }
            if ignore_diffs {
                let trackers = line_blames.as_ref().expect("trackers for ignored chunk");
                let base = (entry.s_lno - tlno).max(0) as usize;
                let total = entry.num_lines as usize;
                let mut start = 0usize;
                while start < total {
                    let mut len = 1usize;
                    while start + len < total {
                        let first = &trackers[base + start + len - 1];
                        let second = &trackers[base + start + len];
                        if first.is_parent == second.is_parent && first.s_lno + 1 == second.s_lno {
                            len += 1;
                        } else {
                            break;
                        }
                    }
                    let tracker = &trackers[base + start];
                    let mut chunk = Entry::new(
                        entry.lno + start as i64,
                        len as i64,
                        entry.suspect,
                        entry.s_lno + start as i64,
                    );
                    chunk.ignored = entry.ignored;
                    chunk.unblamable = entry.unblamable;
                    if tracker.is_parent {
                        chunk.suspect = parent;
                        chunk.s_lno = tracker.s_lno;
                        chunk.ignored = true;
                        dst.push(chunk);
                    } else {
                        chunk.unblamable = true;
                        target_result.push(chunk);
                    }
                    start += len;
                }
            } else {
                target_result.push(entry);
            }
        }
        let mut pending_new = suffixes;
        pending_new.extend(new_pending);
        *pending = pending_new;
        Ok(())
    }
}

/// Upstream `filter_small`: split off entries whose score is at most `score_min`.
fn filter_small(
    sb: &Scoreboard<'_>,
    toosmall: &mut Vec<Entry>,
    source: &mut Vec<Entry>,
    score_min: u32,
) {
    let mut kept = Vec::with_capacity(source.len());
    for mut entry in source.drain(..) {
        if sb.entry_score(&mut entry) <= score_min {
            toosmall.push(entry);
        } else {
            kept.push(entry);
        }
    }
    *source = kept;
}

#[derive(Clone, Copy, Debug)]
struct LineTracker {
    is_parent: bool,
    s_lno: i64,
}


/// Upstream `diff_hunks` with context length zero: the change chunks of `old` to `new`.
pub fn xdiff_hunks(old: &[u8], new: &[u8], xdl_opts: u32) -> Vec<(i64, i64, i64, i64)> {
    let emit = EmitOptions {
        ctxlen: 0,
        interhunkctxlen: 0,
        funcnames: false,
        funccontext: false,
        find_func: None,
    };
    xdiff::diff(old, new, xdl_opts, &emit)
        .into_iter()
        .map(|hunk| {
            let old_start = if hunk.old_count > 0 { hunk.old_start.saturating_sub(1) } else { hunk.old_start };
            let new_start = if hunk.new_count > 0 { hunk.new_start.saturating_sub(1) } else { hunk.new_start };
            (old_start as i64, hunk.old_count as i64, new_start as i64, hunk.new_count as i64)
        })
        .collect()
}

impl<'a> Scoreboard<'a> {
    /// Upstream `pass_blame_to_parent`.
    fn pass_blame_to_parent(
        &mut self,
        target: usize,
        parent: usize,
        ignore_diffs: bool,
    ) -> Result<()> {
        if self.origins[target].suspects.is_empty() {
            return Ok(());
        }
        self.fill_origin_blob(parent, ignore_diffs, self.allow_textconv)?;
        self.fill_origin_blob(target, ignore_diffs, self.allow_textconv)?;
        self.num_get_patch += 1;
        let file_p = self.origins[parent].file.clone().unwrap_or_default();
        let file_o = self.origins[target].file.clone().unwrap_or_default();
        let hunks = xdiff_hunks(&file_p, &file_o, self.xdl_opts);
        let mut dst = Vec::new();
        let mut pending = std::mem::take(&mut self.origins[target].suspects);
        let mut target_result = Vec::new();
        let mut offset = 0i64;
        for (start_a, count_a, start_b, count_b) in hunks {
            if start_a - start_b != offset {
                return Err(Error::fatal("internal error in blame::blame_chunk_cb"));
            }
            self.blame_chunk(
                &mut dst,
                &mut pending,
                &mut target_result,
                start_b,
                start_a - start_b,
                start_b + count_b,
                count_a,
                parent,
                target,
                ignore_diffs,
            )?;
            offset = start_a + count_a - (start_b + count_b);
        }
        self.blame_chunk(
            &mut dst,
            &mut pending,
            &mut target_result,
            i64::MAX,
            offset,
            i64::MAX,
            0,
            parent,
            target,
            false,
        )?;
        self.origins[target].suspects = target_result;
        if ignore_diffs {
            dst.sort_by(|a, b| a.suspect.cmp(&b.suspect).then(a.s_lno.cmp(&b.s_lno)));
        }
        self.queue_blames(parent, dst);
        Ok(())
    }

    /// Upstream `find_move_in_parent`.
    fn find_move_in_parent(
        &mut self,
        blamed: &mut Vec<Entry>,
        toosmall: &mut Vec<Entry>,
        target: usize,
        parent: usize,
    ) -> Result<()> {
        if self.origins[target].suspects.is_empty() {
            return Ok(());
        }
        self.fill_origin_blob(parent, false, self.allow_textconv)?;
        let file_p = self.origins[parent].file.clone().unwrap_or_default();
        let mut unblamed = std::mem::take(&mut self.origins[target].suspects);
        let mut leftover: Vec<Entry> = Vec::new();
        while !unblamed.is_empty() {
            let mut next_unblamed = Vec::new();
            for entry in std::mem::take(&mut unblamed) {
                let mut split = [SplitEntry::default(); 3];
                self.find_copy_in_blob(&entry, parent, &file_p, &mut split);
                if split[1].suspect.is_some() {
                    let mut parent_piece = split[1];
                    let score = self.split_score(&mut parent_piece);
                    if self.move_score < score {
                        split[1] = parent_piece;
                        let (pieces, blamed_piece) = self.split_pieces(&entry, &split);
                        next_unblamed.extend(pieces);
                        if let Some(piece) = blamed_piece {
                            blamed.push(piece);
                        }
                        continue;
                    }
                }
                leftover.push(entry);
            }
            filter_small(self, toosmall, &mut next_unblamed, self.move_score);
            unblamed = next_unblamed;
        }
        self.origins[target].suspects = leftover;
        Ok(())
    }

    /// Upstream `do_diff_cache` for the fake worktree commit: the parent tree against the index,
    /// with the blamed path replaced by its worktree content.
    fn fake_diff_pairs(
        &mut self,
        parent_tree: Oid,
        path: &[u8],
        blob: Oid,
        mode: u16,
        find_copies_harder: bool,
    ) -> Result<Vec<diff::FilePair>> {
        let mut parent_files: HashMap<Vec<u8>, (u16, Oid)> = HashMap::new();
        let mut base = Vec::new();
        self.collect_tree_files(parent_tree, &mut base, &mut parent_files)?;
        let mut index_files: HashMap<Vec<u8>, (u16, Oid)> = HashMap::new();
        for entry in self.world.index.entries() {
            if entry.stage != crate::index::Stage::Merged || entry.mode.is_directory() {
                continue;
            }
            index_files.insert(entry.path.clone(), (entry.mode.bits(), entry.oid));
        }
        index_files.insert(path.to_vec(), (mode, blob));
        let mut paths: HashSet<Vec<u8>> = parent_files.keys().cloned().collect();
        paths.extend(index_files.keys().cloned());
        let mut ordered: Vec<Vec<u8>> = paths.into_iter().collect();
        ordered.sort();
        let hash = self.hash();
        let mut pairs = Vec::new();
        for name in ordered {
            let old = parent_files.get(&name).copied();
            let new = index_files.get(&name).copied();
            if let (Some((om, oo)), Some((nm, no))) = (old, new)
                && om == nm
                && oo == no
                && !find_copies_harder
            {
                continue;
            }
            let one = match old {
                Some((mode, oid)) => diff::FileSpec::present(name.clone(), tree::Mode::from_bits(mode), oid),
                None => diff::FileSpec::absent(name.clone(), hash),
            };
            let two = match new {
                Some((mode, oid)) => diff::FileSpec::present(name.clone(), tree::Mode::from_bits(mode), oid),
                None => diff::FileSpec::absent(name, hash),
            };
            pairs.push(diff::FilePair::new(one, two));
        }
        Ok(pairs)
    }

    fn collect_tree_files(
        &self,
        tree: Oid,
        base: &mut Vec<u8>,
        out: &mut HashMap<Vec<u8>, (u16, Oid)>,
    ) -> Result<()> {
        let odb = self.world.odb;
        let Some(object) = odb.read(&tree)? else {
            return Err(Error::fatal(format!("unable to read tree {tree}").into_bytes()));
        };
        if object.kind != ObjectKind::Tree {
            return Err(Error::fatal(format!("object {tree} is not a tree").into_bytes()));
        }
        for entry in tree::entries(&object.data, tree.kind()) {
            let entry = entry?;
            let base_len = base.len();
            base.extend_from_slice(entry.name);
            if entry.mode.is_directory() {
                base.push(b'/');
                self.collect_tree_files(entry.oid, base, out)?;
            } else {
                out.insert(base.clone(), (entry.mode.bits(), entry.oid));
            }
            base.truncate(base_len);
        }
        Ok(())
    }

    /// Upstream `find_copy_in_parent`.
    #[allow(clippy::too_many_arguments)]
    fn find_copy_in_parent(
        &mut self,
        blamed: &mut Vec<Entry>,
        toosmall: &mut Vec<Entry>,
        target: usize,
        parent: Oid,
        porigin: Option<usize>,
        opt: u32,
    ) -> Result<()> {
        if self.origins[target].suspects.is_empty() {
            return Ok(());
        }
        let target_path = self.origins[target].path.clone();
        let harder = (opt & PICKAXE_BLAME_COPY_HARDEST) != 0
            || ((opt & PICKAXE_BLAME_COPY_HARDER) != 0
                && porigin.is_none_or(|porigin| {
                    self.origins[porigin].path != target_path
                }));
        let parent_tree = self.world.commit_tree(&parent)?;
        let mut options = diff::Options::new();
        options.recursive = true;
        options.output_format = diff::DIFF_FORMAT_NO_OUTPUT;
        options.find_copies_harder = harder;
        let pairs;
        let commit = self.origins[target].commit;
        if commit.is_null() {
            let blob = self.origins[target].blob_oid.expect("fake origin blob");
            let mode = self.origins[target].mode;
            pairs = self.fake_diff_pairs(parent_tree, &target_path, blob, mode, harder)?;
        } else {
            let target_tree = self.world.commit_tree(&commit)?;
            let mut built = Vec::new();
            diff::diff_trees(
                self.world.odb,
                &mut built,
                Some(parent_tree),
                Some(target_tree),
                b"",
                &mut options,
                diff::DEFAULT_MAX_TREE_DEPTH,
            )?;
            if !harder {
                crate::diffcore::standard(&mut options, &mut built, self.world.odb)?;
            }
            pairs = built;
        }
        let porigin_path = porigin.map(|porigin| self.origins[porigin].path.clone());
        let mut unblamed = std::mem::take(&mut self.origins[target].suspects);
        let mut leftover: Vec<Entry> = Vec::new();
        while !unblamed.is_empty() {
            let mut splits: Vec<[SplitEntry; 3]> = vec![[SplitEntry::default(); 3]; unblamed.len()];
            for pair in &pairs {
                if !pair.one.is_valid() {
                    continue;
                }
                if pair.one.mode & 0o170_000 == 0o160_000 {
                    continue;
                }
                if porigin_path.as_deref() == Some(pair.one.path.as_slice()) {
                    continue;
                }
                let norigin = self.get_origin(parent, &pair.one.path);
                self.origins[norigin].blob_oid = Some(pair.one.oid);
                self.origins[norigin].mode = pair.one.mode;
                self.fill_origin_blob(norigin, false, self.allow_textconv)?;
                let file_p = self.origins[norigin].file.clone().unwrap_or_default();
                for (at, entry) in unblamed.iter().enumerate() {
                    let mut potential = [SplitEntry::default(); 3];
                    self.find_copy_in_blob(entry, norigin, &file_p, &mut potential);
                    self.copy_split_if_better(&mut splits[at], &mut potential);
                }
            }
            let mut next_unblamed = Vec::new();
            for (entry, mut split) in unblamed.into_iter().zip(splits.into_iter()) {
                if split[1].suspect.is_some() {
                    let mut parent_piece = split[1];
                    let score = self.split_score(&mut parent_piece);
                    if self.copy_score < score {
                        split[1] = parent_piece;
                        let (pieces, blamed_piece) = self.split_pieces(&entry, &split);
                        next_unblamed.extend(pieces);
                        if let Some(piece) = blamed_piece {
                            blamed.push(piece);
                        }
                        continue;
                    }
                }
                leftover.push(entry);
            }
            filter_small(self, toosmall, &mut next_unblamed, self.copy_score);
            unblamed = next_unblamed;
        }
        self.origins[target].suspects = leftover;
        Ok(())
    }

    /// Upstream `pass_whole_blame`.
    fn pass_whole_blame(&mut self, origin: usize, porigin: usize) {
        if self.origins[porigin].file.is_none() && self.origins[origin].file.is_some() {
            let file = self.origins[origin].file.take();
            self.origins[porigin].file = file;
        }
        let mut suspects = std::mem::take(&mut self.origins[origin].suspects);
        for entry in &mut suspects {
            entry.suspect = porigin;
        }
        self.queue_blames(porigin, suspects);
    }

    fn ensure_parents(&mut self, commit: Oid) -> Result<Vec<Oid>> {
        if let Some(synthetic) = self.synthetic.get(&commit) {
            return Ok(synthetic.parents.clone());
        }
        if let Some(parents) = self.parents.get(&commit) {
            return Ok(parents.clone());
        }
        let parents = self
            .world
            .names
            .commit_parents(&commit)?
            .unwrap_or_default();
        self.parents.insert(commit, parents.clone());
        if !self.commit_dates.contains_key(&commit) {
            let date = match self.world.odb.commit(&commit) {
                Ok(Some(parsed)) => parsed.date,
                _ => 0,
            };
            self.commit_dates.insert(commit, date);
        }
        Ok(parents)
    }

    fn scapegoats(&mut self, commit: Oid) -> Result<Vec<Oid>> {
        if self.reverse {
            return Ok(self.children.get(&commit).cloned().unwrap_or_default());
        }
        let mut parents = self.ensure_parents(commit)?;
        if self.first_parent_only && parents.len() > 1 {
            parents.truncate(1);
        }
        Ok(parents)
    }

    fn mark_parents_uninteresting(&mut self, commit: Oid) -> Result<()> {
        let mut stack = self.ensure_parents(commit)?;
        while let Some(parent) = stack.pop() {
            if self.commit_flags(&parent) & crate::revwalk::UNINTERESTING != 0 {
                continue;
            }
            self.set_commit_flags(parent, crate::revwalk::UNINTERESTING);
            self.uninteresting.insert(parent);
            stack.extend(self.ensure_parents(parent)?);
        }
        Ok(())
    }

    /// Upstream `pass_blame`.
    fn pass_blame(&mut self, origin: usize, opt: u32) -> Result<()> {
        let commit = self.origins[origin].commit;
        let scapegoats = self.scapegoats(commit)?;
        let mut sg_origin: Vec<Option<usize>> = vec![None; scapegoats.len()];
        let mut blamed: Vec<Entry> = Vec::new();
        let mut toosmall: Vec<Entry> = Vec::new();
        if !scapegoats.is_empty() {
            let passes = if self.no_whole_file_rename { 1 } else { 2 };
            for pass in 0..passes {
                for (i, &parent) in scapegoats.iter().enumerate() {
                    if sg_origin[i].is_some() {
                        continue;
                    }
                    match self.world.odb.commit(&parent) {
                        Ok(Some(_)) => {}
                        _ => continue,
                    }
                    let porigin = if pass == 0 {
                        self.find_origin(parent, origin)?
                    } else {
                        self.find_rename(parent, origin)?
                    };
                    let Some(porigin) = porigin else { continue };
                    if self.origins[porigin].blob_oid == self.origins[origin].blob_oid {
                        self.pass_whole_blame(origin, porigin);
                        self.finish_pass_blame(
                            origin,
                            scapegoats,
                            sg_origin,
                            blamed,
                            toosmall,
                        );
                        return Ok(());
                    }
                    let duplicate = (0..i).any(|j| {
                        sg_origin[j].is_some_and(|other| {
                            self.origins[other].blob_oid == self.origins[porigin].blob_oid
                        })
                    });
                    if !duplicate {
                        sg_origin[i] = Some(porigin);
                    }
                }
            }
            self.num_commits += 1;
            for (i, &parent) in scapegoats.iter().enumerate() {
                let Some(porigin) = sg_origin[i] else { continue };
                if self.origins[origin].previous.is_none() {
                    self.origins[origin].previous = Some(porigin);
                }
                self.pass_blame_to_parent(origin, porigin, false)?;
                if self.origins[origin].suspects.is_empty() {
                    self.finish_pass_blame(origin, scapegoats, sg_origin, blamed, toosmall);
                    return Ok(());
                }
                let _ = parent;
            }
            if self.ignore_list.contains(&commit) {
                for i in 0..scapegoats.len() {
                    let Some(porigin) = sg_origin[i] else { continue };
                    self.pass_blame_to_parent(origin, porigin, true)?;
                    self.drop_origin_blob(porigin);
                    if self.origins[origin].suspects.is_empty() {
                        self.finish_pass_blame(origin, scapegoats, sg_origin, blamed, toosmall);
                        return Ok(());
                    }
                }
            }
            if opt & PICKAXE_BLAME_MOVE != 0 {
                let mut suspects = std::mem::take(&mut self.origins[origin].suspects);
                filter_small(self, &mut toosmall, &mut suspects, self.move_score);
                self.origins[origin].suspects = suspects;
                if !self.origins[origin].suspects.is_empty() {
                    for i in 0..scapegoats.len() {
                        let Some(porigin) = sg_origin[i] else { continue };
                        self.find_move_in_parent(&mut blamed, &mut toosmall, origin, porigin)?;
                        if self.origins[origin].suspects.is_empty() {
                            break;
                        }
                    }
                }
            }
            if opt & PICKAXE_BLAME_COPY != 0 {
                if self.copy_score > self.move_score {
                    let mut suspects = std::mem::take(&mut self.origins[origin].suspects);
                    filter_small(self, &mut toosmall, &mut suspects, self.copy_score);
                    self.origins[origin].suspects = suspects;
                } else if self.copy_score < self.move_score {
                    let suspects = std::mem::take(&mut self.origins[origin].suspects);
                    let merged = merge_entries(suspects, std::mem::take(&mut toosmall));
                    self.origins[origin].suspects = merged;
                    let mut suspects = std::mem::take(&mut self.origins[origin].suspects);
                    filter_small(self, &mut toosmall, &mut suspects, self.copy_score);
                    self.origins[origin].suspects = suspects;
                }
                if !self.origins[origin].suspects.is_empty() {
                    for (i, &parent) in scapegoats.iter().enumerate() {
                        let porigin = sg_origin[i];
                        self.find_copy_in_parent(
                            &mut blamed,
                            &mut toosmall,
                            origin,
                            parent,
                            porigin,
                            opt,
                        )?;
                        if self.origins[origin].suspects.is_empty() {
                            break;
                        }
                    }
                }
            }
        }
        self.finish_pass_blame(origin, scapegoats, sg_origin, blamed, toosmall);
        Ok(())
    }

    fn finish_pass_blame(
        &mut self,
        origin: usize,
        scapegoats: Vec<Oid>,
        sg_origin: Vec<Option<usize>>,
        mut blamed: Vec<Entry>,
        toosmall: Vec<Entry>,
    ) {
        blamed.sort_by(|a, b| a.suspect.cmp(&b.suspect).then(a.s_lno.cmp(&b.s_lno)));
        let mut index = 0usize;
        while index < blamed.len() {
            let suspect = blamed[index].suspect;
            let mut end = index + 1;
            while end < blamed.len() && blamed[end].suspect == suspect {
                end += 1;
            }
            let group: Vec<Entry> = blamed[index..end].to_vec();
            self.queue_blames(suspect, group);
            index = end;
        }
        if !toosmall.is_empty() {
            let mut combined = toosmall;
            combined.extend(std::mem::take(&mut self.origins[origin].suspects));
            self.origins[origin].suspects = combined;
        }
        for slot in sg_origin {
            if let Some(porigin) = slot {
                if self.origins[porigin].suspects.is_empty() {
                    self.drop_origin_blob(porigin);
                }
            }
        }
        let _ = scapegoats;
        self.drop_origin_blob(origin);
    }

    /// Upstream `assign_blame`.
    pub fn parents_of(&mut self, commit: Oid) -> Result<Vec<Oid>> {
        self.ensure_parents(commit)
    }

    pub fn score_entry(&self, entry: &mut Entry) -> u32 {
        self.entry_score(entry)
    }

    pub fn queue_origin(&mut self, origin: usize) {
        let commit = self.origins[origin].commit;
        self.put_commit(commit);
    }

    /// Upstream `assign_blame`, reporting each newly guilty group's line count.
    pub fn assign_blame_with_progress(
        &mut self,
        opt: u32,
        progress: &mut dyn FnMut(i64),
    ) -> Result<()> {
        let mut blamed_lines = 0i64;
        while let Some(commit) = self.pop_commit() {
            loop {
                let suspect = self
                    .origins_of_commit(&commit)
                    .iter()
                    .copied()
                    .find(|&origin| !self.origins[origin].suspects.is_empty());
                let Some(suspect) = suspect else { break };
                self.ensure_parents(commit)?;
                let flags = self.commit_flags(&commit);
                let too_old = self.max_age != -1 && self.commit_date(&commit) < self.max_age;
                if self.reverse
                    || (flags & crate::revwalk::UNINTERESTING == 0 && !too_old)
                {
                    self.pass_blame(suspect, opt)?;
                } else {
                    self.set_commit_flags(commit, crate::revwalk::UNINTERESTING);
                    self.mark_parents_uninteresting(commit)?;
                }
                let parents = self.ensure_parents(commit)?;
                if parents.is_empty() && !self.show_root {
                    self.set_commit_flags(commit, crate::revwalk::UNINTERESTING);
                }
                let entries = std::mem::take(&mut self.origins[suspect].suspects);
                if !entries.is_empty() {
                    self.origins[suspect].guilty = true;
                    for entry in &entries {
                        blamed_lines += entry.num_lines;
                        self.guilty_log.push(entry.clone());
                    }
                    self.ent.extend(entries);
                    progress(blamed_lines);
                }
            }
        }
        Ok(())
    }

    pub fn assign_blame(&mut self, opt: u32) -> Result<()> {
        self.assign_blame_with_progress(opt, &mut |_| {})
    }

    /// Upstream `blame_sort_final`.
    pub fn sort_final(&mut self) {
        self.ent.sort_by_key(|entry| entry.lno);
    }

    /// Upstream `blame_coalesce`.
    pub fn coalesce(&mut self) {
        let entries = std::mem::take(&mut self.ent);
        let mut out: Vec<Entry> = Vec::with_capacity(entries.len());
        for entry in entries {
            if let Some(last) = out.last_mut()
                && last.suspect == entry.suspect
                && last.s_lno + last.num_lines == entry.s_lno
                && last.lno + last.num_lines == entry.lno
                && last.ignored == entry.ignored
                && last.unblamable == entry.unblamable
            {
                last.num_lines += entry.num_lines;
                last.score = 0;
                continue;
            }
            out.push(entry);
        }
        self.ent = out;
    }
}

impl<'a> Scoreboard<'a> {
    /// Sets up the final image from a commit's version of the path.
    pub fn setup_final_origin(&mut self, final_oid: Oid, final_name: &[u8]) -> Result<usize> {
        let path = self.final_path.clone();
        let origin = self.get_origin(final_oid, &path);
        if !self.fill_blob_and_mode(origin)? {
            return Err(Error::fatal(message([
                &"no such path " as _,
                &path as _,
                &" in " as _,
                &final_name as _,
            ])));
        }
        let blob = self.origins[origin].blob_oid.expect("filled blob");
        let mode = self.origins[origin].mode;
        self.num_read_blob += 1;
        let data = self.world.blob_data(&blob, &path, mode, self.allow_textconv)?;
        self.origins[origin].file = Some(data.clone());
        self.final_buf = data;
        self.final_commit = final_oid;
        self.lineno = fuzzy::line_starts(&self.final_buf);
        Ok(origin)
    }

    fn merge_head_parents(&self) -> Result<Vec<Oid>> {
        let path = self.world.repository.git_dir.join("MERGE_HEAD");
        let data = match std::fs::read(&path) {
            Ok(data) => data,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(_error) => {
                return Err(Error::fatal(format!(
                    "cannot open '{}' for reading",
                    path.display()
                ).into_bytes()));
            }
        };
        let mut parents = Vec::new();
        for line in data.split(|&byte| byte == b'\n') {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line.is_empty() {
                continue;
            }
            let Some(oid) = Oid::from_hex(self.hash(), line) else {
                return Err(Error::fatal(message([
                    &"unknown line in '" as _,
                    &path.display().to_string() as _,
                    &"': " as _,
                    &line as _,
                ])));
            };
            match self.world.odb.commit(&oid)? {
                Some(_) => parents.push(oid),
                None => {
                    return Err(Error::fatal(message([
                        &"no such commit " as _,
                        &oid.to_string() as _,
                    ])));
                }
            }
        }
        Ok(parents)
    }

    /// Upstream `fake_working_tree_commit`: a synthetic commit holding the worktree (or
    /// `--contents`) version of the path on top of `parent_oid` and any merge parents.
    pub fn setup_worktree_commit(
        &mut self,
        parent_oid: Oid,
        contents_from: Option<&[u8]>,
        stdin_contents: Option<Vec<u8>>,
        original_directory: &Path,
    ) -> Result<usize> {
        let path = self.final_path.clone();
        let mut parents = vec![parent_oid];
        parents.extend(self.merge_head_parents()?);
        let mut verified = false;
        for &parent in &parents {
            if let Some((oid, mode)) = self.world.tree_entry(&parent, &path)? {
                if !tree::Mode::from_bits(mode).is_directory() && self.world.is_blob(&oid)? {
                    verified = true;
                    break;
                }
            }
        }
        if !verified
            && !self
                .world
                .index
                .entries()
                .iter()
                .any(|entry| entry.path == path)
        {
            return Err(Error::fatal(message([
                &"no such path '" as _,
                &path as _,
                &"' in HEAD" as _,
            ])));
        }

        let now = crate::date::current_time();
        let datestamp = crate::date::datestamp(now);
        let (ident_name, ident_email) = if contents_from.is_some() {
            (&b"External file (--contents)"[..], &b"external.file"[..])
        } else {
            (&b"Not Committed Yet"[..], &b"not.committed.yet"[..])
        };
        let mut ident = Vec::new();
        ident.extend_from_slice(ident_name);
        ident.extend_from_slice(b" <");
        ident.extend_from_slice(ident_email);
        ident.extend_from_slice(b"> ");
        ident.extend_from_slice(&datestamp);

        let mut buffer = b"tree ".to_vec();
        let zeros = b"0".repeat(self.hash().hex_len());
        buffer.extend_from_slice(&zeros);
        buffer.push(b'\n');
        for &parent in &parents {
            buffer.extend_from_slice(b"parent ");
            buffer.extend_from_slice(parent.to_string().as_bytes());
            buffer.push(b'\n');
        }
        buffer.extend_from_slice(b"author ");
        buffer.extend_from_slice(&ident);
        buffer.extend_from_slice(b"\ncommitter ");
        buffer.extend_from_slice(&ident);
        buffer.extend_from_slice(b"\n\nVersion of ");
        buffer.extend_from_slice(&path);
        buffer.extend_from_slice(b" from ");
        match contents_from {
            None => buffer.extend_from_slice(&path),
            Some(name) if name == b"-" => buffer.extend_from_slice(b"standard input"),
            Some(name) => buffer.extend_from_slice(name),
        }
        buffer.push(b'\n');

        let sources = self.world.sources();
        let mut mode;
        let mut data;
        if let Some(contents_from) = contents_from {
            if contents_from == b"-" {
                mode = 0u16;
                data = stdin_contents.unwrap_or_default();
            } else {
                let label = Path::new(std::ffi::OsStr::from_bytes(contents_from));
                let resolved = if label.is_absolute() {
                    label.to_path_buf()
                } else {
                    original_directory.join(label)
                };
                let meta = std::fs::symlink_metadata(&resolved).map_err(|error| {
                    Error::io("Cannot stat", label, &error)
                })?;
                mode = canonical_mode(&meta);
                data = if meta.file_type().is_symlink() {
                    let target = std::fs::read_link(&resolved)
                        .map_err(|error| Error::io("cannot readlink", label, &error))?;
                    target.as_os_str().as_bytes().to_vec()
                } else {
                    std::fs::read(&resolved).map_err(|error| {
                        Error::io("cannot open or read", label, &error)
                    })?
                };
                if mode & 0o170_000 == 0o100_000 && self.allow_textconv
                    && let Some(converted) =
                        self.world.textconv(&path, mode, self.null_oid(), &data)?
                {
                    data = converted;
                }
            }
        } else {
            let root = self
                .world
                .repository
                .work_tree
                .as_deref()
                .ok_or_else(|| Error::fatal("this operation must be run in a work tree"))?;
            let display = Path::new(std::ffi::OsStr::from_bytes(&path));
            let full = root.join(display);
            let meta = std::fs::symlink_metadata(&full)
                .map_err(|error| Error::io("Cannot lstat", display, &error))?;
            mode = canonical_mode(&meta);
            data = if meta.file_type().is_symlink() {
                let target = std::fs::read_link(&full)
                    .map_err(|error| Error::io("cannot readlink", display, &error))?;
                target.as_os_str().as_bytes().to_vec()
            } else if meta.file_type().is_file() {
                std::fs::read(&full)
                    .map_err(|error| Error::io("cannot open or read", display, &error))?
            } else {
                return Err(Error::fatal(message([
                    &"unsupported file type " as _,
                    &path as _,
                ])));
            };
            if mode & 0o170_000 == 0o100_000 && self.allow_textconv
                && let Some(converted) =
                    self.world.textconv(&path, mode, self.null_oid(), &data)?
            {
                data = converted;
            }
        }
        let converter = crate::convert::Converter::load(
            self.world.environment,
            &self.world.repository.config,
            Some(self.world.repository),
            self.world.odb.notices(),
        )?;
        let converted = converter.convert_to_git(
            sources,
            &path,
            data,
            crate::index::Storage::HashOnly,
        )?;
        if mode == 0 {
            mode = self
                .world
                .index
                .entries()
                .iter()
                .find(|entry| entry.path == path)
                .map_or(0o100_644, |entry| entry.mode.bits());
        }
        let blob = object::hash_object(self.hash(), ObjectKind::Blob, &converted)?;
        let synthetic = self.null_oid();
        self.add_synthetic(synthetic, buffer, parents, now);
        let origin = self.get_origin(synthetic, &path);
        self.origins[origin].blob_oid = Some(blob);
        self.origins[origin].mode = mode;
        self.origins[origin].file = Some(converted.clone());
        self.final_buf = converted;
        self.final_commit = synthetic;
        self.lineno = fuzzy::line_starts(&self.final_buf);
        Ok(origin)
    }
}

fn canonical_mode(meta: &std::fs::Metadata) -> u16 {
    use std::os::unix::fs::PermissionsExt as _;
    if meta.file_type().is_symlink() {
        0o120_000
    } else if meta.is_dir() {
        0o040_000
    } else if meta.permissions().mode() & 0o111 != 0 {
        0o100_755
    } else {
        0o100_644
    }
}

/// One file argument of the ignore-revs list. `default_marked` names the implicit
/// `.git-blame-ignore-revs` at the worktree root or HEAD.
#[derive(Clone, Debug)]
pub struct IgnoreFile {
    pub path: Vec<u8>,
    pub default_marked: bool,
}

impl<'a> Scoreboard<'a> {
    /// Upstream `build_ignorelist`.
    pub fn build_ignore_list(&mut self, files: &[IgnoreFile], revs: &[Vec<u8>]) -> Result<()> {
        let mut start_idx = 0usize;
        for (index, file) in files.iter().enumerate() {
            if file.path.is_empty() {
                start_idx = index + 1;
            }
        }
        for file in &files[start_idx..] {
            if file.default_marked {
                let name = file.path.clone();
                if let Some(root) = self.world.repository.work_tree.as_deref() {
                    self.world.ignore_list_parse_worktree(
                        &mut self.ignore_list,
                        root,
                        &name,
                        &mut self.warnings,
                    )?;
                } else {
                    self.world.ignore_list_parse_head(
                        &mut self.ignore_list,
                        &name,
                        &mut self.warnings,
                    )?;
                }
            } else {
                let shown = file.path.clone();
                let path = Path::new(std::ffi::OsStr::from_bytes(&file.path));
                self.ignore_list.parse_file(
                    path,
                    &shown,
                    self.hash(),
                    self.world.odb,
                )?;
            }
        }
        let options = NameOptions { hint: crate::object_name::Hint::Committish, ..NameOptions::default() };
        for rev in revs {
            let answer = self.world.names.resolve(rev, &options)?;
            let commit = match answer {
                crate::object_name::Answer::Found(named) => {
                    self.world.names.peel_to_commit(&named.oid)?
                }
                _ => None,
            };
            match commit {
                Some(oid) => self.ignore_list.insert(oid),
                None => {
                    return Err(Error::fatal(message([
                        &"cannot find revision " as _,
                        rev as _,
                        &" to ignore" as _,
                    ])));
                }
            }
        }
        Ok(())
    }
}

impl World<'_> {
    fn ignore_list_parse_worktree(
        &self,
        list: &mut IgnoreList,
        root: &Path,
        name: &[u8],
        warnings: &mut Vec<Vec<u8>>,
    ) -> Result<()> {
        list.parse_worktree_file(root, name, self.hash(), self.odb, warnings)
    }

    fn ignore_list_parse_head(
        &self,
        list: &mut IgnoreList,
        name: &[u8],
        warnings: &mut Vec<Vec<u8>>,
    ) -> Result<()> {
        list.parse_head_blob(name, self.hash(), self.odb, self.names, warnings)
    }
}

// MORE
