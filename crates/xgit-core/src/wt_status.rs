//! `git status`: collecting the differences between HEAD, the index and the worktree and
//! printing them in the long, short, porcelain and porcelain-v2 formats.
//!
//! Ported from upstream Git `wt-status.c`, `wt-status.h` and the status parts of
//! `builtin/commit.c`.

mod collect;
mod fsmonitor;
mod ignored;
mod output;
mod print_long;
mod print_short;
mod print_v2;
mod state;
mod submodule;
mod summary;
mod tracking;

pub use state::{State, Whence};
pub use submodule::parse_ignore as validate_ignore_submodules;
pub use tracking::{TrackingInfo, stat_tracking_info, format_tracking_info};

use std::collections::{BTreeMap, HashSet};

use crate::advice::{Advice, Topic};
use crate::color::{self, ColorBool};
use crate::column::Colopts;
use crate::config::{parse_bool, parse_integer};
use crate::environment::Environment;
use crate::index::Index;
use crate::odb::Odb;
use crate::oid::{HashKind, Oid};
use crate::pathspec::Pathspec;
use crate::refs::{Refs, Resolution, Target};
use crate::repository::Repository;
use crate::stripspace;
use crate::{Error, Result};

pub const HEADER: usize = 0;
pub const UPDATED: usize = 1;
pub const CHANGED: usize = 2;
pub const UNTRACKED: usize = 3;
pub const NOBRANCH: usize = 4;
pub const UNMERGED: usize = 5;
pub const LOCAL_BRANCH: usize = 6;
pub const REMOTE_BRANCH: usize = 7;
pub const ONBRANCH: usize = 8;
pub const MAX_SLOT: usize = 9;

