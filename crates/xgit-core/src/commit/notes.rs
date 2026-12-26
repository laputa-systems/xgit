//! Copying notes across `git commit --amend`, as upstream `notes-utils.c` does.

use std::collections::BTreeMap;
use std::os::unix::ffi::OsStrExt as _;

use crate::commit_object::Commit;
use crate::environment::Environment;
use crate::ident::{self, IdentFlags, IdentSettings};
use crate::loose;
use crate::object::ObjectKind;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::refs::{LogPolicy, NewValue, OldValue, RefUpdate, Refs, Resolution, SymbolicPolicy, UpdateContext};
use crate::repository::Repository;
use crate::tree::{self, Mode, TreeEntry};
use crate::{Error, Result};

const MESSAGE: &[u8] = b"Notes added by 'git commit --amend'\n";

fn warning(text: &[u8]) {
    let _ = std::io::Write::write_all(&mut std::io::stderr().lock(), &[b"warning: ", text, b"\n"].concat());
}

fn matches_glob(pattern: &[u8], text: &[u8]) -> bool {
    crate::wildmatch::matches(pattern, text, crate::wildmatch::Flags::default())
}

fn add_refs_by_glob(refs: &Refs, out: &mut Vec<Vec<u8>>, pattern: &[u8]) -> Result<()> {
    for reference in refs.list(b"")? {
        if matches_glob(pattern, &reference.name) && !out.contains(&reference.name) {
            out.push(reference.name);
        }
    }
    Ok(())
}

fn read_leaves(odb: &Odb, tree_oid: &Oid, prefix: &mut Vec<u8>, out: &mut BTreeMap<Vec<u8>, (Mode, Oid)>) -> Result<()> {
    let Some((peeled, object)) = odb.read_peeled(tree_oid, ObjectKind::Tree).map_err(read_error)? else {
        return Ok(());
    };
    for entry in tree::entries(&object.data, peeled.kind()) {
        let entry = entry?;
        let length = prefix.len();
        prefix.extend_from_slice(entry.name);
        if entry.mode == Mode::DIRECTORY {
            prefix.push(b'/');
            read_leaves(odb, &entry.oid, prefix, out)?;
        } else {
            out.insert(prefix.clone(), (entry.mode, entry.oid));
        }
        prefix.truncate(length);
    }
    Ok(())
}

fn read_error(error: crate::odb::ReadError) -> Error {
    match error {
        crate::odb::ReadError::Failed(error) => error,
        crate::odb::ReadError::Corrupt(text) => Error::Fatal(text),
    }
}

fn build_tree(writer: &loose::Writer<'_>, entries: &[(&[u8], Oid)]) -> Result<Oid> {
    let mut list: Vec<TreeEntry> = Vec::new();
    let mut at = 0usize;
    while at < entries.len() {
        let (path, oid) = entries[at];
        match path.iter().position(|&byte| byte == b'/') {
            None => {
                list.push(TreeEntry {
                    mode: u32::from(Mode::FILE.bits()),
                    name: path.to_vec(),
                    oid,
                });
                at += 1;
            }
            Some(slash) => {
                let name = path[..slash].to_vec();
                let mut child: Vec<(&[u8], Oid)> = Vec::new();
                while at < entries.len()
                    && entries[at].0.len() > slash
                    && entries[at].0.starts_with(&path[..slash + 1])
                {
                    child.push((&entries[at].0[slash + 1..], entries[at].1));
                    at += 1;
                }
                let child_oid = build_tree(writer, &child)?;
                list.push(TreeEntry {
                    mode: u32::from(Mode::DIRECTORY.bits()),
                    name,
                    oid: child_oid,
                });
            }
        }
    }
    let data = tree::serialize_tree(&mut list);
    writer.write(ObjectKind::Tree, &data, || Error::Status(1))
}

fn note_path_for(old_path: &[u8], hex: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(old_path.len());
    let mut digit = 0usize;
    for &byte in old_path {
        if byte == b'/' {
            out.push(b'/');
        } else {
            out.push(hex.get(digit).copied().unwrap_or(b'0'));
            digit += 1;
        }
    }
    out
}

