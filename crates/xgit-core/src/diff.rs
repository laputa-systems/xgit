//! Diff options and output formats, ported from upstream Git `diff.c`, `ws.c` and
//! `tree-diff.c`.

mod check;
pub mod combine;
mod format;
mod moved;
pub mod options;
pub mod pairs;
pub(crate) mod patch;
mod stat;
mod submodule;
mod tree;
mod whitespace;

use std::os::unix::ffi::OsStrExt as _;

use crate::attributes::{Attributes, Sources};
use crate::config::Config;
use crate::environment::Environment;
use crate::odb::Odb;
use crate::oid::{HashKind, Oid};
use crate::pathspec::Pathspec;
use crate::repository::Repository;
use crate::tree::Mode;
use crate::{Error, Result};

pub use format::{Formatting, Output};
pub use moved::ColorMoved;
pub use tree::diff_trees;

/// Stat formats that combined diffs always compute against the first parent.
pub const STAT_FORMAT_MASK: u32 = DIFF_FORMAT_NUMSTAT
    | DIFF_FORMAT_SHORTSTAT
    | DIFF_FORMAT_SUMMARY
    | DIFF_FORMAT_DIRSTAT
    | DIFF_FORMAT_DIFFSTAT;

/// Output format bits, matching upstream `DIFF_FORMAT_*`.
pub const DIFF_FORMAT_RAW: u32 = 0x0001;
pub const DIFF_FORMAT_DIFFSTAT: u32 = 0x0002;
pub const DIFF_FORMAT_NUMSTAT: u32 = 0x0004;
pub const DIFF_FORMAT_SUMMARY: u32 = 0x0008;
pub const DIFF_FORMAT_PATCH: u32 = 0x0010;
pub const DIFF_FORMAT_SHORTSTAT: u32 = 0x0020;
pub const DIFF_FORMAT_DIRSTAT: u32 = 0x0040;
pub const DIFF_FORMAT_NAME: u32 = 0x0100;
pub const DIFF_FORMAT_NAME_STATUS: u32 = 0x0200;
pub const DIFF_FORMAT_CHECKDIFF: u32 = 0x0400;
pub const DIFF_FORMAT_NO_OUTPUT: u32 = 0x0800;

pub const DEFAULT_ABBREV: usize = 7;
pub const MAX_SCORE: i32 = 60000;
pub const DEFAULT_RENAME_SCORE: i32 = 30000;
pub const DEFAULT_BREAK_SCORE: i32 = 30000;
pub const DEFAULT_MERGE_SCORE: i32 = 36000;
pub const MINIMUM_BREAK_SIZE: usize = 400;
pub const DEFAULT_MAX_TREE_DEPTH: i64 = 2048;

pub const STATUS_ADDED: u8 = b'A';
pub const STATUS_COPIED: u8 = b'C';
pub const STATUS_DELETED: u8 = b'D';
pub const STATUS_MODIFIED: u8 = b'M';
pub const STATUS_RENAMED: u8 = b'R';
pub const STATUS_TYPE_CHANGED: u8 = b'T';
pub const STATUS_UNKNOWN: u8 = b'X';
pub const STATUS_UNMERGED: u8 = b'U';

/// One side of a file pair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileSpec {
    pub path: Vec<u8>,
    /// Zero means the side does not exist.
    pub mode: u16,
    pub oid: Oid,
    pub oid_valid: bool,
    /// Shared between clones, as upstream shares one `diff_filespec` between a rename's two
    /// sides and the broken pair it came from.
    pub rename_used: std::rc::Rc<std::cell::Cell<i32>>,
}

impl FileSpec {
    pub fn absent(path: Vec<u8>, hash: HashKind) -> Self {
        Self {
            path,
            mode: 0,
            oid: Oid::null(hash),
            oid_valid: false,
            rename_used: Default::default(),
        }
    }

    pub fn present(path: Vec<u8>, mode: Mode, oid: Oid) -> Self {
        Self {
            path,
            mode: mode.bits(),
            oid,
            oid_valid: true,
            rename_used: Default::default(),
        }
    }

    pub fn is_valid(&self) -> bool {
        self.mode != 0
    }
}

/// Two versions of one path, maybe after rename or copy detection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilePair {
    pub one: FileSpec,
    pub two: FileSpec,
    pub score: i32,
    pub status: u8,
    pub renamed_pair: bool,
    pub broken_pair: bool,
    pub is_unmerged: bool,
    /// Upstream `diff_filespec.dirty_submodule` of each side.
    pub one_dirty_submodule: u8,
    pub two_dirty_submodule: u8,
}

impl FilePair {
    pub fn new(one: FileSpec, two: FileSpec) -> Self {
        Self {
            one,
            two,
            score: 0,
            status: 0,
            renamed_pair: false,
            broken_pair: false,
            is_unmerged: false,
            one_dirty_submodule: 0,
            two_dirty_submodule: 0,
        }
    }

    pub fn similarity_index(&self) -> i32 {
        self.score * 100 / MAX_SCORE
    }

    pub fn is_rename(&self) -> bool {
        self.renamed_pair
    }

    pub fn type_changed(&self) -> bool {
        (self.one.mode & 0o170_000) != (self.two.mode & 0o170_000)
    }
}

