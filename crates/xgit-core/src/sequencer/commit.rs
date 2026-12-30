//! Creating replay commits, both in process and through the commit rules upstream's
//! `run_git_commit` asks for.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::cache_tree::{self, Answer, WriteFlags};
use crate::commit::{self, CleanupMode, SummaryFlags, TemplateContext};
use crate::commit_object::{self, Commit};
use crate::editor;
use crate::environment::Environment;
use crate::hooks::{self, Hooks, Place, RunOptions};
use crate::ident::{self, IdentFlags, IdentSettings};
use crate::index::{Stage, Worktree};
use crate::object::ObjectKind;
use crate::odb::Notices;
use crate::oid::Oid;
use crate::refs::{LogPolicy, NewValue, OldValue, RefUpdate, Resolution, SymbolicPolicy};
use crate::stripspace;
use crate::wt_status::Status as TemplateStatus;
use crate::{Error, Result};

use super::state::{delete_ref, ref_exists, resolve_head, seq_dir, todo_path};
use super::{Failure, SResult, Session};

pub(crate) const ALLOW_EMPTY: u32 = 1 << 0;
pub(crate) const EDIT_MSG: u32 = 1 << 1;
pub(crate) const AMEND_MSG: u32 = 1 << 2;
pub(crate) const CLEANUP_MSG: u32 = 1 << 3;
pub(crate) const VERIFY_MSG: u32 = 1 << 4;
pub(crate) const CREATE_ROOT_COMMIT: u32 = 1 << 5;

/// The head commit's extra headers without any signature header, as an amend copy keeps them.
pub(crate) fn extra_headers_without_signatures(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut skip = false;
    for line in raw.split_inclusive(|&byte| byte == b'\n') {
        if line.first() == Some(&b' ') {
            if !skip {
                out.extend_from_slice(line);
            }
            continue;
        }
        let name_end = line.iter().position(|&byte| byte == b' ').unwrap_or(line.len());
        let name = &line[..name_end];
        skip = name == b"gpgsig" || name == b"gpgsig-sha256";
        if !skip {
            out.extend_from_slice(line);
        }
    }
    out
}

/// The current time as an identity date; one reading is shared by an author and a
/// committer whose dates are reset, as upstream's cached `ident_default_date`.
pub(crate) fn reset_date() -> Vec<u8> {
    crate::date::datestamp(crate::date::current_time())
}

/// The author identity with the date reset to `date`, as `--reset-author-date`/`--ignore-date`
/// asks.
pub(crate) fn author_with_date(
    environment: &Environment,
    settings: &IdentSettings,
    author: &[u8],
    date: &[u8],
) -> SResult<Vec<u8>> {
    let Some(split) = ident::split_ident_line(author) else {
        let mut text = b"invalid author identity '".to_vec();
        text.extend_from_slice(author);
        text.push(b'\'');
        return Err(Failure::Fatal(Error::Fatal(text)));
    };
    ident::fmt_ident(
        environment,
        settings,
        Some(split.name),
        Some(split.mail),
        ident::Role::Author,
        Some(date),
        IdentFlags::STRICT,
    )
    .map_err(|failure| Failure::Fatal(ident::report_failure(failure)))
}

fn committer_with_date(
    environment: &Environment,
    settings: &IdentSettings,
    date: &[u8],
) -> SResult<Vec<u8>> {
    ident::fmt_ident(
        environment,
        settings,
        environment.get("GIT_COMMITTER_NAME").map(OsStr::as_bytes),
        environment.get("GIT_COMMITTER_EMAIL").map(OsStr::as_bytes),
        ident::Role::Committer,
        Some(date),
        IdentFlags::STRICT,
    )
    .map_err(|failure| Failure::Fatal(ident::report_failure(failure)))
}

/// The committer identity with `--committer-date-is-author-date` applied.
pub(crate) fn committer_with_author_date(
    environment: &Environment,
    settings: &IdentSettings,
    author: &[u8],
) -> SResult<Vec<u8>> {
    let Some(split) = ident::split_ident_line(author) else {
        return Err(Failure::Fatal(Error::Fatal(format!(
            "invalid author identity '{}'",
            String::from_utf8_lossy(author)
        ).into_bytes())));
    };
    let (Some(author_date), Some(tz)) = (split.date, split.tz) else {
        return Err(Failure::Fatal(Error::Fatal(b"corrupt author: missing date information".to_vec())));
    };
    let mut date = b"@".to_vec();
    date.extend_from_slice(author_date);
    date.push(b' ');
    date.extend_from_slice(tz);
    committer_with_date(environment, settings, &date)
}

const EMPTY_CHERRY_PICK_ADVICE: &[u8] = b"The previous cherry-pick is now empty, possibly due to conflict resolution.\n\
If you wish to commit it anyway, use:\n\n    git commit --allow-empty\n\n";
const EMPTY_AMEND_ADVICE: &[u8] = b"You asked to amend the most recent commit, but doing so would make\n\
it empty. You can repeat your command with --allow-empty, or you can\n\
remove the commit entirely with \"git reset HEAD^\".\n";
const EMPTY_REBASE_PICK_ADVICE: &[u8] = b"Otherwise, please use 'git rebase --skip'\n";
const EMPTY_CHERRY_PICK_SINGLE: &[u8] = b"Otherwise, please use 'git cherry-pick --skip'\n";
const EMPTY_CHERRY_PICK_MULTI: &[u8] = b"and then use:\n\n    git cherry-pick --continue\n\n\
to resume cherry-picking the remaining commits.\nIf you wish to skip this commit, use:\n\n    git cherry-pick --skip\n\n";
const UTF8_COMMIT_WARNING: &[u8] = b"Warning: commit message did not conform to UTF-8.\n\
You may want to amend it after fixing the message, or set the config\n\
variable i18n.commitEncoding to the encoding your project uses.\n";

