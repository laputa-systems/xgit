use std::fs;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::time::Duration;

use crate::config::Config;
use crate::lockfile::{Lock, LockOptions};
use crate::object_name::ObjectNames;
use crate::permissions::Sharing;
use crate::refs::Refs;
use crate::repository::Repository;
use crate::{Error, Result};

use super::display::{display_width, quote_path, write_name_quoted};
use super::fs::{bytes, remove_recursively, strip_suffix};
use super::list::{prune_reason, should_prune_worktree, Worktree};

pub struct ListOptions {
    pub porcelain: bool,
    pub verbose: bool,
    pub terminator: u8,
    pub expire: u64,
}

pub fn list(
    repository: &Repository,
    refs: &Refs,
    names: &ObjectNames<'_>,
    config: &Config,
    options: &ListOptions,
    out: &mut dyn std::io::Write,
) -> Result<()> {
    let quote_fully = config.flag("core.quotepath")?.unwrap_or(true);
    let mut entries = super::list::get_worktrees(repository, refs)?;
    entries[1..].sort_by(|a, b| a.path.cmp(&b.path));
    for wt in &mut entries {
        prune_reason(repository, wt, options.expire);
    }
    if options.porcelain {
        let mut buffer = Vec::new();
        for wt in &entries {
            show_porcelain(wt, options.terminator, quote_fully, &mut buffer);
        }
        out.write_all(&buffer).map_err(|error| write_failure(&error))?;
        return Ok(());
    }
    let mut display: Vec<(Vec<u8>, usize)> = Vec::with_capacity(entries.len());
    let mut max_width = 0usize;
    let mut abbreviations: Vec<Vec<u8>> = Vec::with_capacity(entries.len());
    let mut abbrev_width = 0usize;
    for wt in &entries {
        let shown = quote_path(&wt.path, quote_fully);
        let width = display_width(&shown);
        max_width = max_width.max(width);
        display.push((shown, width));
        let abbreviation = names.abbreviate(&wt.head_oid, None)?;
        abbrev_width = abbrev_width.max(abbreviation.len());
        abbreviations.push(abbreviation);
    }
    let mut buffer = Vec::new();
    for (index, wt) in entries.iter().enumerate() {
        let (shown, width) = &display[index];
        buffer.extend_from_slice(shown);
        let padding = 1 + max_width.saturating_sub(*width);
        buffer.extend(std::iter::repeat_n(b' ', padding));
        if wt.is_bare {
            buffer.extend_from_slice(b"(bare)");
        } else {
            let abbreviation = &abbreviations[index];
            buffer.extend_from_slice(abbreviation);
            buffer.extend(std::iter::repeat_n(b' ', abbrev_width.saturating_sub(abbreviation.len())));
            buffer.push(b' ');
            if wt.is_detached {
                buffer.extend_from_slice(b"(detached HEAD)");
            } else if let Some(head) = &wt.head_ref {
                let short = refs.shorten(head, false)?;
                buffer.push(b'[');
                buffer.extend_from_slice(&short);
                buffer.push(b']');
            } else {
                buffer.extend_from_slice(b"(error)");
            }
        }
        match &wt.lock_reason {
            Some(reason) if options.verbose && !reason.is_empty() => {
                buffer.extend_from_slice(b"\n\tlocked: ");
                buffer.extend_from_slice(reason);
            }
            Some(_) => buffer.extend_from_slice(b" locked"),
            None => {}
        }
        match &wt.prune_reason {
            Some(reason) if options.verbose => {
                buffer.extend_from_slice(b"\n\tprunable: ");
                buffer.extend_from_slice(reason);
            }
            Some(_) => buffer.extend_from_slice(b" prunable"),
            None => {}
        }
        buffer.push(b'\n');
    }
    out.write_all(&buffer).map_err(|error| write_failure(&error))?;
    Ok(())
}

