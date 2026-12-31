//! Rename-aware three-way tree merges, ported from upstream `merge-ort.c`.

mod merge;

use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::attributes::Attributes;
use crate::config::Config;
use crate::environment::Environment;
use crate::error::message;
use crate::index::{AddOptions, Entry, Index, Settings as IndexSettings, Stage};
use crate::loose;
use crate::object::{self, ObjectKind};
use crate::object_name::{Answer, Hint, ObjectNames, Options as NameOptions};
use crate::odb::{Notice, Odb};
use crate::oid::Oid;
use crate::repository::Repository;
use crate::revwalk::Walk;
use crate::tree::Mode;
use crate::xmerge::ConflictStyle;
use crate::{Error, Result};

/// Options controlling a merge, the fields of upstream `struct merge_options`.
#[derive(Clone, Debug)]
pub struct Options {
    pub detect_renames: Option<bool>,
    pub directory_renames: Option<DirectoryRenames>,
    pub rename_limit: Option<i64>,
    pub rename_score: i32,
    pub subtree_shift: Option<Vec<u8>>,
    pub renormalize: Option<bool>,
    pub mergeability_only: bool,
    pub favor: Favor,
    pub conflict_style: Option<ConflictStyle>,
    pub xdl_flags: u32,
    pub verbosity: Option<i32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Favor {
    #[default]
    None,
    Ours,
    Theirs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DirectoryRenames {
    None,
    #[default]
    Conflict,
    True,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            detect_renames: None,
            directory_renames: None,
            rename_limit: None,
            rename_score: 0,
            subtree_shift: None,
            renormalize: None,
            mergeability_only: false,
            favor: Favor::None,
            conflict_style: None,
            xdl_flags: crate::xdiff::XDF_HISTOGRAM_DIFF,
            verbosity: None,
        }
    }
}

impl Options {
    /// Upstream `parse_merge_opt`; returns `false` for an unknown option.
    pub fn parse_strategy_option(&mut self, value: &[u8]) -> Result<bool> {
        if value == b"subtree" {
            self.subtree_shift = Some(Vec::new());
            return Ok(true);
        }
        if let Some(path) = value.strip_prefix(b"subtree=") {
            self.subtree_shift = Some(path.to_vec());
            return Ok(true);
        }
        if let Some(rest) = value.strip_prefix(b"diff-algorithm=") {
            let ok = match rest.to_ascii_lowercase().as_slice() {
                b"myers" | b"default" => {
                    self.xdl_flags &= !crate::xdiff::XDF_DIFF_ALGORITHM_MASK;
                    true
                }
                b"minimal" => {
                    self.xdl_flags &= !crate::xdiff::XDF_DIFF_ALGORITHM_MASK;
                    self.xdl_flags |= crate::xdiff::XDF_NEED_MINIMAL;
                    true
                }
                b"patience" => {
                    self.xdl_flags &= !crate::xdiff::XDF_DIFF_ALGORITHM_MASK;
                    self.xdl_flags |= crate::xdiff::XDF_PATIENCE_DIFF;
                    true
                }
                b"histogram" => {
                    self.xdl_flags &= !crate::xdiff::XDF_DIFF_ALGORITHM_MASK;
                    self.xdl_flags |= crate::xdiff::XDF_HISTOGRAM_DIFF;
                    true
                }
                _ => false,
            };
            return Ok(ok);
        }
        if let Some(rest) = value
            .strip_prefix(b"find-renames=")
            .or_else(|| value.strip_prefix(b"rename-threshold="))
        {
            let text = String::from_utf8_lossy(rest);
            let Some(score) = parse_rename_score(&text) else { return Ok(false) };
            self.rename_score = score;
            self.detect_renames = Some(true);
            return Ok(true);
        }
        let ok = match value {
            b"ours" => {
                self.favor = Favor::Ours;
                true
            }
            b"theirs" => {
                self.favor = Favor::Theirs;
                true
            }
            b"patience" | b"histogram" => true,
            b"ignore-space-change" => {
                self.xdl_flags |= crate::xdiff::XDF_IGNORE_WHITESPACE_CHANGE;
                true
            }
            b"ignore-all-space" => {
                self.xdl_flags |= crate::xdiff::XDF_IGNORE_WHITESPACE;
                true
            }
            b"ignore-space-at-eol" => {
                self.xdl_flags |= crate::xdiff::XDF_IGNORE_WHITESPACE_AT_EOL;
                true
            }
            b"ignore-cr-at-eol" => {
                self.xdl_flags |= crate::xdiff::XDF_IGNORE_CR_AT_EOL;
                true
            }
            b"renormalize" => {
                self.renormalize = Some(true);
                true
            }
            b"no-renormalize" => {
                self.renormalize = Some(false);
                true
            }
            b"no-renames" => {
                self.detect_renames = Some(false);
                true
            }
            b"find-renames" => {
                self.detect_renames = Some(true);
                self.rename_score = 0;
                true
            }
            _ => false,
        };
        Ok(ok)
    }
}

