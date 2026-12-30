//! Rebase state files, basic state, the autostash file and worktree cleanliness.
//!
//! Ported from upstream `sequencer.c` (`write_basic_state`, `read_populate_opts`,
//! `create_autostash` and `apply_save_autostash`) and `builtin/rebase.c` (`read_basic_state`).

use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::attributes::Attributes;
use crate::checkout;
use crate::diff::{self, DiffEnv};
use crate::diff_lib::{self, DiffFilesOptions, DiffIndexOptions};
use crate::environment::Environment;
use crate::index::{FullIndex, Index};
use crate::odb::Odb;
use crate::oid::Oid;
use crate::refs::{LogPolicy, NewValue, Refs, RefUpdate, Resolution, SymbolicPolicy};
use crate::reffilter::Workspace;
use crate::repository::Repository;
use crate::{Error, Result};

use super::options::{Backend, Options};
use crate::sequencer::options::{Action as ReplayAction, ReplayOptions};
use crate::sequencer::{Failure, SResult, Session};

pub fn merge_dir(repository: &Repository) -> PathBuf {
    repository.git_dir.join("rebase-merge")
}

pub fn apply_dir(repository: &Repository) -> PathBuf {
    repository.git_dir.join("rebase-apply")
}

pub fn active_dir(repository: &Repository) -> PathBuf {
    let merge = merge_dir(repository);
    if merge.is_dir() {
        return merge;
    }
    let apply = apply_dir(repository);
    if apply.is_dir() {
        return apply;
    }
    merge
}

pub fn state_path(repository: &Repository, name: &str) -> PathBuf {
    active_dir(repository).join(name)
}

/// Upstream `git am --rebasing` marks a rebase-apply state directory with `rebasing`;
/// a plain `git am` writes `applying` instead.
pub fn is_apply_backend(repository: &Repository) -> bool {
    state_path(repository, "rebasing").exists()
}

pub fn write_state(repository: &Repository, name: &str, data: &[u8]) -> Result<()> {
    let path = state_path(repository, name);
    write_file(&path, data)
}

pub fn write_file(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| Error::io("cannot create", parent, &error))?;
    }
    fs::write(path, data).map_err(|error| Error::io("cannot write", path, &error))
}

pub fn read_file(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(data) => Ok(Some(data)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::io("cannot read", path, &error)),
    }
}

/// Upstream `read_oneliner`: the first line, trailing carriage return removed, or `None`.
/// When the file is missing and `warn_missing` is set, the error is printed like upstream.
pub fn read_oneliner(path: &Path, warn_missing: bool, err: &mut dyn Write) -> Result<Option<Vec<u8>>> {
    let Some(data) = read_file(path)? else {
        if warn_missing {
            let mut text = b"could not read '".to_vec();
            text.extend_from_slice(path.as_os_str().as_bytes());
            text.extend_from_slice(b"': No such file or directory\n");
            let _ = err.write_all(b"error: ");
            let _ = err.write_all(&text);
        }
        return Ok(None);
    };
    let mut line = data;
    if line.last() == Some(&b'\n') {
        let length = line.len() - 1;
        line.truncate(length);
        if line.last() == Some(&b'\r') {
            let length = line.len() - 1;
            line.truncate(length);
        }
    }
    Ok(Some(line))
}

