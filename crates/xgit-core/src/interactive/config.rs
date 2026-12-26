//! Colors, diff context and prompt settings of the interactive commands.

use std::io::IsTerminal as _;

use crate::color::{self, ColorBool};
use crate::environment::Environment;
use crate::error::message;
use crate::repository::Repository;
use crate::{error::errno_text, Error, Result};

pub(crate) const RESET: &[u8] = b"\x1b[m";
pub(crate) const BOLD: &[u8] = b"\x1b[1m";
pub(crate) const BOLD_RED: &[u8] = b"\x1b[1;31m";
pub(crate) const BOLD_BLUE: &[u8] = b"\x1b[1;34m";
pub(crate) const CYAN: &[u8] = b"\x1b[36m";
pub(crate) const RED: &[u8] = b"\x1b[31m";
pub(crate) const GREEN: &[u8] = b"\x1b[32m";
pub(crate) const BG_RED: &[u8] = b"\x1b[41m";

pub(crate) const WSEH_NEW: u32 = 1 << 16;
pub(crate) const WSEH_CONTEXT: u32 = 1 << 17;
pub(crate) const WSEH_OLD: u32 = 1 << 18;

pub(crate) const WS_BLANK_AT_EOL: u32 = 1 << 6;
pub(crate) const WS_SPACE_BEFORE_TAB: u32 = 1 << 7;
pub(crate) const WS_INDENT_WITH_NON_TAB: u32 = 1 << 8;
pub(crate) const WS_CR_AT_EOL: u32 = 1 << 9;
pub(crate) const WS_BLANK_AT_EOF: u32 = 1 << 10;
pub(crate) const WS_TAB_IN_INDENT: u32 = 1 << 11;
pub(crate) const WS_INCOMPLETE_LINE: u32 = 1 << 12;
pub(crate) const WS_DEFAULT_RULE: u32 =
    WS_BLANK_AT_EOL | WS_BLANK_AT_EOF | WS_SPACE_BEFORE_TAB | 8;

#[derive(Clone, Debug)]
pub struct Config {
    pub use_color_interactive: bool,
    pub use_color_diff: bool,
    pub header_color: Vec<u8>,
    pub help_color: Vec<u8>,
    pub prompt_color: Vec<u8>,
    pub error_color: Vec<u8>,
    pub reset_interactive: Vec<u8>,
    pub fraginfo_color: Vec<u8>,
    pub context_color: Vec<u8>,
    pub file_old_color: Vec<u8>,
    pub file_new_color: Vec<u8>,
    pub reset_diff: Vec<u8>,
    pub meta_color: Vec<u8>,
    pub whitespace_color: Vec<u8>,
    pub func_color: Vec<u8>,
    pub context: i32,
    pub interhunkcontext: i32,
    pub auto_advance: bool,
    pub use_single_key: bool,
    pub diff_filter: Option<Vec<u8>>,
    pub diff_algorithm: Option<Vec<u8>>,
    pub ws_error_highlight: u32,
    pub whitespace_rule: u32,
    pub comment_marker: Vec<u8>,
}

fn color_bool(repository: &Repository, environment: &Environment, key: &str) -> Result<bool> {
    let config = &repository.config;
    let chosen = match config.get(key) {
        Some(entry) => Some(ColorBool::from_entry(entry)?),
        None => match config.get("color.ui") {
            Some(entry) => Some(ColorBool::from_entry(entry)?),
            None => None,
        },
    };
    chosen.unwrap_or(ColorBool::Auto).wants_color(environment, std::io::stdout().is_terminal())
}

fn slot(
    config: &crate::config::Config,
    enabled: bool,
    key: &str,
    default: &[u8],
) -> Result<Vec<u8>> {
    if !enabled {
        return Ok(Vec::new());
    }
    let Some(entry) = config.get(key) else { return Ok(default.to_vec()) };
    let value = entry.string()?;
    Ok(color::parse(value).unwrap_or_else(|| default.to_vec()))
}

fn optional_string(config: &crate::config::Config, key: &str) -> Result<Option<Vec<u8>>> {
    match config.get(key) {
        Some(entry) => Ok(Some(entry.string()?.to_vec())),
        None => Ok(None),
    }
}