pub const SLOT_CONTEXT: usize = 0;
pub const SLOT_METAINFO: usize = 1;
pub const SLOT_FRAGINFO: usize = 2;
pub const SLOT_OLD: usize = 3;
pub const SLOT_NEW: usize = 4;
pub const SLOT_COMMIT: usize = 5;
pub const SLOT_WHITESPACE: usize = 6;
pub const SLOT_FUNCINFO: usize = 7;
pub const SLOT_OLD_MOVED: usize = 8;
pub const SLOT_OLD_MOVED_ALT: usize = 9;
pub const SLOT_OLD_MOVED_DIM: usize = 10;
pub const SLOT_OLD_MOVED_ALT_DIM: usize = 11;
pub const SLOT_NEW_MOVED: usize = 12;
pub const SLOT_NEW_MOVED_ALT: usize = 13;
pub const SLOT_NEW_MOVED_DIM: usize = 14;
pub const SLOT_NEW_MOVED_ALT_DIM: usize = 15;

/// One color setting per slot, matching upstream `diff_colors`.
pub const COLOR_SLOTS: usize = 16;

/// Which kinds of hunk lines get whitespace errors highlighted. Upstream `WSEH_*`.
pub const WSEH_NEW: u32 = 1 << 16;
pub const WSEH_CONTEXT: u32 = 1 << 17;
pub const WSEH_OLD: u32 = 1 << 18;
pub const WSEH_ALL: u32 = WSEH_NEW | WSEH_CONTEXT | WSEH_OLD;

pub const GIT_COLOR_RESET: &[u8] = b"\x1b[m";

fn default_colors() -> [Vec<u8>; COLOR_SLOTS] {
    [
        Vec::new(),
        b"\x1b[1m".to_vec(),
        b"\x1b[36m".to_vec(),
        b"\x1b[31m".to_vec(),
        b"\x1b[32m".to_vec(),
        b"\x1b[33m".to_vec(),
        b"\x1b[41m".to_vec(),
        Vec::new(),
        b"\x1b[1;35m".to_vec(),
        b"\x1b[1;34m".to_vec(),
        b"\x1b[2m".to_vec(),
        b"\x1b[2;3m".to_vec(),
        b"\x1b[1;36m".to_vec(),
        b"\x1b[1;33m".to_vec(),
        b"\x1b[2m".to_vec(),
        b"\x1b[2;3m".to_vec(),
    ]
}

/// The config name of a diff color slot. Upstream `color_diff_slots`.
fn color_slot(name: &[u8]) -> Option<usize> {
    let names: [&[u8]; 16] = [
        b"context",
        b"meta",
        b"frag",
        b"old",
        b"new",
        b"commit",
        b"whitespace",
        b"func",
        b"oldMoved",
        b"oldMovedAlternative",
        b"oldMovedDimmed",
        b"oldMovedAlternativeDimmed",
        b"newMoved",
        b"newMovedAlternative",
        b"newMovedDimmed",
        b"newMovedAlternativeDimmed",
    ];
    if name.eq_ignore_ascii_case(b"plain") {
        return Some(SLOT_CONTEXT);
    }
    names.iter().position(|slot| name.eq_ignore_ascii_case(slot))
}