fn parse_rename_score(text: &str) -> Option<i32> {
    if let Some(percent) = text.strip_suffix('%') {
        let value: i32 = percent.parse().ok()?;
        if !(0..=100).contains(&value) {
            return None;
        }
        return Some((value * crate::diff::MAX_SCORE + 50) / 100);
    }
    let value: i32 = text.parse().ok()?;
    if !(0..=100).contains(&value) {
        return None;
    }
    Some(value * 1000)
}

#[derive(Clone, Debug)]
pub struct ConflictFile {
    pub path: Vec<u8>,
    pub mode: Mode,
    pub oid: Oid,
    pub stage: u8,
}

/// Upstream `enum conflict_and_info_types`: what a recorded merge message is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageKind {
    AutoMerging,
    PathUpdatedDueToDirectoryRename,
    DirectoryRenameSkipped,
    DirectoryRenameSuggested,
    DirectoryRenameSplit,
    DirectoryRenameFileInWay,
    DirectoryRenameCollision,
    BinaryConflict,
    ContentConflict,
    ModifyDelete,
    FileDirectory,
    DistinctModes,
    RenameRename,
    RenameCollides,
    RenameDelete,
    InfoSubmoduleFastForwarding,
    ConflictSubmoduleFailedToMerge,
    ConflictSubmoduleFailedToMergeButPossibleResolution,
    ConflictSubmoduleNotInitialized,
    ConflictSubmoduleHistoryNotAvailable,
    ConflictSubmoduleMayHaveRewinds,
    ConflictSubmoduleNullMergeBase,
    ErrorSubmoduleCorrupt,
    ErrorThreeWayContentMergeFailed,
    ErrorCollectMergeInfo,
}