pub(crate) fn read_commit(session: &Session<'_, '_>, oid: &Oid) -> SResult<Commit> {
    let Some(object) = session.odb.read(oid).map_err(Error::from)? else {
        return Err(Failure::Fatal(Error::fatal(format!("could not parse commit {oid}"))));
    };
    if object.kind != ObjectKind::Commit {
        return Err(Failure::Fatal(Error::fatal(format!("could not parse commit {oid}"))));
    }
    Commit::parse(&object.data, session.hash).map_err(Failure::Fatal)
}

pub(crate) fn head_commit(session: &mut Session<'_, '_>) -> SResult<Option<(Oid, Commit)>> {
    let Some(oid) = resolve_head(session).map_err(Failure::Fatal)? else {
        return Ok(None);
    };
    match read_commit(session, &oid) {
        Ok(commit) => Ok(Some((oid, commit))),
        Err(Failure::Fatal(_)) => {
            session.error_line(b"could not parse HEAD commit")?;
            Err(Failure::Printed)
        }
        Err(Failure::Printed) => Err(Failure::Printed),
    }
}

pub(crate) fn index_differs_from_head(session: &mut Session<'_, '_>) -> SResult<bool> {
    let head = head_commit(session)?;
    let head_tree = match &head {
        Some((_, commit)) => {
            if commit.tree == super::merge::empty_tree_oid(session.hash).map_err(Failure::Fatal)? {
                super::merge::ensure_empty_tree(session)?
            } else {
                commit.tree
            }
        }
        None => super::merge::ensure_empty_tree(session)?,
    };
    let differs = index_differs_from_tree(session, &head_tree)?;
    Ok(differs)
}

fn index_differs_from_tree(session: &Session<'_, '_>, head_tree: &Oid) -> SResult<bool> {
    let changes = crate::diff_lib::index_changes_from_tree(session.odb, &session.index, head_tree, true)
        .map_err(Failure::Fatal)?;
    Ok(!changes.is_empty())
}

pub(crate) fn index_unchanged_against(session: &mut Session<'_, '_>, head_tree: &Oid) -> SResult<bool> {
    Ok(!index_differs_from_tree(session, head_tree)?)
}

pub(crate) fn index_is_unchanged(session: &mut Session<'_, '_>) -> SResult<bool> {
    let head_tree = match session.refs.resolve(b"HEAD").map_err(Failure::Fatal)? {
        crate::refs::Resolution::Found { oid, .. } => {
            let commit = read_commit(session, &oid)?;
            if commit.tree == super::merge::empty_tree_oid(session.hash).map_err(Failure::Fatal)? {
                super::merge::ensure_empty_tree(session)?
            } else {
                commit.tree
            }
        }
        crate::refs::Resolution::Dangling | crate::refs::Resolution::Missing => {
            let unborn = matches!(
                session.refs.read(b"HEAD").map_err(Failure::Fatal)?,
                Some(crate::refs::Target::Symbolic(name)) if name.starts_with(b"refs/heads/")
            );
            if !unborn {
                session.error_line(b"could not resolve HEAD commit")?;
                return Err(Failure::Printed);
            }
            super::merge::ensure_empty_tree(session)?
        }
        _ => {
            session.error_line(b"could not resolve HEAD commit")?;
            return Err(Failure::Printed);
        }
    };
    let differs = index_differs_from_tree(session, &head_tree)?;
    Ok(!differs)
}

fn write_index_tree(session: &mut Session<'_, '_>) -> SResult<Oid> {
    match cache_tree::write_tree(&mut session.index, session.odb, &session.writer, WriteFlags::default(), None)
        .map_err(Failure::Fatal)?
    {
        Answer::Tree(oid) => Ok(oid),
        _ => {
            session.error_line(b"git write-tree failed to write a tree")?;
            Err(Failure::Printed)
        }
    }
}

pub(crate) fn branch_state_cleanup(session: &mut Session<'_, '_>) -> SResult<()> {
    let mut need_cleanup = false;
    for name in [b"CHERRY_PICK_HEAD".as_slice(), b"REVERT_HEAD", b"AUTO_MERGE"] {
        if ref_exists(session.refs, name) {
            delete_ref(session.repository, session.environment, session.odb, session.refs, name)?;
            need_cleanup = true;
        }
    }
    if !need_cleanup {
        return Ok(());
    }
    let todo = todo_path(session.repository);
    let finished = match fs::read(&todo) {
        Ok(data) => {
            let mut lines = data.split(|&byte| byte == b'\n');
            let first = lines.next().unwrap_or_default();
            let rest_empty = lines.all(|line| line.is_empty());
            !first.is_empty() && rest_empty
        }
        Err(_) => false,
    };
    if finished {
        super::state::remove_state(session)?;
    }
    Ok(())
}

fn hook_list<'a>(
    session: &'a Session<'_, '_>,
    environment: &'a Environment,
    notices: &'a Notices,
) -> Result<Hooks<'a>> {
    let root = session
        .repository
        .work_tree
        .as_deref()
        .unwrap_or(session.repository.git_dir.as_path());
    let place = Place { repository: Some(session.repository), directory: root, prefix: OsString::new() };
    let advises = hooks::advises(&session.repository.config)?;
    Hooks::load(place, &session.repository.config, environment, advises, notices)
}