/// What upstream puts in `struct diff_options` for the behavior this crate implements.
#[derive(Clone, Debug)]
pub struct Options {
    pub output_format: u32,
    pub recursive: bool,
    pub tree_in_recursive: bool,
    /// `0` means full object names in raw output; patch uses [`DEFAULT_ABBREV`].
    pub abbrev: usize,
    pub full_index: bool,
    /// `b'\n'`, or zero for `-z`.
    pub line_termination: u8,
    pub reverse: bool,
    pub context: usize,
    pub interhunkcontext: usize,
    pub xdl_flags: u32,
    pub exit_with_status: bool,
    pub quick: bool,
    pub text: bool,
    pub binary: bool,
    pub allow_textconv: bool,
    pub allow_external: bool,
    /// Upstream `diff_options.skip_stat_unmatch`: drop pairs whose two sides hold the same
    /// bytes in the same mode, as `--no-index` and stat-only dirtiness produce.
    pub skip_stat_unmatch: bool,
    pub submodule_log: bool,
    pub submodule_diff: bool,
    pub ignore_submodule_set: bool,
    pub ignore_submodules: bool,
    pub ignore_untracked_in_submodules: bool,
    pub ignore_dirty_submodules: bool,
    pub override_submodule_config: bool,
    pub dirty_submodules: bool,
    pub detect_rename: u8,
    pub rename_score: i32,
    pub rename_limit: i64,
    pub break_opt: i32,
    pub find_copies_harder: bool,
    pub rename_empty: bool,
    pub pickaxe: Option<Pickaxe>,
    pub pickaxe_all: bool,
    pub pickaxe_regex: bool,
    pub pickaxe_ignore_case: bool,
    pub find_object: Option<Oid>,
    pub filter: Option<Filter>,
    /// Upstream `rev_info.remerge_diff`: show a merge as a diff against a fresh remerge.
    pub remerge_diff: bool,
    /// Upstream `diff_options.additional_path_headers`: `remerge CONFLICT` lines per path.
    pub additional_path_headers: Option<std::collections::BTreeMap<Vec<u8>, Vec<Vec<u8>>>>,
    pub orderfile: Option<Vec<u8>>,
    pub rotate_to: Option<Vec<u8>>,
    pub skip_instead_of_rotate: bool,
    pub rotate_to_strict: bool,
    pub max_depth: Option<i64>,
    pub max_depth_valid: bool,
    pub no_prefix: bool,
    pub src_prefix: Vec<u8>,
    pub dst_prefix: Vec<u8>,
    pub src_prefix_fixed: bool,
    pub dst_prefix_fixed: bool,
    pub mnemonic_prefix: bool,
    pub anchors: Vec<Vec<u8>>,
    pub line_prefix: Vec<u8>,
    pub relative_name: bool,
    pub funccontext: bool,
    pub irreversible_delete: bool,
    pub suppress_blank_empty: bool,
    pub indent_heuristic: bool,
    pub diff_from_contents: bool,
    pub found_changes: bool,
    pub has_changes: bool,
    pub check_failed: bool,
    pub stat_width: Option<usize>,
    pub stat_name_width: Option<usize>,
    pub stat_graph_width: Option<usize>,
    pub stat_count: Option<usize>,
    pub compact_summary: bool,
    pub color: bool,
    pub ignore_driver_algorithm: bool,
    pub ws_error_highlight: u32,
    /// `-I`: changes whose every line matches one of these regexes are ignored.
    pub ignore_regex: Vec<crate::regex::Regex>,
    /// The colors of each slot when `color` is set. Upstream `diff_colors`.
    pub colors: [Vec<u8>; COLOR_SLOTS],
    /// `--output-indicator-new`, `-old` and `-context`.
    pub output_indicators: [u8; 3],
    /// `--color-moved`: which moved-line highlighting, if any.
    pub color_moved: ColorMoved,
    /// `--color-moved-ws`: whitespace comparison flags and indentation handling.
    pub color_moved_ws: u32,
    /// Records hunk lines during a patch flush so `--color-moved` can color them.
    pub moved_state: Option<MovedCollector>,
    /// `--word-diff`: which word-diff style, if any.
    pub word_diff: WordDiff,
    /// `--word-diff-regex` or `--color-words=<regex>`.
    pub word_regex: Option<Vec<u8>>,
    /// `diff.wordRegex` from the configuration.
    pub word_regex_config: Option<Vec<u8>>,
    /// `diff.external`: the command that replaces the built-in diff output.
    pub external_command: Option<Vec<u8>>,
    /// `diff.trustExitCode`.
    pub external_trust_exit_code: bool,
    /// `--output`: where the diff is written instead of standard output.
    pub output_file: Option<Vec<u8>>,
    /// `GIT_DIFF_PATH_COUNTER`: set before each external diff command.
    pub diff_path_counter: usize,
    /// `GIT_DIFF_PATH_TOTAL`: the number of pairs being diffed.
    pub diff_path_total: usize,
    pub dirstat_by_line: bool,
    pub dirstat_by_file: bool,
    pub dirstat_cumulative: bool,
    pub dirstat_permille: i64,
    pub pathspec: Pathspec,
    pub prefix: Option<Vec<u8>>,
    pub prefix_length: usize,
    pub needed_rename_limit: usize,
    pub degraded_cc_to_c: bool,
    pub parallel_rename: bool,
    /// Blobs that have no object in the database, such as both sides of `--no-index`, by path.
    pub contents: std::collections::HashMap<Vec<u8>, std::rc::Rc<Vec<u8>>>,
    /// The ids of those blobs for regular files. Raw output shows zeros until a patch fills
    /// each side in; stdin and pipes have none. Upstream `diff_fill_oid_info`.
    pub content_oids: std::collections::HashMap<Vec<u8>, Oid>,
    /// What passes inside diffcore need to run textconv commands, when the caller supplies it.
    pub runtime: Option<std::rc::Rc<Runtime>>,
    /// Warnings the configuration produced, for the caller to print once.
    pub pending_warnings: Vec<Vec<u8>>,
    /// Errors the configuration produced, for the caller to print before the fatal line.
    pub pending_errors: Vec<Vec<u8>>,
}

/// The collector `--color-moved` uses while one patch flush emits its lines.
#[derive(Clone, Debug, Default)]
pub struct MovedCollector(pub(crate) std::rc::Rc<std::cell::RefCell<moved::MovedState>>);

/// What `--word-diff` shows. Upstream `enum diff_words_type`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WordDiff {
    None,
    Color,
    Plain,
    Porcelain,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pickaxe {
    pub kind: PickaxeKind,
    pub pattern: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickaxeKind {
    String,
    Regex,
    FixedRegex,
    Object,
}

/// The `--diff-filter` selection. Upstream keeps two bitmasks, filter and filter_not.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Filter {
    pub include: u32,
    pub exclude: u32,
}

impl Filter {
    /// The status bits the filter keeps, as `diff_setup_done` leaves `diff_options.filter`.
    pub fn bits(&self) -> u32 {
        let mut bits = self.include;
        if self.exclude != 0 {
            if bits == 0 {
                bits = !crate::diffcore::filter_bit(b'*');
            }
            bits &= !self.exclude;
        }
        bits
    }
}

