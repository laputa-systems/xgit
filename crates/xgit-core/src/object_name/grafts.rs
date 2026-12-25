//! Replaced and cut commit parents: `info/grafts` and the shallow boundary file.

use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::advice::{Advice, Topic};
use crate::ctype;
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::odb::{Commit, Notices};
use crate::oid::{HashKind, Oid};
use crate::repository::Repository;
use crate::{Error, Result};

const GRAFT_ADVICE: &[u8] = b"Support for <GIT_DIR>/info/grafts is deprecated\n\
and will be removed in a future Git version.\n\
\n\
Please use \"git replace --convert-graft-file\"\n\
to convert the grafts into replace refs.\n\
\n\
Turn this message off by running\n\
\"git config set advice.graftFileDeprecated false\"";

#[derive(Default)]
struct Loaded {
    table: HashMap<Oid, Vec<Oid>>,
}

#[derive(Default)]
pub(super) struct Grafts {
    loaded: OnceCell<Loaded>,
}

pub(super) struct Context<'a> {
    pub repository: &'a Repository,
    pub environment: &'a Environment,
    pub directory: &'a Path,
    pub hash: HashKind,
    pub notices: &'a Notices,
}

impl Grafts {
    pub(super) fn parents<'c>(
        &self,
        context: &Context<'_>,
        oid: &Oid,
        commit: &'c Commit,
    ) -> Result<Cow<'c, [Oid]>> {
        if self.loaded.get().is_none() {
            let loaded = load(context)?;
            let _ = self.loaded.set(loaded);
        }
        let Some(loaded) = self.loaded.get() else {
            return Err(Error::fatal("graft table was not read"));
        };
        match loaded.table.get(oid) {
            Some(parents) => Ok(Cow::Owned(parents.clone())),
            None => Ok(Cow::Borrowed(&commit.parents)),
        }
    }
}

fn load(context: &Context<'_>) -> Result<Loaded> {
    let mut loaded = Loaded::default();
    let graft_path = match context.environment.get("GIT_GRAFT_FILE") {
        Some(path) => PathBuf::from(path),
        None => context.repository.common_dir.join("info/grafts"),
    };
    read_grafts(context, &graft_path, &mut loaded)?;
    let shallow_path = shallow_path(context);
    if let Some(path) = shallow_path {
        read_shallow(&path, context.hash, &mut loaded)?;
    }
    Ok(loaded)
}

fn shallow_path(context: &Context<'_>) -> Option<PathBuf> {
    match context.environment.get("GIT_SHALLOW_FILE") {
        Some(path) if path.is_empty() => None,
        Some(path) => Some(context.directory.join(path)),
        None => Some(context.repository.common_dir.join("shallow")),
    }
}

fn read_grafts(context: &Context<'_>, path: &Path, loaded: &mut Loaded) -> Result<()> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(());
        }
        Err(error) => {
            context.notices.warning(message([
                &"unable to open '" as _,
                &path as _,
                &"': " as _,
                &errno_text(&error) as _,
            ]));
            return Ok(());
        }
    };
    let advice = Advice::load(context.environment, &context.repository.config)?;
    if advice.is_enabled(Topic::GraftFileDeprecated) {
        context.notices.hint(GRAFT_ADVICE);
    }
    for line in bytes.split_inclusive(|&byte| byte == b'\n') {
        let trimmed = ctype::trim_end(line);
        if trimmed.is_empty() || trimmed[0] == b'#' {
            continue;
        }
        match parse_graft_line(trimmed, context.hash) {
            Some((oid, parents)) => {
                if let std::collections::hash_map::Entry::Vacant(slot) = loaded.table.entry(oid) {
                    slot.insert(parents);
                } else {
                    context
                        .notices
                        .error([b"duplicate graft data: ".as_slice(), trimmed].concat());
                }
            }
            None => {
                context.notices.error([b"bad graft data: ".as_slice(), trimmed].concat());
            }
        }
    }
    Ok(())
}

fn parse_graft_line(line: &[u8], hash: HashKind) -> Option<(Oid, Vec<Oid>)> {
    let hex = hash.hex_len();
    if line.len() < hex {
        return None;
    }
    let oid = Oid::from_hex(hash, &line[..hex])?;
    let mut parents = Vec::new();
    let mut at = hex;
    while at < line.len() {
        if !ctype::is_space(line[at]) {
            return None;
        }
        at += 1;
        let end = at.checked_add(hex)?;
        if end > line.len() {
            return None;
        }
        parents.push(Oid::from_hex(hash, &line[at..end])?);
        at = end;
    }
    Some((oid, parents))
}

fn read_shallow(path: &Path, hash: HashKind, loaded: &mut Loaded) -> Result<()> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(());
        }
        Err(error) => return Err(Error::io("cannot read", path, &error)),
    };
    if bytes.is_empty() {
        return Ok(());
    }
    let hex = hash.hex_len();
    for line in bytes.split_inclusive(|&byte| byte == b'\n') {
        let text = line.strip_suffix(b"\n").unwrap_or(line);
        let text = text.strip_suffix(b"\r").unwrap_or(text);
        if text.len() < hex {
            return Err(Error::Fatal([b"bad shallow line: ", line].concat()));
        }
        let Some(oid) = Oid::from_hex(hash, &text[..hex]) else {
            return Err(Error::Fatal([b"bad shallow line: ", line].concat()));
        };
        loaded.table.insert(oid, Vec::new());
    }
    Ok(())
}