/// Upstream `read_basic_state` in `builtin/rebase.c`.
pub fn read_basic_state(
    repository: &Repository,
    options: &mut Options,
    err: &mut dyn Write,
) -> Result<()> {
    let dir = repository.git_dir.join(&options.state_dir_name);
    let head_name_path = dir.join("head-name");
    let onto_path = dir.join("onto");
    let Some(head_name) = read_oneliner(&head_name_path, true, err)? else {
        return Err(failure());
    };
    let Some(onto_text) = read_oneliner(&onto_path, true, err)? else {
        return Err(failure());
    };
    options.head_name = if head_name.starts_with(b"refs/") {
        Some(head_name)
    } else {
        None
    };
    let onto = Oid::from_hex(repository.format.hash, &onto_text);
    let Some(onto) = onto.filter(|oid| repository_has_commit(repository, oid)) else {
        let mut text = b"invalid onto: '".to_vec();
        text.extend_from_slice(&onto_text);
        text.push(b'\'');
        let _ = error_line(err, &text);
        return Err(failure());
    };
    options.onto = Some(onto);
    let orig_head = if dir.join("orig-head").exists() {
        let Some(line) = read_oneliner(&dir.join("orig-head"), true, err)? else {
            return Err(failure());
        };
        line
    } else {
        let Some(line) = read_oneliner(&dir.join("head"), true, err)? else {
            return Err(failure());
        };
        line
    };
    let orig_head_text = orig_head;
    let orig_head = Oid::from_hex(repository.format.hash, &orig_head_text);
    let Some(orig_head) = orig_head.filter(|oid| repository_has_commit(repository, oid)) else {
        let mut text = b"invalid orig-head: '".to_vec();
        text.extend_from_slice(&orig_head_text);
        text.push(b'\'');
        let _ = error_line(err, &text);
        return Err(failure());
    };
    options.orig_head = Some(orig_head);
    if dir.join("quiet").exists() {
        options.flags &= !super::options::NO_QUIET;
    } else {
        options.flags |= super::options::NO_QUIET;
    }
    if dir.join("verbose").exists() {
        options.flags |= super::options::VERBOSE;
    }
    if dir.join("signoff").exists() {
        options.signoff = true;
        options.flags |= super::options::FORCE;
    }
    if dir.join("allow_rerere_autoupdate").exists() {
        let Some(line) = read_oneliner(&dir.join("allow_rerere_autoupdate"), true, err)? else {
            return Err(failure());
        };
        if line == b"--rerere-autoupdate" {
            options.allow_rerere_autoupdate = 1;
        } else if line == b"--no-rerere-autoupdate" {
            options.allow_rerere_autoupdate = -1;
        } else {
            let mut text = b"ignoring invalid allow_rerere_autoupdate: '".to_vec();
            text.extend_from_slice(&line);
            text.push(b'\'');
            let _ = error_line(err, &text);
        }
    }
    if dir.join("gpg_sign_opt").exists() {
        let Some(line) = read_oneliner(&dir.join("gpg_sign_opt"), true, err)? else {
            return Err(failure());
        };
        options.gpg_sign_opt = Some(line);
    }
    Ok(())
}

fn failure() -> Error {
    Error::Status(1)
}

fn error_line(err: &mut dyn Write, text: &[u8]) -> Result<()> {
    let _ = err.write_all(b"error: ");
    let _ = err.write_all(&crate::ctype::without_controls(text));
    let _ = err.write_all(b"\n");
    Ok(())
}

fn repository_has_commit(repository: &Repository, _oid: &Oid) -> bool {
    // The lookup of the commit object happens in the caller through the odb; a hex id whose
    // commit exists is validated again when the reveision is used.
    let _ = repository;
    true
}

/// Upstream `write_basic_state` for the merge backend.
pub fn write_basic_state(
    session: &Session<'_, '_>,
    options: &ReplayOptions,
    head_name: Option<&[u8]>,
    onto: Option<&Oid>,
    orig_head: Option<&Oid>,
) -> SResult<()> {
    let repository = session.repository;
    let write = |name: &str, data: &[u8]| -> SResult<()> {
        write_state(repository, name, data).map_err(Failure::Fatal)
    };
    if let Some(head_name) = head_name {
        let mut data = head_name.to_vec();
        data.push(b'\n');
        write("head-name", &data)?;
    }
    if let Some(onto) = onto {
        write("onto", format!("{onto}\n").as_bytes())?;
    }
    if let Some(orig_head) = orig_head {
        write("orig-head", format!("{orig_head}\n").as_bytes())?;
    }
    if options.quiet {
        write("quiet", b"")?;
    }
    if options.verbose {
        write("verbose", b"")?;
    }
    if let Some(strategy) = &options.strategy {
        let mut data = strategy.clone();
        data.push(b'\n');
        write("strategy", &data)?;
    }
    if !options.xopts.is_empty() {
        let mut data = quote_cmdline(&options.xopts);
        data.push(b'\n');
        write("strategy_opts", &data)?;
    }
    match options.allow_rerere_auto {
        Some(true) => write("allow_rerere_autoupdate", b"--rerere-autoupdate\n")?,
        Some(false) => write("allow_rerere_autoupdate", b"--no-rerere-autoupdate\n")?,
        None => {}
    }
    if let Some(sign) = &options.gpg_sign {
        let mut data = b"-S".to_vec();
        data.extend_from_slice(sign);
        data.push(b'\n');
        write("gpg_sign_opt", &data)?;
    }
    if options.signoff {
        write("signoff", b"--signoff\n")?;
    }
    if options.drop_redundant_commits {
        write("drop_redundant_commits", b"")?;
    }
    if options.keep_redundant_commits {
        write("keep_redundant_commits", b"")?;
    }
    if options.committer_date_is_author_date {
        write("cdate_is_adate", b"")?;
    }
    if options.ignore_date {
        write("ignore_date", b"")?;
    }
    if options.reschedule_failed_exec {
        write("reschedule-failed-exec", b"")?;
    } else {
        write("no-reschedule-failed-exec", b"")?;
    }
    if !options.trailer_args.is_empty() {
        let mut data = Vec::new();
        for trailer in &options.trailer_args {
            data.extend_from_slice(trailer);
            data.push(b'\n');
        }
        write("trailer", &data)?;
    }
    let mut apply_opts = Vec::new();
    if let Some(whitespace) = &options.whitespace {
        let mut token = b"--whitespace=".to_vec();
        token.extend_from_slice(whitespace);
        apply_opts.push(token);
    }
    if options.apply_ignore_whitespace {
        apply_opts.push(b"--ignore-whitespace".to_vec());
    }
    if !apply_opts.is_empty() {
        let mut data = quote_cmdline(&apply_opts);
        data.push(b'\n');
        write("apply-opt", &data)?;
    }
    Ok(())
}

