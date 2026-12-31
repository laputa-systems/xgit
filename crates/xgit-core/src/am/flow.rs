//! The state machine of `git am`: setup, applying patches, resuming, skipping and aborting.

use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

use crate::advice::Topic;
use crate::hooks;
use crate::oid::Oid;

use super::mail::{self, PatchFormat};
use super::patch;
use super::state;
use super::{
    EmptyAction, Resume, Scissors, Session, Signoff, path_bytes,
};
use crate::{Error, Result};

pub fn dispatch(session: &mut Session<'_>, resume: Resume) -> Result<u8> {
    match resume {
        Resume::False => run(session, false),
        Resume::Apply => run(session, true),
        Resume::Resolved => resolve(session, false).map(|_| 0),
        Resume::AllowEmpty => resolve(session, true).map(|_| 0),
        Resume::Skip => skip(session).map(|_| 0),
        Resume::Abort => abort(session).map(|_| 0),
        Resume::Quit => {
            session.git.rerere_clear(session.stderr);
            state::remove_directory(&session.state.dir);
            Ok(0)
        }
        Resume::ShowPatchRaw => show_patch(session, false),
        Resume::ShowPatchDiff => show_patch(session, true),
    }
}

pub fn setup(session: &mut Session<'_>, paths: Vec<Vec<u8>>) -> Result<()> {
    let format = if session.patch_format == PatchFormat::Unknown {
        mail::detect(&paths, false)?
    } else {
        session.patch_format
    };
    if format == PatchFormat::Unknown {
        let _ = session.stderr.write_all(b"Patch format detection failed.\n");
        return Err(Error::Status(128));
    }
    let dir = session.state.dir.clone();
    if let Err(error) = std::fs::create_dir(&dir)
        && error.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(Error::io("failed to create directory", &dir, &error));
    }
    session.git.delete_ref(b"REBASE_HEAD", b"am");
    let keep_cr = match session.keep_cr {
        Some(value) => value,
        None => session.config.flag("am.keepcr")?.unwrap_or(false),
    };
    let count = match mail::split_mail(
        format,
        &dir,
        session.state.prec,
        keep_cr,
        &paths,
        session.stdin,
    ) {
        Ok(count) => count,
        Err(error) => {
            let failure = match error {
                Error::Failed { message, .. } => Some(message),
                Error::Fatal(message) => Some(message),
                _ => None,
            };
            state::remove_directory(&dir);
            if let Some(message) = failure {
                let mut line = b"error: ".to_vec();
                line.extend_from_slice(&message);
                line.push(b'\n');
                let _ = session.stderr.write_all(&line);
            }
            return Err(Error::Fatal(b"Failed to split patches.".to_vec()));
        }
    };
    session.state.cur = 1;
    session.state.last = count;
    state::write_bool(&dir, "threeway", session.state.threeway)?;
    state::write_bool(&dir, "quiet", session.state.quiet)?;
    state::write_bool(&dir, "sign", session.state.signoff != Signoff::False)?;
    state::write_bool(&dir, "utf8", session.state.utf8)?;
    if let Some(value) = session.state.rerere_autoupdate {
        state::write_bool(&dir, "rerere-autoupdate", value)?;
    }
    let keep = match session.state.keep {
        super::Keep::False => "f",
        super::Keep::True => "t",
        super::Keep::NonPatch => "b",
    };
    state::write_state_text(&dir, "keep", keep.as_bytes())?;
    state::write_bool(&dir, "messageid", session.state.message_id)?;
    let scissors = match session.state.scissors {
        Scissors::Unset => "",
        Scissors::False => "f",
        Scissors::True => "t",
    };
    state::write_state_text(&dir, "scissors", scissors.as_bytes())?;
    let quoted_cr = match session.state.quoted_cr {
        None => "",
        Some(crate::mailinfo::QuotedCr::Nowarn) => "nowarn",
        Some(crate::mailinfo::QuotedCr::Warn) => "warn",
        Some(crate::mailinfo::QuotedCr::Strip) => "strip",
    };
    state::write_state_text(&dir, "quoted-cr", quoted_cr.as_bytes())?;
    let apply_opt = state::quote_argv(&session.state.apply_opts);
    state::write_state_text(&dir, "apply-opt", &apply_opt)?;
    state::write_state_text(&dir, "applying", b"")?;
    match session.git.resolve(b"HEAD")? {
        Some(oid) => {
            state::write_state_text(&dir, "abort-safety", oid.to_string().as_bytes())?;
            session.git.write_orig_head(oid, b"am")?;
        }
        None => {
            state::write_state_text(&dir, "abort-safety", b"")?;
            session.git.delete_orig_head();
        }
    }
    state::write_count(&dir, "next", session.state.cur)?;
    state::write_count(&dir, "last", session.state.last)?;
    Ok(())
}