impl Default for Options {
    fn default() -> Self {
        Self {
            output_format: 0,
            recursive: false,
            tree_in_recursive: false,
            abbrev: 0,
            full_index: false,
            line_termination: b'\n',
            reverse: false,
            context: 3,
            interhunkcontext: 0,
            xdl_flags: crate::xdiff::XDF_INDENT_HEURISTIC,
            exit_with_status: false,
            quick: false,
            text: false,
            binary: false,
            allow_textconv: false,
            allow_external: false,
            skip_stat_unmatch: false,
            submodule_log: false,
            submodule_diff: false,
            ignore_submodule_set: false,
            ignore_submodules: false,
            ignore_untracked_in_submodules: false,
            ignore_dirty_submodules: false,
            override_submodule_config: false,
            dirty_submodules: false,
            detect_rename: 0,
            rename_score: DEFAULT_RENAME_SCORE,
            rename_limit: -1,
            break_opt: -1,
            find_copies_harder: false,
            rename_empty: true,
            pickaxe: None,
            pickaxe_all: false,
            pickaxe_regex: false,
            pickaxe_ignore_case: false,
            find_object: None,
            filter: None,
            remerge_diff: false,
            additional_path_headers: None,
            orderfile: None,
            rotate_to: None,
            skip_instead_of_rotate: false,
            rotate_to_strict: false,
            max_depth: None,
            max_depth_valid: false,
            no_prefix: false,
            src_prefix: b"a/".to_vec(),
            dst_prefix: b"b/".to_vec(),
            src_prefix_fixed: false,
            dst_prefix_fixed: false,
            mnemonic_prefix: false,
            anchors: Vec::new(),
            line_prefix: Vec::new(),
            relative_name: false,
            funccontext: false,
            irreversible_delete: false,
            suppress_blank_empty: false,
            indent_heuristic: true,
            diff_from_contents: false,
            found_changes: false,
            has_changes: false,
            check_failed: false,
            stat_width: None,
            stat_name_width: None,
            stat_graph_width: None,
            stat_count: None,
            compact_summary: false,
            color: false,
            ignore_driver_algorithm: false,
            ws_error_highlight: WSEH_NEW,
            ignore_regex: Vec::new(),
            colors: default_colors(),
            output_indicators: [b'+', b'-', b' '],
            color_moved: ColorMoved::No,
            color_moved_ws: 0,
            moved_state: None,
            word_diff: WordDiff::None,
            word_regex: None,
            word_regex_config: None,
            external_command: None,
            external_trust_exit_code: false,
            output_file: None,
            diff_path_counter: 0,
            diff_path_total: 0,
            dirstat_by_line: false,
            dirstat_by_file: false,
            dirstat_cumulative: false,
            dirstat_permille: 30,
            pathspec: Pathspec::default(),
            prefix: None,
            prefix_length: 0,
            needed_rename_limit: 0,
            degraded_cc_to_c: false,
            parallel_rename: false,
            contents: std::collections::HashMap::new(),
            content_oids: std::collections::HashMap::new(),
            runtime: None,
            pending_warnings: Vec::new(),
            pending_errors: Vec::new(),
        }
    }
}

impl Options {
    pub fn new() -> Self {
        Self::default()
    }

    /// Upstream `include_conflict_headers` in `diff_queue_is_empty` and `diff_flush_patch`.
    pub fn include_conflict_headers(&self) -> bool {
        self.additional_path_headers.as_ref().is_some_and(|headers| !headers.is_empty())
            && self.pickaxe.is_none()
            && self.find_object.is_none()
            && self.filter.is_none_or(|filter| {
                let bits = filter.bits();
                bits == 0 || bits & crate::diffcore::filter_bit(STATUS_UNMERGED) != 0
            })
    }

    /// The escape of one color slot, or nothing when color is off.
    pub fn slot(&self, slot: usize) -> &[u8] {
        if self.color { &self.colors[slot] } else { b"" }
    }

    /// The escape that ends a colored run, or nothing when color is off.
    pub fn reset(&self) -> &[u8] {
        if self.color { GIT_COLOR_RESET } else { b"" }
    }

    /// Upstream `want_color` for the color settings already resolved to on or off.
    pub fn want_color(&self) -> bool {
        self.color
    }

    /// Carries the invocation's environment for `GIT_DIFF_OPTS` and textconv commands that
    /// only need the environment.
    pub fn set_environment(&mut self, environment: &Environment) {
        self.runtime = Some(std::rc::Rc::new(Runtime {
            environment: environment.clone(),
            repository: None,
            notices: crate::odb::Notices::default(),
            userdiff: crate::userdiff::UserDiff::default(),
        }));
    }

    /// Carries everything textconv commands in patch and pickaxe need.
    pub fn set_runtime(
        &mut self,
        environment: &Environment,
        repository: &Repository,
        notices: &crate::odb::Notices,
    ) -> Result<()> {
        let userdiff = crate::userdiff::UserDiff::load(&repository.config)?;
        self.runtime = Some(std::rc::Rc::new(Runtime {
            environment: environment.clone(),
            repository: Some(snapshot_repository(repository)),
            notices: notices.clone(),
            userdiff,
        }));
        Ok(())
    }

