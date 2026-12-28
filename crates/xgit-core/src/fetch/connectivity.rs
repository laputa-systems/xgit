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

#[derive(Default)]
pub struct Options {
    pub is_deepening_fetch: bool,
    pub allow_promisor: bool,
    pub quiet: bool,
    pub shallow_file: Option<std::path::PathBuf>,
}

/// Upstream `connectivity_check_mode`: the mode the check runs in, warning about an
/// algorithm it does not know.
fn connectivity_check_mode(repository: &Repository) -> Vec<u8> {
    let algorithm = repository
        .config
        .get("transfer.connectivitycheck")
        .and_then(|entry| entry.value.clone())
        .unwrap_or_else(|| b"full".to_vec());
    match algorithm.to_ascii_lowercase().as_slice() {
        b"full" => b"full".to_vec(),
        b"incremental" => b"incremental".to_vec(),
        b"auto" => b"auto".to_vec(),
        other => match other.strip_prefix(b"auto=").and_then(|cutoff| {
            std::str::from_utf8(cutoff).ok().and_then(|text| text.parse::<u64>().ok())
        }) {
            Some(limit) => format!("auto={limit}").into_bytes(),
            None => {
                let mut line = b"warning: unknown transfer.connectivityCheck algorithm '".to_vec();
                line.extend_from_slice(&algorithm);
                line.extend_from_slice(b"', using 'full'\n");
                if let Some(mut stderr) = crate::system::stderr_file() {
                    let _ = std::io::Write::write_all(&mut stderr, &line);
                }
                b"full".to_vec()
            }
        },
    }
}

/// The arguments upstream `check_connected` gives `git rev-list`, without the leading `git`.
fn rev_list_arguments(repository: &Repository, options: &Options, has_promisor: bool) -> Vec<Vec<u8>> {
    let mut argv: Vec<Vec<u8>> = Vec::new();
    if let Some(shallow) = &options.shallow_file {
        argv.push(b"--shallow-file".to_vec());
        argv.push(shallow.as_os_str().as_encoded_bytes().to_vec());
    }
    argv.push(b"rev-list".to_vec());
    argv.push(b"--objects".to_vec());
    argv.push(b"--stdin".to_vec());
    if has_promisor {
        argv.push(b"--exclude-promisor-objects".to_vec());
    }
    argv.push(b"--not".to_vec());
    if !options.is_deepening_fetch {
        argv.push(b"--exclude-hidden=fetch".to_vec());
        argv.push(b"--all".to_vec());
    }
    argv.push(b"--alternate-refs".to_vec());
    if options.quiet {
        argv.push(b"--quiet".to_vec());
    }
    let mut mode = b"--connectivity-check=".to_vec();
    mode.extend_from_slice(&connectivity_check_mode(repository));
    argv.push(mode);
    argv
}

/// Upstream `check_connected` starts `git rev-list` for this check; the walk here is in
/// process, so the command is recorded in the traces as the child it stands for.
pub(crate) fn trace_check(
    repository: &Repository,
    options: &Options,
    has_promisor: bool,
) -> crate::trace2::Child {
    let arguments = rev_list_arguments(repository, options, has_promisor);
    crate::fetch_pack::trace_git_child(&arguments)
}

/// Upstream `check_connected_promisor`: whether every root is held by a promisor pack, which
/// makes the check a no-op in a partial clone.
pub(crate) fn all_in_promisor_packs(odb: &Odb, roots: &[Oid]) -> Result<bool> {
    odb.look_for_new_packs().map_err(Error::from)?;
    let promised: HashSet<Oid> = odb.promisor_pack_objects().map_err(Error::from)?.into_iter().collect();
    Ok(roots.iter().all(|oid| promised.contains(oid)))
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
    let mut promised: Option<HashSet<Oid>> = None;
    while let Some(oid) = stack.pop() {
        if oid.is_null() {
            return Ok(false);
        }
        if !seen.insert(oid) {
            continue;
        }
        let object = match odb.read_without_lazy_fetch(&oid) {
            Ok(Some(object)) => object,
            Ok(None) => {
                if options.allow_promisor {
                    let promised = match &mut promised {
                        Some(promised) => promised,
                        None => promised.insert(crate::promisor::promisor_objects(odb)?),
                    };
                    if promised.contains(&oid) {
                        continue;
                    }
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
                grafts.apply(&oid, &mut headers)?;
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
    let has_promisor = odb.has_promisor_remote();
    if has_promisor && all_in_promisor_packs(odb, roots)? {
        return Ok(true);
    }
    let child = trace_check(repository, options, has_promisor);
    let allow_promisor = options.allow_promisor || has_promisor;
    let grafts = Grafts::new(repository, environment, directory);
    let outcome = walk_reachable(
        odb,
        &grafts,
        repository.format.hash,
        roots,
        &Options { is_deepening_fetch: options.is_deepening_fetch, allow_promisor, ..Options::default() },
    );
    child.exit(None, if matches!(outcome, Ok(true)) { 0 } else { 128 });
    outcome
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
    check_connected(
        odb,
        repository,
        environment,
        directory,
        &roots,
        &Options { quiet: true, ..Options::default() },
    )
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
        &Options { is_deepening_fetch, allow_promisor: false, ..Options::default() },
    )
}

pub fn unused(_: &Error) {}
