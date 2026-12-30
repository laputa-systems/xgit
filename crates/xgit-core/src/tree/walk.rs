use crate::error::message;
use crate::object::ObjectKind;
use crate::odb::{Commit, Odb};
use crate::oid::Oid;
use crate::pathspec::{AttrLookup, Interesting, Pathspec};
use crate::{Error, Result};

use super::{entries, Entry, Mode};

/// What a tree visit asks the walk to do after the entry is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Visit {
    /// Do not descend into this entry.
    Skip,
    /// Descend into a directory, or into the tree of a submodule commit.
    Recurse,
}

/// Walks the tree `tree`, calling `visit` for every entry the pathspec finds interesting.
/// `base` and the full path passed to the visitor are bytes; `base` is empty or ends in `/`.
/// Upstream `read_tree`.
pub fn read_tree<F>(
    odb: &Odb,
    tree: &Oid,
    pathspec: &Pathspec,
    max_depth: i64,
    visit: &mut F,
) -> Result<()>
where
    F: FnMut(&Entry<'_>, &[u8], &[u8]) -> Result<Visit>,
{
    read_tree_with_attrs(odb, tree, pathspec, None, max_depth, visit)
}

/// Like [`read_tree`], testing `:(attr:...)` pathspec conditions against `attrs`.
///
/// # Errors
///
/// Fails when the tree cannot be read, or when `pathspec` has attribute conditions and
/// `attrs` is `None`.
pub fn read_tree_with_attrs<F>(
    odb: &Odb,
    tree: &Oid,
    pathspec: &Pathspec,
    attrs: Option<AttrLookup<'_>>,
    max_depth: i64,
    visit: &mut F,
) -> Result<()>
where
    F: FnMut(&Entry<'_>, &[u8], &[u8]) -> Result<Visit>,
{
    let mut base = Vec::new();
    read_tree_at(odb, *tree, &mut base, 0, pathspec, attrs, max_depth, visit)
}

fn read_tree_at<F>(
    odb: &Odb,
    oid: Oid,
    base: &mut Vec<u8>,
    depth: i64,
    pathspec: &Pathspec,
    attrs: Option<AttrLookup<'_>>,
    max_depth: i64,
    visit: &mut F,
) -> Result<()>
where
    F: FnMut(&Entry<'_>, &[u8], &[u8]) -> Result<Visit>,
{
    if depth > max_depth {
        return Err(Error::failed("exceeded maximum allowed tree depth"));
    }
    let Some(object) = odb.read(&oid)? else {
        return Err(Error::failed(format!("Could not read {oid}")));
    };
    if object.kind != ObjectKind::Tree {
        return Err(Error::failed(format!("Object {oid} not a tree")));
    }

    let mut state = Interesting::EntryNotInteresting;
    for entry in entries(&object.data, oid.kind()) {
        let entry = entry?;
        if state != Interesting::AllEntriesInteresting {
            state = pathspec.tree_entry_interesting_with_attrs(entry.name, entry.mode, base, attrs)?;
            if state == Interesting::AllEntriesNotInteresting {
                break;
            }
            if state == Interesting::EntryNotInteresting {
                continue;
            }
        }
        let base_len = base.len();
        base.extend_from_slice(entry.name);
        let decision = visit(&entry, &base[..base_len], base)?;
        match decision {
            Visit::Skip => {
                base.truncate(base_len);
            }
            Visit::Recurse => match entry.mode {
                Mode::DIRECTORY => {
                    base.push(b'/');
                    read_tree_at(odb, entry.oid, base, depth + 1, pathspec, attrs, max_depth, visit)?;
                    base.truncate(base_len);
                }
                Mode::GITLINK => {
                    let path = base.clone();
                    let Some(object) = odb.read(&entry.oid)? else {
                        return Err(Error::Fatal(message([
                            &"Commit " as _,
                            &entry.oid.to_string() as _,
                            &" in submodule path " as _,
                            &path as _,
                            &" not found" as _,
                        ])));
                    };
                    let commit = match Commit::parse(&entry.oid, &object.data) {
                        Ok(commit) => commit,
                        Err(_) => {
                            return Err(Error::Fatal(message([
                                &"Invalid commit " as _,
                                &entry.oid.to_string() as _,
                                &" in submodule path " as _,
                                &path as _,
                            ])));
                        }
                    };
                    base.push(b'/');
                    read_tree_at(
                        odb,
                        commit.tree,
                        base,
                        depth + 1,
                        pathspec,
                        attrs,
                        max_depth,
                        visit,
                    )?;
                    base.truncate(base_len);
                }
                _ => {
                    base.truncate(base_len);
                }
            },
        }
    }
    Ok(())
}
