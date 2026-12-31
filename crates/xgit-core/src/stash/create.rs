//! Building stash entries: index, working tree and untracked commits.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::add::{self, StageFlags};
use crate::attributes::{Attributes, Sources};
use crate::diff::{self, DiffEnv, Options as DiffOptions};
use crate::diff_lib::{self, DiffFilesOptions, DiffIndexOptions};
use crate::dir::Dir;
use crate::environment::Environment;
use crate::index::{Entry, FullIndex, Index, Stage, Worktree};
use crate::loose;
use crate::odb::{Notice, Odb};
use crate::oid::Oid;
use crate::pathspec::{AttrLookup, Pathspec};
use crate::refs::{Refs, Resolution, Target};
use crate::repository::Repository;
use crate::reset::oneline_subject;
use crate::tree::Mode;
use crate::{Error, Result};

use super::{
    failed, flatten_tree, refresh_and_write_index, stash_identity, write_commit, write_index_tree,
};
use crate::commit_object::Commit as CommitObject;

/// How many kinds of untracked files a stash includes. Upstream `INCLUDE_ALL_FILES` is 2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Include {
    None,
    Untracked,
    All,
}

impl Include {
    pub fn is_some(self) -> bool {
        !matches!(self, Self::None)
    }

    pub fn includes_ignored(self) -> bool {
        matches!(self, Self::All)
    }
}

/// Which part of the working state the stash records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Selection {
    Normal,
    Staged,
    Patch,
}

/// The interactive selector for `--patch`, supplied by the command that owns standard input.
pub trait PatchSelect {
    fn select(&mut self, request: &PatchRequest<'_>) -> Result<Option<Oid>>;
}

pub struct PatchRequest<'a> {
    pub repository: &'a Repository,
    pub environment: &'a Environment,
    pub odb: &'a Odb,
    pub directory: &'a Path,
    pub prefix: &'a [u8],
    pub index_path: &'a Path,
    pub head_commit: Oid,
    pub head_tree: Oid,
    pub pathspec: &'a Pathspec,
}

/// The result of creating a stash, before storing it.
#[derive(Clone, Debug)]
pub struct Created {
    pub w_commit: Oid,
    pub b_commit: Oid,
    pub i_commit: Oid,
    pub u_commit: Option<Oid>,
    pub w_tree: Oid,
    pub b_tree: Oid,
    pub i_tree: Oid,
    pub u_tree: Option<Oid>,
    pub message: Vec<u8>,
    pub patch: Vec<u8>,
}

/// Upstream `create_result`.
#[derive(Clone, Debug)]
pub enum Outcome {
    Success(Created),
    Empty,
    NoChanges,
}

pub struct Request<'a> {
    pub pathspec: &'a Pathspec,
    pub message: Vec<u8>,
    pub include_untracked: Include,
    pub selection: Selection,
    pub quiet: bool,
    pub patch: Option<&'a mut dyn PatchSelect>,
}

fn diff_env<'a>(
    repository: &'a Repository,
    odb: &'a Odb,
    index: Option<&'a Index>,
    attributes: Option<&'a Attributes>,
) -> DiffEnv<'a> {
    DiffEnv {
        odb,
        config: &repository.config,
        attributes,
        sources: Sources { repository: Some(repository), odb: Some(odb), index },
        quote_path: true,
        ellipsis: false,
    }
}

fn name_options(pathspec: &Pathspec) -> DiffOptions {
    let mut options = DiffOptions::default();
    options.output_format = diff::DIFF_FORMAT_NAME;
    options.line_termination = 0;
    options.detect_rename = 0;
    options.pathspec = pathspec.clone();
    options
}

fn has_file(changes: &mut DiffOptions, out: &[u8]) -> bool {
    changes.has_changes |= !out.is_empty();
    !out.is_empty()
}

