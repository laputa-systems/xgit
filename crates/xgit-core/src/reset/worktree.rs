//! Upstream `reset_working_tree` and its ref updates, used by commands that move HEAD while
//! resetting the index and worktree.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::convert::CheckoutMetadata;
use crate::environment::Environment;
use crate::hooks::{self, Hooks, Place, RunOptions};
use crate::index::{FullIndex, Index, Worktree, WritePolicy};
use crate::lockfile::Lock;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::refs::{LogPolicy, NewValue, OldValue, RefUpdate, Refs, Resolution, SymbolicPolicy, UpdateContext};
use crate::repository::Repository;
use crate::reset::{report_update_failure, tree_of};
use crate::unpack_trees::{Merge, Reset, UnpackOptions, unpack_trees_porcelain_with_metadata};
use crate::{Error, Result};

/// The bits of upstream `RESET_WORKING_TREE_*`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WorkingTreeFlags {
    pub hard: bool,
    pub refs_only: bool,
    pub update_head: bool,
    pub update_orig_head: bool,
    pub dry_run: bool,
    pub detach: bool,
    pub run_post_checkout_hook: bool,
}

/// Upstream `reset_working_tree_options`.
#[derive(Clone, Copy, Debug, Default)]
pub struct WorkingTreeOptions<'a> {
    pub oid: Option<&'a Oid>,
    pub orig_head: Option<&'a Oid>,
    pub branch: Option<&'a [u8]>,
    pub branch_msg: Option<&'a [u8]>,
    pub head_msg: Option<&'a [u8]>,
    pub orig_head_msg: Option<&'a [u8]>,
    pub oid_from: Option<&'a Oid>,
    pub default_reflog_action: Option<&'a [u8]>,
    pub flags: WorkingTreeFlags,
}

