//! Rebase options, their configuration defaults and the checks between them.
//!
//! Ported from upstream `builtin/rebase.c` (`rebase_config` and the option callbacks).

use std::path::PathBuf;

use crate::config::{Config, parse_bool};
use crate::odb::Notices;
use crate::oid::Oid;
use crate::{Error, Result};

pub const NO_QUIET: u32 = 1 << 0;
pub const VERBOSE: u32 = 1 << 1;
pub const DIFFSTAT: u32 = 1 << 2;
pub const FORCE: u32 = 1 << 3;
pub const INTERACTIVE_EXPLICIT: u32 = 1 << 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    Unspecified,
    Apply,
    Merge,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Empty {
    Unspecified,
    Drop,
    Keep,
    Stop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    None,
    Continue,
    Skip,
    Abort,
    Quit,
    EditTodo,
    ShowCurrentPatch,
}

/// Runtime setting that selects `-S`, kept apart from the configuration value.
#[derive(Clone, Debug)]
pub struct Options {
    pub backend: Backend,
    pub empty: Empty,
    pub default_backend: Vec<u8>,
    pub state_dir_name: String,
    pub upstream: Option<Oid>,
    pub upstream_name: Option<Vec<u8>>,
    pub upstream_arg: Option<Vec<u8>>,
    pub head_name: Option<Vec<u8>>,
    pub orig_head: Option<Oid>,
    pub onto: Option<Oid>,
    pub onto_name: Option<Vec<u8>>,
    pub revisions: Option<Vec<u8>>,
    pub switch_to: Option<Vec<u8>>,
    pub root: bool,
    pub root_with_onto: bool,
    pub squash_onto: Option<Oid>,
    pub restrict_revision: Option<Oid>,
    pub dont_finish_rebase: bool,
    pub flags: u32,
    pub git_am_opts: Vec<Vec<u8>>,
    pub action: Action,
    pub reflog_action: Vec<u8>,
    pub signoff: bool,
    pub trailer_args: Vec<Vec<u8>>,
    pub allow_rerere_autoupdate: i32,
    pub keep_empty: bool,
    pub autosquash: i32,
    pub gpg_sign_opt: Option<Vec<u8>>,
    pub autostash: bool,
    pub committer_date_is_author_date: bool,
    pub ignore_date: bool,
    pub exec: Vec<Vec<u8>>,
    pub allow_empty_message: bool,
    pub rebase_merges: i32,
    pub rebase_cousins: i32,
    pub strategy: Option<Vec<u8>>,
    pub strategy_opts: Vec<Vec<u8>>,
    pub reschedule_failed_exec: i32,
    pub reapply_cherry_picks: i32,
    pub fork_point: i32,
    pub update_refs: i32,
    pub config_autosquash: bool,
    pub config_rebase_merges: i32,
    pub config_update_refs: i32,
    pub ignore_whitespace: bool,
    pub ok_to_skip_pre_rebase: bool,
    pub keep_base: bool,
    pub preserve_merges: bool,
}

impl Options {
    pub fn new() -> Self {
        Self {
            backend: Backend::Unspecified,
            empty: Empty::Unspecified,
            default_backend: b"merge".to_vec(),
            state_dir_name: "rebase-merge".to_owned(),
            upstream: None,
            upstream_name: None,
            upstream_arg: None,
            head_name: None,
            orig_head: None,
            onto: None,
            onto_name: None,
            revisions: None,
            switch_to: None,
            root: false,
            root_with_onto: false,
            squash_onto: None,
            restrict_revision: None,
            dont_finish_rebase: false,
            flags: NO_QUIET,
            git_am_opts: Vec::new(),
            action: Action::None,
            reflog_action: b"rebase".to_vec(),
            signoff: false,
            trailer_args: Vec::new(),
            allow_rerere_autoupdate: 0,
            keep_empty: true,
            autosquash: -1,
            gpg_sign_opt: None,
            autostash: false,
            committer_date_is_author_date: false,
            ignore_date: false,
            exec: Vec::new(),
            allow_empty_message: true,
            rebase_merges: -1,
            rebase_cousins: 0,
            strategy: None,
            strategy_opts: Vec::new(),
            reschedule_failed_exec: 0,
            reapply_cherry_picks: -1,
            fork_point: -1,
            update_refs: -1,
            config_autosquash: false,
            config_rebase_merges: -1,
            config_update_refs: -1,
            ignore_whitespace: false,
            ok_to_skip_pre_rebase: false,
            keep_base: false,
            preserve_merges: false,
        }
    }