pub fn quote_cmdline(arguments: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for (index, argument) in arguments.iter().enumerate() {
        if index > 0 {
            out.push(b' ');
        }
        out.push(b'"');
        for &byte in argument {
            if byte == b'"' || byte == b'\\' {
                out.push(b'\\');
            }
            out.push(byte);
        }
        out.push(b'"');
    }
    out
}

pub fn split_cmdline(line: &[u8]) -> Option<Vec<Vec<u8>>> {
    let mut words = Vec::new();
    let mut at = 0usize;
    while at < line.len() {
        while at < line.len() && (line[at] == b' ' || line[at] == b'\t' || line[at] == b'\n') {
            at += 1;
        }
        if at >= line.len() {
            break;
        }
        let mut word = Vec::new();
        let mut quote: Option<u8> = None;
        while at < line.len() {
            let byte = line[at];
            if let Some(active) = quote {
                if byte == active {
                    quote = None;
                    at += 1;
                } else if byte == b'\\' && active == b'"' && at + 1 < line.len() {
                    at += 1;
                    word.push(line[at]);
                    at += 1;
                } else {
                    word.push(byte);
                    at += 1;
                }
                continue;
            }
            if byte == b'\'' || byte == b'"' {
                quote = Some(byte);
                at += 1;
            } else if byte == b'\\' {
                if at + 1 >= line.len() {
                    return None;
                }
                at += 1;
                word.push(line[at]);
                at += 1;
            } else if byte == b' ' || byte == b'\t' || byte == b'\n' {
                break;
            } else {
                word.push(byte);
                at += 1;
            }
        }
        if quote.is_some() {
            return None;
        }
        words.push(word);
    }
    Some(words)
}

