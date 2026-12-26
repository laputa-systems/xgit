//! Commit messages, revert titles, sign-offs and conflict hints for replays.

use crate::commit::{self, CleanupMode};
use crate::commit_object::Commit;
use crate::date;
use crate::ident;
use crate::object::ObjectKind;
use crate::oid::Oid;
use crate::pretty;
use crate::stripspace;
use crate::trailer::{self, ProcessOptions};
use crate::Error;

use super::{Failure, SResult, Session};

pub(crate) struct ReplayCommit {
    pub oid: Oid,
    pub commit: Commit,
    pub author: Vec<u8>,
    pub message_from_subject: Vec<u8>,
    pub subject: Vec<u8>,
    pub short: Vec<u8>,
    pub label: Vec<u8>,
    pub parent_label: Vec<u8>,
}

pub(crate) fn load_commit(session: &Session<'_, '_>, oid: &Oid) -> SResult<ReplayCommit> {
    let Some(object) = session.odb.read(oid).map_err(Error::from)? else {
        return Err(Failure::Fatal(Error::fatal(format!("could not read commit {oid}"))));
    };
    if object.kind != ObjectKind::Commit {
        return Err(Failure::Fatal(Error::fatal(format!("object {oid} is not a commit"))));
    }
    let commit = Commit::parse(&object.data, session.hash).map_err(Error::from)?;
    let output_encoding = match session.repository.config.string("i18n.commitencoding").map_err(Error::from)? {
        Some(value) if !value.is_empty() => value.to_vec(),
        _ => b"UTF-8".to_vec(),
    };
    let (converted, _) = pretty::logmsg_reencode(&object.data, Some(&output_encoding));
    let converted_commit = Commit::parse(&converted, session.hash).map_err(Error::from)?;
    let message = converted_commit.message;
    let rest = commit::skip_blank_lines(&message);
    let end = rest.iter().position(|&byte| byte == b'\n').unwrap_or(rest.len());
    let subject = rest[..end].to_vec();
    let message_from_subject = if rest.is_empty() { Vec::new() } else { rest.to_vec() };
    let short = session
        .names
        .abbreviate(oid, Some(crate::diff::DEFAULT_ABBREV))
        .map_err(Error::from)?;
    let mut label = short.clone();
    label.extend_from_slice(b" (");
    label.extend_from_slice(&subject);
    label.push(b')');
    let mut parent_label = b"parent of ".to_vec();
    parent_label.extend_from_slice(&label);
    Ok(ReplayCommit {
        oid: *oid,
        commit,
        author: converted_commit.author,
        message_from_subject,
        subject,
        short,
        label,
        parent_label,
    })
}

pub(crate) fn complete_line(message: &mut Vec<u8>) {
    commit::complete_line(message);
}

pub(crate) fn has_conforming_footer(session: &Session<'_, '_>, message: &[u8], sob: Option<&[u8]>) -> SResult<i32> {
    let opts = ProcessOptions { no_divider: true, ..ProcessOptions::default() };
    let block = match trailer::parse_trailer_block(&session.repository.config, &session.comment_line, &opts, message) {
        Ok(block) => block,
        Err(error) => return Err(Failure::Fatal(error)),
    };
    let mut count = 0i32;
    let mut found = 0i32;
    for line in &block.lines {
        count += 1;
        if let Some(sob) = sob
            && line.starts_with(sob)
        {
            found = count;
        }
    }
    if count == 0 {
        Ok(0)
    } else if found == count {
        Ok(3)
    } else if found != 0 {
        Ok(2)
    } else {
        Ok(1)
    }
}

pub(crate) fn append_origin(session: &mut Session<'_, '_>, commit: &Oid) -> SResult<()> {
    let mut message = std::mem::take(&mut session.message);
    complete_line(&mut message);
    if has_conforming_footer(session, &message, None)? == 0 {
        message.push(b'\n');
    }
    message.extend_from_slice(b"(cherry picked from commit ");
    message.extend_from_slice(commit.to_string().as_bytes());
    message.extend_from_slice(b")\n");
    session.message = message;
    Ok(())
}