    pub fn environment(&self) -> Option<&Environment> {
        self.runtime.as_deref().map(|runtime| &runtime.environment)
    }

    pub fn runtime(&self) -> Option<&Runtime> {
        self.runtime.as_deref()
    }

    /// Remembers content that has no blob in any object database, under its path. `oid` is
    /// its blob id when it has one, which patch output fills in.
    pub fn remember_content(&mut self, path: &[u8], data: Vec<u8>, oid: Option<Oid>) {
        self.contents.insert(path.to_vec(), std::rc::Rc::new(data));
        if let Some(oid) = oid {
            self.content_oids.insert(path.to_vec(), oid);
        } else {
            self.content_oids.remove(path);
        }
    }

    pub fn content_of(&self, path: &[u8]) -> Option<&[u8]> {
        self.contents.get(path).map(|data| data.as_slice())
    }

    pub fn read_config(&mut self, config: &Config, environment: &Environment) -> Result<()> {
        let _ = (config, environment);
        self.detect_rename = 1;
        if let Some(entry) = config.get("diff.colormoved") {
            let value = entry.string()?.to_vec();
            match moved::parse_color_moved(&value) {
                Some(value) => self.color_moved = value,
                None => {
                    self.pending_errors.push(moved::COLOR_MOVED_ERROR.to_vec());
                    return Err(Error::Fatal(entry.refusal()));
                }
            }
        }
        if let Some(entry) = config.get("diff.colormovedws") {
            let value = entry.string()?.to_vec();
            match moved::parse_color_moved_ws(&value) {
                Some(value) => self.color_moved_ws = value,
                None => {
                    self.pending_errors.push(moved::color_moved_ws_error(&value));
                    return Err(Error::Fatal(entry.refusal()));
                }
            }
        }
        if let Some(entry) = config.get("diff.submodule") {
            let value = entry.string()?.to_vec();
            match value.as_slice() {
                b"log" => {
                    self.submodule_log = true;
                    self.submodule_diff = false;
                }
                b"short" => {
                    self.submodule_log = false;
                    self.submodule_diff = false;
                }
                b"diff" => {
                    self.submodule_log = false;
                    self.submodule_diff = true;
                }
                other => {
                    let mut warning =
                        b"Unknown value for 'diff.submodule' config variable: '".to_vec();
                    warning.extend_from_slice(other);
                    warning.push(b'\'');
                    self.pending_warnings.push(warning);
                }
            }
        }
        if let Some(entry) = config.get("diff.ignoresubmodules") {
            let value = entry.string()?.to_vec();
            crate::diff::options::handle_ignore_submodules_arg(self, &value)?;
        }
        if let Some(entry) = config.get("diff.relative") {
            self.relative_name = entry.flag()?;
        }
        if let Some(entry) = config.get("diff.suppressblankempty") {
            self.suppress_blank_empty = entry.flag()?;
        }
        if let Some(entry) = config.get("diff.context") {
            let value = entry.integer()?;
            if value < 0 {
                return Err(Error::Fatal(entry.refusal()));
            }
            self.context = value as usize;
        }
        if let Some(entry) = config.get("diff.interhunkcontext") {
            let value = entry.integer()?;
            if value < 0 {
                return Err(Error::Fatal(entry.refusal()));
            }
            self.interhunkcontext = value as usize;
        }
        if let Some(value) = config.string("diff.renames")? {
            self.detect_rename = parse_rename_value(value)?;
        }
        if let Some(value) = config.integer("diff.renamelimit")? {
            self.rename_limit = value;
        }
        let noprefix = config.get("diff.noprefix").is_some_and(|entry| entry.flag().unwrap_or(false));
        let mnemonic = config.get("diff.mnemonicprefix").is_some_and(|entry| entry.flag().unwrap_or(false));
        if noprefix {
            self.no_prefix = true;
            self.src_prefix.clear();
            self.dst_prefix.clear();
            self.src_prefix_fixed = true;
            self.dst_prefix_fixed = true;
        } else if mnemonic {
            self.mnemonic_prefix = true;
            self.src_prefix = b"a/".to_vec();
            self.dst_prefix = b"b/".to_vec();
        } else {
            if let Some(value) = config.string("diff.srcprefix")? {
                self.src_prefix = value.to_vec();
                self.src_prefix_fixed = true;
            }
            if let Some(value) = config.string("diff.dstprefix")? {
                self.dst_prefix = value.to_vec();
                self.dst_prefix_fixed = true;
            }
        }
        if let Some(entry) = config.get("diff.indentheuristic") {
            self.indent_heuristic = entry.flag()?;
            if self.indent_heuristic {
                self.xdl_flags |= crate::xdiff::XDF_INDENT_HEURISTIC;
            } else {
                self.xdl_flags &= !crate::xdiff::XDF_INDENT_HEURISTIC;
            }
        }
        if let Some(entry) = config.get("diff.color").or_else(|| config.get("color.diff")) {
            self.color = crate::color::ColorBool::from_entry(entry)? == crate::color::ColorBool::Always;
        }
        for entry in config.entries() {
            let Some(name) = entry
                .key
                .strip_prefix(b"diff.color.")
                .or_else(|| entry.key.strip_prefix(b"color.diff."))
            else {
                continue;
            };
            let Some(slot) = color_slot(name) else { continue };
            let value = entry.string()?;
            self.colors[slot] = crate::color::parse(value).ok_or_else(|| {
                Error::fatal(format!("invalid color value: {}", String::from_utf8_lossy(value)))
            })?;
        }
        if let Some(entry) = config.get("diff.autorefreshindex") {
            self.skip_stat_unmatch = entry.flag()?;
        } else {
            self.skip_stat_unmatch = true;
        }
        if let Some(entry) = config.get("diff.orderfile") {
            if let Some(path) = entry.path(environment)? {
                self.orderfile = Some(path.as_os_str().as_bytes().to_vec());
            }
        }
        if let Some(value) = config.string("diff.external")? {
            self.external_command = Some(value.to_vec());
        }
        if let Some(entry) = config.get("diff.trustexitcode") {
            self.external_trust_exit_code = entry.flag()?;
        }
        if let Some(value) = config.string("diff.wordregex")? {
            self.word_regex_config = Some(value.to_vec());
        }
        if let Some(entry) = config.get("diff.wserrorhighlight") {
            let value = entry.string()?;
            self.ws_error_highlight = options::parse_ws_error_highlight(value).ok_or_else(|| {
                Error::fatal(format!(
                    "unknown value for config 'diff.wserrorhighlight': {}",
                    String::from_utf8_lossy(value)
                ))
            })?;
        }
        if let Some(entry) = config.get("diff.dirstat") {
            let errors = options::parse_dirstat_params(self, entry.string()?);
            if !errors.is_empty() {
                let mut warning = b"Found errors in 'diff.dirstat' config variable:".to_vec();
                for line in errors.split(|&byte| byte == b'\n').filter(|line| !line.is_empty()) {
                    warning.push(b'\n');
                    warning.extend_from_slice(line);
                }
                self.pending_warnings.push(warning);
            }
        }
        if let Some(value) = config.string("diff.algorithm")? {
            if !self.set_algorithm(value) {
                return Err(Error::fatal(format!(
                    "unknown value for config 'diff.algorithm': {}",
                    String::from_utf8_lossy(value)
                )));
            }
        }
        Ok(())
    }