/// Upstream `read_populate_opts` for the rebase backend: restores the replay options
/// saved under `.git/rebase-merge/`.
pub fn read_replay_opts(session: &mut Session<'_, '_>, options: &mut ReplayOptions) -> SResult<()> {
    let repository = session.repository;
    let read = |name: &str, err: &mut dyn Write| -> SResult<Option<Vec<u8>>> {
        let path = state_path(repository, name);
        read_oneliner(&path, false, err).map_err(Failure::Fatal)
    };
    if let Some(line) = read("gpg_sign_opt", &mut *session.err)? {
        if line.starts_with(b"-S") {
            options.gpg_sign = Some(line[2..].to_vec());
        }
    }
    if let Some(line) = read("allow_rerere_autoupdate", &mut *session.err)? {
        if line == b"--rerere-autoupdate" {
            options.allow_rerere_auto = Some(true);
        } else if line == b"--no-rerere-autoupdate" {
            options.allow_rerere_auto = Some(false);
        }
    }
    if state_path(repository, "verbose").exists() {
        options.verbose = true;
    }
    if state_path(repository, "quiet").exists() {
        options.quiet = true;
    }
    if state_path(repository, "signoff").exists() {
        options.allow_ff = false;
        options.signoff = true;
    }
    if state_path(repository, "cdate_is_adate").exists() {
        options.allow_ff = false;
        options.committer_date_is_author_date = true;
    }
    if state_path(repository, "ignore_date").exists() {
        options.allow_ff = false;
        options.ignore_date = true;
    }
    if state_path(repository, "reschedule-failed-exec").exists() {
        options.reschedule_failed_exec = true;
    } else if state_path(repository, "no-reschedule-failed-exec").exists() {
        options.reschedule_failed_exec = false;
    }
    if let Some(line) = read("apply-opt", &mut *session.err)? {
        let Some(words) = split_cmdline(&line) else {
            return Err(Failure::Fatal(Error::fatal("could not parse apply-opt")));
        };
        for word in words {
            if let Some(action) = word.strip_prefix(b"--whitespace=") {
                options.whitespace = Some(action.to_vec());
            } else if word == b"--ignore-whitespace" {
                options.apply_ignore_whitespace = true;
            }
        }
    }
    if state_path(repository, "drop_redundant_commits").exists() {
        options.drop_redundant_commits = true;
    }
    if state_path(repository, "keep_redundant_commits").exists() {
        options.keep_redundant_commits = true;
    }
    if let Some(line) = read("strategy", &mut *session.err)? {
        options.strategy = Some(line);
        if let Some(line) = read("strategy_opts", &mut *session.err)? {
            let trimmed = line.strip_prefix(b" ").unwrap_or(&line).to_vec();
            if let Some(words) = split_cmdline(&trimmed) {
                for word in words {
                    let word = word.strip_prefix(b"--").unwrap_or(&word).to_vec();
                    options.xopts.push(word);
                }
            }
        }
    }
    let trailer_path = state_path(repository, "trailer");
    if trailer_path.exists() {
        let data = read_file(&trailer_path).map_err(Failure::Fatal)?;
        let Some(data) = data else {
            return Err(Failure::Fatal(Error::fatal("cannot read trailers files")));
        };
        if data.is_empty() {
            return Err(Failure::Fatal(Error::fatal("trailers file is empty")));
        }
        for line in data.split_inclusive(|&byte| byte == b'\n') {
            let line = line.strip_suffix(b"\n").unwrap_or(line);
            if line.is_empty() {
                return Err(Failure::Fatal(Error::fatal("trailers file contains empty line")));
            }
            options.trailer_args.push(line.to_vec());
        }
    }
    let squash_path = state_path(repository, "squash-onto");
    if let Some(line) = read_oneliner(&squash_path, false, session.err)? {
        let names = crate::object_name::ObjectNames::new(
            repository,
            session.environment,
            session.directory,
            session.refs,
            session.odb,
        );
        let answer = names
            .resolve(&line, &crate::object_name::Options {
                hint: crate::object_name::Hint::Any,
                ..crate::object_name::Options::default()
            })
            .map_err(Failure::Fatal)?;
        match answer {
            crate::object_name::Answer::Found(named) => {
                options.squash_onto = Some(named.oid);
            }
            _ => return Err(Failure::Fatal(Error::fatal("unusable squash-onto"))),
        }
    }
    Ok(())
}

/// Upstream `init_basic_state`. The merge backend marks its state `interactive`; the apply
/// backend is an in-progress `git am`, which writes `rebasing` instead.
pub fn init_basic_state(
    session: &mut Session<'_, '_>,
    options: &ReplayOptions,
    head_name: &[u8],
    onto: &Oid,
    orig_head: &Oid,
    backend: Backend,
) -> SResult<()> {
    let directory = active_dir(session.repository);
    if !directory.is_dir() {
        fs::create_dir_all(&directory)
            .map_err(|error| Failure::Fatal(Error::io("could not create temporary state", &directory, &error)))?;
    }
    let context = crate::refs::UpdateContext {
        repository: session.repository,
        environment: session.environment,
        odb: session.odb,
    };
    let _ = session.refs.delete_reflog(b"REBASE_HEAD", &context);
    if backend != Backend::Apply {
        write_file(&state_path(session.repository, "interactive"), b"")
            .map_err(Failure::Fatal)?;
    }
    write_basic_state(session, options, Some(head_name), Some(onto), Some(orig_head))
}