fn reload(session: &mut Session<'_>) -> Result<()> {
    let dir = session.state.dir.clone();
    super::load_state(&dir, session.repository.format.hash, &mut session.state)
}

fn next_patch(session: &mut Session<'_>) -> Result<()> {
    session.state.author_name = None;
    session.state.author_email = None;
    session.state.author_date = None;
    session.state.msg = None;
    state::unlink(&session.state_path("author-script"));
    state::unlink(&session.state_path("final-commit"));
    session.state.orig_commit = None;
    state::unlink(&session.state_path("original-commit"));
    session.git.delete_ref(b"REBASE_HEAD", b"am");
    let head = match session.git.resolve(b"HEAD")? {
        Some(oid) => oid.to_string().into_bytes(),
        None => Vec::new(),
    };
    let dir = session.state.dir.clone();
    state::write_state_text(&dir, "abort-safety", &head)?;
    session.state.cur += 1;
    state::write_count(&dir, "next", session.state.cur)
}

fn advance(session: &mut Session<'_>, resume: bool) -> Result<()> {
    next_patch(session)?;
    if resume {
        reload(session)?;
    }
    Ok(())
}

fn validate_resume_state(session: &mut Session<'_>) -> Result<()> {
    if session.state.msg.is_none() {
        let path = session.state_path("final-commit");
        let mut message = b"cannot resume: ".to_vec();
        message.extend_from_slice(path.as_os_str().as_bytes());
        message.extend_from_slice(b" does not exist.");
        return Err(Error::Fatal(message));
    }
    if session.state.author_name.is_none()
        || session.state.author_email.is_none()
        || session.state.author_date.is_none()
    {
        let path = session.state_path("author-script");
        let mut message = b"cannot resume: ".to_vec();
        message.extend_from_slice(path.as_os_str().as_bytes());
        message.extend_from_slice(b" does not exist.");
        return Err(Error::Fatal(message));
    }
    Ok(())
}

pub fn die_user_resolve(session: &mut Session<'_>) -> Result<()> {
    if let Some(text) = session.resolvemsg.clone() {
        session.advice.give(Topic::MergeConflict, &text, session.odb.notices());
        session.flush_notices();
        return Err(Error::Status(128));
    }
    let cmdline: &[u8] = if session.interactive { b"git am -i" } else { b"git am" };
    let mut text = b"When you have resolved this problem, run \"".to_vec();
    text.extend_from_slice(cmdline);
    text.extend_from_slice(b" --continue\".\nIf you prefer to skip this patch, run \"");
    text.extend_from_slice(cmdline);
    text.extend_from_slice(b" --skip\" instead.\n");
    if session.advice.is_enabled(Topic::AmWorkDir)
        && state::is_empty_or_missing(&session.state_path("patch"))
    {
        let index_path = session.git.index_path();
        let index = session.git.load_index(&index_path)?;
        let head_tree = session.git.head_tree()?;
        if session.git.index_changes(&index, &head_tree)?.is_empty() {
            text.extend_from_slice(b"To record the empty patch as an empty commit, run \"");
            text.extend_from_slice(cmdline);
            text.extend_from_slice(b" --allow-empty\".\n");
        }
    }
    text.extend_from_slice(b"To restore the original branch and stop patching, run \"");
    text.extend_from_slice(cmdline);
    text.extend_from_slice(b" --abort\".");
    session.advice.give(Topic::MergeConflict, &text, session.odb.notices());
    session.flush_notices();
    Err(Error::Status(128))
}