fn hook_exists(session: &Session<'_, '_>, event: &str) -> Result<bool> {
    let mut environment = session.environment.clone();
    environment.set("GIT_INDEX_FILE", session.index_path.as_os_str());
    let notices = Notices::default();
    let loaded = hook_list(session, &environment, &notices)?;
    loaded.exist(OsStr::new(event))
}

fn run_hook(
    session: &mut Session<'_, '_>,
    editor_used: bool,
    event: &str,
    arguments: &[OsString],
) -> SResult<i32> {
    let mut environment = session.environment.clone();
    environment.set("GIT_INDEX_FILE", session.index_path.as_os_str());
    if !editor_used {
        environment.set("GIT_EDITOR", ":");
    }
    let root = session
        .repository
        .work_tree
        .as_deref()
        .unwrap_or(session.repository.git_dir.as_path())
        .to_path_buf();
    let notices = Notices::default();
    let status = {
        let place = Place {
            repository: Some(session.repository),
            directory: &root,
            prefix: OsString::new(),
        };
        let advises = hooks::advises(&session.repository.config).map_err(Failure::Fatal)?;
        let loaded = Hooks::load(place, &session.repository.config, &environment, advises, &notices)
            .map_err(Failure::Fatal)?;
        let options = RunOptions { arguments, jobs: crate::hooks::FORCE_SERIAL, ..RunOptions::default() };
        loaded.run(OsStr::new(event), &options).map_err(Failure::Fatal)?
    };
    let mut buffer = Vec::new();
    let _ = notices.write_to(&mut buffer);
    if !buffer.is_empty() {
        session.write_err(&buffer)?;
    }
    Ok(status)
}

fn write_editmsg(session: &mut Session<'_, '_>, message: &[u8]) -> SResult<()> {
    let path = session.repository.git_dir.join("COMMIT_EDITMSG");
    super::write_atomic(&path, message)
}

pub(crate) fn read_editmsg(session: &mut Session<'_, '_>) -> SResult<Vec<u8>> {
    let path = session.repository.git_dir.join("COMMIT_EDITMSG");
    match fs::read(&path) {
        Ok(data) => Ok(data),
        Err(error) => {
            let mut text = b"unable to read commit message from '".to_vec();
            text.extend_from_slice(path.as_os_str().as_bytes());
            text.push(b'\'');
            let _ = error;
            session.error_line(&text)?;
            Err(Failure::Printed)
        }
    }
}

fn update_head(session: &mut Session<'_, '_>, old: Option<Oid>, new: Oid, reflog_action: Option<&[u8]>, message: &[u8]) -> SResult<()> {
    let action: Vec<u8> = match reflog_action {
        Some(action) => action.to_vec(),
        None => match session.environment.get("GIT_REFLOG_ACTION") {
            Some(value) => value.as_bytes().to_vec(),
            None => {
                if ref_exists(session.refs, b"CHERRY_PICK_HEAD") {
                    b"commit (cherry-pick)".to_vec()
                } else {
                    b"commit".to_vec()
                }
            }
        },
    };
    let mut reflog = action;
    reflog.extend_from_slice(b": ");
    match message.iter().position(|&byte| byte == b'\n') {
        Some(at) => reflog.extend_from_slice(&message[..=at]),
        None => {
            reflog.extend_from_slice(message);
            reflog.push(b'\n');
        }
    }
    let update = RefUpdate {
        name: b"HEAD".to_vec(),
        new: Some(NewValue::Oid(new)),
        old: Some(match old {
            Some(oid) => OldValue::Oid(oid),
            None => OldValue::Missing,
        }),
        symbolic: SymbolicPolicy::Follow,
        log: LogPolicy::Configured,
        message: reflog,
    };
    let context = crate::refs::UpdateContext {
        repository: session.repository,
        environment: session.environment,
        odb: session.odb,
    };
    match session.refs.update(vec![update], &context) {
        Ok(()) => Ok(()),
        Err(error @ Error::Unsupported(_)) => Err(Failure::Fatal(error)),
        Err(error) => {
            let text = match &error {
                Error::Fatal(text) | Error::Failed { message: text, .. } => text.clone(),
                other => format!("{other:?}").into_bytes(),
            };
            session.error_line(&text)?;
            Err(Failure::Printed)
        }
    }
}

fn print_summary(session: &mut Session<'_, '_>, oid: &Oid, flags: SummaryFlags) -> SResult<()> {
    let mut out = Vec::new();
    match commit::print_commit_summary(
        session.repository,
        session.environment,
        session.odb,
        session.refs,
        session.directory,
        oid,
        flags,
        &mut out,
    ) {
        Ok(()) => session.write_out(&out),
        Err(error @ Error::Unsupported(_)) => Err(Failure::Fatal(error)),
        Err(error) => Err(Failure::Fatal(error)),
    }
}

pub(crate) fn default_reflog_action(session: &Session<'_, '_>) -> Vec<u8> {
    match session.environment.get("GIT_REFLOG_ACTION") {
        Some(value) => value.as_bytes().to_vec(),
        None => session.action_name().to_vec(),
    }
}