    /// Prints what reading the configuration recorded, in order.
    pub fn report_pending(&mut self, notices: &crate::odb::Notices) {
        for warning in self.pending_warnings.drain(..) {
            notices.warning(warning);
        }
        for error in self.pending_errors.drain(..) {
            notices.error(error);
        }
    }

    /// Upstream `diff_set_mnemonic_prefix`: the caller's prefixes apply only when nothing chose
    /// one before.
    pub fn set_mnemonic_prefix(&mut self, a: &[u8], b: &[u8]) {
        if self.mnemonic_prefix {
            if !self.src_prefix_fixed {
                self.src_prefix = a.to_vec();
            }
            if !self.dst_prefix_fixed {
                self.dst_prefix = b.to_vec();
            }
        }
    }

    pub fn set_no_prefix(&mut self) {
        self.no_prefix = true;
        self.src_prefix.clear();
        self.dst_prefix.clear();
        self.src_prefix_fixed = true;
        self.dst_prefix_fixed = true;
    }

    pub fn set_default_prefix(&mut self) {
        self.no_prefix = false;
        self.mnemonic_prefix = false;
        self.src_prefix = b"a/".to_vec();
        self.dst_prefix = b"b/".to_vec();
        self.src_prefix_fixed = true;
        self.dst_prefix_fixed = true;
    }

    /// Upstream `set_diff_algorithm`: a name it knows, after clearing the old choice.
    pub fn set_algorithm(&mut self, name: &[u8]) -> bool {
        let value = if name.eq_ignore_ascii_case(b"myers") || name.eq_ignore_ascii_case(b"default") {
            0
        } else if name.eq_ignore_ascii_case(b"minimal") {
            crate::xdiff::XDF_NEED_MINIMAL
        } else if name.eq_ignore_ascii_case(b"patience") {
            crate::xdiff::XDF_PATIENCE_DIFF
        } else if name.eq_ignore_ascii_case(b"histogram") {
            crate::xdiff::XDF_HISTOGRAM_DIFF
        } else {
            return false;
        };
        self.xdl_flags &= !crate::xdiff::XDF_DIFF_ALGORITHM_MASK;
        self.xdl_flags |= value;
        true
    }

    /// Applies `diff.statNameWidth` and `diff.statGraphWidth` where no explicit width was given.
    pub fn apply_stat_config(&mut self, config: &Config) -> Result<()> {
        if self.stat_name_width.is_none()
            && let Some(value) = config.integer("diff.statnamewidth")?
            && value > 0
        {
            self.stat_name_width = Some(value as usize);
        }
        if self.stat_graph_width.is_none()
            && let Some(value) = config.integer("diff.statgraphwidth")?
            && value > 0
        {
            self.stat_graph_width = Some(value as usize);
        }
        Ok(())
    }