fn find_note(leaves: &BTreeMap<Vec<u8>, (Mode, Oid)>, oid: &Oid) -> Option<(Vec<u8>, Oid)> {
    let hex = oid.to_string();
    for (path, (_, blob)) in leaves {
        let flattened: Vec<u8> = path.iter().copied().filter(|&byte| byte != b'/').collect();
        if flattened == hex.as_bytes() {
            return Some((path.clone(), *blob));
        }
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RewriteMode {
    Overwrite,
    Ignore,
    Concatenate,
    CatSortUniq,
}

fn parse_rewrite_mode(value: &[u8]) -> Option<RewriteMode> {
    match value.to_ascii_lowercase().as_slice() {
        b"overwrite" => Some(RewriteMode::Overwrite),
        b"ignore" => Some(RewriteMode::Ignore),
        b"concatenate" => Some(RewriteMode::Concatenate),
        b"cat_sort_uniq" => Some(RewriteMode::CatSortUniq),
        _ => None,
    }
}

fn combine_concatenate(existing: &[u8], new: &[u8]) -> Vec<u8> {
    if new.is_empty() {
        return existing.to_vec();
    }
    if existing.is_empty() {
        return new.to_vec();
    }
    let mut out = existing.to_vec();
    if out.last() == Some(&b'\n') {
        out.pop();
    }
    out.extend_from_slice(b"\n\n");
    out.extend_from_slice(new);
    out
}

fn combine_cat_sort_uniq(existing: &[u8], new: &[u8]) -> Vec<u8> {
    let mut lines: Vec<&[u8]> = existing
        .split(|&byte| byte == b'\n')
        .chain(new.split(|&byte| byte == b'\n'))
        .filter(|line| !line.is_empty())
        .collect();
    lines.sort_unstable();
    lines.dedup();
    let mut out = Vec::new();
    for line in lines {
        out.extend_from_slice(line);
        out.push(b'\n');
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn rewrite_ref(
    repository: &Repository,
    environment: &Environment,
    refs: &Refs,
    odb: &Odb,
    writer: &loose::Writer<'_>,
    name: &[u8],
    from: &Oid,
    to: &Oid,
    mode: RewriteMode,
) -> Result<()> {
    let Resolution::Found { oid: branch, .. } = refs.resolve(name)? else { return Ok(()) };
    let Some((_, object)) = odb.read_peeled(&branch, ObjectKind::Commit).map_err(read_error)? else {
        return Ok(());
    };
    let notes_commit = Commit::parse(&object.data, repository.format.hash)?;
    let mut leaves = BTreeMap::new();
    let mut prefix = Vec::new();
    read_leaves(odb, &notes_commit.tree, &mut prefix, &mut leaves)?;
    let old_note = find_note(&leaves, from);
    let new_path = old_note
        .as_ref()
        .map(|(old_path, _)| note_path_for(old_path, to.to_string().as_bytes()))
        .unwrap_or_else(|| to.to_string().into_bytes());
    let existing = leaves.get(&new_path).map(|(_, oid)| *oid);
    let old_blob = match &old_note {
        Some((_, oid)) => odb.read(oid).map_err(read_error)?,
        None => None,
    };
    let new_data = match (&old_blob, existing) {
        (Some(blob), Some(existing_oid)) => {
            let existing_data = odb
                .read(&existing_oid)
                .map_err(read_error)?
                .map_or_else(Vec::new, |object| object.data);
            let combined = match mode {
                RewriteMode::Ignore => None,
                RewriteMode::Overwrite => Some(blob.data.clone()),
                RewriteMode::Concatenate => Some(combine_concatenate(&existing_data, &blob.data)),
                RewriteMode::CatSortUniq => Some(combine_cat_sort_uniq(&existing_data, &blob.data)),
            };
            match combined {
                Some(data) => Some(data),
                None => return Ok(()),
            }
        }
        (Some(blob), None) => Some(blob.data.clone()),
        (None, Some(_)) => {
            if mode == RewriteMode::Overwrite {
                leaves.remove(&new_path);
                None
            } else {
                return Ok(());
            }
        }
        (None, None) => return Ok(()),
    };
    if let Some(data) = new_data {
        let new_blob = writer.write(ObjectKind::Blob, &data, || Error::Status(1))?;
        leaves.insert(new_path, (Mode::FILE, new_blob));
    }
    let entries: Vec<(&[u8], Oid)> = leaves.iter().map(|(path, (_, oid))| (path.as_slice(), *oid)).collect();
    let tree_oid = build_tree(writer, &entries)?;
    let settings = IdentSettings::from_config(&repository.config)?;
    let author = ident::author_info(environment, &settings, IdentFlags::STRICT).map_err(ident::report_failure)?;
    let committer = ident::committer_info(environment, &settings, IdentFlags::STRICT).map_err(ident::report_failure)?;
    let configured_encoding = repository.config.string("i18n.commitencoding")?.map(<[u8]>::to_vec);
    let encoding_is_utf8 = crate::commit_object::is_utf8_encoding(configured_encoding.as_deref());
    let encoding = if encoding_is_utf8 { None } else { configured_encoding };
    let new_commit = Commit {
        tree: tree_oid,
        parents: vec![branch],
        author,
        committer,
        encoding,
        extra_headers: Vec::new(),
        message: MESSAGE.to_vec(),
    };
    let commit_oid = writer.write(ObjectKind::Commit, &new_commit.to_bytes(), || Error::Status(1))?;
    let update = RefUpdate {
        name: name.to_vec(),
        new: Some(NewValue::Oid(commit_oid)),
        old: Some(OldValue::Oid(branch)),
        symbolic: SymbolicPolicy::Follow,
        log: LogPolicy::Configured,
        message: [b"notes: ".as_slice(), MESSAGE].concat(),
    };
    let context = UpdateContext { repository, environment, odb };
    refs.update(vec![update], &context)
}

/// Copies notes from `from` to `to` in every notes ref selected by configuration.
pub fn copy_notes_rewrite(
    repository: &Repository,
    environment: &Environment,
    refs: &Refs,
    odb: &Odb,
    writer: &loose::Writer<'_>,
    from: &Oid,
    to: &Oid,
) -> Result<()> {
    let mut enabled = true;
    let mut mode = RewriteMode::Concatenate;
    let mut mode_from_env = false;
    let mut refs_wanted: Vec<Vec<u8>> = Vec::new();
    let mut refs_from_env = false;
    if let Some(value) = environment.get("GIT_NOTES_REWRITE_MODE") {
        mode_from_env = true;
        match parse_rewrite_mode(value.as_bytes()) {
            Some(parsed) => mode = parsed,
            None => {
                let text = [b"error: Bad GIT_NOTES_REWRITE_MODE value: '".as_slice(), value.as_bytes(), b"'\n"].concat();
                let _ = std::io::Write::write_all(&mut std::io::stderr().lock(), &text);
            }
        }
    }
    if let Some(value) = environment.get("GIT_NOTES_REWRITE_REF") {
        refs_from_env = true;
        let mut rest = value.as_bytes();
        while !rest.is_empty() {
            let end = rest.iter().position(|&byte| byte == b':').unwrap_or(rest.len());
            let pattern = &rest[..end];
            if !pattern.is_empty() {
                let full = if pattern.starts_with(b"refs/notes/") {
                    pattern.to_vec()
                } else {
                    [b"refs/notes/".as_slice(), pattern].concat()
                };
                add_refs_by_glob(refs, &mut refs_wanted, &full)?;
            }
            rest = if end < rest.len() { &rest[end + 1..] } else { &[] };
        }
    }
    for entry in repository.config.entries() {
        if entry.key == b"notes.rewrite.amend" {
            enabled = entry.flag()?;
        } else if !refs_from_env && entry.key == b"notes.rewriteref" {
            let value = entry.string()?.to_vec();
            if value.starts_with(b"refs/notes/") {
                add_refs_by_glob(refs, &mut refs_wanted, &value)?;
            } else {
                warning(&[b"Refusing to rewrite notes in ".as_slice(), &value, b" (outside of refs/notes/)"].concat());
            }
        } else if !mode_from_env && entry.key == b"notes.rewritemode" {
            let value = entry.string()?.to_vec();
            match parse_rewrite_mode(&value) {
                Some(parsed) => mode = parsed,
                None => {
                    let text = [b"error: Bad notes.rewriteMode value: '".as_slice(), &value, b"'\n"].concat();
                    let _ = std::io::Write::write_all(&mut std::io::stderr().lock(), &text);
                }
            }
        }
    }
    if !enabled || refs_wanted.is_empty() {
        return Ok(());
    }
    for name in refs_wanted {
        rewrite_ref(repository, environment, refs, odb, writer, &name, from, to, mode)?;
    }
    Ok(())
}