/// Upstream `try_to_commit` for a non-amend replay commit.
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_to_commit(
    session: &mut Session<'_, '_>,
    msg: Option<&[u8]>,
    author: Option<&[u8]>,
    reflog_action: &[u8],
    flags: u32,
    oid_out: &mut Option<Oid>,
) -> SResult<i32> {
    let current = head_commit(session)?;
    let amend = flags & AMEND_MSG != 0;
    let mut amended_author: Option<Vec<u8>> = None;
    let mut amended_extra: Vec<u8> = Vec::new();
    let mut amended_message: Option<Vec<u8>> = None;
    let mut parents = Vec::new();
    if amend {
        let Some((_, commit)) = &current else {
            session.error_line(b"cannot amend non-existing commit")?;
            return Ok(-1);
        };
        amended_author = Some(commit.author.clone());
        amended_extra = extra_headers_without_signatures(&commit.extra_headers);
        parents = commit.parents.clone();
        if msg.is_none() {
            amended_message = Some(commit.message.clone());
        }
    } else if let Some((oid, _)) = &current {
        if flags & CREATE_ROOT_COMMIT == 0 {
            parents.push(*oid);
        }
    }

    let tree = match write_index_tree(session) {
        Ok(tree) => tree,
        Err(Failure::Printed) => return Ok(-1),
        Err(other) => return Err(other),
    };

    if flags & ALLOW_EMPTY == 0 {
        let first_tree = if amend {
            let parent = current.as_ref().and_then(|(_, commit)| commit.parents.first().copied());
            match parent {
                Some(parent) => read_commit(session, &parent)?.tree,
                None => super::merge::ensure_empty_tree(session)?,
            }
        } else {
            match &current {
                Some((_, commit)) => {
                    if commit.tree == super::merge::empty_tree_oid(session.hash).map_err(Failure::Fatal)? {
                        super::merge::ensure_empty_tree(session)?
                    } else {
                        commit.tree
                    }
                }
                None => super::merge::ensure_empty_tree(session)?,
            }
        };
        if first_tree == tree {
            return Ok(1);
        }
    }

    let mut message = msg
        .map(<[u8]>::to_vec)
        .or(amended_message)
        .unwrap_or_default();
    if hook_exists(session, "prepare-commit-msg").map_err(Failure::Fatal)? {
        let path = session.repository.git_dir.join("COMMIT_EDITMSG");
        super::write_atomic(&path, &message)?;
        let arguments = vec![
            path.as_os_str().to_os_string(),
            OsString::from("message"),
        ];
        let status = run_hook(session, false, "prepare-commit-msg", &arguments)?;
        if status != 0 {
            session.error_line(b"'prepare-commit-msg' hook failed")?;
            return Ok(-1);
        }
        message = read_editmsg(session)?;
    }

    let cleanup = if flags & CLEANUP_MSG != 0 {
        CleanupMode::All
    } else if (session.options.signoff || session.options.record_origin) && !session.options.explicit_cleanup {
        CleanupMode::Space
    } else {
        session.options.default_msg_cleanup
    };
    if cleanup != CleanupMode::None {
        let comment = if cleanup == CleanupMode::All { Some(session.comment_line.as_slice()) } else { None };
        message = stripspace::strip(&message, comment);
    }
    if flags & EDIT_MSG != 0 && commit::message_is_empty(&message, cleanup) {
        return Ok(1);
    }

    let mut author_ident = match amended_author {
        Some(author) => author,
        None => match author {
            Some(author) => author.to_vec(),
            None => ident::author_info(session.environment, &session.ident_settings, IdentFlags::STRICT)
                .map_err(ident::report_failure)?,
        },
    };
    let options = session.options.clone();
    if options.ignore_date {
        let date = reset_date();
        author_ident = author_with_date(
            session.environment,
            &session.ident_settings,
            &author_ident,
            &date,
        )?;
    }
    let committer = if options.committer_date_is_author_date {
        committer_with_author_date(
            session.environment,
            &session.ident_settings,
            &author_ident,
        )?
    } else {
        ident::committer_info(session.environment, &session.ident_settings, IdentFlags::STRICT)
            .map_err(ident::report_failure)?
    };
    let oid = match write_commit_object(
        session,
        tree,
        parents,
        author_ident,
        committer,
        &message,
        &mut amended_extra,
    ) {
        Ok(oid) => oid,
        Err(Failure::Printed) => return Ok(-1),
        Err(other) => return Err(other),
    };
    if let Err(failure) = update_head(session, current.map(|(oid, _)| oid), oid, Some(reflog_action), &message) {
        return match failure {
            Failure::Printed => Ok(-1),
            other => Err(other),
        };
    }
    let _ = run_hook(session, false, "post-commit", &[]);
    let _ = delete_ref(session.repository, session.environment, session.odb, session.refs, b"CHERRY_PICK_HEAD");
    super::unlink(&session.repository.git_dir.join("MERGE_MSG"));
    *oid_out = Some(oid);
    if !session.options.action.is_rebase() {
        print_summary(
            session,
            &oid,
            SummaryFlags { initial: false, show_author_date: true },
        )?;
    }
    Ok(0)
}

/// Signs a serialized commit object with the replay signing key, reporting a signing failure as
/// upstream `commit_tree_extended` does.
pub(crate) fn sign_commit_data(session: &mut Session<'_, '_>, data: &mut Vec<u8>) -> SResult<()> {
    let Some(key) = session.options.gpg_sign.as_deref() else { return Ok(()) };
    let notices = Notices::default();
    let signed = commit::sign_commit(
        data,
        key,
        session.repository,
        session.odb,
        session.environment,
        &notices,
    );
    let mut buffer = Vec::new();
    let _ = notices.write_to(&mut buffer);
    if !buffer.is_empty() {
        session.write_err(&buffer)?;
    }
    match signed {
        Ok(true) => Ok(()),
        Ok(false) => {
            session.error_line(b"failed to write commit object")?;
            Err(Failure::Printed)
        }
        Err(error) => Err(Failure::Fatal(error)),
    }
}