pub(crate) fn parse_ws_error_highlight(value: &[u8]) -> Option<u32> {
    let mut result = 0u32;
    for token in value.split(|&byte| byte == b',' || byte == b' ' || byte == b'\t') {
        if token.is_empty() {
            continue;
        }
        match token {
            b"none" => result = 0,
            b"default" => result = WSEH_NEW,
            b"all" => result = WSEH_NEW | WSEH_OLD | WSEH_CONTEXT,
            b"new" => result |= WSEH_NEW,
            b"old" => result |= WSEH_OLD,
            b"context" => result |= WSEH_CONTEXT,
            _ => return None,
        }
    }
    Some(result)
}

impl Config {
    pub fn load(
        environment: &Environment,
        repository: &Repository,
        context: i32,
        interhunkcontext: i32,
        auto_advance: bool,
    ) -> Result<Self> {
        let config = &repository.config;
        let use_color_interactive = color_bool(repository, environment, "color.interactive")?;
        let use_color_diff = color_bool(repository, environment, "color.diff")?;
        let header_color = slot(config, use_color_interactive, "color.interactive.header", BOLD)?;
        let help_color = slot(config, use_color_interactive, "color.interactive.help", BOLD_RED)?;
        let prompt_color =
            slot(config, use_color_interactive, "color.interactive.prompt", BOLD_BLUE)?;
        let error_color =
            slot(config, use_color_interactive, "color.interactive.error", BOLD_RED)?;
        let reset_interactive =
            if use_color_interactive { RESET.to_vec() } else { Vec::new() };
        let fraginfo_color = slot(config, use_color_diff, "color.diff.frag", CYAN)?;
        let context_color = if config.get("color.diff.context").is_some() {
            slot(config, use_color_diff, "color.diff.context", b"")?
        } else {
            slot(config, use_color_diff, "color.diff.plain", b"")?
        };
        let file_old_color = slot(config, use_color_diff, "color.diff.old", RED)?;
        let file_new_color = slot(config, use_color_diff, "color.diff.new", GREEN)?;
        let meta_color = slot(config, use_color_diff, "color.diff.meta", BOLD)?;
        let whitespace_color =
            slot(config, use_color_diff, "color.diff.whitespace", BG_RED)?;
        let func_color = slot(config, use_color_diff, "color.diff.func", b"")?;
        let reset_diff = if use_color_diff { RESET.to_vec() } else { Vec::new() };
        let mut settings = Self {
            use_color_interactive,
            use_color_diff,
            header_color,
            help_color,
            prompt_color,
            error_color,
            reset_interactive,
            fraginfo_color,
            context_color,
            file_old_color,
            file_new_color,
            reset_diff,
            meta_color,
            whitespace_color,
            func_color,
            context: -1,
            interhunkcontext: -1,
            auto_advance,
            use_single_key: false,
            diff_filter: optional_string(config, "interactive.difffilter")?,
            diff_algorithm: optional_string(config, "diff.algorithm")?,
            ws_error_highlight: WSEH_NEW,
            whitespace_rule: WS_DEFAULT_RULE,
            comment_marker: crate::stripspace::comment_marker(config)?,
        };
        if let Some(value) = config.integer("diff.context")? {
            if value < 0 {
                return Err(Error::fatal("diff.context cannot be negative"));
            }
            settings.context = value as i32;
        }
        if let Some(value) = config.integer("diff.interhunkcontext")? {
            if value < 0 {
                return Err(Error::fatal("diff.interHunkContext cannot be negative"));
            }
            settings.interhunkcontext = value as i32;
        }
        if let Some(value) = config.string("diff.wserrorhighlight")? {
            settings.ws_error_highlight = parse_ws_error_highlight(value).ok_or_else(|| {
                let text = message([
                    &"unknown value for config 'diff.wsErrorHighlight': " as _,
                    &value as _,
                ]);
                Error::failed(text)
            })?;
        }
        settings.use_single_key = config.flag("interactive.singlekey")?.unwrap_or(false);
        if context != -1 {
            if context < 0 {
                return Err(Error::fatal("'--unified' cannot be negative"));
            }
            settings.context = context;
        }
        if interhunkcontext != -1 {
            if interhunkcontext < 0 {
                return Err(Error::fatal("'--inter-hunk-context' cannot be negative"));
            }
            settings.interhunkcontext = interhunkcontext;
        }
        let _ = errno_text;
        Ok(settings)
    }
}
