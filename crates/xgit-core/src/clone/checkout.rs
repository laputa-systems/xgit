//! The initial checkout and its post-checkout hook.

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::io::Write;

use crate::advice::{Advice, Topic};
use crate::convert::CheckoutMetadata;
use crate::environment::Environment;
use crate::error::message;
use crate::hooks::{self, Hooks, Place, RunOptions};
use crate::index::{FullIndex, Index, Settings, WritePolicy, Worktree};
use crate::lockfile::Lock;
use crate::odb::{Notices, Odb};
use crate::oid::Oid;
use crate::refs::{Refs, Resolution};
use crate::repository::Repository;
use crate::unpack_trees::{Merge, UnpackOptions, unpack_trees_with_metadata};
use crate::{Error, Result};

use super::setup;

pub struct CheckoutOptions<'a> {
    pub verbosity: i32,
    pub no_checkout: bool,
    pub recurse_submodules: &'a [Vec<u8>],
}

struct InitialCheckout<'a> {
    odb: Odb,
    policy: WritePolicy<'a>,
    lock: Lock,
    index: Index,
    settings: Settings,
    tree: Oid,
}

pub fn checkout(
    environment: &Environment,
    repository: &Repository,
    err: &mut dyn Write,
    options: &CheckoutOptions<'_>,
) -> Result<u8> {
    if options.no_checkout {
        return Ok(0);
    }
    let refs = Refs::open(repository)?;
    let resolution = refs.resolve(b"HEAD")?;
    let (head_name, oid) = match resolution {
        Resolution::Found { name, oid } if !oid.is_null() => (name, oid),
        _ => {
            let _ = err.write_all(b"warning: remote HEAD refers to nonexistent ref, unable to checkout\n");
            return Ok(0);
        }
    };
    if head_name == b"HEAD" {
        let advice = Advice::load(environment, &repository.config)?;
        if advice.is_enabled(Topic::DetachedHead) {
            let text = setup::detached_advice_text(oid.to_string().as_bytes());
            let _ = err.write_all(&text);
        }
    } else if !head_name.starts_with(b"refs/heads/") {
        return Err(Error::fatal("HEAD not found below refs/heads!"));
    }
    let worktree_root = repository
        .work_tree
        .clone()
        .ok_or_else(|| Error::fatal("this operation must be run in a work tree"))?;
    std::env::set_current_dir(&worktree_root)
        .map_err(|error| Error::io("cannot change to", &worktree_root, &error))?;
    let mut state = prepare_initial_checkout(environment, repository, &worktree_root, &refs, oid)?;
    unpack_initial_checkout(
        environment,
        repository,
        &mut state,
        &head_name,
        oid,
        options.verbosity,
        err,
    )?;
    let (hash, notices) = finish_initial_checkout(environment, repository, state, options, err)?;
    run_post_checkout_hook(
        environment,
        repository,
        &worktree_root,
        oid,
        hash,
        &notices,
    )
}

fn prepare_initial_checkout<'a>(
    environment: &Environment,
    repository: &'a Repository,
    worktree_root: &Path,
    refs: &Refs,
    oid: Oid,
) -> Result<Box<InitialCheckout<'a>>> {
    let odb = Odb::open(repository, environment, worktree_root, refs)?;
    let headers = odb
        .commit(&oid)
        .map_err(Error::from)?
        .ok_or_else(|| Error::fatal(message([&"unable to parse commit " as _, &oid.to_string() as _])))?;
    let tree = headers.tree;
    let index_path = Index::path(repository, environment, worktree_root);
    let policy = WritePolicy::load(repository, environment, OsStr::new(""), odb.notices())?;
    let lock = Lock::acquire(&index_path, policy.lock_options())?;
    let mut index = Index::read_with_sparsity(repository, environment, &odb, &index_path, FullIndex::NotRequired)?;
    policy.prepare(&mut index)?;
    index.clear_resolve_undo();
    let settings = Settings::from_config(&repository.config)?;
    Ok(Box::new(InitialCheckout { odb, policy, lock, index, settings, tree }))
}

fn unpack_initial_checkout(
    environment: &Environment,
    repository: &Repository,
    state: &mut InitialCheckout<'_>,
    head_name: &[u8],
    oid: Oid,
    verbosity: i32,
    err: &mut dyn Write,
) -> Result<()> {
    let unpack_options = UnpackOptions {
        merge: true,
        update: true,
        clone: true,
        preserve_ignored: false,
        verbose_update: verbosity >= 0,
        kind: Merge::OneWay,
        head_idx: 1,
        ..UnpackOptions::default()
    };
    let metadata = CheckoutMetadata {
        ref_name: (head_name != b"HEAD").then(|| head_name.to_vec()),
        treeish: Some(oid),
        blob: None,
    };
    let unpacked = unpack_trees_with_metadata(
        repository,
        environment,
        &state.odb,
        &mut state.index,
        &[state.tree],
        &unpack_options,
        &state.settings,
        metadata,
    );
    let _ = state.odb.notices().write_to(&mut *err);
    if let Err(error) = unpacked {
        return match error {
            Error::Status(_) => Err(Error::fatal("unable to checkout working tree")),
            other => Err(other),
        };
    }
    Ok(())
}

fn finish_initial_checkout(
    environment: &Environment,
    repository: &Repository,
    state: Box<InitialCheckout<'_>>,
    options: &CheckoutOptions<'_>,
    err: &mut dyn Write,
) -> Result<(crate::oid::HashKind, Notices)> {
    let InitialCheckout { odb, policy, lock, mut index, settings: _, tree: _ } = *state;
    let worktree = Worktree::open(repository, environment, &odb)?;
    index.write(lock, &policy, &worktree, odb.notices(), || Error::fatal("unable to write new index file"))?;
    let _ = odb.notices().write_to(&mut *err);
    if options
        .recurse_submodules
        .iter()
        .any(|_| index.entries().iter().any(|entry| entry.mode == crate::tree::Mode::GITLINK))
    {
        return Err(Error::unsupported("--recurse-submodules"));
    }
    Ok((odb.hash(), odb.notices().clone()))
}

fn run_post_checkout_hook(
    environment: &Environment,
    repository: &Repository,
    worktree_root: &Path,
    oid: Oid,
    hash: crate::oid::HashKind,
    notices: &Notices,
) -> Result<u8> {
    let zero = Oid::null(hash);
    let arguments = vec![
        OsString::from(zero.to_string()),
        OsString::from(oid.to_string()),
        OsString::from("1"),
    ];
    let place = Place { repository: Some(repository), directory: worktree_root, prefix: OsString::new() };
    let advises = hooks::advises(&repository.config)?;
    let hook_list = Hooks::load(place, &repository.config, environment, advises, notices)?;
    let run_options = RunOptions { arguments: &arguments, stdin: None, jobs: None, is_required: false };
    let status = hook_list.run(OsStr::new("post-checkout"), &run_options)?;
    if status != 0 {
        return Ok(u8::try_from(status).unwrap_or(1));
    }
    Ok(0)
}