fn write_commit_object(
    session: &mut Session<'_, '_>,
    tree: Oid,
    parents: Vec<Oid>,
    author: Vec<u8>,
    committer: Vec<u8>,
    message: &[u8],
    extra_headers: &mut Vec<u8>,
) -> SResult<Oid> {
    let configured_encoding = session
        .repository
        .config
        .string("i18n.commitencoding")
        .map_err(Failure::Fatal)?
        .map(<[u8]>::to_vec);
    let encoding_is_utf8 = commit_object::is_utf8_encoding(configured_encoding.as_deref());
    let encoding = if encoding_is_utf8 { None } else { configured_encoding };
    if let Err(error) = commit_object::check_message(message) {
        session.flush_notices()?;
        if let Error::Fatal(text) | Error::Failed { message: text, .. } = error {
            session.error_line(&text)?;
        }
        return Err(Failure::Printed);
    }
    let commit = Commit {
        tree,
        parents,
        author,
        committer,
        encoding,
        extra_headers: std::mem::take(extra_headers),
        message: message.to_vec(),
    };
    let mut data = commit.to_bytes();
    if encoding_is_utf8 && !commit_object::ensure_utf8(&mut data) {
        session.write_err(UTF8_COMMIT_WARNING)?;
    }
    sign_commit_data(session, &mut data)?;
    match session.writer.write(ObjectKind::Commit, &data, || Error::failed("failed to write commit object")) {
        Ok(oid) => Ok(oid),
        Err(error @ Error::Unsupported(_)) => Err(Failure::Fatal(error)),
        Err(_) => {
            session.error_line(b"failed to write commit object")?;
            Err(Failure::Printed)
        }
    }
}

pub(crate) struct CommitRequest<'a> {
    pub defmsg: Option<&'a [u8]>,
    pub reflog_action: Option<&'a [u8]>,
    pub author: Option<Vec<u8>>,
    pub amend: bool,
    pub use_editor: bool,
    pub no_verify: bool,
    pub allow_empty: bool,
    pub allow_empty_message: bool,
    pub cleanup: Option<CleanupMode>,
    pub cleanup_all: bool,
    pub author_message: bool,
}

fn config_cleanup(session: &mut Session<'_, '_>, use_editor: bool) -> SResult<CleanupMode> {
    let value = session
        .repository
        .config
        .string("commit.cleanup")
        .map_err(Failure::Fatal)?
        .map(<[u8]>::to_vec);
    commit::cleanup_mode(value.as_deref(), use_editor).map_err(Failure::Fatal)
}

fn empty_commit_advice(session: &mut Session<'_, '_>) -> SResult<()> {
    if !ref_exists(session.refs, b"CHERRY_PICK_HEAD") {
        return Ok(());
    }
    let mut rebase_pick = false;
    if !super::is_directory(&seq_dir(session.repository))
        && session.repository.git_dir.join("rebase-merge").exists()
    {
        let rebase_head = session.refs.resolve(b"REBASE_HEAD").map_err(Failure::Fatal)?;
        let pick_head = session.refs.resolve(b"CHERRY_PICK_HEAD").map_err(Failure::Fatal)?;
        if let (
            Resolution::Found { oid: rebase, .. },
            Resolution::Found { oid: pick, .. },
        ) = (rebase_head, pick_head)
            && rebase == pick
        {
            rebase_pick = true;
        }
    }
    session.write_err(EMPTY_CHERRY_PICK_ADVICE)?;
    if rebase_pick {
        session.write_err(EMPTY_REBASE_PICK_ADVICE)?;
    } else if super::is_directory(&seq_dir(session.repository)) {
        session.write_err(EMPTY_CHERRY_PICK_MULTI)?;
    } else {
        session.write_err(EMPTY_CHERRY_PICK_SINGLE)?;
    }
    Ok(())
}

fn auto_comment_line(config: &crate::config::Config) -> bool {
    let mut auto = false;
    for entry in config.entries() {
        if entry.key.as_slice() == b"core.commentchar" || entry.key.as_slice() == b"core.commentstring" {
            auto = entry
                .value
                .as_deref()
                .is_some_and(|value| value.eq_ignore_ascii_case(b"auto"));
        }
    }
    auto
}

fn current_author_header(session: &mut Session<'_, '_>) -> SResult<Vec<u8>> {
    if ref_exists(session.refs, b"CHERRY_PICK_HEAD") {
        if let Ok(crate::refs::Resolution::Found { oid, .. }) = session.refs.resolve(b"CHERRY_PICK_HEAD") {
            if let Ok(commit) = read_commit(session, &oid) {
                return Ok(commit.author);
            }
        }
    }
    ident::author_info(session.environment, &session.ident_settings, IdentFlags::STRICT)
        .map_err(ident::report_failure)
        .map_err(|error| Failure::Fatal(error))
}