/// Upstream `check_changes_tracked_files`: whether the index or worktree differs from HEAD
/// below `pathspec`. Returns `None` when HEAD cannot be resolved.
pub fn check_changes_tracked_files(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &Index,
    head: &Oid,
    pathspec: &Pathspec,
    attributes: &Attributes,
) -> Result<bool> {
    let mut options = name_options(pathspec);
    options.ignore_submodules = true;
    let mut out = Vec::new();
    let cached = DiffIndexOptions { cached: true, ..DiffIndexOptions::default() };
    let env = diff_env(repository, odb, Some(index), Some(attributes));
    diff_lib::run_diff_index(
        repository,
        environment,
        odb,
        index,
        head,
        b"",
        &cached,
        &mut options,
        &env,
        &mut out,
    )?;
    if has_file(&mut options, &out) {
        return Ok(true);
    }
    let mut options = name_options(pathspec);
    options.ignore_submodules = true;
    let files_flags = DiffFilesOptions {
        unmerged_stage: 2,
        ita_invisible_in_index: false,
        combine_merges: false,
        dense_combined: false,
        combined_all_paths: false,
    };
    let mut out = Vec::new();
    diff_lib::run_diff_files(
        repository,
        environment,
        odb,
        index,
        &files_flags,
        &mut options,
        &env,
        &mut out,
    )?;
    Ok(!out.is_empty())
}

/// Upstream `get_untracked_files`: untracked (or, with `Include::All`, also ignored) files
/// below the pathspec.
pub fn untracked_files(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &Index,
    pathspec: &Pathspec,
    include: Include,
    attributes: &Attributes,
) -> Result<Vec<Vec<u8>>> {
    let mut dir = Dir::new(environment, repository, index, Some(odb), odb.notices())?;
    if !include.includes_ignored() {
        dir.setup_standard_excludes()?;
    }
    let attrs = Some(AttrLookup {
        attributes,
        sources: Sources { repository: Some(repository), odb: Some(odb), index: Some(index) },
    });
    dir.fill_directory_with_attrs(pathspec, attrs)?;
    Ok(dir.entries().iter().map(|entry| entry.name.clone()).collect())
}

/// Stages untracked files into a tree, as upstream `save_untracked_files`'s temporary index
/// and `git update-index --add --stdin` do.
pub fn untracked_tree(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    writer: &loose::Writer<'_>,
    files: &[Vec<u8>],
) -> Result<Oid> {
    let worktree = Worktree::open(repository, environment, odb)?;
    let mut index = Index::empty(odb.hash());
    let mut out = Vec::new();
    for path in files {
        if path.last() == Some(&b'/') {
            let mut line = b"Ignoring path ".to_vec();
            line.extend_from_slice(path);
            odb.notices().push(Notice::Plain(line));
            continue;
        }
        let ok = add::stage_file(
            repository,
            environment,
            odb,
            &mut index,
            &worktree,
            writer,
            path,
            StageFlags::default(),
            &mut out,
            odb.notices(),
        )?;
        if !ok {
            return Err(failed(b"Cannot save the untracked files"));
        }
    }
    write_index_tree(&mut index, odb, writer)
}

