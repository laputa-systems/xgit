//! Parsing one patch mail, applying it and committing the result for `git am`.

use std::ffi::{OsStr, OsString};
use std::num::NonZeroU32;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::Path;

use crate::attributes::{Attributes, Sources};
use crate::cache_tree::{self, Answer, WriteFlags};
use crate::diff::{self, DiffEnv, Options as DiffOptions};
use crate::diff_lib::{self, DiffIndexOptions};
use crate::hooks::{self, Hooks, Place, RunOptions};
use crate::mailinfo::{self, Options as MailinfoOptions, QuotedCr};
use crate::stripspace;
use crate::{Error, Result};

use super::git::ApplyOverride;
use super::{Keep, Scissors, Session, path_bytes, state};

pub fn first_line(msg: &[u8]) -> &[u8] {
    match msg.iter().position(|&byte| byte == b'\n') {
        Some(at) => &msg[..at],
        None => msg,
    }
}

pub fn run_hook(
    session: &mut Session<'_>,
    event: &str,
    arguments: &[OsString],
    stdin: Option<&Path>,
    jobs: Option<NonZeroU32>,
) -> Result<i32> {
    let place = Place {
        repository: Some(session.repository),
        directory: session.directory,
        prefix: OsString::from_vec(session.prefix.to_vec()),
    };
    let advises = hooks::advises(session.config)?;
    let _ = session.stdout.flush();
    let status = {
        let hooks = Hooks::load(
            place,
            session.config,
            session.environment,
            advises,
            session.odb.notices(),
        )?;
        let options = RunOptions { arguments, stdin, jobs, is_required: false };
        hooks.run(OsStr::new(event), &options)?
    };
    session.flush_notices();
    Ok(status)
}

pub fn parse_mail(session: &mut Session<'_>, mail_path: &Path) -> Result<bool> {
    let mut options = MailinfoOptions::default();
    if session.state.utf8 {
        let encoding = session
            .config
            .string("i18n.commitencoding")?
            .map(<[u8]>::to_vec)
            .unwrap_or_else(|| b"UTF-8".to_vec());
        options.metainfo_charset = Some(encoding);
    }
    match session.state.keep {
        Keep::False => {}
        Keep::True => options.keep_subject = true,
        Keep::NonPatch => options.keep_non_patch_brackets_in_subject = true,
    }
    if session.state.message_id {
        options.add_message_id = true;
    }
    if let Some(flag) = session.config.flag("mailinfo.scissors")? {
        options.use_scissors = flag;
    }
    if let Some(action) = session.config.string("mailinfo.quotedcr")? {
        match QuotedCr::parse(action) {
            Some(parsed) => options.quoted_cr = parsed,
            None => {
                let mut message = b"bad action '".to_vec();
                message.extend_from_slice(action);
                message.extend_from_slice(b"' for 'mailinfo.quotedCr'");
                return Err(error_message(message));
            }
        }
    }
    match session.state.scissors {
        Scissors::Unset => {}
        Scissors::True => options.use_scissors = true,
        Scissors::False => options.use_scissors = false,
    }
    if let Some(action) = session.state.quoted_cr {
        options.quoted_cr = action;
    }
    let input = std::fs::read(mail_path).map_err(|error| Error::io("could not read", mail_path, &error))?;
    let patch_path = session.state_path("patch");
    let outcome = mailinfo::run(&input, &options, path_bytes(&patch_path));
    let dir = session.state.dir.clone();
    state::write_text(&dir, "msg", &outcome.log_message)?;
    state::write_text(&dir, "patch", &outcome.patch)?;
    state::write_text(&dir, "info", &outcome.info)?;
    let _ = session.stderr.write_all(&outcome.diagnostics);
    if outcome.status != 0 {
        return Err(Error::Fatal(b"could not parse patch".to_vec()));
    }
    if super::mail::is_format_flowed(&input) {
        let _ = session.stderr.write_all(
            b"warning: Patch sent with format=flowed; space at the end of lines might be lost.\n",
        );
    }
    let mut msg: Vec<u8> = Vec::new();
    let mut author_name: Vec<u8> = Vec::new();
    let mut author_email: Vec<u8> = Vec::new();
    let mut author_date: Vec<u8> = Vec::new();
    for line in outcome.info.split(|&byte| byte == b'\n') {
        if let Some(value) = line.strip_prefix(b"Subject: ") {
            if !msg.is_empty() {
                msg.push(b'\n');
            }
            msg.extend_from_slice(value);
        } else if let Some(value) = line.strip_prefix(b"Author: ") {
            author_name.extend_from_slice(value);
        } else if let Some(value) = line.strip_prefix(b"Email: ") {
            author_email.extend_from_slice(value);
        } else if let Some(value) = line.strip_prefix(b"Date: ") {
            author_date.extend_from_slice(value);
        }
    }
    if author_name == b"Mail System Internal Data" {
        return Ok(true);
    }
    msg.extend_from_slice(b"\n\n");
    msg.extend_from_slice(&outcome.log_message);
    let msg = stripspace::strip(&msg, None);
    session.state.author_name = Some(author_name);
    session.state.author_email = Some(author_email);
    session.state.author_date = Some(author_date);
    session.state.msg = Some(msg);
    Ok(false)
}