fn show_porcelain(wt: &Worktree, terminator: u8, quote_fully: bool, out: &mut Vec<u8>) {
    out.extend_from_slice(b"worktree ");
    out.extend_from_slice(&wt.path);
    out.push(terminator);
    if wt.is_bare {
        out.extend_from_slice(b"bare");
        out.push(terminator);
    } else {
        out.extend_from_slice(b"HEAD ");
        out.extend_from_slice(wt.head_oid.to_string().as_bytes());
        out.push(terminator);
        if wt.is_detached {
            out.extend_from_slice(b"detached");
            out.push(terminator);
        } else if let Some(head) = &wt.head_ref {
            out.extend_from_slice(b"branch ");
            out.extend_from_slice(head);
            out.push(terminator);
        }
    }
    if let Some(reason) = &wt.lock_reason {
        out.extend_from_slice(b"locked");
        if reason.is_empty() {
            out.push(terminator);
        } else {
            out.push(b' ');
            write_name_quoted(reason, terminator, quote_fully, out);
        }
    }
    if let Some(reason) = &wt.prune_reason {
        out.extend_from_slice(b"prunable ");
        out.extend_from_slice(reason);
        out.push(terminator);
    }
    out.push(terminator);
}

fn write_failure(error: &std::io::Error) -> Error {
    if error.kind() == std::io::ErrorKind::BrokenPipe {
        return Error::ClosedOutput;
    }
    Error::fatal(format!(
        "write failure on standard output: {}",
        crate::error::errno_text(error)
    ))
}

pub struct PruneOptions {
    pub show_only: bool,
    pub verbose: bool,
    pub expire: u64,
}

fn prune_worktree(repository: &Repository, id: &[u8], reason: &[u8], options: &PruneOptions, err: &mut dyn std::io::Write) {
    if options.show_only || options.verbose {
        let mut line = b"Removing worktrees/".to_vec();
        line.extend_from_slice(id);
        line.extend_from_slice(b": ");
        line.extend_from_slice(reason);
        line.push(b'\n');
        let _ = err.write_all(&line);
    }
    if options.show_only {
        return;
    }
    let path = repository.common_dir.join("worktrees").join(std::ffi::OsStr::from_bytes(id));
    if let Err(error) = remove_recursively(&path) {
        let text = crate::error::message([
            &"failed to delete '" as _,
            &path.as_path() as _,
            &"': " as _,
            &crate::error::errno_text(&error) as _,
        ]);
        let _ = err.write_all(&[b"error: ".as_slice(), &text, b"\n"].concat());
    }
}

struct Kept {
    path: Vec<u8>,
    id: Option<Vec<u8>>,
}

pub fn prune(repository: &Repository, options: &PruneOptions, err: &mut dyn std::io::Write) -> Result<()> {
    let worktrees = repository.common_dir.join("worktrees");
    let Ok(read) = fs::read_dir(&worktrees) else { return Ok(()) };
    let mut kept: Vec<Kept> = Vec::new();
    for entry in read.flatten() {
        let id = entry.file_name().as_os_str().as_bytes().to_vec();
        match should_prune_worktree(repository, &id, options.expire) {
            Some((reason, _)) if !reason.is_empty() => prune_worktree(repository, &id, &reason, options, err),
            Some((_, Some(path))) => kept.push(Kept { path, id: Some(id) }),
            _ => {}
        }
    }
    let mut main_path = bytes(&repository.common_dir).to_vec();
    if main_path.ends_with(b"/.") {
        main_path.truncate(main_path.len() - 2);
    }
    kept.push(Kept { path: main_path, id: None });
    kept.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then_with(|| match (&a.id, &b.id) {
                (None, None) => std::cmp::Ordering::Equal,
                (None, Some(_)) => std::cmp::Ordering::Less,
                (Some(_), None) => std::cmp::Ordering::Greater,
                (Some(left), Some(right)) => left.cmp(right),
            })
    });
    for index in 1..kept.len() {
        if kept[index].path == kept[index - 1].path
            && let Some(id) = &kept[index].id
        {
            prune_worktree(repository, id, b"duplicate entry", options, err);
        }
    }
    if !options.show_only {
        let _ = fs::remove_dir(&worktrees);
    }
    Ok(())
}

