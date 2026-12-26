//! Line diff algorithms and hunk emission, ported from upstream Git `xdiff/` and
//! `xdiff-interface.c`.

mod emit;
mod engine;
mod histogram;
mod patience;

/// Flags accepted by the xdiff engine, matching upstream `XDF_*`.
pub const XDF_NEED_MINIMAL: u32 = 1 << 0;
pub const XDF_IGNORE_WHITESPACE: u32 = 1 << 1;
pub const XDF_IGNORE_WHITESPACE_CHANGE: u32 = 1 << 2;
pub const XDF_IGNORE_WHITESPACE_AT_EOL: u32 = 1 << 3;
pub const XDF_IGNORE_CR_AT_EOL: u32 = 1 << 4;
pub const XDF_WHITESPACE_FLAGS: u32 = XDF_IGNORE_WHITESPACE
    | XDF_IGNORE_WHITESPACE_CHANGE
    | XDF_IGNORE_WHITESPACE_AT_EOL
    | XDF_IGNORE_CR_AT_EOL;
pub const XDF_IGNORE_BLANK_LINES: u32 = 1 << 7;
pub const XDF_PATIENCE_DIFF: u32 = 1 << 14;
pub const XDF_HISTOGRAM_DIFF: u32 = 1 << 15;
pub const XDF_DIFF_ALGORITHM_MASK: u32 = XDF_PATIENCE_DIFF | XDF_HISTOGRAM_DIFF | XDF_NEED_MINIMAL;
pub const XDF_INDENT_HEURISTIC: u32 = 1 << 23;

/// Whether a line counts as blank under the active whitespace flags. Upstream `xdl_blankline`.
pub fn blank_line(line: &[u8], flags: u32) -> bool {
    if flags & XDF_WHITESPACE_FLAGS == 0 {
        return line.len() <= 1;
    }
    line.iter().all(|&byte| is_xdl_space(byte))
}

/// C `isspace` for xdiff.
pub(crate) fn is_xdl_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

/// A line of a hunk, with its original bytes including any trailing newline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HunkLine {
    pub kind: LineKind,
    pub text: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    Context,
    Delete,
    Insert,
}

/// One emitted hunk. Starts and counts are as upstream `out_hunk`: a zero count uses the
/// line before the insertion as its start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
    pub old_start: usize,
    pub old_count: usize,
    pub new_start: usize,
    pub new_count: usize,
    pub func: Vec<u8>,
    pub lines: Vec<HunkLine>,
}

/// How the function-context pattern resolves a hunk header.
pub type FindFunc<'a> = &'a dyn Fn(&[u8]) -> Option<Vec<u8>>;

/// How a hunk is split and labeled. Upstream `xdemitconf_t` and `xemit`.
#[derive(Clone, Copy)]
pub struct EmitOptions<'a> {
    pub ctxlen: usize,
    pub interhunkctxlen: usize,
    pub funcnames: bool,
    pub funccontext: bool,
    pub find_func: Option<FindFunc<'a>>,
}

impl Default for EmitOptions<'_> {
    fn default() -> Self {
        Self { ctxlen: 3, interhunkctxlen: 0, funcnames: true, funccontext: false, find_func: None }
    }
}

/// The result of a line diff before hunk grouping: an ordered edit script.
#[derive(Clone, Debug)]
pub(crate) struct Change {
    pub i1: usize,
    pub i2: usize,
    pub chg1: usize,
    pub chg2: usize,
    pub ignore: bool,
}

/// Runs the line diff and emits grouped hunks. Upstream `xdl_diff` plus `xdl_emit_diff`.
pub fn diff(old: &[u8], new: &[u8], flags: u32, emit: &EmitOptions<'_>) -> Vec<Hunk> {
    diff_ignoring(old, new, flags, emit, &[], &[])
}

/// Like [`diff`], and changes whose every line matches one of `ignore_regex` are ignorable, as
/// `-I` asks. `anchors` are the lines `--anchored` pins for patience diff.
pub fn diff_ignoring(
    old: &[u8],
    new: &[u8],
    flags: u32,
    emit: &EmitOptions<'_>,
    ignore_regex: &[crate::regex::Regex],
    anchors: &[Vec<u8>],
) -> Vec<Hunk> {
    let (mut old, mut new) = (old, new);
    if emit.ctxlen == 0 && !emit.funccontext {
        trim_common_tail(&mut old, &mut new);
    }
    let changes = engine::edit_script_ignoring(old, new, flags, ignore_regex, anchors);
    emit::hunks(old, new, changes, flags, emit)
}

/// Whether a buffer is binary for diff purposes: a NUL in its first 8000 bytes.
/// Upstream `xdiff_compare_lines`: whether two raw lines match under `flags`.
pub fn compare_lines(a: &[u8], b: &[u8], flags: u32) -> bool {
    engine::recmatch(a, b, flags)
}

/// Upstream `xdiff_hash_string`: a hash of a raw line under `flags`.
pub fn hash_string(line: &[u8], flags: u32) -> u64 {
    engine::hash_record_with_whitespace(line, flags)
}

pub fn is_binary(data: &[u8]) -> bool {
    let window = &data[..data.len().min(8000)];
    window.contains(&0)
}

/// Upstream `trim_common_tail`, applied when no context and no function context is requested.
pub(crate) fn trim_common_tail<'a>(a: &mut &'a [u8], b: &mut &'a [u8]) {
    const BLOCK: usize = 1024;
    let mut trimmed = 0usize;
    let mut recovered = 0usize;
    let smaller = a.len().min(b.len());
    while BLOCK + trimmed <= smaller
        && a[a.len() - trimmed - BLOCK..a.len() - trimmed]
            == b[b.len() - trimmed - BLOCK..b.len() - trimmed]
    {
        trimmed += BLOCK;
    }
    while recovered < trimmed {
        let byte = a[a.len() - trimmed + recovered];
        recovered += 1;
        if byte == b'\n' {
            break;
        }
    }
    let cut = trimmed - recovered;
    *a = &a[..a.len() - cut];
    *b = &b[..b.len() - cut];
}