/// The commit rules `run_git_commit` and `continue_single_pick` ask upstream's `git commit` for.
pub(crate) fn commit_via_machinery(session: &mut Session<'_, '_>, request: &CommitRequest<'_>) -> SResult<i32> {
    if session.index.entries().iter().any(|entry| entry.stage != Stage::Merged) {
        session.error_line(b"Committing is not possible because you have unmerged files.")?;
        if session.advice.is_enabled(crate::advice::Topic::ResolveConflict) {
            session.advise_plain(
                crate::advice::Topic::ResolveConflict,
                b"Fix them up in the work tree, and then use 'git add/rm <file>'\nas appropriate to mark resolution and make a commit.",
            )?;
        }
        session.write_err(b"fatal: Exiting because of an unresolved conflict.\n")?;
        return Ok(128);
    }
    let current = head_commit(session)?;
    let amend = request.amend;
    let mut author = if amend {
        let Some((_, commit)) = &current else {
            session.error_line(b"cannot amend non-existing commit")?;
            return Ok(1);
        };
        commit.author.clone()
    } else {
        match &request.author {
            Some(author) => author.clone(),
            None => current_author_header(session)?,
        }
    };

    let mut message = if let Some(defmsg) = request.defmsg {
        defmsg.to_vec()
    } else if amend {
        current.as_ref().map(|(_, commit)| commit.message.clone()).unwrap_or_default()
    } else if let Ok(data) = fs::read(session.repository.git_dir.join("MERGE_MSG")) {
        data
    } else if let Ok(data) = fs::read(session.repository.git_dir.join("SQUASH_MSG")) {
        data
    } else {
        Vec::new()
    };
    let has_merge_msg = session.repository.git_dir.join("MERGE_MSG").exists();
    let has_squash_msg = session.repository.git_dir.join("SQUASH_MSG").exists();

    let committable = if amend {
        let parent_tree = match current.as_ref().and_then(|(_, commit)| commit.parents.first().copied()) {
            Some(parent) => read_commit(session, &parent)?.tree,
            None => super::merge::ensure_empty_tree(session)?,
        };
        index_differs_from_tree(session, &parent_tree)?
    } else {
        index_differs_from_head(session)?
    };
    let is_amend_merge = amend && current.as_ref().is_some_and(|(_, commit)| commit.parents.len() > 1);
    let from_merge = session.repository.git_dir.join("MERGE_HEAD").exists();
    if !committable && !from_merge && !request.allow_empty && !is_amend_merge {
        if amend {
            session.write_err(EMPTY_AMEND_ADVICE)?;
        } else {
            empty_commit_advice(session)?;
        }
        return Ok(1);
    }

    let cleanup = match request.cleanup {
        Some(mode) => mode,
        None if request.cleanup_all => CleanupMode::All,
        None => config_cleanup(session, request.use_editor)?,
    };
    let mut comment_line = session.comment_line.clone();
    if cleanup != CleanupMode::None {
        message = stripspace::strip(&message, None);
    }
    if request.use_editor {
        let include_status = session
            .repository
            .config
            .flag("commit.status")
            .map_err(Failure::Fatal)?
            .unwrap_or(true);
        if include_status {
            let prefix = session.repository.prefix(session.directory).unwrap_or_default();
            let prefix_bytes = prefix.as_bytes().to_vec();
            let worktree = Worktree::open(session.repository, session.environment, session.odb)
                .map_err(Failure::Fatal)?;
            let mut template_status = TemplateStatus::new(
                session.repository,
                session.environment,
                session.odb,
                session.refs,
                &prefix_bytes,
            )
            .map_err(Failure::Fatal)?;
            template_status.commit_template = true;
            template_status.finalize_config();
            if auto_comment_line(&session.repository.config) && !crate::BREAKING_CHANGES {
                template_status.comment_line =
                    commit::adjust_comment_line_char(&message, &template_status.comment_line)
                        .map_err(Failure::Fatal)?;
            }
            comment_line = template_status.comment_line.clone();
            let template_committer = if session.options.committer_date_is_author_date {
                if session.options.ignore_date {
                    committer_with_date(
                        session.environment,
                        &session.ident_settings,
                        &reset_date(),
                    )?
                } else {
                    committer_with_author_date(
                        session.environment,
                        &session.ident_settings,
                        &author,
                    )?
                }
            } else {
                ident::committer_info(session.environment, &session.ident_settings, IdentFlags::STRICT)
                    .map_err(ident::report_failure)?
            };
            let verbose = usize::try_from(commit::config_commit_verbose(&session.repository.config)
                .map_err(Failure::Fatal)?
                .max(0))
            .unwrap_or(usize::MAX);
            let template_context = TemplateContext {
                odb: session.odb,
                index: &session.index,
                worktree: &worktree,
                prefix: &prefix_bytes,
                index_file: &session.index_path,
                amend,
                verbose,
                cleanup_mode: cleanup,
                allow_empty_message: request.allow_empty_message,
                whence: template_status.whence,
                author_ident: &author,
                committer_ident: &template_committer,
                author_date_interesting: amend || (request.author_message && request.defmsg.is_none()),
            };
            let _ = commit::append_commit_template(&mut template_status, &template_context, &mut message)
                .map_err(Failure::Fatal)?;
        }
    }
    session.comment_line = comment_line.clone();
    write_editmsg(session, &message)?;

    if !request.no_verify {
        let status = run_hook(session, request.use_editor, "pre-commit", &[])?;
        if status != 0 {
            return Ok(1);
        }
    }

    if hook_exists(session, "prepare-commit-msg").map_err(Failure::Fatal)? {
        let path = session.repository.git_dir.join("COMMIT_EDITMSG");
        let mut arguments = vec![path.as_os_str().to_os_string()];
        if has_merge_msg {
            arguments.push(OsString::from("merge"));
        } else if has_squash_msg {
            arguments.push(OsString::from("squash"));
        } else if ref_exists(session.refs, b"CHERRY_PICK_HEAD") {
            arguments.push(OsString::from("commit"));
            arguments.push(OsString::from("CHERRY_PICK_HEAD"));
        }
        let status = run_hook(session, request.use_editor, "prepare-commit-msg", &arguments)?;
        if status != 0 {
            return Ok(1);
        }
        message = read_editmsg(session)?;
    }

    if request.use_editor {
        let mut child_env = session.environment.clone();
        child_env.set("GIT_INDEX_FILE", session.index_path.as_os_str());
        if let Some(split) = ident::split_ident_line(&author) {
            child_env.set("GIT_AUTHOR_NAME", OsString::from(String::from_utf8_lossy(split.name).as_ref()));
            child_env.set("GIT_AUTHOR_EMAIL", OsString::from(String::from_utf8_lossy(split.mail).as_ref()));
            if let Some(date_time) = split.date_time {
                let mut date = b"@".to_vec();
                date.extend_from_slice(date_time);
                child_env.set("GIT_AUTHOR_DATE", OsString::from(String::from_utf8_lossy(&date).as_ref()));
            }
        }
        let path = session.repository.git_dir.join("COMMIT_EDITMSG");
        let index_var = session.index_path.as_os_str().to_os_string();
        match editor::launch(&child_env, &session.repository.config, &path, &[("GIT_INDEX_FILE", index_var)]) {
            Ok(()) => {}
            Err(Error::Status(_) | Error::Failed { .. }) => {
                session.write_err(b"Please supply the message using either -m or -F option.\n")?;
                return Ok(1);
            }
            Err(error) => return Err(Failure::Fatal(error)),
        }
        message = read_editmsg(session)?;
    }

    if !request.no_verify {
        let path = session.repository.git_dir.join("COMMIT_EDITMSG");
        let arguments = vec![path.as_os_str().to_os_string()];
        let status = run_hook(session, request.use_editor, "commit-msg", &arguments)?;
        if status != 0 {
            return Ok(1);
        }
    }

    commit::cleanup_message(&mut message, cleanup, 0, &comment_line);
    if commit::message_is_empty(&message, cleanup) && !request.allow_empty_message {
        session.write_err(b"Aborting commit due to empty commit message.\n")?;
        return Ok(1);
    }

    let tree = match write_index_tree(session) {
        Ok(tree) => tree,
        Err(Failure::Printed) => return Ok(1),
        Err(other) => return Err(other),
    };
    if !amend && !request.allow_empty {
        let first_tree = match &current {
            Some((_, commit)) => {
                if commit.tree == super::merge::empty_tree_oid(session.hash).map_err(Failure::Fatal)? {
                    super::merge::ensure_empty_tree(session)?
                } else {
                    commit.tree
                }
            }
            None => super::merge::ensure_empty_tree(session)?,
        };
        if first_tree == tree {
            empty_commit_advice(session)?;
            return Ok(1);
        }
    }

    let (parents, mut extra) = if amend {
        match &current {
            Some((_, commit)) => (
                commit.parents.clone(),
                extra_headers_without_signatures(&commit.extra_headers),
            ),
            None => (Vec::new(), Vec::new()),
        }
    } else {
        let mut parents = match &current {
            Some((oid, _)) => vec![*oid],
            None => Vec::new(),
        };
        if let Ok(data) = fs::read(session.repository.git_dir.join("MERGE_HEAD")) {
            for line in data.split(|&byte| byte == b'\n') {
                let line = crate::ctype::trim(line);
                if let Some(oid) = Oid::from_hex(session.hash, line) {
                    parents.push(oid);
                }
            }
        }
        (parents, Vec::new())
    };
    let options = session.options.clone();
    if options.ignore_date {
        let date = reset_date();
        author = author_with_date(
            session.environment,
            &session.ident_settings,
            &author,
            &date,
        )?;
    }
    let committer = if options.committer_date_is_author_date {
        committer_with_author_date(
            session.environment,
            &session.ident_settings,
            &author,
        )?
    } else {
        ident::committer_info(session.environment, &session.ident_settings, IdentFlags::STRICT)
            .map_err(ident::report_failure)?
    };
    let oid = match write_commit_object(session, tree, parents, author, committer, &message, &mut extra) {
        Ok(oid) => oid,
        Err(Failure::Printed) => return Ok(1),
        Err(other) => return Err(other),
    };
    let reflog_action = request.reflog_action;
    update_head(session, current.as_ref().map(|(oid, _)| *oid), oid, reflog_action, &message)?;
    branch_state_cleanup(session)?;
    let mut rerere_out = Vec::new();
    let rerere = crate::rerere::repo_rerere(
        session.repository,
        session.environment,
        session.odb,
        &mut session.index,
        session.directory,
        crate::rerere::Flags::default(),
        &mut rerere_out,
    );
    if !rerere_out.is_empty() {
        session.write_err(&rerere_out)?;
    }
    if let Err(error) = rerere
        && let Error::Unsupported(what) = error
    {
        return Err(Failure::Fatal(Error::Unsupported(what)));
    }
    let _ = run_hook(session, false, "post-commit", &[]);
    for name in ["MERGE_MSG", "MERGE_LABELS", "SQUASH_MSG", "MERGE_MODE", "MERGE_HEAD"] {
        super::unlink(&session.repository.git_dir.join(name));
    }
    if !session.options.action.is_rebase() {
        print_summary(
            session,
            &oid,
            SummaryFlags { initial: current.is_none(), show_author_date: request.author_message },
        )?;
    }
    Ok(0)
}