    /// Upstream `rebase_config`.
    pub fn load_config(config: &Config, notices: &Notices) -> Result<Self> {
        let mut options = Self::new();
        for entry in config.entries() {
            let value = entry.value.as_deref();
            match entry.key.as_slice() {
                b"rebase.stat" => {
                    let flag = parse_bool(value.unwrap_or_default()).unwrap_or(false);
                    if flag {
                        options.flags |= DIFFSTAT;
                    } else {
                        options.flags &= !DIFFSTAT;
                    }
                }
                b"rebase.autosquash" => {
                    if let Some(flag) = parse_bool(value.unwrap_or_default()) {
                        options.config_autosquash = flag;
                    }
                }
                b"commit.gpgsign" => {
                    let flag = parse_bool(value.unwrap_or_default()).unwrap_or(false);
                    options.gpg_sign_opt = flag.then(|| b"-S".to_vec());
                }
                b"rebase.autostash" => {
                    if let Some(flag) = parse_bool(value.unwrap_or_default()) {
                        options.autostash = flag;
                    }
                }
                b"rebase.rebasemerges" => match value.and_then(|text| parse_maybe_bool(text)) {
                    Some(flag) => {
                        options.config_rebase_merges = i32::from(flag);
                        options.rebase_cousins = 0;
                    }
                    None => {
                        options.config_rebase_merges = 1;
                        let text = value.unwrap_or_default();
                        options.parse_rebase_merges_value(text)?;
                    }
                },
                b"rebase.updaterefs" => {
                    if let Some(flag) = parse_bool(value.unwrap_or_default()) {
                        options.config_update_refs = i32::from(flag);
                    }
                }
                b"rebase.reschedulefailedexec" => {
                    if let Some(flag) = parse_bool(value.unwrap_or_default()) {
                        options.reschedule_failed_exec = i32::from(flag);
                    }
                }
                b"rebase.forkpoint" => {
                    let flag = parse_bool(value.unwrap_or_default()).unwrap_or(false);
                    options.fork_point = if flag { -1 } else { 0 };
                }
                b"rebase.backend" => {
                    options.default_backend =
                        value.map(<[u8]>::to_vec).unwrap_or_default();
                }
                _ => {}
            }
        }
        let _ = notices;
        Ok(options)
    }

    pub fn parse_rebase_merges_value(&mut self, value: &[u8]) -> Result<()> {
        if value == b"no-rebase-cousins" {
            self.rebase_cousins = 0;
            Ok(())
        } else if value == b"rebase-cousins" {
            self.rebase_cousins = 1;
            Ok(())
        } else {
            let mut text = b"Unknown rebase-merges mode: ".to_vec();
            text.extend_from_slice(value);
            Err(Error::Fatal(text))
        }
    }

    pub fn imply_merge(&mut self, option: &str) -> Result<()> {
        match self.backend {
            Backend::Apply => {
                let mut text = option.as_bytes().to_vec();
                text.extend_from_slice(b" requires the merge backend");
                Err(Error::Fatal(text))
            }
            Backend::Merge => Ok(()),
            Backend::Unspecified => {
                self.backend = Backend::Merge;
                Ok(())
            }
        }
    }

    pub fn set_apply(&mut self) -> Result<()> {
        if self.backend != Backend::Unspecified && self.backend != Backend::Apply {
            return Err(Error::Fatal(
                b"apply options and merge options cannot be used together".to_vec(),
            ));
        }
        self.backend = Backend::Apply;
        Ok(())
    }

    pub fn set_merge(&mut self) -> Result<()> {
        if self.backend != Backend::Unspecified && self.backend != Backend::Merge {
            return Err(Error::Fatal(
                b"apply options and merge options cannot be used together".to_vec(),
            ));
        }
        self.backend = Backend::Merge;
        Ok(())
    }

    pub fn set_interactive(&mut self) -> Result<()> {
        if self.backend != Backend::Unspecified && self.backend != Backend::Merge {
            return Err(Error::Fatal(
                b"apply options and merge options cannot be used together".to_vec(),
            ));
        }
        self.backend = Backend::Merge;
        self.flags |= INTERACTIVE_EXPLICIT;
        Ok(())
    }

    pub fn parse_empty_value(value: &[u8], notices: &Notices) -> Result<Empty> {
        if value.eq_ignore_ascii_case(b"drop") {
            Ok(Empty::Drop)
        } else if value.eq_ignore_ascii_case(b"keep") {
            Ok(Empty::Keep)
        } else if value.eq_ignore_ascii_case(b"stop") {
            Ok(Empty::Stop)
        } else if value.eq_ignore_ascii_case(b"ask") {
            notices.warning(b"--empty=ask is deprecated; use '--empty=stop' instead.".to_vec());
            Ok(Empty::Stop)
        } else {
            let mut text = b"unrecognized empty type '".to_vec();
            text.extend_from_slice(value);
            text.extend_from_slice(
                b"'; valid values are \"drop\", \"keep\", and \"stop\".",
            );
            Err(Error::Fatal(text))
        }
    }

    pub fn state_dir(&self, git_dir: &std::path::Path) -> PathBuf {
        git_dir.join(&self.state_dir_name)
    }

    pub fn is_merge(&self) -> bool {
        self.backend == Backend::Merge
    }
}

impl Default for Options {
    fn default() -> Self {
        Self::new()
    }
}

fn parse_maybe_bool(value: &[u8]) -> Option<bool> {
    parse_bool(value)
}

/// Upstream `check_exec_cmd`.
pub fn check_exec_cmd(command: &[u8]) -> Result<()> {
    if command.contains(&b'\n') {
        return Err(Error::failed("exec commands cannot contain newlines"));
    }
    if command.iter().all(|&byte| matches!(byte, b' ' | b'\t' | b'\r' | 0x0c | 0x0b)) {
        return Err(Error::failed("empty exec command"));
    }
    Ok(())
}