    /// Upstream `init_diffstat_widths`: config defaults and the terminal width.
    pub fn init_stat_widths(&mut self, config: &Config, environment: &Environment) -> Result<()> {
        self.apply_stat_config(config)?;
        if self.stat_width.is_none() {
            let prefix_width = crate::pretty::utf8_strnwidth(&self.line_prefix, true);
            self.stat_width = Some(terminal_columns(environment).saturating_sub(prefix_width));
        }
        Ok(())
    }

    /// The settings that `git_diff_basic_config` reads; `diff-tree` has no UI options.
    pub fn read_basic_config(&mut self, config: &Config) -> Result<()> {
        if let Some(value) = config.integer("diff.renamelimit")? {
            self.rename_limit = value;
        }
        if let Some(entry) = config.get("diff.indentheuristic") {
            self.indent_heuristic = entry.flag()?;
            if self.indent_heuristic {
                self.xdl_flags |= crate::xdiff::XDF_INDENT_HEURISTIC;
            } else {
                self.xdl_flags &= !crate::xdiff::XDF_INDENT_HEURISTIC;
            }
        }
        Ok(())
    }
}

/// The width of the terminal on standard output, unless `COLUMNS` overrides it. Upstream
/// `term_columns`.
pub(crate) fn terminal_columns(environment: &Environment) -> usize {
    if let Some(value) = environment.get("COLUMNS")
        && let Ok(text) = std::str::from_utf8(value.as_encoded_bytes())
        && let Ok(columns) = text.trim().parse::<i64>()
        && columns > 0
    {
        return columns as usize;
    }
    rustix::termios::tcgetwinsize(std::io::stdout())
        .ok()
        .map(|size| usize::from(size.ws_col))
        .filter(|columns| *columns > 0)
        .unwrap_or(80)
}

pub fn parse_rename_value(value: &[u8]) -> Result<u8> {
    if let Some(flag) = crate::config::parse_bool(value) {
        return Ok(if flag { 1 } else { 0 });
    }
    if value.eq_ignore_ascii_case(b"copy") || value.eq_ignore_ascii_case(b"copies") {
        return Ok(2);
    }
    Err(Error::fatal(format!(
        "unknown value for config 'diff.renames': {}",
        String::from_utf8_lossy(value)
    )))
}


/// The parts of a repository that running a textconv command needs, copied so that the options
/// can carry them without borrowing.
#[derive(Debug)]
pub struct Runtime {
    pub environment: Environment,
    pub repository: Option<Repository>,
    pub notices: crate::odb::Notices,
    pub userdiff: crate::userdiff::UserDiff,
}

/// A copy of a repository's paths, format and settings.
pub fn snapshot_repository(repository: &Repository) -> Repository {
    Repository {
        git_dir: repository.git_dir.clone(),
        common_dir: repository.common_dir.clone(),
        work_tree: repository.work_tree.clone(),
        worktree_config_is_bogus: repository.worktree_config_is_bogus,
        format: repository.format.clone(),
        config: repository.config.clone(),
        setup: repository.setup.clone(),
    }
}

/// The repository state a diff output needs beyond its options.
pub struct DiffEnv<'a> {
    pub odb: &'a Odb,
    pub config: &'a Config,
    pub attributes: Option<&'a Attributes>,
    pub sources: Sources<'a>,
    pub quote_path: bool,
    pub ellipsis: bool,
}

/// Whether a side counts as binary by its size or content. Upstream
/// `diff_filespec_is_binary` after the driver's own setting.
pub(crate) fn is_binary_data(env: &DiffEnv<'_>, data: &[u8]) -> Result<bool> {
    Ok(data.len() as u64 > env.config.big_file_threshold()? || crate::xdiff::is_binary(data))
}

/// Whether the patch of a pair is nonempty, the way `diff_from_contents` asks for raw output.
fn content_differs(options: &Options, pair: &FilePair, env: &DiffEnv<'_>) -> Result<bool> {
    if pair.status == STATUS_UNKNOWN {
        return Ok(false);
    }
    let mut probe = options.clone();
    probe.output_format = DIFF_FORMAT_PATCH;
    probe.diff_from_contents = false;
    let mut sink = Vec::new();
    patch::process_pair(&mut probe, pair, env, &mut sink)
}

/// Upstream `create_filepairs_for_header_only_notifications`: pairs for conflict headers
/// whose path has no diff pair, then the re-sort `diffcore_fix_diff_index` does.
fn create_filepairs_for_header_only_notifications(
    options: &Options,
    pairs: &mut Vec<FilePair>,
    hash: crate::oid::HashKind,
) {
    let Some(headers) = options.additional_path_headers.as_ref() else { return };
    let mut present = std::collections::HashSet::new();
    for pair in pairs.iter() {
        if headers.contains_key(&pair.one.path) {
            present.insert(pair.one.path.clone());
        }
    }
    for path in headers.keys() {
        if present.contains(path) {
            continue;
        }
        let one = FileSpec::absent(path.clone(), hash);
        let two = FileSpec::absent(path.clone(), hash);
        let mut pair = FilePair::new(one, two);
        pair.status = STATUS_MODIFIED;
        pairs.push(pair);
    }
    pairs.sort_by(|a, b| a.one.path.cmp(&b.one.path));
}