/// Upstream `update_refs`: moves ORIG_HEAD and HEAD (or a branch plus symbolic HEAD).
pub fn update_refs(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    refs: &Refs,
    oid: &Oid,
    head: Option<&Oid>,
    options: &WorkingTreeOptions<'_>,
) -> Result<()> {
    let flags = options.flags;
    let mut msg = Vec::new();
    let mut reflog_branch = options.branch_msg.map(|bytes| bytes.to_vec());
    let mut reflog_head = options.head_msg.map(|bytes| bytes.to_vec());
    let mut reflog_orig_head = options.orig_head_msg.map(|bytes| bytes.to_vec());
    if (flags.update_orig_head && reflog_orig_head.is_none()) || reflog_head.is_none() {
        let Some(default) = options.default_reflog_action else {
            return Err(Error::fatal(
                "BUG: default_reflog_action must be given when reflog messages are omitted",
            ));
        };
        let action = match environment.get("GIT_REFLOG_ACTION") {
            Some(value) => value.as_bytes().to_vec(),
            None => default.to_vec(),
        };
        msg.extend_from_slice(&action);
        msg.extend_from_slice(b": ");
    }
    let prefix_len = msg.len();
    let context = UpdateContext { repository, environment, odb };
    if flags.update_orig_head {
        let old_orig = match refs.resolve(b"ORIG_HEAD")? {
            Resolution::Found { oid, .. } => Some(oid),
            _ => None,
        };
        if let Some(head) = head {
            if reflog_orig_head.is_none() {
                msg.truncate(prefix_len);
                msg.extend_from_slice(b"updating ORIG_HEAD");
                reflog_orig_head = Some(msg.clone());
            }
            let new = options.orig_head.copied().unwrap_or(*head);
            let update = RefUpdate {
                name: b"ORIG_HEAD".to_vec(),
                new: Some(NewValue::Oid(new)),
                old: old_orig.map(OldValue::Oid),
                symbolic: SymbolicPolicy::Follow,
                log: LogPolicy::Configured,
                message: reflog_orig_head.unwrap_or_default(),
            };
            if let Err(error) = refs.update(vec![update], &context) {
                if matches!(error, Error::Unsupported(_)) {
                    return Err(error);
                }
                report_update_failure(odb.notices(), b"ORIG_HEAD", &error);
            }
        } else if let Some(old) = old_orig {
            let update = RefUpdate {
                name: b"ORIG_HEAD".to_vec(),
                new: Some(NewValue::Deleted),
                old: Some(OldValue::Oid(old)),
                symbolic: SymbolicPolicy::Follow,
                log: LogPolicy::Configured,
                message: Vec::new(),
            };
            let _ = refs.update(vec![update], &context);
        }
    }
    if reflog_head.is_none() {
        msg.truncate(prefix_len);
        msg.extend_from_slice(b"updating HEAD");
        reflog_head = Some(msg.clone());
    }
    let head_message = reflog_head.unwrap_or_default();
    let result = if let Some(branch) = options.branch {
        let branch_update = RefUpdate {
            name: branch.to_vec(),
            new: Some(NewValue::Oid(*oid)),
            old: None,
            symbolic: SymbolicPolicy::Follow,
            log: LogPolicy::Configured,
            message: reflog_branch.take().unwrap_or_else(|| head_message.clone()),
        };
        match refs.update(vec![branch_update], &context) {
            Ok(()) => {
                let symbolic = RefUpdate {
                    name: b"HEAD".to_vec(),
                    new: Some(NewValue::Symbolic(branch.to_vec())),
                    old: None,
                    symbolic: SymbolicPolicy::Replace,
                    log: LogPolicy::Configured,
                    message: head_message,
                };
                refs.update(vec![symbolic], &context)
            }
            Err(error) => Err(error),
        }
    } else {
        let update = RefUpdate {
            name: b"HEAD".to_vec(),
            new: Some(NewValue::Oid(*oid)),
            old: head.copied().map(OldValue::Oid),
            symbolic: if flags.detach {
                SymbolicPolicy::Replace
            } else {
                SymbolicPolicy::Follow
            },
            log: LogPolicy::Configured,
            message: head_message,
        };
        refs.update(vec![update], &context)
    };
    let result = match result {
        Ok(()) => Ok(()),
        Err(error @ Error::Unsupported(_)) => Err(error),
        Err(error) => {
            let name: &[u8] = options.branch.unwrap_or(b"HEAD");
            Err(crate::reset::reflog_error(name, &error))
        }
    };
    result?;
    if flags.run_post_checkout_hook {
        let old = head.copied().unwrap_or_else(|| Oid::null(odb.hash()));
        let arguments = [
            OsString::from(old.to_string()),
            OsString::from(oid.to_string()),
            OsString::from("1"),
        ];
        let prefix = repository
            .prefix(&repository.setup.directory)
            .unwrap_or_default();
        let place = Place {
            repository: Some(repository),
            directory: &repository.setup.directory,
            prefix,
        };
        let options = RunOptions { arguments: &arguments, ..RunOptions::default() };
        Hooks::load(place, &repository.config, environment, hooks::advises(&repository.config)?, odb.notices())?
            .run(OsStr::new("post-checkout"), &options)?;
    }
    Ok(())
}