fn error_message(message: Vec<u8>) -> Error {
    Error::Failed { message, status: 1 }
}

pub fn apply_patch(session: &mut Session<'_>, index_file: Option<&Path>) -> Result<u8> {
    let patch_path = session.state_path("patch");
    let tokens = session.state.apply_opts.clone();
    let override_ = if index_file.is_some() {
        ApplyOverride { cached: true, ..ApplyOverride::default() }
    } else {
        ApplyOverride {
            index: true,
            verbosity: if session.state.threeway { Some(-1) } else { None },
            ..ApplyOverride::default()
        }
    };
    let result = {
        let Session { git, stdout, stderr, .. } = session;
        git.apply(
            &tokens,
            path_bytes(&patch_path),
            index_file,
            override_,
            &mut **stdout,
            &mut **stderr,
        )
    };
    session.flush_notices();
    result
}

pub fn fall_back_threeway(session: &mut Session<'_>, index_path: &Path) -> Result<bool> {
    let patch_path = session.state_path("patch");
    let tokens = session.state.apply_opts.clone();
    let patch_bytes = path_bytes(&patch_path).to_vec();
    let index_bytes = path_bytes(index_path).to_vec();
    let head_tree = session.git.head_tree()?;
    let fake = ApplyOverride {
        fake_ancestor: Some(index_bytes),
        ..ApplyOverride::default()
    };
    let status = {
        let Session { git, stdout, stderr, .. } = session;
        git.apply(&tokens, &patch_bytes, None, fake, &mut **stdout, &mut **stderr)
    };
    session.flush_notices();
    if status? != 0 {
        return error_false(session, b"could not build fake ancestor");
    }
    let base_tree = {
        let mut index = session.git.load_index(index_path)?;
        match cache_tree::write_tree(
            &mut index,
            session.odb,
            &session.git.writer,
            WriteFlags::default(),
            None,
        )? {
            Answer::Tree(oid) => oid,
            _ => {
                session.err_line(b"error: Repository lacks necessary blobs to fall back on 3-way merge.");
                return Ok(false);
            }
        }
    };
    session.say_out_line(b"Using index info to reconstruct a base tree...");
    let status = {
        let apply_override = ApplyOverride { cached: true, ..ApplyOverride::default() };
        let Session { git, stdout, stderr, .. } = session;
        git.apply(
            &tokens,
            &patch_bytes,
            Some(index_path),
            apply_override,
            &mut **stdout,
            &mut **stderr,
        )
    }?;
    if status != 0 {
        session.err_line(b"error: Did you hand edit your patch?\nIt does not apply to blobs recorded in its index.");
        return Ok(false);
    }
    let their_tree = {
        let mut index = session.git.load_index(index_path)?;
        match cache_tree::write_tree(
            &mut index,
            session.odb,
            &session.git.writer,
            WriteFlags::default(),
            None,
        )? {
            Answer::Tree(oid) => oid,
            _ => {
                session.err_line(b"error: could not write tree");
                return Ok(false);
            }
        }
    };
    session.say_out_line(b"Falling back to patching base and 3-way merge...");
    let branch2 = first_line(session.state.msg.as_deref().unwrap_or(b"")).to_vec();
    let quiet = session.state.quiet;
    let merged = {
        let git = &session.git;
        git.merge_trees(base_tree, head_tree, their_tree, &branch2, quiet)
    };
    let output = match merged {
        Ok(output) => output,
        Err(error @ Error::Unsupported(_)) => return Err(error),
        Err(_) => {
            session.err_line(b"error: Failed to merge in the changes.");
            return Ok(false);
        }
    };
    let result_tree = match output.tree {
        Some(tree) => tree,
        None => {
            session.err_line(b"error: Failed to merge in the changes.");
            return Ok(false);
        }
    };
    let real_index = session.git.index_path();
    let merge_result = session.git.merged_into_worktree(head_tree, result_tree, &output, &real_index);
    merge_result?;
    if !output.clean {
        let mut index = session.git.load_index(&real_index)?;
        let autoupdate = session.state.rerere_autoupdate;
        rerere(session, &mut index, autoupdate)?;
        session.err_line(b"error: Failed to merge in the changes.");
        return Ok(false);
    }
    Ok(true)
}