/// Upstream `stash_working_tree`: the tree of the working state, starting from the index
/// tree and replacing every path that differs between HEAD and the worktree.
pub fn working_tree(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    writer: &loose::Writer<'_>,
    index: &Index,
    head: &Oid,
    pathspec: &Pathspec,
    attributes: &Attributes,
) -> Result<Oid> {
    if let Some(entry) = index.entries().iter().find(|entry| entry.intent_to_add) {
        let mut text = b"Entry '".to_vec();
        text.extend_from_slice(&entry.path);
        text.extend_from_slice(b"' not uptodate. Cannot merge.");
        odb.notices().error(text);
        return Err(failed("Entry not uptodate"));
    }
    let mut temp = index.clone();
    let mut options = name_options(pathspec);
    let mut out = Vec::new();
    let flags = DiffIndexOptions { cached: false, ..DiffIndexOptions::default() };
    let env = diff_env(repository, odb, Some(index), Some(attributes));
    diff_lib::run_diff_index(
        repository,
        environment,
        odb,
        &temp,
        head,
        b"",
        &flags,
        &mut options,
        &env,
        &mut out,
    )?;
    let worktree = Worktree::open(repository, environment, odb)?;
    let root = repository
        .work_tree
        .as_deref()
        .ok_or_else(|| Error::fatal("this operation must be run in a work tree"))?;
    for path in out.split(|&byte| byte == 0).filter(|path| !path.is_empty()) {
        let icase = repository.config.flag("core.ignorecase")?.unwrap_or(false);
        temp.expand_to_path(repository, environment, odb, path, icase)?;
        if temp.find(path, Stage::Merged)?.is_some_and(|entry| entry.skip_worktree) {
            continue;
        }
        let full = root.join(OsStr::from_bytes(path));
        let meta = fs::symlink_metadata(&full);
        if matches!(&meta, Ok(info) if info.is_dir()) {
            let gitlink = temp
                .find(path, Stage::Merged)?
                .is_some_and(|entry| entry.mode == Mode::GITLINK);
            if !gitlink {
                temp.remove(path)?;
            }
        } else if meta.is_ok() {
            let ok = add::stage_file(
                repository,
                environment,
                odb,
                &mut temp,
                &worktree,
                writer,
                path,
                StageFlags::default(),
                &mut Vec::new(),
                odb.notices(),
            )?;
            if !ok {
                return Err(failed(b"Cannot save the current worktree state"));
            }
        } else {
            temp.remove(path)?;
        }
    }
    write_index_tree(&mut temp, odb, writer)
}

/// The patch between two trees in the form upstream `stash_staged` and `stash_patch` ask
/// `git diff-tree` for.
pub fn tree_patch(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    old_tree: &Oid,
    new_tree: &Oid,
    binary: bool,
) -> Result<Vec<u8>> {
    let mut options = DiffOptions::default();
    options.output_format = diff::DIFF_FORMAT_PATCH;
    options.context = 1;
    options.xdl_flags = 0;
    options.binary = binary;
    options.detect_rename = 0;
    options.recursive = true;
    let max_depth = repository
        .config
        .integer("core.maxtreedepth")?
        .unwrap_or(diff::DEFAULT_MAX_TREE_DEPTH);
    let mut pairs = Vec::new();
    diff::diff_trees(odb, &mut pairs, Some(*old_tree), Some(*new_tree), b"", &mut options, max_depth)?;
    crate::diffcore::standard(&mut options, &mut pairs, odb)?;
    let mut out = Vec::new();
    let env = diff_env(repository, odb, None, None);
    let _ = environment;
    diff::flush(&mut options, &pairs, &env, &mut out)?;
    Ok(out)
}

/// Writes a tree into a fresh index file, without touching the worktree.
pub fn write_index_from_tree_file(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    tree_oid: &Oid,
    path: &Path,
    prefix: &OsStr,
) -> Result<()> {
    let entries = flatten_tree(odb, tree_oid)?;
    let settings = crate::index::Settings::from_config(&repository.config)?;
    let mut index = Index::empty(odb.hash());
    for (path, (mode, oid)) in &entries {
        let entry = Entry::new(path.clone(), Stage::Merged, *mode, *oid);
        index.add(entry, crate::index::AddOptions { add: true, replace: true }, &settings)?;
    }
    let policy = crate::index::WritePolicy::load(repository, environment, prefix, odb.notices())?;
    let lock = crate::lockfile::Lock::acquire(path, policy.lock_options())?;
    policy.prepare(&mut index)?;
    let worktree = Worktree::open(repository, environment, odb)?;
    index.write(lock, &policy, &worktree, odb.notices(), || failed("could not write index"))
}

/// The tree written in an index file.
pub fn tree_of_index_file(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    path: &Path,
) -> Result<Oid> {
    let mut index = Index::read_with_sparsity(repository, environment, odb, path, FullIndex::NotRequired)?;
    let writer = loose::Writer::open(odb, &repository.config, environment)?;
    write_index_tree(&mut index, odb, &writer)
}