/// Upstream `do_commit`.
pub(crate) fn do_commit(
    session: &mut Session<'_, '_>,
    msg_file: Option<&[u8]>,
    author: Option<&[u8]>,
    reflog_action: &[u8],
    flags: u32,
    _oid: Option<Oid>,
) -> SResult<i32> {
    let mut res = 1;
    if flags & EDIT_MSG == 0 && flags & VERIFY_MSG == 0 {
        let mut sb = Vec::new();
        if let Some(path) = msg_file {
            let path = Path::new(OsStr::from_bytes(path));
            match fs::read(path) {
                Ok(data) => sb = data,
                Err(error) => {
                    let mut text = b"unable to read commit message from '".to_vec();
                    text.extend_from_slice(path.as_os_str().as_bytes());
                    text.extend_from_slice(b"': ");
                    text.extend_from_slice(crate::error::errno_text(&error).as_bytes());
                    session.error_line(&text)?;
                    return Ok(-1);
                }
            }
        }
        let mut oid = None;
        res = try_to_commit(
            session,
            if msg_file.is_some() { Some(&sb) } else { None },
            author,
            reflog_action,
            flags,
            &mut oid,
        )?;
        if res == 0 {
            return Ok(0);
        }
    }
    if res == 1 {
        if session.options.action.is_rebase()
            && let Some(oid) = _oid
        {
            write_rebase_head(session, &oid)?;
        }
        let mut defmsg: Option<Vec<u8>> = None;
        if let Some(path) = msg_file {
            let path = Path::new(OsStr::from_bytes(path));
            match fs::read(path) {
                Ok(data) => defmsg = Some(data),
                Err(error) => {
                    let mut text = b"unable to read commit message from '".to_vec();
                    text.extend_from_slice(path.as_os_str().as_bytes());
                    text.extend_from_slice(b"': ");
                    text.extend_from_slice(crate::error::errno_text(&error).as_bytes());
                    session.error_line(&text)?;
                    return Ok(-1);
                }
            }
        }
        let request = CommitRequest {
            defmsg: defmsg.as_deref(),
            reflog_action: Some(reflog_action),
            author: author.map(<[u8]>::to_vec),
            amend: flags & AMEND_MSG != 0,
            use_editor: flags & EDIT_MSG != 0,
            no_verify: flags & VERIFY_MSG == 0,
            allow_empty: flags & ALLOW_EMPTY != 0,
            allow_empty_message: flags & EDIT_MSG == 0,
            cleanup: if flags & CLEANUP_MSG != 0 { Some(CleanupMode::All) } else { None },
            cleanup_all: false,
            author_message: author.is_some(),
        };
        res = commit_via_machinery(session, &request)?;
        if res == 0 && session.options.action.is_rebase() && _oid.is_some() {
            let _ = delete_ref(
                session.repository,
                session.environment,
                session.odb,
                session.refs,
                b"REBASE_HEAD",
            );
        }
    }
    Ok(if res == 0 { 0 } else if res < 0 { -1 } else { 1 })
}

