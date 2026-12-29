//! Three-way file merge and conflict rendering, ported from upstream Git
//! `xdiff/xmerge.c` and the built-in low-level merge drivers in `merge-ll.c`.

mod compact;
pub(crate) mod driver;
mod histogram;
#[allow(dead_code, reason = "shares the xdiff engine for raw changed flags")]
mod raw_engine;
mod merge;
mod render;
mod script;

/// Upstream `DEFAULT_CONFLICT_MARKER_SIZE`.
pub const DEFAULT_CONFLICT_MARKER_SIZE: usize = 7;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ConflictStyle {
    #[default]
    Merge,
    Diff3,
    ZealousDiff3,
}

impl ConflictStyle {
    /// Upstream `parse_conflict_style_name`.
    pub fn parse(value: &[u8]) -> Option<Self> {
        match value {
            b"merge" => Some(Self::Merge),
            b"diff3" => Some(Self::Diff3),
            b"zdiff3" => Some(Self::ZealousDiff3),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Favor {
    #[default]
    None,
    Ours,
    Theirs,
    Union,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Level {
    #[default]
    Minimal,
    Eager,
    Zealous,
    ZealousAlnum,
}

impl Level {
    fn rank(self) -> u8 {
        match self {
            Self::Minimal => 0,
            Self::Eager => 1,
            Self::Zealous => 2,
            Self::ZealousAlnum => 3,
        }
    }
}

/// Inputs and behavior for [`merge`], upstream `xmparam_t`.
#[derive(Clone, Copy, Debug)]
pub struct MergeParams<'a> {
    /// Diff flags, upstream `xpp.flags`.
    pub flags: u32,
    pub level: Level,
    pub style: ConflictStyle,
    pub favor: Favor,
    /// Marker width; zero selects [`DEFAULT_CONFLICT_MARKER_SIZE`].
    pub marker_size: usize,
    pub ancestor: &'a [u8],
    pub file1: &'a [u8],
    pub file2: &'a [u8],
}

impl<'a> MergeParams<'a> {
    pub fn new(ancestor: &'a [u8], file1: &'a [u8], file2: &'a [u8]) -> Self {
        Self {
            flags: 0,
            level: Level::ZealousAlnum,
            style: ConflictStyle::Merge,
            favor: Favor::None,
            marker_size: 0,
            ancestor,
            file1,
            file2,
        }
    }
}

/// The merged bytes and the number of unresolved conflicts, upstream `xdl_merge`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeResult {
    pub data: Vec<u8>,
    pub conflicts: usize,
}

/// Merges `ours` and `theirs` over their common ancestor `orig`.
pub fn merge(orig: &[u8], ours: &[u8], theirs: &[u8], params: &MergeParams<'_>) -> MergeResult {
    let orig_lines = script::split_lines(orig);
    let ours_lines = script::split_lines(ours);
    let theirs_lines = script::split_lines(theirs);
    let ours_changes = script::changes(orig, ours, params.flags);
    let theirs_changes = script::changes(orig, theirs, params.flags);
    if ours_changes.is_empty() {
        return MergeResult { data: theirs.to_vec(), conflicts: 0 };
    }
    if theirs_changes.is_empty() {
        return MergeResult { data: ours.to_vec(), conflicts: 0 };
    }
    let sides = merge::Sides {
        orig: &orig_lines,
        ours: &ours_lines,
        theirs: &theirs_lines,
        orig_len: orig_lines.len(),
    };
    merge::run(&sides, &ours_changes, &theirs_changes, params)
}

pub(crate) struct ScriptChange {
    pub i1: usize,
    pub i2: usize,
    pub chg1: usize,
    pub chg2: usize,
}

/// Length used by upstream `MAX_XDIFF_SIZE`.
pub const MAX_XDIFF_SIZE: usize = 1024 * 1024 * 1023;

#[cfg(test)]
mod tests {
    use super::*;

    fn merge_with(
        orig: &[u8],
        ours: &[u8],
        theirs: &[u8],
        configure: impl FnOnce(&mut MergeParams<'_>),
    ) -> MergeResult {
        let mut params = MergeParams::new(b"base", b"ours", b"theirs");
        configure(&mut params);
        merge(orig, ours, theirs, &params)
    }

    #[test]
    fn clean_changes_combine() {
        let result = merge_with(b"a\nb\nc\n", b"a\nb\nc\n", b"a\nB\nc\n", |_| {});
        assert_eq!(result.data, b"a\nB\nc\n");
        assert_eq!(result.conflicts, 0);
    }

    #[test]
    fn overlap_conflicts_with_markers_and_labels() {
        let result = merge_with(b"a\nbase\nc\n", b"a\nours\nc\n", b"a\ntheirs\nc\n", |_| {});
        assert_eq!(result.conflicts, 1);
        assert_eq!(
            result.data,
            b"a\n<<<<<<< ours\nours\n=======\ntheirs\n>>>>>>> theirs\nc\n"
        );
    }

    #[test]
    fn conflict_styles_and_favor() {
        let diff3 = merge_with(b"base\n", b"ours\n", b"theirs\n", |params| {
            params.style = ConflictStyle::Diff3;
        });
        assert_eq!(
            diff3.data,
            b"<<<<<<< ours\nours\n||||||| base\nbase\n=======\ntheirs\n>>>>>>> theirs\n"
        );
        let union = merge_with(b"base\n", b"ours\n", b"theirs\n", |params| {
            params.favor = Favor::Union;
        });
        assert_eq!(union.conflicts, 0);
        assert_eq!(union.data, b"ours\ntheirs\n");
    }

    #[test]
    fn blank_line_changes_survive_and_conflict() {
        let clean = merge_with(b"a\nb\n", b"a\n\nb\n", b"a\nb\nc\n", |_| {});
        assert_eq!(clean.data, b"a\n\nb\nc\n");
        assert_eq!(clean.conflicts, 0);
        let conflicting = merge_with(b"a\nb\n", b"a\n\nb\n", b"a\n \nb\n", |_| {});
        assert_eq!(conflicting.conflicts, 1);
    }


}
