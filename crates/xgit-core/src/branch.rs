//! Creating, listing, moving and deleting branches: `git branch`.
//!
//! Behavior follows upstream `builtin/branch.c` and `branch.c`, with the shared concepts
//! from `refs`, `refname`, `config`, `object_name`, `revwalk` and `reffilter`.

macro_rules! cat {
    ([$($part:expr),* $(,)?]) => {{
        let mut out = Vec::new();
        $( out.extend_from_slice(AsRef::<[u8]>::as_ref(&$part)); )*
        out
    }};
    ($($part:expr),* $(,)?) => {{
        let mut out = Vec::new();
        $( out.extend_from_slice(AsRef::<[u8]>::as_ref(&$part)); )*
        out
    }};
}
pub(crate) use cat;

mod config_write;
mod copy;
mod delete;
mod delete_merged;
mod diag;
mod head;
mod list;
mod names;
mod submodule;
mod ops;
mod tracking;
mod upstream;
mod worktree;


use crate::color::ColorBool;
use crate::config::Config;
use crate::oid::Oid;
use crate::reffilter::Workspace;
use crate::refs::Refs;
use crate::repository::Repository;
use crate::{Error, Result};

pub use delete::DeleteFlags;
pub use list::{BranchColors, ListOptions, COLOR_CURRENT, COLOR_LOCAL, COLOR_PLAIN, COLOR_REMOTE, COLOR_RESET, COLOR_UPSTREAM, COLOR_WORKTREE};
pub use tracking::{AutoRebase, Track};

pub use delete::delete_branches;
pub use copy::copy_or_rename_branch;
pub use delete_merged::delete_merged_branches;
pub use list::list;
pub use names::forked_pattern;
pub use submodule::create_branches_recursively;
pub use ops::{create_branch, edit_branch_description, set_upstream, unset_upstream};

/// The parts of branch configuration the command reads at startup.
pub struct Settings {
    pub track: Track,
    pub auto_rebase: AutoRebase,
    pub colors: BranchColors,
    pub color: Option<ColorBool>,
    pub color_ui: ColorBool,
    pub sort_options: Vec<Vec<u8>>,
    pub recurse_submodules: bool,
    pub propagate_branches: bool,
    pub default_abbrev: i32,
}

impl Settings {
    pub fn load(config: &Config) -> Result<Self> {
        let (mut track, auto_rebase) = tracking::load_auto_settings(config)?;
        let mut colors = BranchColors::default();
        let mut color = None;
        let mut color_ui = ColorBool::Auto;
        let mut sort_options = Vec::new();
        let mut recurse_submodules = false;
        let mut propagate_branches = false;
        let mut default_abbrev = -1i32;
        for entry in config.entries() {
            if entry.key == b"branch.sort" {
                sort_options.push(entry.string()?.to_vec());
                continue;
            }
            if entry.key == b"color.branch" {
                color = Some(ColorBool::from_entry(entry)?);
                continue;
            }
            if let Some(slot) = entry.key.strip_prefix(b"color.branch.") {
                let index = match slot.to_ascii_lowercase().as_slice() {
                    b"reset" => Some(COLOR_RESET),
                    b"plain" => Some(COLOR_PLAIN),
                    b"remote" => Some(COLOR_REMOTE),
                    b"local" => Some(COLOR_LOCAL),
                    b"current" => Some(COLOR_CURRENT),
                    b"upstream" => Some(COLOR_UPSTREAM),
                    b"worktree" => Some(COLOR_WORKTREE),
                    _ => None,
                };
                if let Some(index) = index {
                    let value = entry.string()?;
                    let Some(parsed) = crate::color::parse(value) else {
                        return Err(Error::Fatal(cat!([
                            &"invalid color value: ",
                            value,
                        ])));
                    };
                    let target = match index {
                        COLOR_RESET => &mut colors.reset,
                        COLOR_PLAIN => &mut colors.plain,
                        COLOR_REMOTE => &mut colors.remote,
                        COLOR_LOCAL => &mut colors.local,
                        COLOR_CURRENT => &mut colors.current,
                        COLOR_UPSTREAM => &mut colors.upstream,
                        _ => &mut colors.worktree,
                    };
                    *target = parsed;
                }
                continue;
            }
            if entry.key == b"submodule.recurse" {
                recurse_submodules = entry.flag()?;
                continue;
            }
            if entry.key.eq_ignore_ascii_case(b"submodule.propagatebranches") {
                propagate_branches = entry.flag()?;
                continue;
            }
            if entry.key == b"color.ui" {
                color_ui = ColorBool::from_entry(entry)?;
                continue;
            }
            if entry.key == b"core.abbrev" {
                let Some(value) = entry.value.as_deref() else {
                    return Err(Error::fatal("missing value for 'core.abbrev'"));
                };
                if value.eq_ignore_ascii_case(b"auto") {
                    default_abbrev = -1;
                } else if crate::config::parse_bool(value) == Some(false) {
                    default_abbrev = 64;
                } else if let Some(number) = crate::config::parse_integer(value) {
                    if number < 4 {
                        return Err(Error::Fatal(format!("abbrev length out of range: {number}").into_bytes()));
                    }
                    default_abbrev = i32::try_from(number).unwrap_or(i32::MAX);
                } else {
                    return Err(Error::Fatal(cat!([
                        &"bad numeric config value '",
                        value,
                        &"' for 'core.abbrev'",
                    ])));
                }
            }
        }
        let _ = &mut track;
        Ok(Self {
            track,
            auto_rebase,
            colors,
            color,
            color_ui,
            sort_options,
            recurse_submodules,
            propagate_branches,
            default_abbrev,
        })
    }