pub fn run(session: &mut Session<'_>, mut resume: bool) -> Result<u8> {
    state::unlink(&session.state_path("dirtyindex"));
    let index_path = session.git.index_path();
    let mut index = session.git.load_index(&index_path)?;
    session.git.refresh_index(&index_path, &mut index)?;
    let head_tree = session.git.head_tree()?;
    let dirty = session.git.index_changes(&index, &head_tree)?;
    if !dirty.is_empty() {
        let dir = session.state.dir.clone();
        state::write_bool(&dir, "dirtyindex", true)?;
        let mut joined = Vec::new();
        for (at, path) in dirty.iter().enumerate() {
            if at > 0 {
                joined.push(b' ');
            }
            joined.extend_from_slice(path);
        }
        let mut message = b"Dirty index: cannot apply patches (dirty: ".to_vec();
        message.extend_from_slice(&joined);
        message.push(b')');
        return Err(Error::Fatal(message));
    }
    while session.state.cur <= session.state.last {
        let mail_path = session.state_path(&session.msgnum());
        if !state::exists(&mail_path) {
            advance(session, resume)?;
            resume = false;
            continue;
        }
        if resume {
            validate_resume_state(session)?;
        } else {
            let skip = patch::parse_mail(session, &mail_path)?;
            if skip {
                advance(session, resume)?;
                resume = false;
                continue;
            }
            if session.state.signoff != Signoff::False {
                session.append_signoff()?;
            }
            let dir = session.state.dir.clone();
            let name = session.state.author_name.clone().unwrap_or_default();
            let email = session.state.author_email.clone().unwrap_or_default();
            let date = session.state.author_date.clone().unwrap_or_default();
            state::write_author_script(&dir, &name, &email, &date)?;
            state::write_text(&dir, "final-commit", session.state.msg.as_deref().unwrap_or(b""))?;
        }
        if session.interactive && patch::interactive(session)? {
            advance(session, resume)?;
            resume = false;
            continue;
        }
        let mut to_keep = false;
        if state::is_empty_or_missing(&session.state_path("patch")) {
            let subject = patch::first_line(session.state.msg.as_deref().unwrap_or(b"")).to_vec();
            match session.empty_type {
                EmptyAction::Drop => {
                    let mut line = b"Skipping: ".to_vec();
                    line.extend_from_slice(&subject);
                    session.say_out_line(&line);
                    advance(session, resume)?;
                    resume = false;
                    continue;
                }
                EmptyAction::Keep => {
                    to_keep = true;
                    let mut line = b"Creating an empty commit: ".to_vec();
                    line.extend_from_slice(&subject);
                    session.say_out_line(&line);
                }
                EmptyAction::Stop => {
                    session.out_line(b"Patch is empty.");
                    die_user_resolve(session)?;
                }
            }
        }
        if !session.no_verify {
            let final_commit = session.state_path("final-commit");
            let arguments = [OsString::from_vec(path_bytes(&final_commit).to_vec())];
            let status = patch::run_hook(session, "applypatch-msg", &arguments, None, hooks::FORCE_SERIAL)?;
            if status != 0 {
                return Ok(1);
            }
            match std::fs::read(&final_commit) {
                Ok(data) => session.state.msg = Some(data),
                Err(_) => {
                    let mut message = b"'".to_vec();
                    message.extend_from_slice(path_bytes(&final_commit));
                    message.extend_from_slice(b"' was deleted by the applypatch-msg hook");
                    return Err(Error::Fatal(message));
                }
            }
        }
        if !to_keep {
            let subject = patch::first_line(session.state.msg.as_deref().unwrap_or(b"")).to_vec();
            let mut applying = b"Applying: ".to_vec();
            applying.extend_from_slice(&subject);
            session.say_out_line(&applying);
            let mut apply_status = patch::apply_patch(session, None)?;
            if apply_status != 0 && session.state.threeway {
                let patch_index = session.state_path("patch-merge-index");
                if patch::fall_back_threeway(session, &patch_index)? {
                    apply_status = 0;
                    let index = session.git.load_index(&index_path)?;
                    let head_tree = session.git.head_tree()?;
                    if session.git.index_changes(&index, &head_tree)?.is_empty() {
                        session.say_out_line(b"No changes -- Patch already applied.");
                        advance(session, resume)?;
                        resume = false;
                        continue;
                    }
                } else {
                    apply_status = 1;
                }
            }
            if apply_status != 0 {
                let mut line = b"Patch failed at ".to_vec();
                line.extend_from_slice(session.msgnum().as_bytes());
                line.push(b' ');
                line.extend_from_slice(&subject);
                session.out_line(&line);
                if session.advice.is_enabled(Topic::AmWorkDir) {
                    session.advice.give(
                        Topic::AmWorkDir,
                        b"Use 'git am --show-current-patch=diff' to see the failed patch",
                        session.odb.notices(),
                    );
                    session.flush_notices();
                }
                die_user_resolve(session)?;
            }
        }
        patch::do_commit(session)?;
        advance(session, resume)?;
        resume = false;
    }
    if !session.state.rebasing {
        state::remove_directory(&session.state.dir);
    }
    Ok(0)
}

