//! The commit message template an editor receives, and status output inside it.
//!
//! Ported from upstream `builtin/commit.c` (`prepare_to_commit`) and `wt-status.c` (`run_status`).

use std::fmt;
use std::path::Path;

use crate::color::ColorBool;
use crate::commit_object::Commit;
use crate::ident;
use crate::index::{Index, Worktree};
use crate::object::ObjectKind;
use crate::odb::{Odb, ReadError};
use crate::refs::Resolution;
use crate::wt_status::{Status, Whence};
use crate::{Error, Result};

use super::author::{committer_ident_sufficiently_given, ident_cmp, show_ident_date};
use super::message::{append_cut_line, CleanupMode};

/// Upstream `commit.verbose` setting: `-1` when unspecified.
///
/// # Errors
/// Returns an error if `commit.verbose` is neither an integer nor a boolean.
pub fn config_commit_verbose(config: &crate::config::Config) -> Result<i64> {
    let Some(entry) = config.get("commit.verbose") else { return Ok(-1) };
    let Some(value) = entry.value.as_deref() else { return Ok(1) };
    if let Some(number) = crate::config::parse_integer(value) {
        return Ok(number);
    }
    if let Some(flag) = crate::config::parse_bool(value) {
        return Ok(if flag { 1 } else { 0 });
    }
    Err(Error::Fatal(
        [b"bad numeric config value '".as_slice(), value, b"' for 'commit.verbose'".as_slice()].concat(),
    ))
}

fn read_error(error: ReadError) -> Error {
    match error {
        ReadError::Failed(error) => error,
        ReadError::Corrupt(text) => Error::Fatal(text),
    }
}

/// Upstream `wt_status_get_state` reference selection for commit templates.
///
/// # Errors
/// Returns an error if HEAD cannot be resolved or read as a commit.
pub fn set_status_reference(status: &mut Status<'_>, odb: &Odb, amend: bool) -> Result<()> {
    if amend {
        status.amend = true;
        status.reference = b"HEAD^1".to_vec();
        let parent = match status.refs.resolve(b"HEAD")? {
            Resolution::Found { oid, .. } => match odb.read_peeled(&oid, ObjectKind::Commit).map_err(read_error)? {
                Some((_, object)) => Commit::parse(&object.data, status.hash())?.parents.first().copied(),
                None => None,
            },
            _ => None,
        };
        status.is_initial = parent.is_none();
        status.oid_commit = parent;
    } else {
        status.amend = false;
        status.reference = b"HEAD".to_vec();
        let resolution = status.refs.resolve(b"HEAD")?;
        match resolution {
            Resolution::Found { oid, .. } => {
                status.is_initial = false;
                status.oid_commit = Some(oid);
            }
            _ => {
                status.is_initial = true;
                status.oid_commit = None;
            }
        }
    }
    Ok(())
}

fn insert_cut_line(full: &mut Vec<u8>, plain: &[u8], comment_line: &[u8], committable: bool) {
    let mut cut = Vec::new();
    append_cut_line(&mut cut, comment_line);
    let offset = if full.as_slice() == plain {
        if committable {
            full.len()
        } else {
            let mut at = 0usize;
            let mut found = full.len();
            while at < full.len() {
                let end = full[at..]
                    .iter()
                    .position(|&byte| byte == b'\n')
                    .map_or(full.len(), |offset| at + offset + 1);
                if !full[at..].starts_with(comment_line) {
                    found = at;
                    break;
                }
                at = end;
            }
            found
        }
    } else {
        let mut offset = 0usize;
        let mut a = 0usize;
        let mut b = 0usize;
        while a < full.len() && b < plain.len() {
            let a_end = full[a..]
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(full.len(), |delta| a + delta + 1);
            let b_end = plain[b..]
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(plain.len(), |delta| b + delta + 1);
            if full[a..a_end] != plain[b..b_end] {
                break;
            }
            offset += a_end - a;
            a = a_end;
            b = b_end;
        }
        offset
    };
    full.splice(offset..offset, cut.iter().copied());
}

/// Upstream `run_status` with a write-only status object, returning `committable`.
#[allow(clippy::too_many_arguments)]
fn render_status_template(
    status: &mut Status<'_>,
    odb: &Odb,
    index: &Index,
    worktree: &Worktree<'_>,
    prefix: &[u8],
    index_file: &Path,
    amend: bool,
    verbose: usize,
    out: &mut Vec<u8>,
) -> Result<bool> {
    if status.relative_paths {
        status.prefix = if prefix.is_empty() { None } else { Some(prefix.to_vec()) };
    }
    status.verbose = verbose;
    status.index_file = index_file.to_path_buf();
    status.nowarn = true;
    set_status_reference(status, odb, amend)?;
    status.collect(index, worktree)?;
    let committable = status.committable;
    // wt_status prints an amend's "No changes" without the comment prefix, so emit the
    // commented template line here instead of letting it enter the edited message.
    let no_changes = status.amend && !committable;
    if no_changes {
        status.amend = false;
    }
    let printed = if verbose == 0 {
        status.print(out)
    } else {
        let mut plain = Vec::new();
        status.verbose = 0;
        let plain_result = status.print(&mut plain);
        status.verbose = verbose;
        plain_result.and_then(|()| {
            let mut full = Vec::new();
            status.print(&mut full)?;
            if !status.added_cut_line {
                insert_cut_line(&mut full, &plain, &status.comment_line, committable);
                status.added_cut_line = true;
            }
            out.extend_from_slice(&full);
            Ok(())
        })
    };
    if no_changes {
        status.amend = true;
    }
    printed?;
    if no_changes {
        out.extend_from_slice(&status.comment_line);
        out.extend_from_slice(b" No changes\n");
    }
    Ok(committable)
}

