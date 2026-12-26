//! Diff options and output formats, ported from upstream Git `diff.c`, `ws.c` and
//! `tree-diff.c`.

mod check;
pub mod combine;
mod format;
pub mod options;
pub mod pairs;
pub(crate) mod patch;
mod stat;
mod tree;
mod whitespace;

use crate::attributes::{Attributes, Sources};
use crate::config::Config;
use crate::environment::Environment;
use crate::odb::Odb;
use crate::oid::{HashKind, Oid};
use crate::pathspec::Pathspec;
use crate::tree::Mode;
use crate::{Error, Result};

pub use format::{Formatting, Output};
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
    pub ignore_submodules: Ignores,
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
    pub orderfile: Option<Vec<u8>>,
    pub rotate_to: Option<Vec<u8>>,
    pub skip_to: Option<Vec<u8>>,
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
    /// Warnings the configuration produced, for the caller to print once.
    pub pending_warnings: Vec<Vec<u8>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ignores {
    None,
    Untracked,
    Dirty,
    All,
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
            ignore_submodules: Ignores::None,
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
            orderfile: None,
            rotate_to: None,
            skip_to: None,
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
            ws_error_highlight: 0,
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
            pending_warnings: Vec::new(),
        }
    }
}

impl Options {
    pub fn new() -> Self {
        Self::default()
    }

    /// Remembers content that has no blob in any object database, under its path.
    pub fn remember_content(&mut self, path: &[u8], data: Vec<u8>) {
        self.contents.insert(path.to_vec(), std::rc::Rc::new(data));
    }

    pub fn content_of(&self, path: &[u8]) -> Option<&[u8]> {
        self.contents.get(path).map(|data| data.as_slice())
    }

    pub fn read_config(&mut self, config: &Config, environment: &Environment) -> Result<()> {
        let _ = (config, environment);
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
        let value = if name.eq_ignore_ascii_case(b"myers") {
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


/// The repository state a diff output needs beyond its options.
pub struct DiffEnv<'a> {
    pub odb: &'a Odb,
    pub config: &'a Config,
    pub attributes: Option<&'a Attributes>,
    pub sources: Sources<'a>,
    pub quote_path: bool,
    pub ellipsis: bool,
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
    if !pairs.is_empty() {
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
                    if options.diff_from_contents {
                        let mut sink = Vec::new();
                        if !patch::process_pair(options, pair, env, &mut sink)? {
                            continue;
                        }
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
            let mut files = stat::compute_diffstat(options, pairs, env.odb)?;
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
            if separator {
                out.extend_from_slice(&options.line_prefix);
                out.push(options.line_termination);
            }
            let mut any = false;
            for pair in pairs {
                if pair.status == STATUS_UNKNOWN {
                    continue;
                }
                if patch::process_pair(options, pair, env, out)? {
                    any = true;
                }
            }
            if any {
                options.found_changes = true;
            }
        }
        if fmt & DIFF_FORMAT_NO_OUTPUT != 0
            && options.exit_with_status
            && options.diff_from_contents
        {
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
