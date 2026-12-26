//! Options for `git fsck` and the per-object flags its walk keeps.

/// What the command line asked fsck to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Flags {
    pub verbose: bool,
    pub show_unreachable: bool,
    pub show_dangling: bool,
    pub show_tags: bool,
    pub show_root: bool,
    pub keep_cache_objects: bool,
    pub include_reflogs: bool,
    pub full: bool,
    pub connectivity_only: bool,
    pub strict: bool,
    pub write_lost_and_found: bool,
    pub show_progress: Option<bool>,
    pub name_objects: bool,
    pub check_references: bool,
}

impl Default for Flags {
    fn default() -> Self {
        Self {
            verbose: false,
            show_unreachable: false,
            show_dangling: true,
            show_tags: false,
            show_root: false,
            keep_cache_objects: false,
            include_reflogs: true,
            full: true,
            connectivity_only: false,
            strict: false,
            write_lost_and_found: false,
            show_progress: None,
            name_objects: false,
            check_references: true,
        }
    }
}