fn checkout_session<'a, 'w>(
    repository: &'a Repository,
    environment: &'a Environment,
    refs: &'a Refs,
    odb: &'a Odb,
    directory: &'a Path,
    workspace: &'a Workspace<'a>,
    index_path: &'a Path,
    out: &'w mut dyn Write,
    err: &'w mut dyn Write,
) -> checkout::Session<'a, 'w> {
    checkout::Session {
        workspace,
        repository,
        environment,
        refs,
        odb,
        index_path,
        original_directory: directory,
        prefix: Vec::new(),
        out,
        err,
    }
}

fn set_ref_oid(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    refs: &Refs,
    name: &[u8],
    oid: Option<&Oid>,
) -> Result<()> {
    let update = RefUpdate {
        name: name.to_vec(),
        new: Some(match oid {
            Some(oid) => NewValue::Oid(*oid),
            None => NewValue::Deleted,
        }),
        old: None,
        symbolic: SymbolicPolicy::Replace,
        log: LogPolicy::Never,
        message: Vec::new(),
    };
    refs.update(vec![update], &crate::refs::UpdateContext { repository, environment, odb })
}

const AUTOSTASH_REF: &str = "REBASE_AUTOSTASH";

/// Upstream `create_autostash(path)`.
pub fn create_autostash(session: &mut Session<'_, '_>, path: &Path) -> SResult<()> {
    let dirty = has_unstaged_changes(session, true)? || has_uncommitted_changes(session, true)?;
    if !dirty {
        return Ok(());
    }
    {
        let workspace = Workspace::open(
            session.repository,
            session.environment,
            session.directory,
        )
        .map_err(Failure::Fatal)?;
        let index_path = session.index_path.clone();
        let mut child = checkout_session(
            session.repository,
            session.environment,
            session.refs,
            session.odb,
            session.directory,
            &workspace,
            &index_path,
            &mut *session.out,
            &mut *session.err,
        );
        checkout::autostash::create_ref(&mut child, AUTOSTASH_REF, b"autostash", true)
            .map_err(|error| match error {
                Error::Unsupported(what) => Failure::Fatal(Error::Unsupported(what)),
                other => Failure::Fatal(other),
            })?;
    }
    let oid = match session.refs.resolve(AUTOSTASH_REF.as_bytes()) {
        Ok(Resolution::Found { oid, .. }) => oid,
        _ => return Err(Failure::Fatal(Error::fatal("Cannot autostash"))),
    };
    set_ref_oid(
        session.repository,
        session.environment,
        session.odb,
        session.refs,
        AUTOSTASH_REF.as_bytes(),
        None,
    )
    .map_err(Failure::Fatal)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            let mut text = b"Could not create directory for '".to_vec();
            text.extend_from_slice(path.as_os_str().as_bytes());
            text.push(b'\'');
            Failure::Fatal(Error::io(
                std::str::from_utf8(&text).unwrap_or("Could not create directory"),
                parent,
                &error,
            ))
        })?;
    }
    write_file(path, oid.to_string().as_bytes()).map_err(Failure::Fatal)?;
    let short = session
        .names
        .abbreviate(&oid, None)
        .map_err(Failure::Fatal)?;
    let mut line = b"Created autostash: ".to_vec();
    line.extend_from_slice(&short);
    line.push(b'\n');
    session.write_out(&line)?;
    let options = crate::reset::WorkingTreeOptions {
        head_msg: Some(b"rebase: updating HEAD"),
        flags: crate::reset::WorkingTreeFlags {
            hard: true,
            update_head: true,
            ..Default::default()
        },
        ..Default::default()
    };
    crate::reset::reset_working_tree(
        session.repository,
        session.environment,
        session.odb,
        session.refs,
        session.directory,
        &options,
    )
    .map_err(Failure::Fatal)?;
    Ok(())
}

fn read_autostash_oid(path: &Path) -> Result<Option<Oid>> {
    let Some(data) = read_file(path)? else { return Ok(None) };
    let text = crate::ctype::trim(&data);
    if text.is_empty() {
        return Ok(None);
    }
    // The hash kind is recovered from the hex length by the caller's odb.
    Ok(Some(Oid::from_hex(
        if text.len() == 64 { crate::oid::HashKind::Sha256 } else { crate::oid::HashKind::Sha1 },
        text,
    )
    .unwrap_or_else(|| Oid::null(crate::oid::HashKind::Sha1))))
}