pub const DIRTY_SUBMODULE_MODIFIED: u8 = 1;
pub const DIRTY_SUBMODULE_UNTRACKED: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    None,
    Long,
    Short,
    Porcelain,
    PorcelainV2,
    Unspecified,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShowUntracked {
    No,
    Normal,
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShowIgnored {
    No,
    Traditional,
    Matching,
}

impl ShowIgnored {
    pub fn is_on(self) -> bool {
        self != Self::No
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AheadBehind {
    Unspecified,
    Quick,
    Full,
}

#[derive(Clone, Debug, Default)]
pub struct ChangeData {
    pub worktree_status: u8,
    pub index_status: u8,
    pub stagemask: u8,
    pub mode_head: u16,
    pub mode_index: u16,
    pub mode_worktree: u16,
    pub oid_head: Option<Oid>,
    pub oid_index: Option<Oid>,
    pub rename_status: u8,
    pub rename_score: i32,
    pub rename_source: Option<Vec<u8>>,
    pub dirty_submodule: u8,
    pub new_submodule_commits: bool,
}

/// Deferred settings that only apply to formats other than porcelain and `-z`.
#[derive(Clone, Debug, Default)]
pub struct DeferredConfig {
    pub status_format: Option<Format>,
    pub show_branch: Option<bool>,
    pub ahead_behind: Option<AheadBehind>,
}

pub struct Status<'a> {
    pub repository: &'a Repository,
    pub environment: &'a Environment,
    pub odb: &'a Odb,
    pub refs: &'a Refs,
    pub is_initial: bool,
    /// The full name of the branch HEAD points to, or `HEAD` when detached.
    pub branch: Option<Vec<u8>>,
    pub reference: Vec<u8>,
    pub oid_commit: Option<Oid>,
    pub pathspec: Pathspec,
    pub verbose: usize,
    pub amend: bool,
    pub nowarn: bool,
    pub whence: Whence,
    pub commit_template: bool,
    pub use_color: Option<ColorBool>,
    pub color_ui: ColorBool,
    pub no_gettext: bool,
    pub display_comment_prefix: bool,
    pub relative_paths: bool,
    pub submodule_summary: i64,
    pub show_ignored_mode: ShowIgnored,
    pub show_untracked_files: ShowUntracked,
    pub ignore_submodule_arg: Option<Vec<u8>>,
    pub color_palette: [Vec<u8>; MAX_SLOT],
    pub colopts: Colopts,
    pub null_termination: bool,
    pub show_branch: bool,
    pub show_branch_explicit: bool,
    pub show_stash: bool,
    pub hints: bool,
    pub ahead_behind_flags: AheadBehind,
    /// -1 means unspecified.
    pub detect_rename: i32,
    /// -1 means unspecified.
    pub rename_score: i32,
    /// -1 means unspecified.
    pub rename_limit: i64,
    pub status_format: Format,
    pub state: State,
    pub index: Option<Index>,
    pub index_entries: Vec<crate::index::Entry>,
    pub fsmonitor_valid: HashSet<Vec<u8>>,
    pub fsmonitor_active: bool,
    pub fsmonitor_token: Option<Vec<u8>>,
    pub fsmonitor_trusted: bool,
    pub fsmonitor_suppress_untracked: bool,
    pub fsmonitor_reported: Vec<Vec<u8>>,
    pub untracked_extension: Option<Vec<u8>>,
    pub drop_untracked_cache: bool,
    pub change: BTreeMap<Vec<u8>, ChangeData>,
    pub untracked: Vec<Vec<u8>>,
    pub ignored: Vec<Vec<u8>>,
    pub committable: bool,
    pub workdir_dirty: bool,
    pub added_cut_line: bool,
    /// The current directory inside the worktree, ending in `/`, for relative output.
    pub prefix: Option<Vec<u8>>,
    pub index_file: std::path::PathBuf,
    pub comment_line: Vec<u8>,
    pub quote_path_fully: bool,
    pub advice: Advice,
    pub untracked_in_ms: u128,
    pub deferred: DeferredConfig,
    pub show_ignored_arg: Option<Vec<u8>>,
}

impl<'a> Status<'a> {
    pub fn new(
        repository: &'a Repository,
        environment: &'a Environment,
        odb: &'a Odb,
        refs: &'a Refs,
        prefix_bytes: &[u8],
    ) -> Result<Self> {
        let branch = match refs.read(b"HEAD")? {
            Some(Target::Symbolic(name)) => Some(name),
            Some(Target::Oid(_)) => Some(b"HEAD".to_vec()),
            _ => Some(b"HEAD".to_vec()),
        };
        let (is_initial, oid_commit) = match refs.resolve(b"HEAD")? {
            Resolution::Found { oid, .. } => (false, Some(oid)),
            _ => (true, None),
        };
        let advice = Advice::load(environment, &repository.config)?;
        let hints = advice.is_enabled(Topic::StatusHints);
        let comment_line = stripspace::comment_marker(&repository.config)?;
        let quote_path_fully = repository.config.flag("core.quotepath")?.unwrap_or(true);
        let index_file = Index::path(
            repository,
            environment,
            repository.work_tree.as_deref().unwrap_or(repository.git_dir.as_path()),
        );
        let mut status = Self {
            repository,
            environment,
            odb,
            refs,
            is_initial,
            branch,
            reference: b"HEAD".to_vec(),
            oid_commit,
            pathspec: Pathspec::default(),
            verbose: 0,
            amend: false,
            nowarn: false,
            whence: Whence::Commit,
            commit_template: false,
            use_color: None,
            color_ui: ColorBool::Auto,
            no_gettext: false,
            display_comment_prefix: false,
            relative_paths: true,
            submodule_summary: 0,
            show_ignored_mode: ShowIgnored::No,
            show_untracked_files: ShowUntracked::Normal,
            ignore_submodule_arg: None,
            color_palette: [
                Vec::new(),
                b"\x1b[32m".to_vec(),
                b"\x1b[31m".to_vec(),
                b"\x1b[31m".to_vec(),
                b"\x1b[31m".to_vec(),
                b"\x1b[31m".to_vec(),
                b"\x1b[32m".to_vec(),
                b"\x1b[31m".to_vec(),
                b"NIL".to_vec(),
            ],
            colopts: Colopts::from_config(&repository.config, Some(b"status"))?,
            null_termination: false,
            show_branch: false,
            show_branch_explicit: false,
            show_stash: false,
            hints,
            ahead_behind_flags: AheadBehind::Unspecified,
            detect_rename: -1,
            rename_score: -1,
            rename_limit: -1,
            status_format: Format::Unspecified,
            state: State::default(),
            index: None,
            index_entries: Vec::new(),
            fsmonitor_valid: HashSet::new(),
            fsmonitor_active: false,
            fsmonitor_token: None,
            fsmonitor_trusted: false,
            fsmonitor_suppress_untracked: false,
            fsmonitor_reported: Vec::new(),
            untracked_extension: None,
            drop_untracked_cache: false,
            change: BTreeMap::new(),
            untracked: Vec::new(),
            ignored: Vec::new(),
            committable: false,
            workdir_dirty: false,
            added_cut_line: false,
            prefix: if prefix_bytes.is_empty() { None } else { Some(prefix_bytes.to_vec()) },
            index_file,
            comment_line,
            quote_path_fully,
            advice,
            untracked_in_ms: 0,
            deferred: DeferredConfig::default(),
            show_ignored_arg: None,
        };
        status.read_config()?;
        status.whence = status.determine_whence()?;
        status.hints = status.advice.is_enabled(Topic::StatusHints);
        Ok(status)
    }

    fn read_config(&mut self) -> Result<()> {
        let config = self.repository.config.clone();
        for entry in config.entries() {
            let key = entry.key.as_slice();
            if key == b"column.ui" || key == b"column.status" {
                self.colopts = Colopts::from_config(&config, Some(b"status"))?;
            } else if key == b"status.submodulesummary" {
                let value = entry.string()?;
                let (number, is_bool) = match parse_bool(value) {
                    Some(flag) => (i64::from(flag), true),
                    None => {
                        let number = parse_integer(value).ok_or_else(|| {
                            Error::fatal(format!(
                                "bad numeric config value '{}' for 'status.submodulesummary'",
                                String::from_utf8_lossy(value)
                            ))
                        })?;
                        (number, false)
                    }
                };
                self.submodule_summary = if is_bool && number != 0 { -1 } else { number };
            } else if key == b"status.short" {
                self.deferred.status_format = Some(if entry.flag()? { Format::Short } else { Format::None });
            } else if key == b"status.branch" {
                self.deferred.show_branch = Some(entry.flag()?);
            } else if key == b"status.aheadbehind" {
                self.deferred.ahead_behind = Some(if entry.flag()? { AheadBehind::Full } else { AheadBehind::Quick });
            } else if key == b"status.showstash" {
                self.show_stash = entry.flag()?;
            } else if key == b"status.color" || key == b"color.status" {
                self.use_color = Some(ColorBool::from_entry(entry)?);
            } else if key == b"color.ui" {
                self.color_ui = ColorBool::from_entry(entry)?;
            } else if key == b"status.displaycommentprefix" {
                self.display_comment_prefix = entry.flag()?;
            } else if key == b"status.relativepaths" {
                self.relative_paths = entry.flag()?;
            } else if key == b"status.showuntrackedfiles" {
                let value = entry.string()?;
                self.show_untracked_files = parse_untracked_setting(value).ok_or_else(|| {
                    Error::Fatal(crate::error::message([
                        &"Invalid untracked files mode '" as _,
                        &value as _,
                        &"'" as _,
                    ]))
                })?;
            } else if key == b"diff.renamelimit" {
                if self.rename_limit < 0 {
                    self.rename_limit = entry.integer()?;
                }
            } else if key == b"status.renamelimit" {
                self.rename_limit = entry.integer()?;
            } else if key == b"diff.renames" {
                if self.detect_rename < 0 {
                    self.detect_rename = rename_value(entry)?;
                }
            } else if key == b"status.renames" {
                self.detect_rename = rename_value(entry)?;
            } else if let Some(slot) = key.strip_prefix(b"status.color.").or_else(|| key.strip_prefix(b"color.status."))
                && let Some(index) = status_slot(slot)
            {
                let value = entry.string()?;
                self.color_palette[index] = color::parse(value).ok_or_else(|| Error::Failed {
                    message: crate::error::message([
                        &"invalid color value: " as _,
                        &value as _,
                        &"\nfatal: " as _,
                        &entry.refusal() as _,
                    ]),
                    status: 128,
                })?;
            }
        }
        Ok(())
    }

    fn determine_whence(&mut self) -> Result<Whence> {
        if file_exists(&self.repository.git_dir.join("MERGE_HEAD")) {
            return Ok(Whence::Merge);
        }
        let cherry = self.refs.read(b"CHERRY_PICK_HEAD")?;
        if matches!(cherry, Some(Target::Oid(_))) {
            if file_exists(&self.repository.git_dir.join("sequencer")) {
                return Ok(Whence::CherryPickMulti);
            }
            if file_exists(&self.state_rebase_dir()) {
                let rebase_head = self.refs.resolve(b"REBASE_HEAD")?;
                let pick_head = self.refs.resolve(b"CHERRY_PICK_HEAD")?;
                if let (Resolution::Found { oid: a, .. }, Resolution::Found { oid: b, .. }) = (rebase_head, pick_head)
                    && a == b
                {
                    return Ok(Whence::RebasePick);
                }
            }
            return Ok(Whence::CherryPickSingle);
        }
        Ok(Whence::Commit)
    }

    fn state_rebase_dir(&self) -> std::path::PathBuf {
        self.repository.git_dir.join("rebase-merge")
    }

    pub fn color(&self, slot: usize) -> Vec<u8> {
        if !self.want_color() {
            return Vec::new();
        }
        let slot = if slot == ONBRANCH && self.color_palette[ONBRANCH] == b"NIL" { HEADER } else { slot };
        self.color_palette[slot].clone()
    }

    pub fn want_color(&self) -> bool {
        let setting = self.use_color.unwrap_or(self.color_ui);
        let tty = std::io::IsTerminal::is_terminal(&std::io::stdout());
        setting.wants_color(self.environment, tty).unwrap_or(false)
    }

    pub fn hash(&self) -> HashKind {
        self.odb.hash()
    }

    pub fn finalize_config(&mut self) {
        let use_deferred = !matches!(self.status_format, Format::Porcelain | Format::PorcelainV2)
            && !self.null_termination;
        if self.null_termination
            && matches!(self.status_format, Format::None | Format::Unspecified)
        {
            self.status_format = Format::Porcelain;
        }
        if use_deferred
            && self.status_format == Format::Unspecified
            && let Some(format) = self.deferred.status_format
        {
            self.status_format = format;
        }
        if self.status_format == Format::Unspecified {
            self.status_format = Format::None;
        }
        if use_deferred
            && !self.show_branch_explicit
            && let Some(show_branch) = self.deferred.show_branch
        {
            self.show_branch = show_branch;
        }
        if use_deferred
            && self.ahead_behind_flags == AheadBehind::Unspecified
            && let Some(ahead) = self.deferred.ahead_behind
        {
            self.ahead_behind_flags = ahead;
        }
        if self.ahead_behind_flags == AheadBehind::Unspecified {
            self.ahead_behind_flags = AheadBehind::Full;
        }
    }

    pub fn handle_untracked_files_arg(&mut self, argument: Option<&[u8]>) -> Result<()> {
        let Some(value) = argument else { return Ok(()) };
        self.show_untracked_files = parse_untracked_setting(value).ok_or_else(|| {
            Error::Fatal(crate::error::message([
                &"Invalid untracked files mode '" as _,
                &value as _,
                &"'" as _,
            ]))
        })?;
        Ok(())
    }

    pub fn handle_ignored_arg(&mut self, argument: Option<&[u8]>) -> Result<()> {
        let Some(value) = argument else { return Ok(()) };
        self.show_ignored_mode = match value {
            b"traditional" => ShowIgnored::Traditional,
            b"no" => ShowIgnored::No,
            b"matching" => ShowIgnored::Matching,
            _ => {
                return Err(Error::Fatal(crate::error::message([
                    &"Invalid ignored mode '" as _,
                    &value as _,
                    &"'" as _,
                ])));
            }
        };
        Ok(())
    }

    pub fn collect(&mut self, index: &Index, worktree: &crate::index::Worktree<'_>) -> Result<()> {
        collect::collect(self, index, worktree)
    }

    pub fn print(&mut self, out: &mut Vec<u8>) -> Result<()> {
        if self.want_color() && matches!(self.status_format, Format::Long | Format::None) {
            // nothing, color method handles
        }
        match self.status_format {
            Format::Short => print_short::print_short(self, out),
            Format::Porcelain => print_short::print_porcelain(self, out),
            Format::PorcelainV2 => print_v2::print(self, out),
            Format::None | Format::Long | Format::Unspecified => print_long::print(self, out),
        }
    }

    pub fn fsmonitor_enabled(&self) -> bool {
        let Some(entry) = self.repository.config.get("core.fsmonitor") else {
            return self
                .environment
                .get("GIT_TEST_FSMONITOR")
                .is_some_and(|value| !value.is_empty());
        };
        match entry.value.as_deref().and_then(parse_bool) {
            Some(flag) => flag,
            None => entry
                .value
                .as_deref()
                .is_some_and(|value| !value.is_empty() && !value.eq_ignore_ascii_case(b"false")),
        }
    }

    pub fn count_stash_entries(&self) -> Result<usize> {
        Ok(self.refs.reflog(b"refs/stash")?.map_or(0, |log| log.entries.len()))
    }
}

fn file_exists(path: &std::path::Path) -> bool {
    std::fs::metadata(path).is_ok()
}

fn status_slot(name: &[u8]) -> Option<usize> {
    let slots: [(&[u8], usize); 9] = [
        (b"header", HEADER),
        (b"updated", UPDATED),
        (b"changed", CHANGED),
        (b"untracked", UNTRACKED),
        (b"nobranch", NOBRANCH),
        (b"unmerged", UNMERGED),
        (b"localbranch", LOCAL_BRANCH),
        (b"remotebranch", REMOTE_BRANCH),
        (b"branch", ONBRANCH),
    ];
    if name.eq_ignore_ascii_case(b"added") {
        return Some(UPDATED);
    }
    slots.iter().find(|(slot, _)| slot.eq_ignore_ascii_case(name)).map(|(_, index)| *index)
}

pub fn parse_untracked_setting(value: &[u8]) -> Option<ShowUntracked> {
    if let Some(flag) = parse_bool(value) {
        return Some(if flag { ShowUntracked::Normal } else { ShowUntracked::No });
    }
    match value {
        b"no" => Some(ShowUntracked::No),
        b"normal" => Some(ShowUntracked::Normal),
        b"all" => Some(ShowUntracked::All),
        _ => None,
    }
}

fn rename_value(entry: &crate::config::Entry) -> Result<i32> {
    match entry.value.as_deref() {
        None => Ok(1),
        Some(value) if value.eq_ignore_ascii_case(b"copy") || value.eq_ignore_ascii_case(b"copies") => Ok(2),
        Some(value) => Ok(if parse_bool(value).ok_or_else(|| Error::fatal(format!(
            "bad boolean config value '{}' for '{}'",
            String::from_utf8_lossy(value),
            String::from_utf8_lossy(&entry.key)
        )))? { 1 } else { 0 }),
    }
}