fn error_false(session: &mut Session<'_>, text: &[u8]) -> Result<bool> {
    let mut line = b"error: ".to_vec();
    line.extend_from_slice(text);
    session.err_line(&line);
    Ok(false)
}

fn rerere(session: &mut Session<'_>, index: &mut crate::index::Index, autoupdate: Option<bool>) -> Result<()> {
    let Session { git, stderr, .. } = session;
    git.rerere(index, autoupdate, &mut **stderr)
}

pub fn rerere_resolved(session: &mut Session<'_>) -> Result<()> {
    let path = session.git.index_path();
    let mut index = session.git.load_index(&path)?;
    rerere(session, &mut index, None)
}

pub fn do_commit(session: &mut Session<'_>) -> Result<()> {
    if !session.no_verify {
        let status = run_hook(session, "pre-applypatch", &[], None, None)?;
        if status != 0 {
            return Err(Error::Status(1));
        }
    }
    let index_path = session.git.index_path();
    let tree = {
        let mut index = session.git.load_index(&index_path)?;
        session.git.write_tree(&mut index)?
    };
    let parent = session.git.head_commit()?;
    if parent.is_none() {
        session.say_err_line(b"applying to an empty history");
    }
    let name = session.state.author_name.clone().unwrap_or_default();
    let email = session.state.author_email.clone().unwrap_or_default();
    let date = session.state.author_date.clone().unwrap_or_default();
    let author_date = if session.ignore_date { None } else { Some(date.as_slice()) };
    let author = super::git::author_ident(
        &session.ident_settings,
        session.environment,
        &name,
        &email,
        author_date,
    )?;
    let committer = if session.committer_date_is_author_date {
        if session.ignore_date {
            super::git::ident_now(&session.ident_settings, session.environment)?
        } else {
            super::git::committer_with_author_date(
                &session.ident_settings,
                session.environment,
                Some(&date),
            )?
        }
    } else {
        super::git::ident_now(&session.ident_settings, session.environment)?
    };
    let msg = session.state.msg.clone().unwrap_or_default();
    let commit = {
        let Session { git, stderr, .. } = session;
        git.write_commit_object(tree, parent, &author, &committer, &msg, &mut **stderr)?
    };
    let reflog_action = session
        .environment
        .get("GIT_REFLOG_ACTION")
        .map(OsStr::as_bytes)
        .unwrap_or(b"am")
        .to_vec();
    let mut reflog = reflog_action;
    reflog.extend_from_slice(b": ");
    reflog.extend_from_slice(first_line(&msg));
    reflog.push(b'\n');
    session.git.update_head(commit, parent, &reflog)?;
    let _ = run_hook(session, "post-applypatch", &[], None, None)?;
    Ok(())
}

pub fn interactive(session: &mut Session<'_>) -> Result<bool> {
    let Some(skip) = super::flow::interactive_prompt(session)? else { return Ok(false) };
    Ok(skip)
}

pub fn write_index_patch(session: &mut Session<'_>) -> Result<()> {
    let index_path = session.git.index_path();
    let index = session.git.load_index(&index_path)?;
    let head_tree = session.git.head_tree()?;
    let quote_path = session.config.flag("core.quotepath")?.unwrap_or(true);
    let attributes = Attributes::load(
        session.environment,
        session.config,
        session.repository.work_tree.as_deref(),
        Some(session.repository.common_dir.as_path()),
    )?;
    let diff_env = DiffEnv {
        odb: session.odb,
        config: session.config,
        attributes: Some(&attributes),
        sources: Sources {
            repository: Some(session.repository),
            odb: Some(session.odb),
            index: Some(&index),
        },
        quote_path,
        ellipsis: false,
    };
    let mut options = DiffOptions::new();
    options.output_format = diff::DIFF_FORMAT_PATCH;
    options.finalize(session.repository.format.hash, session.config)?;
    let flags = DiffIndexOptions { cached: true, ..DiffIndexOptions::default() };
    let mut out = Vec::new();
    diff_lib::run_diff_index(
        session.repository,
        session.environment,
        session.odb,
        &index,
        &head_tree,
        b"HEAD",
        &flags,
        &mut options,
        &diff_env,
        &mut out,
    )?;
    let dir = session.state.dir.clone();
    state::write_text(&dir, "patch", &out)
}