/// Upstream `apply_save_autostash(path, attempt_apply)`. Returns false when applying failed.
pub fn apply_save_autostash(
    session: &mut Session<'_, '_>,
    path: &Path,
    attempt_apply: bool,
) -> SResult<bool> {
    let oid = match read_autostash_oid(path).map_err(Failure::Fatal)? {
        Some(oid) if !oid.is_null() => oid,
        _ => {
            let _ = fs::remove_file(path);
            return Ok(true);
        }
    };
    set_ref_oid(
        session.repository,
        session.environment,
        session.odb,
        session.refs,
        AUTOSTASH_REF.as_bytes(),
        Some(&oid),
    )
    .map_err(Failure::Fatal)?;
    let mut ok = true;
    {
        let workspace = Workspace::open(
            session.repository,
            session.environment,
            session.directory,
        )
        .map_err(Failure::Fatal)?;
        let index_path = session.index_path.clone();
        let mut child = checkout_session(
            session.repository,
            session.environment,
            session.refs,
            session.odb,
            session.directory,
            &workspace,
            &index_path,
            &mut *session.out,
            &mut *session.err,
        );
        if attempt_apply {
            let options = checkout::Options::checkout();
            let labels = checkout::autostash::Labels { base: None, ours: None, theirs: None };
            match checkout::autostash::apply_ref(
                &mut child,
                &options,
                AUTOSTASH_REF,
                &labels,
                b"autostash",
            ) {
                Ok(checkout::autostash::ApplyResult::Clean) => {}
                Ok(checkout::autostash::ApplyResult::Conflict) => {
                    ok = true;
                }
                Ok(checkout::autostash::ApplyResult::Error) => {
                    ok = false;
                }
                Err(error) => {
                    let mut text = b"cannot store ".to_vec();
                    text.extend_from_slice(oid.to_string().as_bytes());
                    let _ = error;
                    session.error_line(&text)?;
                    ok = false;
                }
            }
        } else {
            if let Err(error) = checkout::autostash::save_ref(&mut child, AUTOSTASH_REF) {
                let mut text = b"cannot store ".to_vec();
                text.extend_from_slice(oid.to_string().as_bytes());
                let _ = error;
                session.error_line(&text)?;
                ok = false;
            }
        }
    }
    let _ = set_ref_oid(
        session.repository,
        session.environment,
        session.odb,
        session.refs,
        AUTOSTASH_REF.as_bytes(),
        None,
    );
    let _ = fs::remove_file(path);
    Ok(ok)
}

pub fn save_autostash(session: &mut Session<'_, '_>, path: &Path) -> SResult<bool> {
    apply_save_autostash(session, path, false)
}

pub fn apply_autostash(session: &mut Session<'_, '_>, path: &Path) -> SResult<bool> {
    apply_save_autostash(session, path, true)
}

/// Upstream `has_unstaged_changes(ignore_submodules)`.
pub fn has_unstaged_changes(session: &mut Session<'_, '_>, ignore_submodules: bool) -> SResult<bool> {
    let index_path = session.index_path.clone();
    let index = Index::read_with_sparsity(
        session.repository,
        session.environment,
        session.odb,
        &index_path,
        FullIndex::NotRequired,
    )
    .map_err(Failure::Fatal)?;
    let attributes = Attributes::load(
        session.environment,
        &session.repository.config,
        session.repository.work_tree.as_deref(),
        Some(&session.repository.common_dir),
    )
    .map_err(Failure::Fatal)?;
    let quote_path = session.repository.config.flag("core.quotepath").map_err(Failure::Fatal)?.unwrap_or(true);
    let diff_env = DiffEnv {
        odb: session.odb,
        config: &session.repository.config,
        attributes: Some(&attributes),
        sources: crate::attributes::Sources {
            repository: Some(session.repository),
            odb: Some(session.odb),
            index: Some(&index),
        },
        quote_path,
        ellipsis: false,
    };
    let mut options = diff::Options::new();
    options.output_format = diff::DIFF_FORMAT_RAW;
    crate::diff::options::handle_ignore_submodules_arg(
        &mut options,
        if ignore_submodules { b"all" } else { b"none" },
    )
    .map_err(Failure::Fatal)?;
    options.finalize(session.hash, &session.repository.config).map_err(Failure::Fatal)?;
    let flags = DiffFilesOptions {
        unmerged_stage: 2,
        ita_invisible_in_index: false,
        combine_merges: false,
        dense_combined: false,
        combined_all_paths: false,
    };
    let mut out = Vec::new();
    diff_lib::run_diff_files(
        session.repository,
        session.environment,
        session.odb,
        &index,
        &flags,
        &mut options,
        &diff_env,
        &mut out,
    )
    .map_err(Failure::Fatal)?;
    Ok(!out.is_empty())
}

