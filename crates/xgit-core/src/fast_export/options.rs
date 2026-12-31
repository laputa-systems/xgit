//! Options of `git fast-export`, ported from upstream `builtin/fast-export.c`.

use std::collections::BTreeMap;

/// How signed tags and commits are exported. Upstream `enum sign_mode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignMode {
    Abort,
    WarnVerbatim,
    Verbatim,
    WarnStrip,
    Strip,
}

impl SignMode {
    /// Parses a `--signed-tags=<mode>` or `--signed-commits=<mode>` value. The
    /// `*-if-invalid` modes belong to fast-import and are rejected here.
    pub fn parse(arg: &[u8]) -> Option<Self> {
        match arg {
            b"abort" => Some(Self::Abort),
            b"verbatim" | b"ignore" => Some(Self::Verbatim),
            b"warn-verbatim" | b"warn" => Some(Self::WarnVerbatim),
            b"warn-strip" => Some(Self::WarnStrip),
            b"strip" => Some(Self::Strip),
            _ => None,
        }
    }
}

/// How a tag whose target is not exported is handled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TagOfFilteredMode {
    Abort,
    Drop,
    Rewrite,
}

impl TagOfFilteredMode {
    pub fn parse(arg: &[u8]) -> Option<Self> {
        match arg {
            b"abort" => Some(Self::Abort),
            b"drop" => Some(Self::Drop),
            b"rewrite" => Some(Self::Rewrite),
            _ => None,
        }
    }
}

/// How a commit message in another encoding is exported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReencodeMode {
    Abort,
    Yes,
    No,
}

impl ReencodeMode {
    pub fn parse(arg: &[u8]) -> Option<Self> {
        if let Some(value) = crate::config::parse_bool(arg) {
            return Some(if value { Self::Yes } else { Self::No });
        }
        if arg.eq_ignore_ascii_case(b"abort") {
            return Some(Self::Abort);
        }
        None
    }
}

/// Everything `--signed-*`, `--reencode` and the boolean switches control.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    pub progress: i64,
    pub signed_tag_mode: SignMode,
    pub signed_commit_mode: SignMode,
    pub tag_of_filtered_mode: TagOfFilteredMode,
    pub reencode_mode: ReencodeMode,
    pub export_marks: Option<Vec<u8>>,
    pub import_marks: Option<Vec<u8>>,
    pub import_marks_if_exists: Option<Vec<u8>>,
    pub fake_missing_tagger: bool,
    pub full_tree: bool,
    pub use_done_feature: bool,
    pub no_data: bool,
    pub refspecs: Vec<Vec<u8>>,
    pub anonymize: bool,
    pub anonymize_map: BTreeMap<Vec<u8>, Vec<u8>>,
    pub reference_excluded_parents: bool,
    pub show_original_ids: bool,
    pub mark_tags: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            progress: 0,
            signed_tag_mode: SignMode::Abort,
            signed_commit_mode: SignMode::Strip,
            tag_of_filtered_mode: TagOfFilteredMode::Abort,
            reencode_mode: ReencodeMode::Abort,
            export_marks: None,
            import_marks: None,
            import_marks_if_exists: None,
            fake_missing_tagger: false,
            full_tree: false,
            use_done_feature: false,
            no_data: false,
            refspecs: Vec::new(),
            anonymize: false,
            anonymize_map: BTreeMap::new(),
            reference_excluded_parents: false,
            show_original_ids: false,
            mark_tags: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_and_reencode_modes_parse_as_upstream() {
        assert_eq!(SignMode::parse(b"warn"), Some(SignMode::WarnVerbatim));
        assert_eq!(SignMode::parse(b"warn-strip"), Some(SignMode::WarnStrip));
        assert_eq!(SignMode::parse(b"strip-if-invalid"), None);
        assert_eq!(ReencodeMode::parse(b"yes"), Some(ReencodeMode::Yes));
        assert_eq!(ReencodeMode::parse(b"no"), Some(ReencodeMode::No));
        assert_eq!(ReencodeMode::parse(b"abort"), Some(ReencodeMode::Abort));
        assert_eq!(ReencodeMode::parse(b"other"), None);
    }
}