/// Upstream `reset_working_tree`.
#[allow(clippy::too_many_arguments)]
pub fn reset_working_tree(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    refs: &Refs,
    directory: &Path,
    options: &WorkingTreeOptions<'_>,
) -> Result<()> {
    let flags = options.flags;
    if let Some(branch) = options.branch
        && !branch.starts_with(b"refs/")
    {
        return Err(Error::fatal(format!(
            "BUG: Not a fully qualified branch: '{}'",
            String::from_utf8_lossy(branch)
        )));
    }
    if options.orig_head_msg.is_some() && !flags.update_orig_head {
        return Err(Error::fatal(
            "BUG: ORIG_HEAD reflog message given without updating ORIG_HEAD",
        ));
    }
    if options.branch_msg.is_some() && options.branch.is_none() {
        return Err(Error::fatal("BUG: branch reflog message given without a branch"));
    }
    if flags.update_orig_head && !flags.update_head {
        return Err(Error::fatal(
            "BUG: cannot update ORIG_HEAD without updating HEAD",
        ));
    }
    let index_path = Index::path(repository, environment, directory);
    let policy = if !flags.refs_only && !flags.dry_run {
        let prefix = repository
            .prefix(&repository.setup.directory)
            .unwrap_or_default();
        Some(WritePolicy::load(repository, environment, &prefix, odb.notices())?)
    } else {
        None
    };
    let lock = if let Some(policy) = &policy {
        policy.mark_worktree_updated();
        Some(Lock::acquire(&index_path, policy.lock_options())?)
    } else {
        None
    };
    let head_oid = if let Some(oid) = options.oid_from {
        Some(*oid)
    } else {
        match refs.resolve(b"HEAD")? {
            Resolution::Found { oid, .. } => Some(oid),
            _ => None,
        }
    };
    if head_oid.is_none() && (options.oid.is_none() || !flags.hard) {
        return Err(Error::failed("could not determine HEAD revision"));
    }
    let target = options
        .oid
        .copied()
        .unwrap_or_else(|| head_oid.unwrap_or_else(|| Oid::null(odb.hash())));
    if flags.refs_only {
        if !flags.dry_run && flags.update_head {
            update_refs(repository, environment, odb, refs, &target, head_oid.as_ref(), options)?;
        }
        return Ok(());
    }
    let mut index = if flags.dry_run {
        match Index::read(&index_path, odb.hash(), odb.notices()) {
            Ok(index) => index,
            Err(error) => {
                if let Error::Fatal(text) | Error::Failed { message: text, .. } = error {
                    odb.notices().error(text);
                }
                return Err(Error::failed("could not read index"));
            }
        }
    } else {
        match Index::read_with_sparsity(
            repository,
            environment,
            odb,
            &index_path,
            FullIndex::NotRequired,
        ) {
            Ok(index) => index,
            Err(error) => {
                if let Error::Fatal(text) | Error::Failed { message: text, .. } = error {
                    odb.notices().error(text);
                }
                return Err(Error::failed("could not read index"));
            }
        }
    };
    if let Some(policy) = &policy {
        policy.prepare(&mut index)?;
    }
    let mut trees = Vec::with_capacity(2);
    if !flags.hard {
        let Some(head) = head_oid else {
            return Err(Error::failed("could not determine HEAD revision"));
        };
        let Some(tree) = tree_of(odb, &head)? else {
            return Err(Error::failed(format!("failed to find tree of {}", head)));
        };
        trees.push(tree);
    }
    let Some(target_tree) = tree_of(odb, &target)? else {
        return Err(Error::failed(format!("failed to find tree of {}", target)));
    };
    trees.push(target_tree);
    let recurse = repository.config.flag("submodule.recurse")?.unwrap_or(false);
    let unpack_options = UnpackOptions {
        merge: true,
        update: !flags.dry_run,
        preserve_ignored: false,
        clone: false,
        index_only: false,
        trivial_merges_only: false,
        verbose_update: false,
        aggressive: false,
        skip_unmerged: false,
        initial_checkout: false,
        diff_index_cached: false,
        skip_sparse_checkout: false,
        quiet: false,
        exiting_early: false,
        dry_run: flags.dry_run,
        skip_cache_tree_update: flags.hard,
        reset: if flags.hard { Reset::ProtectUntracked } else { Reset::None },
        prefix: None,
        head_idx: 1,
        kind: if flags.hard { Merge::OneWay } else { Merge::TwoWay },
        super_prefix: None,
        recurse_submodules: recurse,
        worktree_cow_commit: None,
    };
    let metadata = CheckoutMetadata {
        ref_name: options.branch.map(<[u8]>::to_vec),
        treeish: Some(target),
        blob: None,
    };
    let settings = crate::index::Settings::from_config(&repository.config)?;
    let action: &[u8] = if flags.hard { b"reset" } else { b"checkout" };
    unpack_trees_porcelain_with_metadata(
        repository,
        environment,
        odb,
        &mut index,
        &trees,
        &unpack_options,
        &settings,
        action,
        metadata,
    )?;
    if flags.dry_run {
        return Ok(());
    }
    if flags.hard {
        crate::cache_tree::prime_cache_tree(&mut index, odb, &target_tree)?;
    }
    let worktree = Worktree::open(repository, environment, odb)?;
    let Some(policy) = policy else {
        return Err(Error::fatal("BUG: missing index policy"));
    };
    let Some(lock) = lock else {
        return Err(Error::fatal("BUG: missing index lock"));
    };
    let failure = || Error::failed("could not write index");
    index.write(lock, &policy, &worktree, odb.notices(), failure)?;
    if flags.update_head
        && (options.oid.is_some() || flags.update_orig_head || options.branch.is_some())
    {
        update_refs(repository, environment, odb, refs, &target, head_oid.as_ref(), options)?;
    }
    Ok(())
}