pub fn write_locked_file(repository: &Repository, path: &Path, contents: &[u8]) -> Result<()> {
    let sharing = Sharing::from_config(&repository.config)?;
    let options = LockOptions {
        timeout: Some(Duration::from_millis(1000)),
        sharing,
        ..LockOptions::default()
    };
    let mut lock = Lock::try_acquire(path, options).map_err(|error| {
        Error::Fatal(crate::error::message([
            &"could not write to '" as _,
            &path as _,
            &"': " as _,
            &crate::error::errno_text(&error) as _,
        ]))
    })?;
    lock.write_all(contents).map_err(|error| {
        Error::Fatal(crate::error::message([
            &"could not write to '" as _,
            &path as _,
            &"': " as _,
            &crate::error::errno_text(&error) as _,
        ]))
    })?;
    lock.commit().map_err(|error| {
        Error::Fatal(crate::error::message([
            &"could not close '" as _,
            &path as _,
            &"': " as _,
            &crate::error::errno_text(&error) as _,
        ]))
    })
}

pub fn lock(repository: &Repository, refs: &Refs, prefix: &[u8], arg: &[u8], reason: &[u8]) -> Result<()> {
    let entries = super::list::get_worktrees(repository, refs)?;
    let Some(wt) = super::list::find_worktree(&entries, prefix, arg) else {
        return Err(Error::Fatal(crate::error::message([
            &"'" as _,
            &arg as _,
            &"' is not a working tree" as _,
        ])));
    };
    if wt.is_main {
        return Err(Error::fatal("The main working tree cannot be locked or unlocked"));
    }
    if let Some(old) = &wt.lock_reason {
        let text = if !old.is_empty() {
            crate::error::message([&"'" as _, &arg as _, &"' is already locked, reason: " as _, &&old[..] as _])
        } else {
            crate::error::message([&"'" as _, &arg as _, &"' is already locked" as _])
        };
        return Err(Error::Fatal(text));
    }
    let id = wt.id.clone().unwrap_or_default();
    let path = repository.common_dir.join("worktrees").join(std::ffi::OsStr::from_bytes(&id)).join("locked");
    let mut contents = reason.to_vec();
    if !contents.is_empty() {
        contents.push(b'\n');
    }
    write_locked_file(repository, &path, &contents)
}

pub fn unlock(repository: &Repository, refs: &Refs, prefix: &[u8], arg: &[u8]) -> Result<()> {
    let entries = super::list::get_worktrees(repository, refs)?;
    let Some(wt) = super::list::find_worktree(&entries, prefix, arg) else {
        return Err(Error::Fatal(crate::error::message([
            &"'" as _,
            &arg as _,
            &"' is not a working tree" as _,
        ])));
    };
    if wt.is_main {
        return Err(Error::fatal("The main working tree cannot be locked or unlocked"));
    }
    if wt.lock_reason.is_none() {
        return Err(Error::Fatal(crate::error::message([
            &"'" as _,
            &arg as _,
            &"' is not locked" as _,
        ])));
    }
    let id = wt.id.clone().unwrap_or_default();
    let path = repository.common_dir.join("worktrees").join(std::ffi::OsStr::from_bytes(&id)).join("locked");
    if let Err(error) = fs::remove_file(&path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            let mut line = b"warning: unable to unlink '".to_vec();
            line.extend_from_slice(bytes(&path));
            line.extend_from_slice(b"': ");
            line.extend_from_slice(crate::error::errno_text(&error).as_bytes());
            line.push(b'\n');
            return Err(Error::Failed { message: line, status: 1 });
        }
    }
    Ok(())
}

pub fn delete_git_dir(repository: &Repository, id: &[u8], err: &mut dyn std::io::Write) -> bool {
    let path = repository.common_dir.join("worktrees").join(std::ffi::OsStr::from_bytes(id));
    match remove_recursively(&path) {
        Ok(()) => true,
        Err(error) => {
            let text = crate::error::message([
                &"failed to delete '" as _,
                &path.as_path() as _,
                &"': " as _,
                &crate::error::errno_text(&error) as _,
            ]);
            let _ = err.write_all(&[b"error: ".as_slice(), &text, b"\n"].concat());
            false
        }
    }
}

pub fn delete_worktrees_dir_if_empty(repository: &Repository) {
    let _ = fs::remove_dir(repository.common_dir.join("worktrees"));
}

pub fn main_path(common_dir: &Path) -> Vec<u8> {
    let raw = bytes(common_dir).to_vec();
    strip_suffix(&raw, b"/.git").to_vec()
}