/// Upstream `write_rebase_head`.
pub(crate) fn write_rebase_head(session: &mut Session<'_, '_>, oid: &Oid) -> SResult<()> {
    if let Err(error) = super::state::set_ref(
        session.repository,
        session.environment,
        session.odb,
        session.refs,
        b"REBASE_HEAD",
        Some(oid),
    ) {
        let text = match error {
            Error::Fatal(text) | Error::Failed { message: text, .. } => text,
            other => format!("{other:?}").into_bytes(),
        };
        session.error_line(&text)?;
        return Err(Failure::Printed);
    }
    Ok(())
}

/// Upstream `continue_single_pick`: the `git commit` of a resolved conflict.
pub(crate) fn continue_single_pick(session: &mut Session<'_, '_>, edit: i32) -> SResult<i32> {
    if !ref_exists(session.refs, b"CHERRY_PICK_HEAD") && !ref_exists(session.refs, b"REVERT_HEAD") {
        session.error_line(b"no cherry-pick or revert in progress")?;
        return Err(Failure::Printed);
    }
    let is_tty = std::io::IsTerminal::is_terminal(&std::io::stdin());
    let use_editor = if edit < 0 { is_tty } else { edit > 0 };
    let cleanup = if use_editor { None } else { Some(CleanupMode::All) };
    let request = CommitRequest {
        defmsg: None,
        reflog_action: None,
        author: None,
        amend: false,
        use_editor,
        no_verify: false,
        allow_empty: false,
        allow_empty_message: false,
        cleanup,
        cleanup_all: false,
        author_message: ref_exists(session.refs, b"CHERRY_PICK_HEAD"),
    };
    commit_via_machinery(session, &request)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_dates_share_one_clock_reading() {
        let mut environment = Environment::default();
        environment.set("GIT_AUTHOR_NAME", "A U Thor");
        environment.set("GIT_AUTHOR_EMAIL", "author@example.com");
        environment.set("GIT_AUTHOR_DATE", "1112912113 -0700");
        environment.set("GIT_COMMITTER_NAME", "C O Mitter");
        environment.set("GIT_COMMITTER_EMAIL", "committer@example.com");
        environment.set("GIT_COMMITTER_DATE", "1112912999 -0700");
        let settings = IdentSettings::default();
        let original = b"A U Thor <author@example.com> 123456 +0300";
        let date = b"1700000000 -0800";
        let author = author_with_date(&environment, &settings, original, date)
            .ok()
            .expect("reset author");
        let committer = committer_with_author_date(&environment, &settings, &author)
            .ok()
            .expect("copy date");
        assert_eq!(author, b"A U Thor <author@example.com> 1700000000 -0800");
        assert_eq!(committer, b"C O Mitter <committer@example.com> 1700000000 -0800");
    }
}
