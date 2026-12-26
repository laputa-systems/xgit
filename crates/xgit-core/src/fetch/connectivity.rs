//! Whether every object reachable from a set of commits is present.
//!
//! Ported from the traversal `check_connected` in upstream `connected.c` and `fetch-pack.c`.
//! The object walk lives in this process instead of starting `git rev-list`.

use std::collections::HashSet;
use std::path::Path;

use crate::environment::Environment;
use crate::fetch_pack::Ref;
use crate::odb::{Odb, Tag};
use crate::object::ObjectKind;
use crate::oid::Oid;
use crate::repository::Repository;
use crate::shallow::Grafts;
use crate::tree;
use crate::{Error, Result};

pub struct Options {
    pub is_deepening_fetch: bool,
    pub allow_promisor: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self { is_deepening_fetch: false, allow_promisor: false }
    }
}

fn walk_reachable(
    odb: &Odb,
    grafts: &Grafts,
    hash: crate::oid::HashKind,
    roots: &[Oid],
    options: &Options,
) -> Result<bool> {
    let mut stack: Vec<Oid> = roots.to_vec();
    let mut seen: HashSet<Oid> = HashSet::new();
    while let Some(oid) = stack.pop() {
        if oid.is_null() {
            return Ok(false);
        }
        if !seen.insert(oid) {
            continue;
        }
        let object = match odb.read(&oid) {
            Ok(Some(object)) => object,
            Ok(None) => {
                if options.allow_promisor {
                    continue;
                }
                return Ok(false);
            }
            Err(_) => return Ok(false),
        };
        match object.kind {
            ObjectKind::Commit => {
                let Ok(mut headers) = crate::commit_object::Headers::parse(&oid, &object.data) else {
                    return Ok(false);
                };
                if options.is_deepening_fetch {
                    grafts.apply(&oid, &mut headers)?;
                } else {
                    grafts.apply(&oid, &mut headers)?;
                }
                stack.push(headers.tree);
                stack.extend(headers.parents);
            }
            ObjectKind::Tree => {
                for entry in tree::entries(&object.data, hash) {
                    let Ok(entry) = entry else { return Ok(false) };
                    if entry.mode != tree::Mode::GITLINK {
                        stack.push(entry.oid);
                    }
                }
            }
            ObjectKind::Tag => {
                let Ok(Some(tag)) = Tag::parse(&oid, &object.data) else { return Ok(false) };
                stack.push(tag.target);
            }
            ObjectKind::Blob => {}
        }
    }
    Ok(true)
}

/// Upstream `check_connected` over explicit head ids.
pub fn check_connected(
    odb: &Odb,
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    roots: &[Oid],
    options: &Options,
) -> Result<bool> {
    if roots.is_empty() {
        return Ok(true);
    }
    let allow_promisor = options.allow_promisor || odb.has_promisor_remote();
    let grafts = Grafts::new(repository, environment, directory);
    walk_reachable(
        odb,
        &grafts,
        repository.format.hash,
        roots,
        &Options { is_deepening_fetch: options.is_deepening_fetch, allow_promisor },
    )
}

/// All advertised ids that a fetch still needs checked, skipping shallow-rejected refs.
pub fn head_oids(refs: &[crate::remote::FetchRef]) -> Vec<Oid> {
    refs.iter()
        .filter(|reference| reference.status != crate::remote::RefStatus::RejectShallow)
        .map(|reference| reference.old_oid)
        .collect()
}

/// Upstream `check_exist_and_connected`: `false` when the transfer must happen.
pub fn exists_and_connected(
    odb: &Odb,
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    ref_map: &[crate::remote::FetchRef],
    deepen: bool,
    refetch: bool,
) -> Result<bool> {
    if deepen || refetch {
        return Ok(false);
    }
    for reference in ref_map {
        if matches!(odb.exists(&reference.old_oid), Ok(false) | Err(_)) {
            return Ok(false);
        }
    }
    let roots: Vec<Oid> = head_oids(ref_map);
    check_connected(odb, repository, environment, directory, &roots, &Options::default())
}

/// Whether the pack a fetch just received holds every object it should. The ids of the
/// fetched refs, after the transfer.
pub fn fetched_connected(
    odb: &Odb,
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    fetched: &[Ref],
    is_deepening_fetch: bool,
) -> Result<bool> {
    let roots: Vec<Oid> = fetched.iter().map(|reference| reference.oid).collect();
    check_connected(
        odb,
        repository,
        environment,
        directory,
        &roots,
        &Options { is_deepening_fetch, allow_promisor: false },
    )
}

pub fn unused(_: &Error) {}
