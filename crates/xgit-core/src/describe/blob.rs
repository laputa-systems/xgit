//! Describing a blob as `<commit-ish>:<path>`. Behavior follows upstream `describe_blob`
//! and the `--objects --in-commit-order --reverse` traversal in `list-objects.c`.

use std::collections::HashSet;

use crate::error::message;
use crate::object::ObjectKind;
use crate::object_name::{Answer, Options as NameOptions};
use crate::odb::Odb;
use crate::oid::Oid;
use crate::tree::{self, Mode};
use crate::{Error, Result};

use super::commit::{lookup_commit, CommitStore};
use super::Describe;

fn find_blob(
    odb: &Odb,
    tree_oid: &Oid,
    prefix: &mut Vec<u8>,
    blob: &Oid,
    seen_trees: &mut HashSet<Oid>,
) -> Result<Option<Vec<u8>>> {
    if !seen_trees.insert(*tree_oid) {
        return Ok(None);
    }
    let object = match odb.read(tree_oid) {
        Ok(Some(object)) => object,
        Ok(None) => return Err(Error::Fatal(message([&"bad tree object " as _, &tree_oid.to_string() as _]))),
        Err(crate::odb::ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
        Err(crate::odb::ReadError::Failed(error)) => return Err(error),
    };
    if object.kind != ObjectKind::Tree {
        return Err(Error::Fatal(message([&"bad tree object " as _, &tree_oid.to_string() as _])));
    }
    let entries: Vec<(Mode, Vec<u8>, Oid)> = {
        let mut parsed = Vec::new();
        for entry in tree::entries(&object.data, odb.hash()) {
            let entry = entry?;
            parsed.push((entry.mode, entry.name.to_vec(), entry.oid));
        }
        parsed
    };
    for (mode, name, oid) in entries {
        if mode == Mode::DIRECTORY {
            prefix.extend_from_slice(&name);
            prefix.push(b'/');
            if let Some(found) = find_blob(odb, &oid, prefix, blob, seen_trees)? {
                return Ok(Some(found));
            }
            prefix.pop();
            prefix.truncate(prefix.len() - name.len());
        } else if mode == Mode::GITLINK {
            continue;
        } else if oid == *blob {
            prefix.extend_from_slice(&name);
            return Ok(Some(prefix.clone()));
        }
    }
    Ok(None)
}

pub(crate) fn describe_blob(
    describe: &mut Describe<'_>,
    blob: &Oid,
    suffix: Option<&[u8]>,
    dst: &mut Vec<u8>,
) -> Result<()> {
    let head = match describe.names().resolve(b"HEAD", &NameOptions::default())? {
        Answer::Found(named) => named.oid,
        _ => {
            return Err(Error::Fatal(message([
                &"cannot search for blob '" as _,
                &blob.to_string() as _,
                &"' on an unborn branch" as _,
            ])))
        }
    };
    let odb = describe.odb();
    let head_commit = match lookup_commit(odb, &head)? {
        Some(commit) => commit,
        None => {
            return Err(Error::Fatal(message([
                &"blob '" as _,
                &blob.to_string() as _,
                &"' not reachable from HEAD" as _,
            ])))
        }
    };
    let mut store = CommitStore::new(
        odb,
        describe.repository(),
        describe.environment(),
        describe.directory(),
    );
    let commits = store.reachable_reverse(head_commit)?;
    let mut seen_trees = HashSet::new();
    for commit in commits {
        let tree = match store.commit(&commit)? {
            Some(commit) => commit.tree,
            None => continue,
        };
        let mut prefix = Vec::new();
        if let Some(path) = find_blob(odb, &tree, &mut prefix, blob, &mut seen_trees)? {
            let mut described = Vec::new();
            describe.describe_commit(&commit, suffix, &mut described)?;
            described.push(b':');
            described.extend_from_slice(&path);
            dst.extend_from_slice(&described);
            return Ok(());
        }
    }
    Err(Error::Fatal(message([
        &"blob '" as _,
        &blob.to_string() as _,
        &"' not reachable from HEAD" as _,
    ])))
}