/// Outputs a diff queue in the configured formats, in upstream `diff_flush` order.
pub fn flush(
    options: &mut Options,
    pairs: &[FilePair],
    env: &DiffEnv<'_>,
    out: &mut Vec<u8>,
) -> Result<()> {
    let fmt = options.output_format;
    let mut separator = false;
    if !pairs.is_empty() || options.additional_path_headers.is_some() {
        if fmt & (DIFF_FORMAT_RAW | DIFF_FORMAT_NAME | DIFF_FORMAT_NAME_STATUS | DIFF_FORMAT_CHECKDIFF)
            != 0
        {
            let mut found = false;
            if fmt & DIFF_FORMAT_CHECKDIFF != 0 {
                for pair in pairs {
                    if pair.status == STATUS_UNKNOWN {
                        continue;
                    }
                    if options.diff_from_contents {
                        let mut sink = Vec::new();
                        if !patch::process_pair(options, pair, env, &mut sink)? {
                            continue;
                        }
                    }
                    if check::check_pair(options, pair, env, out)? {
                        options.check_failed = true;
                    }
                    found = true;
                }
            } else {
                for pair in pairs {
                    if pair.status == STATUS_UNKNOWN {
                        continue;
                    }
                    if options.diff_from_contents && !content_differs(options, pair, env)? {
                        continue;
                    }
                    let formatting =
                        Formatting::new(options, env.odb, env.quote_path, env.ellipsis);
                    if fmt & (DIFF_FORMAT_RAW | DIFF_FORMAT_NAME_STATUS) != 0 {
                        formatting.raw(pair, out)?;
                    } else {
                        formatting.name_only(pair, out);
                    }
                    found = true;
                }
            }
            if found {
                options.found_changes = true;
            }
            separator = true;
        }
        let dirstat_by_line = fmt & DIFF_FORMAT_DIRSTAT != 0 && options.dirstat_by_line;
        if fmt & (DIFF_FORMAT_DIFFSTAT | DIFF_FORMAT_SHORTSTAT | DIFF_FORMAT_NUMSTAT) != 0
            || dirstat_by_line
        {
            let mut files = stat::compute_diffstat(options, pairs, env)?;
            options.found_changes = !files.is_empty();
            if fmt & DIFF_FORMAT_NUMSTAT != 0 {
                stat::show_numstat(&mut files, options, env.quote_path, out);
            }
            if fmt & DIFF_FORMAT_DIFFSTAT != 0 {
                stat::show_stats(&mut files, options, env.quote_path, out);
            }
            if fmt & DIFF_FORMAT_SHORTSTAT != 0 {
                stat::show_shortstats(&files, options, out);
            }
            if dirstat_by_line {
                stat::show_dirstat_by_line(&files, options, out);
            }
            separator = true;
        }
        if fmt & DIFF_FORMAT_DIRSTAT != 0 && !options.dirstat_by_line {
            stat::show_dirstat(options, pairs, env.odb, out)?;
        }
        if fmt & DIFF_FORMAT_SUMMARY != 0 && !stat::summary_is_empty(pairs) {
            stat::show_summary(options, pairs, env.quote_path, out);
            separator = true;
        }
        if fmt & DIFF_FORMAT_PATCH != 0 {
            let mut owned_pairs;
            let patch_pairs: &[FilePair] = if options.additional_path_headers.is_some() {
                owned_pairs = pairs.to_vec();
                create_filepairs_for_header_only_notifications(
                    options,
                    &mut owned_pairs,
                    env.odb.hash(),
                );
                &owned_pairs
            } else {
                pairs
            };
            if separator {
                out.extend_from_slice(&options.line_prefix);
                out.push(options.line_termination);
            }
            options.diff_path_total = patch_pairs.len();
            let include_headers = options.include_conflict_headers();
            let tracked = options.color_moved != ColorMoved::No && options.want_color();
            if tracked {
                options.moved_state = Some(MovedCollector(std::rc::Rc::new(
                    std::cell::RefCell::new(moved::MovedState::default()),
                )));
            }
            let mut any = false;
            let mut outcome: Result<()> = Ok(());
            for pair in patch_pairs {
                if crate::diffcore::diff_unmodified_pair(pair) && !include_headers {
                    continue;
                }
                if tracked {
                    patch::record_other(options);
                }
                match patch::process_pair(options, pair, env, out) {
                    Ok(changed) => any = any || changed,
                    Err(error) => {
                        outcome = Err(error);
                        break;
                    }
                }
            }
            if let Some(state) = options.moved_state.take() {
                let borrowed = state.0.borrow();
                moved::apply(options, &borrowed, out);
            }
            outcome?;
            if any {
                options.found_changes = true;
            }
        }
        if fmt & DIFF_FORMAT_NO_OUTPUT != 0
            && options.exit_with_status
            && options.diff_from_contents
        {
            options.diff_path_total = pairs.len();
            for pair in pairs {
                if pair.status == STATUS_UNKNOWN {
                    continue;
                }
                let mut sink = Vec::new();
                if patch::process_pair(options, pair, env, &mut sink)? {
                    options.found_changes = true;
                    break;
                }
            }
        }
    }
    if options.diff_from_contents {
        options.has_changes = options.found_changes;
    }
    Ok(())
}
