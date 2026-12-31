//! The staging rules of `git add`: turning a worktree path into an index entry.

use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::environment::Environment;
use crate::index::{AddOptions, Entry, Index, Stage, Storage, Trust, Worktree};
use crate::loose;
use crate::object::ObjectKind;
use crate::odb::{Notices, Odb};
use crate::repository::Repository;
use crate::{Error, Result};

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct StageFlags {
    /// Prints `add` and `remove` lines, as `-v` and `--dry-run` do.
    pub announce: bool,
    pub pretend: bool,
    pub intent: bool,
    pub renormalize: bool,
}

pub(crate) fn remove_from_index(
    index: &mut Index,
    path: &[u8],
    announce: bool,
    pretend: bool,
    out: &mut dyn Write,
) -> Result<()> {
    if announce {
        write_out(out, b"remove '")?;
        write_out(out, path)?;
        write_out(out, b"'\n")?;
    }
    if !pretend {
        index.remove(path)?;
    }
    Ok(())
}

pub(crate) fn write_out(out: &mut dyn Write, bytes: &[u8]) -> Result<()> {
    out.write_all(bytes).map_err(|error| {
        if error.kind() == std::io::ErrorKind::BrokenPipe {
            Error::ClosedOutput
        } else {
            Error::fatal(format!("write failure on standard output: {}", crate::error::errno_text(&error)))
        }
    })
}

fn announce_add(out: &mut dyn Write, path: &[u8]) -> Result<()> {
    write_out(out, b"add '")?;
    write_out(out, path)?;
    write_out(out, b"'\n")
}

fn stat_path(path: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(path))
}

fn strip_trailing_slashes(path: &[u8]) -> &[u8] {
    let mut end = path.len();
    while end > 0 && path[end - 1] == b'/' {
        end -= 1;
    }
    &path[..end]
}

fn existing_entry(index: &Index, path: &[u8]) -> Result<Option<Entry>> {
    let stages = index.stages(path)?;
    for wanted in [Stage::Ours, Stage::Base, Stage::Theirs] {
        if let Some(entry) = stages.iter().find(|entry| entry.stage == wanted) {
            return Ok(Some(entry.clone()));
        }
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn stage_file(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &mut Index,
    worktree: &Worktree<'_>,
    writer: &loose::Writer<'_>,
    path: &[u8],
    flags: StageFlags,
    out: &mut dyn Write,
    notices: &Notices,
) -> Result<bool> {
    let meta = worktree
        .lstat(path)
        .map_err(|error| Error::io("unable to stat", stat_path(path), &error))?;
    if !meta.is_file() && !meta.is_symlink() && !meta.is_dir() {
        notices.error(
            [
                path,
                b": can only add regular files, symbolic links or git-directories",
            ]
            .concat(),
        );
        return Ok(false);
    }
    let entry_path = if meta.is_dir() { strip_trailing_slashes(path) } else { path };
    let icase = repository.config.flag("core.ignorecase")?.unwrap_or(false);
    index.expand_to_path(repository, environment, odb, entry_path, icase)?;
    let adjusted;
    let entry_path = if icase && entry_path.contains(&b'/') {
        adjusted = adjust_dirname_case(index, entry_path);
        adjusted.as_slice()
    } else {
        entry_path
    };
    let old = existing_entry(index, entry_path)?;
    let mode = worktree.mode(old.as_ref(), &meta);

    let alias = if flags.renormalize {
        None
    } else {
        index.find(entry_path, Stage::Merged)?.cloned()
    };
    if let Some(alias) = &alias {
        let mut probe = alias.clone();
        probe.skip_worktree = false;
        probe.assume_valid = false;
        if worktree.matches(index, &probe, &meta, Trust::Files)? {
            return Ok(true);
        }
    }

    if flags.intent {
        let oid = writer.write(ObjectKind::Blob, b"", || {
            Error::failed(b"cannot create an empty blob in the object database".to_vec())
        })?;
        let was_same = alias
            .as_ref()
            .is_some_and(|alias| alias.oid == oid && alias.mode == mode);
        if !flags.pretend && alias.is_none() {
            let mut entry = Entry::new(entry_path.to_vec(), Stage::Merged, mode, oid);
            entry.intent_to_add = true;
            match index.add(entry, AddOptions { add: true, replace: true }, worktree.settings()) {
                Ok(true) => {}
                Ok(false) => {}
                Err(Error::Failed { message, .. }) => {
                    notices.error(message);
                    notices.error(add_failed(entry_path));
                    return Ok(false);
                }
                Err(error) => return Err(error),
            }
        }
        if flags.announce && !was_same {
            announce_add(out, path)?;
        }
        return Ok(true);
    }

    let storage = if flags.pretend { Storage::HashOnly } else { Storage::Write };
    let empty_index;
    let source_index = if flags.renormalize {
        empty_index = Index::empty(odb.hash());
        &empty_index
    } else {
        &*index
    };
    let oid = match worktree.hash_file(source_index, path, &meta, storage) {
        Ok(oid) => oid,
        Err(Error::Failed { message, .. }) => {
            notices.error(message);
            notices.error([b"unable to index file '".as_slice(), path, b"'" as _].concat());
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    let was_same = alias
        .as_ref()
        .is_some_and(|alias| alias.oid == oid && alias.mode == mode);
    if !flags.pretend {
        let entry = worktree.entry(entry_path, mode, oid, &meta);
        match index.add(entry, AddOptions { add: true, replace: true }, worktree.settings()) {
            Ok(true) => {}
            Ok(false) => {
                notices.error(add_failed(entry_path));
                return Ok(false);
            }
            Err(Error::Failed { message, .. }) => {
                notices.error(message);
                notices.error(add_failed(entry_path));
                return Ok(false);
            }
            Err(error) => return Err(error),
        }
    }
    if flags.announce && !was_same {
        announce_add(out, path)?;
    }
    Ok(true)
}

fn add_failed(path: &[u8]) -> Vec<u8> {
    [b"unable to add '".as_slice(), path, b"' to index"].concat()
}

/// Upstream `adjust_dirname_case`: folds the case of each directory component that the index
/// already has, so a path added with a different directory case joins the existing directory.
fn adjust_dirname_case(index: &Index, path: &[u8]) -> Vec<u8> {
    let mut adjusted = path.to_vec();
    let mut start = 0usize;
    while let Some(offset) = adjusted[start..].iter().position(|&byte| byte == b'/') {
        let slash = start + offset;
        let prefix = &adjusted[..slash];
        let found = index.entries().iter().find_map(|entry| {
            (entry.path.get(slash) == Some(&b'/') && entry.path[..slash].eq_ignore_ascii_case(prefix))
                .then(|| entry.path[..slash].to_vec())
        });
        if let Some(canonical) = found {
            adjusted[..slash].copy_from_slice(&canonical);
        }
        start = slash + 1;
    }
    adjusted
}