pub(crate) fn append_signoff(session: &mut Session<'_, '_>) -> SResult<()> {
    let committer = commit::committer_name(session.environment, &session.ident_settings)
        .map_err(Error::from)?;
    let mut message = std::mem::take(&mut session.message);
    if let Err(error) = trailer::append_signoff(
        &mut message,
        0,
        false,
        &session.repository.config,
        session.environment,
        &session.comment_line,
        &committer,
    ) {
        session.message = message;
        return Err(Failure::Fatal(error));
    }
    session.message = message;
    Ok(())
}

fn ident_tz(tz: &[u8]) -> i32 {
    let Some((&sign, digits)) = tz.split_first() else { return 0 };
    let mut value = 0i32;
    for &byte in digits {
        if !byte.is_ascii_digit() {
            return 0;
        }
        value = value * 10 + i32::from(byte - b'0');
    }
    if sign == b'-' { -value } else { value }
}

fn refer_to_commit(session: &mut Session<'_, '_>, commit: &Oid, use_reference: bool, out: &mut Vec<u8>) -> SResult<()> {
    if !use_reference {
        out.extend_from_slice(commit.to_string().as_bytes());
        return Ok(());
    }
    let info = load_commit(session, commit)?;
    out.extend_from_slice(&info.short);
    out.extend_from_slice(b" (");
    out.extend_from_slice(&info.subject);
    out.extend_from_slice(b", ");
    let split = ident::split_ident_line(&info.commit.author);
    let date_text = split
        .and_then(|split| {
            let date = std::str::from_utf8(split.date?).ok()?.parse::<i64>().ok()?;
            Some(date::show_short(date, ident_tz(split.tz?)))
        })
        .unwrap_or_default();
    out.extend_from_slice(date_text.as_bytes());
    out.push(b')');
    Ok(())
}

/// Upstream `sequencer_format_revert_message`.
pub(crate) fn format_revert_message(
    session: &mut Session<'_, '_>,
    info: &ReplayCommit,
    parent: Option<&ReplayCommit>,
    use_reference: bool,
) -> SResult<()> {
    let mut message = Vec::new();
    if use_reference {
        let line = stripspace::comment(b"*** SAY WHY WE ARE REVERTING ON THE TITLE LINE ***", &session.comment_line);
        message.extend_from_slice(&line);
    } else if let Some(rest) = info.subject.strip_prefix(b"Revert \"")
        && !rest.starts_with(b"Revert \"")
    {
        message.extend_from_slice(b"Reapply \"");
        message.extend_from_slice(rest);
        message.extend_from_slice(b"\n");
    } else {
        message.extend_from_slice(b"Revert \"");
        message.extend_from_slice(&info.subject);
        message.extend_from_slice(b"\"\n");
    }
    message.extend_from_slice(b"\nThis reverts commit ");
    refer_to_commit(session, &info.oid, use_reference, &mut message)?;
    if info.commit.parents.len() > 1
        && let Some(parent) = parent
    {
        message.extend_from_slice(b", reversing\nchanges made to ");
        refer_to_commit(session, &parent.oid, use_reference, &mut message)?;
    }
    message.extend_from_slice(b".\n");
    session.message = message;
    Ok(())
}

/// Upstream `append_conflicts_hint`.
pub(crate) fn append_conflicts_hint(
    session: &mut Session<'_, '_>,
    cleanup: CleanupMode,
) -> SResult<()> {
    let mut message = std::mem::take(&mut session.message);
    if cleanup == CleanupMode::Scissors {
        message.push(b'\n');
        commit::append_cut_line(&mut message, &session.comment_line);
        message.extend_from_slice(&session.comment_line);
    }
    message.push(b'\n');
    message.extend_from_slice(&stripspace::comment(b"Conflicts:\n", &session.comment_line));
    let mut seen: Option<Vec<u8>> = None;
    for entry in session.index.entries() {
        if entry.stage == crate::index::Stage::Merged {
            continue;
        }
        if seen.as_deref() == Some(entry.path.as_slice()) {
            continue;
        }
        seen = Some(entry.path.clone());
        let mut line = b"\t".to_vec();
        line.extend_from_slice(&entry.path);
        line.push(b'\n');
        message.extend_from_slice(&stripspace::comment(&line, &session.comment_line));
    }
    session.message = message;
    Ok(())
}

pub(crate) fn write_merge_msg(session: &mut Session<'_, '_>) -> SResult<()> {
    let path = session.repository.git_dir.join("MERGE_MSG");
    let message = std::mem::take(&mut session.message);
    let result = super::write_atomic(&path, &message);
    session.message = message;
    result
}