fn head_tree_of(odb: &Odb, head: &Oid) -> Result<Oid> {
    let Some((_, object)) = odb.read_peeled(head, crate::object::ObjectKind::Commit)? else {
        return Err(failed("Cannot read HEAD"));
    };
    let commit = CommitObject::parse(&object.data, odb.hash())?;
    Ok(commit.tree)
}

fn head_subject(odb: &Odb, head: &Oid) -> Result<Vec<u8>> {
    let Some((_, object)) = odb.read_peeled(head, crate::object::ObjectKind::Commit)? else {
        return Ok(Vec::new());
    };
    let commit = CommitObject::parse(&object.data, odb.hash())?;
    Ok(oneline_subject(&commit.message))
}

fn branch_name(refs: &Refs) -> Result<Vec<u8>> {
    let symbolic = matches!(refs.read(b"HEAD")?, Some(Target::Symbolic(_)));
    if !symbolic {
        return Ok(b"(no branch)".to_vec());
    }
    let resolution = refs.resolve(b"HEAD")?;
    if let Resolution::Found { name, .. } = resolution
        && let Some(branch) = name.strip_prefix(b"refs/heads/")
    {
        return Ok(branch.to_vec());
    }
    Ok(b"(no branch)".to_vec())
}

/// Upstream `do_create_stash`.
#[allow(clippy::too_many_arguments)]
pub fn create_stash(
    repository: &Repository,
    environment: &Environment,
    refs: &Refs,
    odb: &Odb,
    directory: &Path,
    index_path: &Path,
    prefix: &OsStr,
    mut request: Request<'_>,
) -> Result<Outcome> {
    let mut index = refresh_and_write_index(repository, environment, odb, index_path, prefix, odb.notices())?;
    let head = match refs.resolve(b"HEAD")? {
        Resolution::Found { oid, .. } => oid,
        _ => {
            if !request.quiet {
                odb.notices().push(Notice::Plain(b"You do not have the initial commit yet".to_vec()));
            }
            return Err(Error::Status(128));
        }
    };
    let attributes = Attributes::load(
        environment,
        &repository.config,
        repository.work_tree.as_deref(),
        Some(repository.common_dir.as_path()),
    )?;
    let mut untracked = Vec::new();
    let tracked = check_changes_tracked_files(
        repository,
        environment,
        odb,
        &index,
        &head,
        request.pathspec,
        &attributes,
    )?;
    if request.include_untracked.is_some() {
        untracked = untracked_files(
            repository,
            environment,
            odb,
            &index,
            request.pathspec,
            request.include_untracked,
            &attributes,
        )?;
    }
    if !tracked && untracked.is_empty() {
        return Ok(Outcome::NoChanges);
    }
    let branch = branch_name(refs)?;
    let names = crate::object_name::ObjectNames::new(repository, environment, directory, refs, odb);
    let short = names.abbreviate(&head, Some(7))?;
    let subject = head_subject(odb, &head)?;
    let mut base_msg = branch.clone();
    base_msg.extend_from_slice(b": ");
    base_msg.extend_from_slice(&short);
    base_msg.push(b' ');
    base_msg.extend_from_slice(&subject);
    let identity = stash_identity(repository, environment)?;
    let writer = loose::Writer::open(odb, &repository.config, environment)?;
    let head_tree = head_tree_of(odb, &head)?;
    let i_tree = match write_index_tree(&mut index, odb, &writer) {
        Ok(tree) => tree,
        Err(_) => {
            if !request.quiet {
                odb.notices().push(Notice::Plain(b"Cannot save the current index state".to_vec()));
            }
            return Err(Error::Status(128));
        }
    };
    let mut index_msg = b"index on ".to_vec();
    index_msg.extend_from_slice(&base_msg);
    index_msg.push(b'\n');
    let i_commit = write_commit(&writer, i_tree, &[head], &index_msg, &identity)?;
    let mut u_commit = None;
    let mut u_tree = None;
    if request.include_untracked.is_some() {
        let tree = match untracked_tree(repository, environment, odb, &writer, &untracked) {
            Ok(tree) => tree,
            Err(_) => {
                if !request.quiet {
                    odb.notices().push(Notice::Plain(b"Cannot save the untracked files".to_vec()));
                }
                return Err(Error::Status(128));
            }
        };
        let mut untracked_msg = b"untracked files on ".to_vec();
        untracked_msg.extend_from_slice(&base_msg);
        untracked_msg.push(b'\n');
        let commit = write_commit(&writer, tree, &[], &untracked_msg, &identity)?;
        u_tree = Some(tree);
        u_commit = Some(commit);
    }
    let (w_tree, patch) = match request.selection {
        Selection::Normal => {
            let tree = match working_tree(
                repository,
                environment,
                odb,
                &writer,
                &index,
                &head,
                request.pathspec,
                &attributes,
            ) {
                Ok(tree) => tree,
                Err(error) if matches!(error, Error::Unsupported(_)) => return Err(error),
                Err(_) => {
                    if !request.quiet {
                        odb.notices().push(Notice::Plain(b"Cannot save the current worktree state".to_vec()));
                    }
                    return Err(Error::Status(128));
                }
            };
            (tree, Vec::new())
        }
        Selection::Staged => {
            let mut copy = index.clone();
            let tree = match write_index_tree(&mut copy, odb, &writer) {
                Ok(tree) => tree,
                Err(_) => {
                    if !request.quiet {
                        odb.notices().push(Notice::Plain(b"Cannot save the current staged state".to_vec()));
                    }
                    return Err(Error::Status(128));
                }
            };
            let patch = tree_patch(repository, environment, odb, &head_tree, &tree, true)?;
            if patch.is_empty() {
                if !request.quiet {
                    odb.notices().push(Notice::Plain(b"No staged changes".to_vec()));
                }
                return Ok(Outcome::Empty);
            }
            (tree, patch)
        }
        Selection::Patch => {
            let Some(selector) = request.patch.as_deref_mut() else {
                return Err(Error::fatal("patch selection was not supplied"));
            };
            let patch_request = PatchRequest {
                repository,
                environment,
                odb,
                directory,
                prefix: prefix.as_bytes(),
                index_path,
                head_commit: head,
                head_tree,
                pathspec: request.pathspec,
            };
            let Some(tree) = selector.select(&patch_request)? else {
                if !request.quiet {
                    odb.notices().push(Notice::Plain(b"No changes selected".to_vec()));
                }
                return Ok(Outcome::Empty);
            };
            let patch = tree_patch(repository, environment, odb, &head_tree, &tree, false)?;
            if patch.is_empty() {
                if !request.quiet {
                    odb.notices().push(Notice::Plain(b"No changes selected".to_vec()));
                }
                return Ok(Outcome::Empty);
            }
            (tree, patch)
        }
    };
    let stash_message = if request.message.is_empty() {
        let mut text = b"WIP on ".to_vec();
        text.extend_from_slice(&base_msg);
        text
    } else {
        let mut text = b"On ".to_vec();
        text.extend_from_slice(&branch);
        text.extend_from_slice(b": ");
        text.extend_from_slice(&request.message);
        text
    };
    let mut parents = vec![head, i_commit];
    if let Some(commit) = u_commit {
        parents.push(commit);
    }
    let w_commit = match write_commit(&writer, w_tree, &parents, &stash_message, &identity) {
        Ok(oid) => oid,
        Err(_) => {
            if !request.quiet {
                odb.notices().push(Notice::Plain(b"Cannot record working tree state".to_vec()));
            }
            return Err(Error::Status(128));
        }
    };
    Ok(Outcome::Success(Created {
        w_commit,
        b_commit: head,
        i_commit,
        u_commit,
        w_tree,
        b_tree: head_tree,
        i_tree,
        u_tree,
        message: stash_message,
        patch,
    }))
}