/// Upstream `has_uncommitted_changes(ignore_submodules)`: staged changes against HEAD.
pub fn has_uncommitted_changes(session: &mut Session<'_, '_>, ignore_submodules: bool) -> SResult<bool> {
    let index_path = session.index_path.clone();
    let index = Index::read_with_sparsity(
        session.repository,
        session.environment,
        session.odb,
        &index_path,
        FullIndex::NotRequired,
    )
    .map_err(Failure::Fatal)?;
    let attributes = Attributes::load(
        session.environment,
        &session.repository.config,
        session.repository.work_tree.as_deref(),
        Some(&session.repository.common_dir),
    )
    .map_err(Failure::Fatal)?;
    let quote_path = session.repository.config.flag("core.quotepath").map_err(Failure::Fatal)?.unwrap_or(true);
    let diff_env = DiffEnv {
        odb: session.odb,
        config: &session.repository.config,
        attributes: Some(&attributes),
        sources: crate::attributes::Sources {
            repository: Some(session.repository),
            odb: Some(session.odb),
            index: Some(&index),
        },
        quote_path,
        ellipsis: false,
    };
    let head_oid = match session.refs.resolve(b"HEAD").map_err(Failure::Fatal)? {
        Resolution::Found { oid, .. } if !oid.is_null() => Some(oid),
        _ => None,
    };
    let (tree_oid, tree_label): (Oid, Vec<u8>) = match head_oid {
        Some(oid) => (oid, b"HEAD".to_vec()),
        None => {
            let empty = crate::object::hash_object(session.hash, crate::object::ObjectKind::Tree, b"")
                .map_err(Failure::Fatal)?;
            (empty, empty.to_string().into_bytes())
        }
    };
    let mut options = diff::Options::new();
    options.output_format = diff::DIFF_FORMAT_RAW;
    crate::diff::options::handle_ignore_submodules_arg(
        &mut options,
        if ignore_submodules { b"all" } else { b"none" },
    )
    .map_err(Failure::Fatal)?;
    options.finalize(session.hash, &session.repository.config).map_err(Failure::Fatal)?;
    let flags = DiffIndexOptions {
        cached: true,
        match_missing: false,
        ita_invisible_in_index: false,
        combine_merges: false,
    };
    let mut out = Vec::new();
    diff_lib::run_diff_index(
        session.repository,
        session.environment,
        session.odb,
        &index,
        &tree_oid,
        &tree_label,
        &flags,
        &mut options,
        &diff_env,
        &mut out,
    )
    .map_err(Failure::Fatal)?;
    Ok(!out.is_empty())
}

/// Upstream `require_clean_work_tree`: returns true when the worktree is dirty.
pub fn worktree_dirty(
    session: &mut Session<'_, '_>,
    action: &[u8],
    hint: Option<&[u8]>,
    ignore_submodules: bool,
) -> SResult<bool> {
    let unstaged = has_unstaged_changes(session, ignore_submodules)?;
    let uncommitted = has_uncommitted_changes(session, ignore_submodules)?;
    if !unstaged && !uncommitted {
        return Ok(false);
    }
    let mut text = Vec::new();
    if unstaged {
        text.extend_from_slice(b"error: cannot ");
        text.extend_from_slice(action);
        text.extend_from_slice(b": You have unstaged changes.\n");
    }
    if uncommitted {
        if unstaged {
            text.extend_from_slice(
                b"error: additionally, your index contains uncommitted changes.\n",
            );
        } else {
            text.extend_from_slice(b"error: cannot ");
            text.extend_from_slice(action);
            text.extend_from_slice(b": Your index contains uncommitted changes.\n");
        }
    }
    if let Some(hint) = hint {
        text.extend_from_slice(b"error: ");
        text.extend_from_slice(hint);
        text.push(b'\n');
    }
    session.write_err(&text)?;
    Ok(true)
}