pub fn resolve(session: &mut Session<'_>, allow_empty: bool) -> Result<()> {
    validate_resume_state(session)?;
    let subject = patch::first_line(session.state.msg.as_deref().unwrap_or(b"")).to_vec();
    let mut applying = b"Applying: ".to_vec();
    applying.extend_from_slice(&subject);
    session.say_out_line(&applying);
    let index_path = session.git.index_path();
    let index = session.git.load_index(&index_path)?;
    let head_tree = session.git.head_tree()?;
    let changes = session.git.index_changes(&index, &head_tree)?;
    if changes.is_empty() {
        if allow_empty && state::is_empty_or_missing(&session.state_path("patch")) {
            session.out_line(b"No changes - recorded it as an empty commit.");
        } else {
            session.out_line(
                b"No changes - did you forget to use 'git add'?\n\
If there is nothing left to stage, chances are that something else\n\
already introduced the same changes; you might want to skip this patch.",
            );
            die_user_resolve(session)?;
        }
    }
    if index.entries().iter().any(|entry| entry.stage != crate::index::Stage::Merged) {
        session.out_line(
            b"You still have unmerged paths in your index.\n\
You should 'git add' each file with resolved conflicts to mark them as such.\n\
You might run `git rm` on a file to accept \"deleted by them\" for it.",
        );
        die_user_resolve(session)?;
    }
    if session.interactive {
        patch::write_index_patch(session)?;
        if patch::interactive(session)? {
            next_patch(session)?;
            reload(session)?;
            return run(session, false).map(|_| ());
        }
    }
    let _ = index;
    patch::rerere_resolved(session)?;
    patch::do_commit(session)?;
    next_patch(session)?;
    reload(session)?;
    run(session, false).map(|_| ())
}

pub fn skip(session: &mut Session<'_>) -> Result<()> {
    session.git.rerere_clear(session.stderr);
    let tree = match session.git.resolve(b"HEAD")? {
        Some(oid) => session.git.tree_of_indirect(&oid)?,
        None => session.git.empty_tree()?,
    };
    if session.git.clean_index(tree, tree).is_err() {
        return Err(Error::Fatal(b"failed to clean index".to_vec()));
    }
    next_patch(session)?;
    reload(session)?;
    run(session, false).map(|_| ())
}

fn safe_to_abort(session: &mut Session<'_>) -> Result<bool> {
    if state::exists(&session.state_path("dirtyindex")) {
        return Ok(false);
    }
    let hash = session.repository.format.hash;
    let abort_safety = match state::read_trimmed(&session.state.dir, "abort-safety")? {
        Some(text) if !text.is_empty() => {
            let target = session.state_path("abort-safety");
            Oid::from_hex(hash, &text).ok_or_else(|| {
                let mut message = b"could not parse ".to_vec();
                message.extend_from_slice(path_bytes(&target));
                Error::Fatal(message)
            })?
        }
        _ => Oid::null(hash),
    };
    let head = session.git.resolve(b"HEAD")?.unwrap_or_else(|| Oid::null(hash));
    if head == abort_safety {
        return Ok(true);
    }
    let _ = session.stderr.write_all(
        b"warning: You seem to have moved HEAD since the last 'am' failure.\n\
Not rewinding to ORIG_HEAD\n",
    );
    Ok(false)
}