    pub fn effective_color(&self) -> ColorBool {
        self.color.unwrap_or(self.color_ui)
    }
}

/// `HEAD` as the branch command sees it.
pub struct Head {
    /// The short branch name, or `HEAD` when detached.
    pub short: Vec<u8>,
    pub oid: Oid,
    pub detached: bool,
}

pub fn resolve_head(repository: &Repository, refs: &Refs) -> Result<Head> {
    let Some((name, oid, _)) = tracking::head_ref(refs, repository.format.hash)? else {
        return Err(Error::fatal("failed to resolve HEAD as a valid ref"));
    };
    if name == b"HEAD" {
        return Ok(Head { short: b"HEAD".to_vec(), oid, detached: true });
    }
    let Some(short) = name.strip_prefix(b"refs/heads/") else {
        return Err(Error::fatal("HEAD not found below refs/heads!"));
    };
    Ok(Head { short: short.to_vec(), oid, detached: false })
}

/// Upstream `print_current_branch_name`.
pub fn show_current(workspace: &Workspace<'_>, out: &mut dyn std::io::Write) -> Result<u8> {
    let raw = workspace.refs().read(b"HEAD")?;
    let symbolic = matches!(raw, Some(crate::refs::Target::Symbolic(_)));
    if !symbolic {
        return Ok(0);
    }
    let Some((name, _, symref)) = tracking::head_ref(workspace.refs(), workspace.repository.format.hash)?
    else {
        return Err(Error::fatal("could not resolve HEAD"));
    };
    if !symref {
        return Ok(0);
    }
    if let Some(short) = name.strip_prefix(b"refs/heads/") {
        let mut line = short.to_vec();
        line.push(b'\n');
        diag::write_out(out, &line)?;
        return Ok(0);
    }
    Err(Error::Fatal(cat!([
        &"HEAD (",
        &name,
        &") points outside of refs/heads/",
    ])))
}

pub fn branch_short_name(refs: &Refs, name: &[u8]) -> Result<Vec<u8>> {
    let full = crate::object_name::branch_ref(Some(refs), name)?;
    Ok(full
        .name
        .strip_prefix(b"refs/heads/")
        .unwrap_or(&full.name)
        .to_vec())
}

pub fn checked_out_path(workspace: &Workspace<'_>, full: &[u8]) -> Result<Option<Vec<u8>>> {
    let worktrees = worktree::read_worktrees(workspace.repository, workspace.refs())?;
    let entries = worktree::checked_out(&worktrees);
    Ok(worktree::find_checked_out(&entries, full).map(|entry| entry.path.clone()))
}

/// Upstream `die_if_checked_out(branch, 1)`: the path of another worktree that has `full`
/// checked out, ignoring this one.
pub fn checked_out_path_ignoring_current(workspace: &Workspace<'_>, full: &[u8]) -> Result<Option<Vec<u8>>> {
    let worktrees = worktree::read_worktrees(workspace.repository, workspace.refs())?;
    let canonical = |path: &std::path::Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let current = canonical(&workspace.repository.git_dir);
    let others: Vec<_> = worktrees
        .into_iter()
        .filter(|wt| canonical(&wt.git_dir) != current)
        .collect();
    let entries = worktree::checked_out(&others);
    Ok(worktree::find_checked_out(&entries, full).map(|entry| entry.path.clone()))
}