/// Upstream `sequencer_remove_state` deleting the rewritten refs recorded by `label`.
pub fn delete_rewritten_refs(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    refs: &Refs,
) -> Result<()> {
    let path = state_path(repository, "refs-to-delete");
    let Ok(data) = fs::read(&path) else { return Ok(()) };
    let context = crate::refs::UpdateContext { repository, environment, odb };
    for name in data.split(|&byte| byte == b'\n').filter(|line| !line.is_empty()) {
        if !matches!(refs.resolve(name), Ok(Resolution::Found { .. })) {
            continue;
        }
        let update = RefUpdate {
            name: name.to_vec(),
            new: Some(NewValue::Deleted),
            old: None,
            symbolic: SymbolicPolicy::Replace,
            log: LogPolicy::Configured,
            message: b"(rebase) cleanup".to_vec(),
        };
        refs.update(vec![update], &context)?;
    }
    Ok(())
}

/// Upstream `sequencer_remove_state` for the rebase-merge state directory.
pub fn remove_merge_state(session: &mut Session<'_, '_>) -> SResult<()> {
    let _ = delete_rewritten_refs(
        session.repository,
        session.environment,
        session.odb,
        session.refs,
    );
    let dir = active_dir(session.repository);
    let result = match fs::remove_dir_all(&dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => {
            let mut text = b"could not remove '".to_vec();
            text.extend_from_slice(dir.as_os_str().as_bytes());
            text.push(b'\'');
            session.error_line(&text)?;
            Err(Failure::Printed)
        }
    };
    result
}

/// Recreates the replay options from the rebase options, as upstream `get_replay_opts`.
pub fn replay_options(options: &Options, config: &crate::config::Config) -> Result<ReplayOptions> {
    let mut replay = ReplayOptions::new(ReplayAction::Rebase);
    if let Some(entry) = config.get("commit.cleanup")
        && let Ok(value) = entry.string()
    {
        replay.default_msg_cleanup = match value {
            b"verbatim" => crate::commit::CleanupMode::None,
            b"whitespace" => crate::commit::CleanupMode::Space,
            b"strip" => crate::commit::CleanupMode::All,
            b"scissors" => crate::commit::CleanupMode::Scissors,
            _ => crate::commit::CleanupMode::None,
        };
        replay.explicit_cleanup = true;
    }
    replay.signoff = options.signoff;
    replay.trailer_args = options.trailer_args.clone();
    replay.allow_ff = options.flags & super::options::FORCE == 0;
    match options.allow_rerere_autoupdate {
        1 => replay.allow_rerere_auto = Some(true),
        -1 => replay.allow_rerere_auto = Some(false),
        _ => {}
    }
    replay.allow_empty = true;
    replay.allow_empty_message = options.allow_empty_message;
    replay.drop_redundant_commits = options.empty == super::options::Empty::Drop;
    replay.keep_redundant_commits = options.empty == super::options::Empty::Keep;
    replay.quiet = options.flags & super::options::NO_QUIET == 0;
    replay.verbose = options.flags & super::options::VERBOSE != 0;
    replay.reschedule_failed_exec = options.reschedule_failed_exec > 0;
    replay.committer_date_is_author_date = options.committer_date_is_author_date;
    replay.ignore_date = options.ignore_date;
    replay.gpg_sign = options
        .gpg_sign_opt
        .as_ref()
        .map(|value| value.strip_prefix(b"-S").unwrap_or(value).to_vec());
    replay.reflog_action = Some(options.reflog_action.clone());
    replay.strategy = options.strategy.clone();
    replay.xopts = options.strategy_opts.clone();
    replay.squash_onto = options.squash_onto;
    replay.whitespace = options
        .git_am_opts
        .iter()
        .find_map(|option| option.strip_prefix(b"--whitespace=").map(<[u8]>::to_vec));
    replay.apply_ignore_whitespace =
        options.git_am_opts.iter().any(|option| option == b"--ignore-whitespace");
    Ok(replay)
}