/// What the template needs besides the status object itself.
pub struct TemplateContext<'a> {
    pub odb: &'a Odb,
    pub index: &'a Index,
    pub worktree: &'a Worktree<'a>,
    pub prefix: &'a [u8],
    pub index_file: &'a Path,
    pub amend: bool,
    pub verbose: usize,
    pub cleanup_mode: CleanupMode,
    pub allow_empty_message: bool,
    pub whence: Whence,
    pub author_ident: &'a [u8],
    pub committer_ident: &'a [u8],
    pub author_date_interesting: bool,
}

impl fmt::Debug for TemplateContext<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TemplateContext")
            .field("prefix", &self.prefix)
            .field("index_file", &self.index_file)
            .field("amend", &self.amend)
            .field("verbose", &self.verbose)
            .field("cleanup_mode", &self.cleanup_mode)
            .field("allow_empty_message", &self.allow_empty_message)
            .field("whence", &self.whence)
            .field("author_ident", &self.author_ident)
            .field("committer_ident", &self.committer_ident)
            .field("author_date_interesting", &self.author_date_interesting)
            .finish_non_exhaustive()
    }
}

/// Appends the hints, identities and status that follow the commit message in a template,
/// returning the committable flag.
///
/// # Errors
/// Returns an error if the status output or the template identity parsing fails.
pub fn append_commit_template(
    status: &mut Status<'_>,
    context: &TemplateContext<'_>,
    out: &mut Vec<u8>,
) -> Result<bool> {
    let old_use_color = status.use_color;
    status.display_comment_prefix = true;
    status.hints = false;
    if context.whence != Whence::Commit {
        if context.cleanup_mode == CleanupMode::Scissors && !status.added_cut_line {
            append_cut_line(out, &status.comment_line);
            status.added_cut_line = true;
        }
        let text: &[u8] = if context.whence == Whence::Merge {
            b"\nIt looks like you may be committing a merge.\nIf this is not correct, please run\n\tgit update-ref -d MERGE_HEAD\nand try again.\n"
        } else {
            b"\nIt looks like you may be committing a cherry-pick.\nIf this is not correct, please run\n\tgit update-ref -d CHERRY_PICK_HEAD\nand try again.\n"
        };
        let normal = status.color_normal();
        status.status_printf_ln(out, &normal, text);
    }
    out.push(b'\n');
    match context.cleanup_mode {
        CleanupMode::All => {
            let mut text =
                b"Please enter the commit message for your changes. Lines starting\nwith '".to_vec();
            text.extend_from_slice(&status.comment_line);
            text.extend_from_slice(b"' will be ignored");
            if context.allow_empty_message {
                text.extend_from_slice(b".\n");
            } else {
                text.extend_from_slice(b", and an empty message aborts the commit.\n");
            }
            let normal = status.color_normal();
            status.status_printf(out, &normal, &text);
        }
        CleanupMode::Scissors => {
            if context.whence == Whence::Commit && !status.added_cut_line {
                append_cut_line(out, &status.comment_line);
                status.added_cut_line = true;
            }
        }
        CleanupMode::Space | CleanupMode::None => {
            let mut text =
                b"Please enter the commit message for your changes. Lines starting\nwith '".to_vec();
            text.extend_from_slice(&status.comment_line);
            text.extend_from_slice(b"' will be kept; you may remove them yourself if you want to.\n");
            if !context.allow_empty_message {
                text.extend_from_slice(b"An empty message aborts the commit.\n");
            }
            let normal = status.color_normal();
            status.status_printf(out, &normal, &text);
        }
    }
    let author_split =
        ident::split_ident_line(context.author_ident).ok_or_else(|| Error::fatal("unable to parse our own ident"))?;
    let committer_split = ident::split_ident_line(context.committer_ident)
        .ok_or_else(|| Error::fatal("unable to parse our own ident"))?;
    let mut ident_shown = false;
    let normal = status.color_normal();
    if ident_cmp(&author_split, &committer_split) != std::cmp::Ordering::Equal {
        if !ident_shown {
            status.status_printf_ln(out, &normal, b"");
        }
        let mut text = Vec::new();
        ident_shown = true;
        text.extend_from_slice(b"Author:    ");
        text.extend_from_slice(author_split.name);
        text.extend_from_slice(b" <");
        text.extend_from_slice(author_split.mail);
        text.push(b'>');
        status.status_printf_ln(out, &normal, &text);
    }
    if context.author_date_interesting {
        if !ident_shown {
            status.status_printf_ln(out, &normal, b"");
        }
        let mut text = Vec::new();
        ident_shown = true;
        text.extend_from_slice(b"Date:      ");
        text.extend_from_slice(&show_ident_date(&author_split));
        status.status_printf_ln(out, &normal, &text);
    }
    if !committer_ident_sufficiently_given(status.environment, &status.repository.config) {
        if !ident_shown {
            status.status_printf_ln(out, &normal, b"");
        }
        let mut text = Vec::new();
        text.extend_from_slice(b"Committer: ");
        text.extend_from_slice(committer_split.name);
        text.extend_from_slice(b" <");
        text.extend_from_slice(committer_split.mail);
        text.push(b'>');
        status.status_printf_ln(out, &normal, &text);
    }
    let normal = status.color_normal();
    status.status_printf_ln(out, &normal, b"");
    status.use_color = Some(ColorBool::Never);
    let committable = render_status_template(
        status,
        context.odb,
        context.index,
        context.worktree,
        context.prefix,
        context.index_file,
        context.amend,
        context.verbose,
        out,
    )?;
    status.use_color = old_use_color;
    Ok(committable)
}