pub fn abort(session: &mut Session<'_>) -> Result<()> {
    if !safe_to_abort(session)? {
        state::remove_directory(&session.state.dir);
        return Ok(());
    }
    session.git.rerere_clear(session.stderr);
    let head_symbolic = match session.git.refs.read(b"HEAD")? {
        Some(crate::refs::Target::Symbolic(name)) => Some(name),
        _ => None,
    };
    let curr_head = session.git.resolve(b"HEAD")?;
    let orig_head = session.git.resolve(b"ORIG_HEAD")?;
    let hash = session.repository.format.hash;
    let curr_tree = match curr_head {
        Some(oid) => session.git.tree_of_indirect(&oid)?,
        None => session.git.empty_tree()?,
    };
    let orig_tree = match orig_head {
        Some(oid) => session.git.tree_of_indirect(&oid)?,
        None => session.git.empty_tree()?,
    };
    if session.git.clean_index(curr_tree, orig_tree).is_err() {
        return Err(Error::Fatal(b"failed to clean index".to_vec()));
    }
    if let Some(orig) = orig_head {
        session.git.update_head(orig, curr_head, b"am --abort")?;
    } else if let Some(branch) = head_symbolic {
        session.git.delete_ref(&branch, b"am --abort");
    }
    let _ = hash;
    state::remove_directory(&session.state.dir);
    Ok(())
}

fn show_patch(session: &mut Session<'_>, diff: bool) -> Result<u8> {
    if let Some(oid) = session.state.orig_commit {
        let mut message = b"git am --rebasing: showing ".to_vec();
        message.extend_from_slice(oid.to_string().as_bytes());
        return Err(Error::unsupported(message));
    }
    let path = if diff {
        session.state_path("patch")
    } else {
        session.state_path(&session.msgnum())
    };
    let data = std::fs::read(&path).map_err(|error| Error::io("failed to read", &path, &error))?;
    session
        .stdout
        .write_all(&data)
        .map_err(|error| Error::fatal(format!("write failure: {}", crate::error::errno_text(&error))))?;
    Ok(0)
}

pub fn interactive_prompt(session: &mut Session<'_>) -> Result<Option<bool>> {
    session.out_line(b"Commit Body is:");
    session.out_line(b"--------------------------");
    {
        let msg = session.state.msg.clone().unwrap_or_default();
        let _ = session.stdout.write_all(&msg);
        if !msg.ends_with(b"\n") {
            let _ = session.stdout.write_all(b"\n");
        }
    }
    session.out_line(b"--------------------------");
    loop {
        let prompt = b"Apply? [y]es/[n]o/[e]dit/[v]iew patch/[a]ccept all: ";
        let _ = session.stdout.write_all(prompt);
        let _ = session.stdout.flush();
        let mut reply = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            match session.stdin.read(&mut byte) {
                Ok(0) => {
                    if reply.is_empty() {
                        return Err(Error::Fatal(b"unable to read from stdin; aborting".to_vec()));
                    }
                    break;
                }
                Ok(_) => {
                    if byte[0] == b'\n' {
                        break;
                    }
                    reply.push(byte[0]);
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(Error::fatal(format!(
                        "could not read from stdin: {}",
                        crate::error::errno_text(&error)
                    )));
                }
            }
        }
        let first = reply.first().copied().unwrap_or(0);
        match first {
            b'y' | b'Y' => return Ok(Some(false)),
            b'a' | b'A' => {
                session.interactive = false;
                return Ok(Some(false));
            }
            b'n' | b'N' => return Ok(Some(true)),
            b'e' | b'E' => {
                let path = session.state_path("final-commit");
                crate::editor::launch(session.environment, session.config, &path, &[])?;
                if let Ok(data) = std::fs::read(&path) {
                    session.state.msg = Some(data);
                }
            }
            b'v' | b'V' => {
                let path = session.state_path("patch");
                if let Ok(data) = std::fs::read(&path) {
                    let _ = session.stdout.write_all(&data);
                }
            }
            _ => {}
        }
    }
}

impl Session<'_> {
    pub fn flush_notices(&mut self) {
        let _ = self.odb.notices().write_to(self.stderr);
    }
}