impl MessageKind {
    /// Upstream `type_short_descriptions`.
    pub fn description(self) -> &'static str {
        match self {
            Self::AutoMerging => "Auto-merging",
            Self::PathUpdatedDueToDirectoryRename => "Path updated due to directory rename",
            Self::DirectoryRenameSkipped => {
                "Directory rename skipped since directory was renamed on both sides"
            }
            Self::DirectoryRenameSuggested => "CONFLICT (directory rename suggested)",
            Self::DirectoryRenameSplit => "CONFLICT (directory rename split)",
            Self::DirectoryRenameFileInWay => "CONFLICT (file in way of directory rename)",
            Self::DirectoryRenameCollision => "CONFLICT(directory rename collision)",
            Self::BinaryConflict => "CONFLICT (binary)",
            Self::ContentConflict => "CONFLICT (contents)",
            Self::ModifyDelete => "CONFLICT (modify/delete)",
            Self::FileDirectory => "CONFLICT (file/directory)",
            Self::DistinctModes => "CONFLICT (distinct modes)",
            Self::RenameRename => "CONFLICT (rename/rename)",
            Self::RenameCollides => "CONFLICT (rename involved in collision)",
            Self::RenameDelete => "CONFLICT (rename/delete)",
            Self::InfoSubmoduleFastForwarding => "Fast forwarding submodule",
            Self::ConflictSubmoduleFailedToMerge => "CONFLICT (submodule)",
            Self::ConflictSubmoduleFailedToMergeButPossibleResolution => {
                "CONFLICT (submodule with possible resolution)"
            }
            Self::ConflictSubmoduleNotInitialized => "CONFLICT (submodule not initialized)",
            Self::ConflictSubmoduleHistoryNotAvailable => {
                "CONFLICT (submodule history not available)"
            }
            Self::ConflictSubmoduleMayHaveRewinds => {
                "CONFLICT (submodule may have rewinds)"
            }
            Self::ConflictSubmoduleNullMergeBase => "CONFLICT (submodule lacks merge base)",
            Self::ErrorSubmoduleCorrupt => "ERROR (submodule corrupt)",
            Self::ErrorThreeWayContentMergeFailed => {
                "ERROR (three-way content merge failed)"
            }
            Self::ErrorCollectMergeInfo => "ERROR (collecting merge info)",
        }
    }

    /// Upstream `omittable_hint`: hints are not recorded in remerge conflict headers.
    pub fn omittable_hint(self) -> bool {
        matches!(
            self,
            Self::AutoMerging
                | Self::PathUpdatedDueToDirectoryRename
                | Self::DirectoryRenameSkipped
                | Self::DirectoryRenameSuggested
                | Self::InfoSubmoduleFastForwarding
        )
    }

    /// Upstream `ERROR_*` types: shown instead of regular conflicts when a merge fails.
    pub fn is_error(self) -> bool {
        matches!(
            self,
            Self::ErrorSubmoduleCorrupt
                | Self::ErrorThreeWayContentMergeFailed
                | Self::ErrorCollectMergeInfo
        )
    }
}

#[derive(Clone, Debug)]
pub struct Message {
    pub paths: Vec<Vec<u8>>,
    pub kind: MessageKind,
    pub text: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SubmoduleConflictFlag {
    FailedToMerge,
    FailedToMergeButPossibleResolution,
    NotInitialized,
    HistoryNotAvailable,
    MayHaveRewinds,
    NullMergeBase,
}

#[derive(Clone, Debug)]
pub(crate) struct SubmoduleConflictInfo {
    pub path: Vec<u8>,
    pub flag: SubmoduleConflictFlag,
    pub abbrev: Option<Vec<u8>>,
}

#[derive(Clone, Debug)]
pub struct MergeOutput {
    pub clean: bool,
    /// Upstream `result.clean < 0`: the merge stopped on an error, not conflicts.
    pub failed: bool,
    pub tree: Option<Oid>,
    pub conflicted_files: Vec<ConflictFile>,
    pub messages: Vec<Message>,
    pub(crate) conflicted_submodules: Vec<SubmoduleConflictInfo>,
}

/// Upstream `record_conflicted_index_entries`: records the conflicted paths' stages.
///
/// Replaces the stage-0 entries of conflicted paths with their stages, writing conflict
/// contents to the worktree even when the path is outside the sparse-checkout definition.
///
/// # Errors
///
/// Fails when the sparse-checkout patterns cannot be read, the index cannot be expanded, or
/// a conflicted entry cannot be written or added.
pub fn record_conflicted_index_entries(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &mut Index,
    conflicts: &[ConflictFile],
) -> Result<()> {
    if conflicts.is_empty() {
        return Ok(());
    }
    if index.is_sparse() {
        let settings = crate::sparse::SparseSettings::from_config(repository, environment)?;
        if settings.apply_sparse_checkout
            && let Some(patterns) = crate::sparse::PatternList::from_repository(
                &repository.git_dir,
                settings.core_sparse_checkout_cone,
                crate::sparse::ignore_case(repository)?,
                odb.notices(),
            )?
            && conflicts.iter().any(|conflict| !patterns.path_in_sparse_checkout(&conflict.path))
        {
            crate::index::ensure_full_index(index, repository, environment, odb)?;
        }
    }
    let settings = IndexSettings::from_config(&repository.config)?;
    let mut checkout = crate::entry::Checkout::new(repository, environment, odb)?;
    checkout.force = true;
    checkout.quiet = true;
    checkout.refresh_cache = true;
    let mut at = 0usize;
    while at < conflicts.len() {
        let path = conflicts[at].path.clone();
        let mut end = at;
        while end < conflicts.len() && conflicts[end].path == path {
            end += 1;
        }
        if let Some(entry) = index.find(&path, Stage::Merged)?.cloned()
            && entry.skip_worktree
        {
            checkout.checkout_entry(index, &entry, None)?;
        }
        index.remove(&path)?;
        for conflict in &conflicts[at..end] {
            let stage = match conflict.stage {
                1 => Stage::Base,
                2 => Stage::Ours,
                3 => Stage::Theirs,
                _ => continue,
            };
            let entry = Entry::new(path.clone(), stage, conflict.mode, conflict.oid);
            index.add(entry, AddOptions { add: true, replace: true }, &settings)?;
        }
        at = end;
    }
    Ok(())
}

/// Settings derived from the command, configuration and environment for one merge.
pub(crate) struct Settings {
    pub detect_renames: bool,
    pub directory_renames: DirectoryRenames,
    pub rename_limit: i64,
    pub rename_score: i32,
    pub renormalize: bool,
    pub mergeability_only: bool,
    pub favor: Favor,
    pub conflict_style: ConflictStyle,
    pub xdl_flags: u32,
    pub verbosity: i32,
}

pub(crate) fn load_settings(
    config: &Config,
    environment: &Environment,
    options: &Options,
    odb: &Odb,
) -> Result<Settings> {
    let verbosity = match options.verbosity {
        Some(value) => value,
        None => {
            let mut verbosity = match config.get("merge.verbosity") {
                Some(entry) => entry.small_integer()? as i32,
                None => 2,
            };
            if let Some(value) = environment.get("GIT_MERGE_VERBOSITY") {
                verbosity = crate::number::leading_decimal(value.as_bytes())
                    .map_or(0, |(number, _)| number as i32);
            }
            verbosity
        }
    };
    let mut rename_limit = config.integer("diff.renamelimit")?.unwrap_or(-1);
    if let Some(value) = config.integer("merge.renamelimit")? {
        rename_limit = value;
    }
    if let Some(value) = options.rename_limit {
        rename_limit = value;
    }
    let mut detect_renames = true;
    for key in ["diff.renames", "merge.renames"] {
        let Some(entry) = config.get(key) else { continue };
        detect_renames = match entry.value.as_deref() {
            None => true,
            Some(value) => crate::diff::parse_rename_value(value)? != 0,
        };
    }
    if let Some(value) = options.detect_renames {
        detect_renames = value;
    }
    let mut directory_renames = DirectoryRenames::Conflict;
    if let Some(entry) = config.get("merge.directoryrenames") {
        match entry.value.as_deref() {
            None => directory_renames = DirectoryRenames::True,
            Some(value) => {
                if let Some(flag) = crate::config::parse_bool(value) {
                    directory_renames =
                        if flag { DirectoryRenames::True } else { DirectoryRenames::None };
                } else if value.eq_ignore_ascii_case(b"conflict") {
                    directory_renames = DirectoryRenames::Conflict;
                }
            }
        }
    }
    if let Some(value) = options.directory_renames {
        directory_renames = value;
    }
    let renormalize =
        options.renormalize.unwrap_or(config.flag("merge.renormalize")?.unwrap_or(false));
    let mut conflict_style = ConflictStyle::Merge;
    if let Some(value) = config.string("merge.conflictstyle")? {
        match ConflictStyle::parse(value) {
            Some(style) => conflict_style = style,
            None => {
                let text = message([
                    &"unknown style '" as _,
                    &value as _,
                    &"' given for 'merge.conflictStyle'" as _,
                ]);
                odb.notices().error(text);
            }
        }
    }
    if let Some(style) = options.conflict_style {
        conflict_style = style;
    }
    Ok(Settings {
        detect_renames,
        directory_renames,
        rename_limit,
        rename_score: options.rename_score,
        renormalize,
        mergeability_only: options.mergeability_only,
        favor: options.favor,
        conflict_style,
        xdl_flags: options.xdl_flags,
        verbosity,
    })
}

pub fn merge_tree(
    repository: &Repository,
    environment: &Environment,
    _directory: &Path,
    odb: &Odb,
    names: &ObjectNames<'_>,
    options: &mut Options,
    merge_base: Option<&[u8]>,
    branch1: &[u8],
    branch2: &[u8],
    allow_unrelated: bool,
) -> Result<MergeOutput> {
    let settings = load_settings(&repository.config, environment, options, odb)?;
    let writer = loose::Writer::open(odb, &repository.config, environment)?;
    let attributes = Attributes::load(
        environment,
        &repository.config,
        repository.work_tree.as_deref(),
        Some(repository.common_dir.as_path()),
    )?;
    let mut runner = merge::Runner::new(
        odb,
        environment,
        &writer,
        &attributes,
        settings,
        repository,
        options.subtree_shift.clone(),
    );
    runner.run(
        repository,
        environment,
        _directory,
        names,
        merge_base,
        branch1,
        branch2,
        allow_unrelated,
    )
}

/// Upstream `merge_incore_nonrecursive`: merges explicit tree ids with caller-supplied
/// labels for conflict markers and messages.
#[allow(clippy::too_many_arguments)]
pub fn merge_nonrecursive(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    options: &mut Options,
    base_tree: Oid,
    head_tree: Oid,
    next_tree: Oid,
    ancestor: &[u8],
    branch1: &[u8],
    branch2: &[u8],
) -> Result<MergeOutput> {
    merge_nonrecursive_depth(
        repository,
        environment,
        odb,
        options,
        base_tree,
        head_tree,
        next_tree,
        ancestor,
        branch1,
        branch2,
        0,
    )
}

/// `merge_incore_nonrecursive` at a recursion depth when building a virtual merge base.
#[allow(clippy::too_many_arguments)]
pub fn merge_nonrecursive_depth(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    options: &mut Options,
    base_tree: Oid,
    head_tree: Oid,
    next_tree: Oid,
    ancestor: &[u8],
    branch1: &[u8],
    branch2: &[u8],
    call_depth: usize,
) -> Result<MergeOutput> {
    let settings = load_settings(&repository.config, environment, options, odb)?;
    let writer = loose::Writer::open(odb, &repository.config, environment)?;
    let attributes = Attributes::load(
        environment,
        &repository.config,
        repository.work_tree.as_deref(),
        Some(repository.common_dir.as_path()),
    )?;
    let runner = merge::Runner::new(
        odb,
        environment,
        &writer,
        &attributes,
        settings,
        repository,
        options.subtree_shift.clone(),
    );
    let outcome = runner.nonrecursive(
        base_tree,
        head_tree,
        next_tree,
        branch1.to_vec(),
        branch2.to_vec(),
        ancestor.to_vec(),
        call_depth,
    )?;
    Ok(MergeOutput {
        clean: outcome.clean,
        failed: outcome.failed,
        tree: outcome.tree,
        conflicted_files: outcome.conflicted_files,
        messages: outcome.messages,
        conflicted_submodules: outcome.conflicted_submodules,
    })
}

/// Upstream `merge_incore_recursive`: remerge the parents of a merge commit from their
/// merge bases, collapsing multiple bases into a virtual merge base first.
///
/// # Errors
///
/// Fails when a commit or tree cannot be read or an inner merge fails.
#[allow(clippy::too_many_arguments)]
pub fn merge_recursive(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    odb: &Odb,
    options: &mut Options,
    bases: &[Oid],
    side1: Oid,
    side2: Oid,
    branch1: &[u8],
    branch2: &[u8],
) -> Result<MergeOutput> {
    let side1_tree = tree_of_commit(odb, &side1)?;
    let side2_tree = tree_of_commit(odb, &side2)?;
    let (base_tree, ancestor) =
        virtual_merge_base(repository, environment, directory, odb, options, bases, 1)?;
    merge_nonrecursive_depth(
        repository,
        environment,
        odb,
        options,
        base_tree,
        side1_tree,
        side2_tree,
        &ancestor,
        branch1,
        branch2,
        0,
    )
}

fn virtual_merge_base(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    odb: &Odb,
    options: &mut Options,
    bases: &[Oid],
    call_depth: usize,
) -> Result<(Oid, Vec<u8>)> {
    match bases.len() {
        0 => Ok((
            object::hash_object(odb.hash(), ObjectKind::Tree, b"")?,
            b"empty tree".to_vec(),
        )),
        1 => {
            let tree = tree_of_commit(odb, &bases[0])?;
            let hex = bases[0].to_string();
            let digits = odb.unique_digits(&bases[0], crate::diff::DEFAULT_ABBREV)?;
            let short = hex.into_bytes()[..digits].to_vec();
            Ok((tree, short))
        }
        _ => {
            let mut merged_tree = tree_of_commit(odb, &bases[0])?;
            let mut processed: Vec<Oid> = vec![bases[0]];
            for &next in &bases[1..] {
                // The virtual merge commit's parents are every processed base; its merge
                // bases with `next` are those of `next` against that union.
                let inner = if processed.len() == 1 {
                    merge_bases(
                        repository,
                        environment,
                        directory,
                        odb,
                        processed[0],
                        next,
                    )?
                } else {
                    let mut walk = Walk::new(odb, repository, environment, directory);
                    walk.merge_bases_many(next, &processed)?
                };
                // Merge-base lookups come newest first; reverse them to match
                // merge_ort_internal(), while a caller-supplied list keeps its own order.
                let inner: Vec<Oid> = inner.into_iter().rev().collect();
                let (inner_tree, inner_ancestor) = virtual_merge_base(
                    repository,
                    environment,
                    directory,
                    odb,
                    options,
                    &inner,
                    call_depth + 1,
                )?;
                let left_tree = merged_tree;
                let right_tree = tree_of_commit(odb, &next)?;
                let output = merge_nonrecursive_depth(
                    repository,
                    environment,
                    odb,
                    options,
                    inner_tree,
                    left_tree,
                    right_tree,
                    &inner_ancestor,
                    b"Temporary merge branch 1",
                    b"Temporary merge branch 2",
                    call_depth,
                )?;
                if output.failed {
                    return Err(Error::fatal("failure to merge"));
                }
                merged_tree = output
                    .tree
                    .ok_or_else(|| Error::fatal("failure to merge"))?;
                processed.push(next);
            }
            Ok((merged_tree, b"merged common ancestors".to_vec()))
        }
    }
}

/// Upstream `merge_display_update_messages` into `out`.
pub fn display_messages(output: &MergeOutput, detailed: bool, out: &mut Vec<u8>) {
    for item in &output.messages {
        if detailed {
            out.extend_from_slice(item.paths.len().to_string().as_bytes());
            out.push(0);
            for path in &item.paths {
                out.extend_from_slice(path);
                out.push(0);
            }
            out.extend_from_slice(item.kind.description().as_bytes());
            out.push(0);
            out.extend_from_slice(&item.text);
            out.push(b'\n');
            out.push(0);
        } else {
            out.extend_from_slice(&item.text);
            out.push(b'\n');
        }
    }
}

/// Upstream `print_submodule_conflict_suggestion`: the advice text for conflicted submodules.
pub(crate) fn submodule_conflict_advice(output: &MergeOutput) -> Option<Vec<u8>> {
    if output.failed || output.conflicted_submodules.is_empty() {
        return None;
    }
    let mut subs = Vec::new();
    for (at, item) in output.conflicted_submodules.iter().enumerate() {
        if at > 0 {
            subs.push(b' ');
        }
        subs.extend_from_slice(&item.path);
    }
    let mut steps = Vec::new();
    for item in &output.conflicted_submodules {
        if matches!(
            item.flag,
            SubmoduleConflictFlag::NotInitialized | SubmoduleConflictFlag::HistoryNotAvailable
        ) {
            continue;
        }
        steps.extend_from_slice(b" - go to submodule (");
        steps.extend_from_slice(&item.path);
        steps.extend_from_slice(b"), and either merge commit ");
        if let Some(abbrev) = &item.abbrev {
            steps.extend_from_slice(abbrev);
        }
        steps.extend_from_slice(
            b"\n   or update to an existing commit which has merged those changes\n",
        );
    }
    let mut text = b"Recursive merging with submodules currently only supports trivial cases.\nPlease manually handle the merging of each conflicted submodule.\nThis can be accomplished with the following steps:\n".to_vec();
    text.extend_from_slice(&steps);
    text.extend_from_slice(b" - come back to superproject and run:\n\n      git add ");
    text.extend_from_slice(&subs);
    text.extend_from_slice(
        b"\n\n   to record the above merge or update\n - resolve any other conflicts in the superproject\n - commit the resulting index in superproject\n",
    );
    Some(text)
}

/// Resolves a tree-ish argument for `--merge-base` mode.
pub(crate) fn resolve_treeish(
    names: &ObjectNames<'_>,
    odb: &Odb,
    spec: &[u8],
    what: &str,
) -> Result<Oid> {
    let oid = match names.resolve(spec, &NameOptions { hint: Hint::Treeish, ..NameOptions::default() })? {
        Answer::Found(named) => named.oid,
        _ => {
            let text = message([
                &"could not parse as " as _,
                &what.as_bytes() as _,
                &" '" as _,
                &spec as _,
                &"'" as _,
            ]);
            return Err(Error::Fatal(text));
        }
    };
    match odb.read_peeled(&oid, ObjectKind::Tree) {
        Ok(Some((tree, _))) => Ok(tree),
        _ => {
            let text = message([&"unable to read tree (" as _, &oid.to_string() as _, &")" as _]);
            Err(Error::Fatal(text))
        }
    }
}

pub(crate) fn tree_of_commit(odb: &Odb, oid: &Oid) -> Result<Oid> {
    match odb.commit(oid)? {
        Some(commit) => Ok(commit.tree),
        None => {
            let text = message([&"Could not read " as _, &oid.to_string() as _]);
            Err(Error::Fatal(text))
        }
    }
}

pub(crate) fn empty_tree(odb: &Odb) -> Result<Oid> {
    object::hash_object(odb.hash(), ObjectKind::Tree, b"")
}

pub(crate) fn unknown_ref(odb: &Odb, name: &[u8], command: &str) -> Error {
    let mut line = Vec::new();
    line.extend_from_slice(command.as_bytes());
    line.extend_from_slice(b": ");
    line.extend_from_slice(name);
    line.extend_from_slice(b" - not something we can merge");
    odb.notices().push(Notice::Plain(line));
    Error::Status(1)
}

pub(crate) fn merge_bases(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    odb: &Odb,
    one: Oid,
    two: Oid,
) -> Result<Vec<Oid>> {
    let mut walk = Walk::new(odb, repository, environment, directory);
    walk.merge_bases(one, two)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strategy_options_update_the_settings() {
        let mut options = Options::default();
        assert!(matches!(options.parse_strategy_option(b"ours"), Ok(true)));
        assert_eq!(options.favor, Favor::Ours);
        assert!(matches!(options.parse_strategy_option(b"find-renames=75%"), Ok(true)));
        assert_eq!(options.rename_score, 45_000);
        assert_eq!(options.detect_renames, Some(true));
        assert!(matches!(options.parse_strategy_option(b"no-renames"), Ok(true)));
        assert_eq!(options.detect_renames, Some(false));
        assert_eq!(options.subtree_shift, None);
        assert!(matches!(options.parse_strategy_option(b"subtree=files_subtree"), Ok(true)));
        assert_eq!(options.subtree_shift.as_deref(), Some(&b"files_subtree"[..]));
        assert!(matches!(options.parse_strategy_option(b"subtree"), Ok(true)));
        assert_eq!(options.subtree_shift.as_deref(), Some(&b""[..]));
        assert!(matches!(options.parse_strategy_option(b"unknown"), Ok(false)));
    }

    #[test]
    fn rename_score_rejects_invalid_values() {
        assert!(parse_rename_score("50%").is_some());
        assert!(parse_rename_score("101%").is_none());
        assert!(parse_rename_score("-1").is_none());
        assert!(parse_rename_score("abc").is_none());
    }

    #[test]
    fn explicit_labels_reach_conflict_markers() {
        use crate::odb::tests::Fixture;
        use crate::object::ObjectKind;
        use crate::xmerge::ConflictStyle;

        let fixture = Fixture::new("merge-labels", crate::oid::HashKind::Sha1);
        let odb = fixture.odb();
        let writer = loose::Writer::open(&odb, &fixture.repository.config, &fixture.environment).unwrap();
        let blob = |text: &[u8]| writer.write(ObjectKind::Blob, text, || Error::failed("blob")).unwrap();
        let tree = |entries: &[(&[u8], Oid)]| {
            let mut data = Vec::new();
            for (name, oid) in entries {
                data.extend_from_slice(b"100644 ");
                data.extend_from_slice(name);
                data.push(0);
                data.extend_from_slice(oid.as_raw());
            }
            writer.write(ObjectKind::Tree, &data, || Error::failed("tree")).unwrap()
        };
        let base = blob(b"one\n");
        let ours = blob(b"two\n");
        let theirs = blob(b"three\n");
        let base_tree = tree(&[(b"foo", base)]);
        let head_tree = tree(&[(b"foo", ours)]);
        let next_tree = tree(&[(b"foo", theirs)]);
        let mut options = Options { conflict_style: Some(ConflictStyle::Diff3), ..Options::default() };
        let output = merge_nonrecursive(
            &fixture.repository,
            &fixture.environment,
            &odb,
            &mut options,
            base_tree,
            head_tree,
            next_tree,
            b"parent of deadbeef (base)",
            b"HEAD",
            b"deadbeef (topic)",
        )
        .unwrap();
        assert!(!output.clean);
        let result = output.tree.expect("merge tree");
        let object = odb.read(&result).unwrap().expect("result tree");
        let entry = crate::tree::entries(&object.data, odb.hash())
            .next()
            .unwrap()
            .unwrap();
        let merged = odb.read(&entry.oid).unwrap().expect("merged blob");
        let text = String::from_utf8(merged.data).unwrap();
        assert!(text.contains("<<<<<<< HEAD"), "{text}");
        assert!(text.contains("||||||| parent of deadbeef (base)"), "{text}");
        assert!(text.contains(">>>>>>> deadbeef (topic)"), "{text}");
    }

    #[test]
    fn multiple_merge_bases_collapse_into_a_virtual_ancestor() {
        use crate::odb::tests::Fixture;

        let fixture = Fixture::new("merge-virtual-base", crate::oid::HashKind::Sha1);
        let odb = fixture.odb();
        let blob = |text: &[u8]| fixture.put(ObjectKind::Blob, text);
        let tree = |text: &[u8]| fixture.tree(&[("100644", "foo", blob(text))]);
        let root = fixture.commit(tree(b"1\n"), &[], 1, "root");
        let base_a = fixture.commit(tree(b"A\n"), &[root], 2, "A");
        let base_b = fixture.commit(tree(b"B\n"), &[root], 3, "B");
        let base_c = fixture.commit(tree(b"C\n"), &[root], 4, "C");
        let side1 = fixture.commit(tree(b"F\n"), &[base_a, base_b, base_c], 5, "side1");
        let side2 = fixture.commit(tree(b"G\n"), &[base_a, base_b, base_c], 6, "side2");
        let mut options = Options::default();
        let output = merge_recursive(
            &fixture.repository,
            &fixture.environment,
            fixture.root(),
            &odb,
            &mut options,
            &[base_c, base_b, base_a],
            side1,
            side2,
            b"HEAD",
            b"side2",
        )
        .unwrap();
        assert!(!output.clean);
        let ancestor = output
            .conflicted_files
            .iter()
            .find(|conflict| conflict.stage == 1)
            .expect("virtual merge base stage");
        let object = odb.read(&ancestor.oid).unwrap().expect("stage 1 blob");
        let text = String::from_utf8(object.data).unwrap();
        let lt = "<".repeat(9);
        let gt = ">".repeat(9);
        let eq = "=".repeat(9);
        let expected = format!(
            "{lt} Temporary merge branch 1\n{lt} Temporary merge branch 1\nC\n{eq}\nB\n{gt} Temporary merge branch 2\n{eq}\nA\n{gt} Temporary merge branch 2\n"
        );
        assert_eq!(text, expected);
    }
}
