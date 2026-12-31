//! `git add`: staging rules and the pathspec, ignore, sparse and resolve behavior around them.
//!
//! Ported from upstream Git `builtin/add.c`, with worktree scanning from `read-cache.c`
//! (`add_files_to_cache`, `update_callback`, `add_to_index`) and directory flags from `dir.c`.

mod stage;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt as _;

use crate::advice::{Advice, Topic};
use crate::attributes::{Attributes, Sources, Value};
use crate::config;
use crate::dir::{Dir, Flags, index_name_is_other};
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::ignore::Dtype;
use crate::index::{Index, Reason, RefreshOptions, Stage, Trust, Worktree, is_missing};
use crate::loose;
use crate::number;
use crate::odb::{Notice, Notices, Odb};
use crate::object::ObjectKind;
use crate::pathspec::{AttrLookup, Item as PathspecItem, Magic, Match, Pathspec};
use crate::repository::Repository;
use crate::sparse::{PatternList, SparseSettings};
use crate::tree::Mode;
use crate::{Error, Result};

pub(crate) use stage::{StageFlags, remove_from_index, stage_file, write_out};

/// What the command line asks `git add` to do.
#[derive(Clone, Debug, Default)]
pub struct Options {
    pub verbose: bool,
    pub dry_run: bool,
    pub ignore_add_errors: bool,
    pub intent_to_add: bool,
    pub take_worktree_changes: bool,
    pub addremove: bool,
    pub add_renormalize: bool,
    pub add_resolved: bool,
    pub refresh_only: bool,
    pub ignored_too: bool,
    pub include_sparse: bool,
    pub ignore_missing: bool,
    pub warn_on_embedded_repo: bool,
    /// `Some(true)` for `--chmod=+x`, `Some(false)` for `--chmod=-x`.
    pub chmod: Option<bool>,
    /// The directory the user started in, below the worktree root, ending in `/`.
    pub prefix: Vec<u8>,
    pub require_pathspec: bool,
}

pub(crate) struct SparsePaths {
    patterns: Option<PatternList>,
}

impl SparsePaths {
    fn load(repository: &Repository, environment: &Environment, notices: &Notices) -> Result<Self> {
        let settings = SparseSettings::from_config(repository, environment)?;
        if !settings.apply_sparse_checkout {
            return Ok(Self { patterns: None });
        }
        let ignore_case = repository.config.flag("core.ignorecase")?.unwrap_or(false);
        let path = repository.git_dir.join("info/sparse-checkout");
        let patterns =
            PatternList::from_file(&path, settings.core_sparse_checkout_cone, ignore_case, notices)?;
        Ok(Self { patterns })
    }

    fn contains(&self, path: &[u8]) -> bool {
        match &self.patterns {
            None => true,
            Some(patterns) => patterns.path_in_sparse_checkout(path),
        }
    }
}

fn sparse_advice(advice: &Advice, notices: &Notices, paths: &[Vec<u8>]) {
    if paths.is_empty() {
        return;
    }
    notices.push(Notice::Plain(
        b"The following paths and/or pathspecs matched paths that exist\n\
          outside of your sparse-checkout definition, so will not be\n\
          updated in the index:"
            .to_vec(),
    ));
    for path in paths {
        notices.push(Notice::Plain(path.clone()));
    }
    advice.give(
        Topic::UpdateSparsePath,
        b"If you intend to update such entries, try one of the following:\n\
          * Use the --sparse option.\n\
          * Disable or modify the sparsity rules.",
        notices,
    );
}

fn is_dir_mode(mode: Mode) -> bool {
    mode == Mode::DIRECTORY || mode == Mode::GITLINK
}

fn attr_lookup<'a>(
    repository: &'a Repository,
    odb: &'a Odb,
    index: &'a Index,
    attributes: &'a Attributes,
) -> AttrLookup<'a> {
    AttrLookup {
        attributes,
        sources: Sources { repository: Some(repository), odb: Some(odb), index: Some(index) },
    }
}

fn mark_index_matches(
    repository: &Repository,
    odb: &Odb,
    attributes: &Attributes,
    pathspec: &Pathspec,
    index: &Index,
    sparse: &SparsePaths,
    seen: &mut [Match],
    ignore_skip_worktree: bool,
) -> Result<()> {
    if pathspec.items.is_empty() {
        return Ok(());
    }
    let attrs = Some(attr_lookup(repository, odb, index, attributes));
    for entry in index.entries() {
        if ignore_skip_worktree && (entry.skip_worktree || !sparse.contains(&entry.path)) {
            continue;
        }
        pathspec.match_pathspec_with_attrs(
            &entry.path,
            0,
            Some(seen),
            is_dir_mode(entry.mode),
            attrs,
        )?;
    }
    Ok(())
}

fn find_matching_index(
    repository: &Repository,
    odb: &Odb,
    attributes: &Attributes,
    pathspec: &Pathspec,
    index: &Index,
    sparse: &SparsePaths,
) -> Result<Vec<Match>> {
    let mut seen = vec![Match::NONE; pathspec.items.len()];
    mark_index_matches(repository, odb, attributes, pathspec, index, sparse, &mut seen, true)?;
    Ok(seen)
}

fn find_matching_skip_worktree(
    repository: &Repository,
    odb: &Odb,
    attributes: &Attributes,
    pathspec: &Pathspec,
    index: &Index,
    sparse: &SparsePaths,
) -> Result<Vec<Match>> {
    let mut seen = vec![Match::NONE; pathspec.items.len()];
    if pathspec.items.is_empty() {
        return Ok(seen);
    }
    let attrs = Some(attr_lookup(repository, odb, index, attributes));
    for entry in index.entries() {
        if entry.skip_worktree || !sparse.contains(&entry.path) {
            pathspec.match_pathspec_with_attrs(
                &entry.path,
                0,
                Some(&mut seen),
                is_dir_mode(entry.mode),
                attrs,
            )?;
        }
    }
    Ok(seen)
}

fn same_prefix(item: &PathspecItem, left: &[u8], right: &[u8]) -> bool {
    if item.magic.contains(Magic::ICASE) {
        left.eq_ignore_ascii_case(right)
    } else {
        left == right
    }
}

fn exclude_matches_pathspec(path: &[u8], pathspec: &Pathspec) -> bool {
    for item in &pathspec.items {
        let len = item.nowildcard_len.min(item.pattern.len());
        if len == path.len() && same_prefix(item, &item.pattern[..len], path) {
            return true;
        }
        if len > path.len()
            && item.pattern.get(path.len()) == Some(&b'/')
            && same_prefix(item, &item.pattern[..path.len()], path)
        {
            return true;
        }
    }
    false
}

fn file_exists(repository: &Repository, path: &[u8]) -> bool {
    let Some(root) = repository.work_tree.as_deref() else { return false };
    fs::metadata(root.join(OsStr::from_bytes(path))).is_ok()
}

type GitmodulesEntry = (Option<Vec<u8>>, Option<Vec<u8>>);

#[derive(Default)]
struct Gitmodules {
    entries: BTreeMap<Vec<u8>, GitmodulesEntry>,
}

impl Gitmodules {
    fn load(repository: &Repository, odb: &Odb, index: &Index) -> Result<Self> {
        let from_worktree = repository
            .work_tree
            .as_deref()
            .and_then(|root| fs::read(root.join(".gitmodules")).ok());
        let data = match from_worktree {
            Some(data) => Some(data),
            None => match index.find(b".gitmodules", Stage::Merged)? {
                Some(entry) => odb
                    .read(&entry.oid)?
                    .filter(|object| object.kind == ObjectKind::Blob)
                    .map(|object| object.data),
                None => None,
            },
        };
        let mut modules = Self::default();
        let Some(data) = data else { return Ok(modules) };
        let (text, _) = config::parse_text(&data);
        for entry in text {
            let Some(rest) = entry.key.strip_prefix(b"submodule.") else { continue };
            let Some(dot) = rest.iter().rposition(|&byte| byte == b'.') else { continue };
            let (name, field) = rest.split_at(dot);
            let field = &field[1..];
            let slot = modules.entries.entry(name.to_vec()).or_default();
            match field {
                b"path" => slot.0 = entry.value,
                b"ignore" => slot.1 = entry.value,
                _ => {}
            }
        }
        Ok(modules)
    }

    fn ignores_all(&self, path: &[u8]) -> bool {
        self.entries.values().any(|(module_path, ignore)| {
            module_path.as_deref() == Some(path) && ignore.as_deref() == Some(b"all")
        })
    }
}

enum Removed {
    Present(fs::Metadata),
    Gone,
    Failed,
}

fn check_removed(worktree: &Worktree<'_>, entry: &crate::index::Entry) -> Result<Removed> {
    let meta = match worktree.lstat(&entry.path) {
        Ok(meta) => meta,
        Err(error) if is_missing(&error) => return Ok(Removed::Gone),
        Err(_) => return Ok(Removed::Failed),
    };
    if worktree.is_beyond_symlink(&entry.path) {
        return Ok(Removed::Gone);
    }
    if meta.is_dir()
        && entry.mode != Mode::GITLINK
        && worktree.checked_out_commit(&entry.path)?.is_none()
    {
        return Ok(Removed::Gone);
    }
    Ok(Removed::Present(meta))
}

#[allow(clippy::too_many_arguments)]
fn skip_submodule(
    worktree: &Worktree<'_>,
    path: &[u8],
    pathspec: &Pathspec,
    ignored_too: bool,
    gitmodules: &Gitmodules,
    advice: &Advice,
    notices: &Notices,
) -> Result<bool> {
    let is_dir = worktree.lstat(path).is_ok_and(|meta| meta.is_dir());
    if !is_dir || !gitmodules.ignores_all(path) {
        return Ok(false);
    }
    let explicit = pathspec.items.iter().any(|item| {
        let mut pattern = item.pattern.as_slice();
        while pattern.last() == Some(&b'/') {
            pattern = &pattern[..pattern.len() - 1];
        }
        pattern == path
    });
    if !explicit {
        return Ok(true);
    }
    if ignored_too {
        return Ok(false);
    }
    advice.give(
        Topic::AddIgnoredFile,
        &[b"Skipping submodule due to ignore=all: ".as_slice(), path, b"\nUse --force if you really want to add the submodule." as _].concat(),
        notices,
    );
    Ok(true)
}

/// Stages changes to tracked files as `commit -a` and `commit --include` do.
///
/// Modified files, type changes and removals are staged; untracked files are not. Ported
/// from upstream `add_files_to_cache`. Returns the pathspec matches seen in the index, one
/// per item in `pathspec`.
///
/// # Errors
///
/// Returns an error when the index cannot be updated, an object cannot be written, or a
/// configuration, attribute or ignore file cannot be read.
pub fn add_files_to_cache(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &mut Index,
    worktree: &Worktree<'_>,
    pathspec: &Pathspec,
) -> Result<Vec<Match>> {
    let notices = odb.notices();
    let advice = Advice::load(environment, &repository.config)?;
    let sparse = SparsePaths::load(repository, environment, notices)?;
    let gitmodules = Gitmodules::load(repository, odb, index)?;
    let writer = loose::Writer::open(odb, &repository.config, environment)?;
    let attributes = Attributes::load(
        environment,
        &repository.config,
        repository.work_tree.as_deref(),
        Some(repository.common_dir.as_path()),
    )?;
    let mut seen = vec![Match::NONE; pathspec.items.len()];
    stage_worktree_changes(
        repository,
        environment,
        odb,
        index,
        worktree,
        pathspec,
        &sparse,
        &attributes,
        &Options::default(),
        StageFlags::default(),
        false,
        &mut seen,
        &writer,
        &mut std::io::sink(),
        notices,
        &advice,
        &gitmodules,
    )?;
    Ok(seen)
}

#[allow(clippy::too_many_arguments)]
fn stage_worktree_changes(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &mut Index,
    worktree: &Worktree<'_>,
    pathspec: &Pathspec,
    sparse: &SparsePaths,
    attributes: &Attributes,
    options: &Options,
    flags: StageFlags,
    ignore_removal: bool,
    ps_seen: &mut [Match],
    writer: &loose::Writer<'_>,
    out: &mut dyn Write,
    notices: &Notices,
    advice: &Advice,
    gitmodules: &Gitmodules,
) -> Result<u8> {
    let snapshot = index.clone();
    let entries = snapshot.entries();
    let mut exit_status = 0u8;
    let mut at = 0usize;
    while at < entries.len() {
        let first = &entries[at];
        let mut end = at + 1;
        while end < entries.len() && entries[end].path == first.path {
            end += 1;
        }
        let selected = if pathspec.items.is_empty() {
            true
        } else {
            pathspec
                .match_pathspec_with_attrs(
                    &first.path,
                    0,
                    Some(ps_seen),
                    is_dir_mode(first.mode),
                    Some(attr_lookup(repository, odb, index, attributes)),
                )?
                .is_matched()
        };
        if !selected || !options.include_sparse && !sparse.contains(&first.path) {
            at = end;
            continue;
        }
        let unmerged = entries[at..end].iter().any(|entry| entry.stage != Stage::Merged);
        if unmerged {
            match check_removed(worktree, first)? {
                Removed::Failed => {
                    at = end;
                    continue;
                }
                Removed::Gone if !ignore_removal => {
                    remove_from_index(index, &first.path, flags.announce, flags.pretend, out)?;
                    at = end;
                    continue;
                }
                Removed::Gone | Removed::Present(_) => {}
            }
            let ok = stage_file(
                repository,
                environment,
                odb,
                index,
                worktree,
                writer,
                &first.path,
                flags,
                out,
                notices,
            )?;
            if !ok {
                if !options.ignore_add_errors {
                    return Err(Error::fatal("updating files failed"));
                }
                exit_status = 1;
            }
            at = end;
            continue;
        }
        let entry = first;
        if entry.uptodate || entry.skip_worktree || entry.assume_valid {
            at = end;
            continue;
        }
        let meta = match check_removed(worktree, entry)? {
            Removed::Failed => {
                at = end;
                continue;
            }
            Removed::Gone => {
                if !ignore_removal {
                    remove_from_index(index, &entry.path, flags.announce, flags.pretend, out)?;
                }
                at = end;
                continue;
            }
            Removed::Present(meta) => meta,
        };
        let changed = if entry.intent_to_add {
            true
        } else {
            !worktree.matches(index, entry, &meta, Trust::Marks)?
        };
        if !changed {
            at = end;
            continue;
        }
        if skip_submodule(
            worktree,
            &entry.path,
            pathspec,
            options.ignored_too,
            gitmodules,
            advice,
            notices,
        )? {
            at = end;
            continue;
        }
        let _ = meta;
        let ok = stage_file(
            repository,
            environment,
            odb,
            index,
            worktree,
            writer,
            &entry.path,
            flags,
            out,
            notices,
        )?;
        if !ok {
            if !options.ignore_add_errors {
                return Err(Error::fatal("updating files failed"));
            }
            exit_status = 1;
        }
        at = end;
    }
    Ok(exit_status)
}

fn conflict_marker_size(
    attributes: &Attributes,
    repository: &Repository,
    odb: &Odb,
    index: &Index,
    path: &[u8],
    notices: &Notices,
) -> Result<usize> {
    let sources = Sources { repository: Some(repository), odb: Some(odb), index: Some(index) };
    let values = attributes.get(sources, path)?;
    let Some(Value::Value(value)) = values.get(b"conflict-marker-size".as_slice()) else {
        return Ok(crate::xmerge::DEFAULT_CONFLICT_MARKER_SIZE);
    };
    let parsed = number::leading_decimal(value).filter(|&(number, used)| {
        used == value.len() && i32::try_from(number).is_ok()
    });
    let Some((number, _)) = parsed else {
        notices.warning(message([
            &"invalid marker-size '" as _,
            &value.as_slice() as _,
            &"', expecting an integer" as _,
        ]));
        return Ok(crate::xmerge::DEFAULT_CONFLICT_MARKER_SIZE);
    };
    if number <= 0 {
        return Ok(crate::xmerge::DEFAULT_CONFLICT_MARKER_SIZE);
    }
    Ok(number as usize)
}

fn is_c_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

fn is_conflict_marker_line(line: &[u8], marker_size: usize) -> bool {
    if line.len() < marker_size + 1 {
        return false;
    }
    let first = line[0];
    if !matches!(first, b'=' | b'>' | b'<' | b'|') {
        return false;
    }
    if line[1..marker_size].iter().any(|&byte| byte != first) {
        return false;
    }
    if (first == b'<' || first == b'>') && line[marker_size] != b' ' {
        return false;
    }
    is_c_space(line[marker_size])
}

fn has_conflict_markers(repository: &Repository, path: &[u8], marker_size: usize) -> bool {
    let Some(root) = repository.work_tree.as_deref() else { return false };
    let Ok(data) = fs::read(root.join(OsStr::from_bytes(path))) else { return false };
    let mut start = 0usize;
    while start < data.len() {
        let end = data[start..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(data.len(), |offset| start + offset + 1);
        let line = &data[start..end];
        if is_conflict_marker_line(line, marker_size) {
            return true;
        }
        let check = &line[..line.len().min(8000)];
        if check.contains(&0) {
            break;
        }
        start = end;
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn add_resolved_files(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &mut Index,
    worktree: &Worktree<'_>,
    pathspec: &Pathspec,
    sparse: &SparsePaths,
    attributes: &Attributes,
    options: &Options,
    flags: StageFlags,
    writer: &loose::Writer<'_>,
    out: &mut dyn Write,
    notices: &Notices,
) -> Result<u8> {
    let mut unmerged: Vec<Vec<u8>> = Vec::new();
    for entry in index.entries() {
        if entry.stage == Stage::Merged {
            continue;
        }
        if !pathspec.items.is_empty()
            && !pathspec
                .match_pathspec_with_attrs(
                    &entry.path,
                    0,
                    None,
                    is_dir_mode(entry.mode),
                    Some(attr_lookup(repository, odb, index, attributes)),
                )?
                .is_matched()
        {
            continue;
        }
        if unmerged.last().map(Vec::as_slice) != Some(entry.path.as_slice()) {
            unmerged.push(entry.path.clone());
        }
    }
    if unmerged.is_empty() {
        return Ok(0);
    }
    let mut unresolved = Vec::new();
    for path in &unmerged {
        match worktree.lstat(path) {
            Ok(meta) if meta.is_file() => {
                let marker_size = conflict_marker_size(attributes, repository, odb, index, path, notices)?;
                if has_conflict_markers(repository, path, marker_size) {
                    unresolved.push(path.clone());
                }
            }
            _ => {}
        }
    }
    if !unresolved.is_empty() {
        let mut text = b"the following paths still have conflict markers:\n".to_vec();
        for path in &unresolved {
            text.push(b'\t');
            text.extend_from_slice(path);
            text.push(b'\n');
        }
        return Err(Error::Fatal(text));
    }
    let mut exit_status = 0u8;
    let failed_to_add = |options: &Options, path: &[u8]| -> Result<u8> {
        if !options.ignore_add_errors {
            return Err(Error::fatal(message([
                &"updating file '" as _,
                &path as _,
                &"' failed" as _,
            ])));
        }
        Ok(1)
    };
    for path in &unmerged {
        let _ = sparse;
        match worktree.lstat(path) {
            Err(error) if is_missing(&error) => {
                remove_from_index(index, path, flags.announce, flags.pretend, out)?;
                if flags.pretend {
                    continue;
                }
            }
            Err(error) => {
                let reason = errno_text(&error);
                return Err(Error::fatal(message([
                    &"cannot lstat: '" as _,
                    &path.as_slice() as _,
                    &"': " as _,
                    &reason as _,
                ])));
            }
            Ok(_) => {
                let ok = stage_file(
                    repository,
                    environment,
                    odb,
                    index,
                    worktree,
                    writer,
                    path,
                    flags,
                    out,
                    notices,
                )?;
                if !ok {
                    exit_status |= failed_to_add(options, path)?;
                }
            }
        }
    }
    Ok(exit_status)
}

#[allow(clippy::too_many_arguments)]
fn renormalize_tracked_files(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &mut Index,
    worktree: &Worktree<'_>,
    pathspec: &Pathspec,
    sparse: &SparsePaths,
    attributes: &Attributes,
    options: &Options,
    flags: StageFlags,
    writer: &loose::Writer<'_>,
    out: &mut dyn Write,
    notices: &Notices,
) -> Result<u8> {
    let mut paths = Vec::new();
    for entry in index.entries() {
        if !options.include_sparse && (entry.skip_worktree || !sparse.contains(&entry.path)) {
            continue;
        }
        if entry.stage != Stage::Merged {
            continue;
        }
        if !matches!(entry.mode, Mode::FILE | Mode::EXECUTABLE | Mode::SYMLINK) {
            continue;
        }
        if !pathspec.items.is_empty()
            && !pathspec
                .match_pathspec_with_attrs(
                    &entry.path,
                    0,
                    None,
                    is_dir_mode(entry.mode),
                    Some(attr_lookup(repository, odb, index, attributes)),
                )?
                .is_matched()
        {
            continue;
        }
        paths.push(entry.path.clone());
    }
    let mut exit_status = 0u8;
    for path in paths {
        if !stage_file(
            repository,
            environment,
            odb,
            index,
            worktree,
            writer,
            &path,
            flags,
            out,
            notices,
        )? {
            exit_status |= 1;
        }
    }
    Ok(exit_status)
}

#[allow(clippy::too_many_arguments)]
fn chmod_pathspec(
    repository: &Repository,
    odb: &Odb,
    attributes: &Attributes,
    index: &mut Index,
    pathspec: &Pathspec,
    sparse: &SparsePaths,
    executable: bool,
    show_only: bool,
    include_sparse: bool,
    notices: &Notices,
) -> Result<bool> {
    let flip = if executable { '+' } else { '-' };
    let attrs = Some(attr_lookup(repository, odb, index, attributes));
    let mut candidates: Vec<(Vec<u8>, Mode)> = Vec::new();
    for entry in index.entries() {
        if !include_sparse && (entry.skip_worktree || !sparse.contains(&entry.path)) {
            continue;
        }
        if !pathspec.items.is_empty()
            && !pathspec
                .match_pathspec_with_attrs(
                    &entry.path,
                    0,
                    None,
                    is_dir_mode(entry.mode),
                    attrs,
                )?
                .is_matched()
        {
            continue;
        }
        candidates.push((entry.path.clone(), entry.mode));
    }
    let mut failed = false;
    for (path, mode) in candidates {
        let regular = matches!(mode, Mode::FILE | Mode::EXECUTABLE);
        let ok = if show_only {
            regular
        } else {
            regular && index.set_executable(&path, executable)
        };
        if !ok {
            notices.error(message([
                &"cannot chmod " as _,
                &format!("{flip}x '") as _,
                &path as _,
                &"'" as _,
            ]));
            failed = true;
        }
    }
    Ok(failed)
}

type CollectedFiles = (Vec<Vec<u8>>, Vec<Vec<u8>>, Option<Vec<Match>>);

#[allow(clippy::too_many_arguments)]
fn collect_new_files(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &Index,
    pathspec: &Pathspec,
    sparse: &SparsePaths,
    attributes: &Attributes,
    ignored_too: bool,
    notices: &Notices,
) -> Result<CollectedFiles> {
    let attrs = Some(attr_lookup(repository, odb, index, attributes));
    let mut dir = Dir::new(environment, repository, index, Some(odb), notices)?;
    if !ignored_too {
        dir.setup_standard_excludes()?;
    }
    dir.fill_directory_with_attrs(pathspec, attrs)?;
    let mut seen = if pathspec.items.is_empty() {
        None
    } else {
        Some(vec![Match::NONE; pathspec.items.len()])
    };
    let mut untracked = Vec::new();
    for entry in dir.entries() {
        let has_slash = entry.name.last() == Some(&b'/');
        let path = if has_slash { &entry.name[..entry.name.len() - 1] } else { &entry.name };
        if let Some(seen) = seen.as_mut()
            && !pathspec
                .match_pathspec_with_attrs(path, 0, Some(seen), has_slash, attrs)?
                .is_matched()
        {
            continue;
        }
        untracked.push(entry.name.clone());
    }
    if let Some(seen) = seen.as_mut() {
        mark_index_matches(repository, odb, attributes, pathspec, index, sparse, seen, true)?;
    }
    let mut ignored = Vec::new();
    if !ignored_too {
        let mut ignored_dir = Dir::new(environment, repository, index, Some(odb), notices)?;
        ignored_dir.flags.insert(Flags::SHOW_IGNORED);
        ignored_dir.flags.insert(Flags::SHOW_OTHER_DIRECTORIES);
        ignored_dir.setup_standard_excludes()?;
        ignored_dir.fill_directory_with_attrs(pathspec, attrs)?;
        for entry in ignored_dir.entries() {
            let path = if entry.name.last() == Some(&b'/') {
                &entry.name[..entry.name.len() - 1]
            } else {
                &entry.name
            };
            if !exclude_matches_pathspec(path, pathspec) {
                continue;
            }
            if !index_name_is_other(index, &entry.name)? {
                continue;
            }
            ignored.push(path.to_vec());
        }
    }
    Ok((untracked, ignored, seen))
}

fn embedded_advice(name: &[u8]) -> Vec<u8> {
    let mut out = b"You've added another git repository inside your current repository.\n\
        Clones of the outer repository will not contain the contents of\n\
        the embedded repository and will not know how to obtain it.\n\
        If you meant to add a submodule, use:\n\n\tgit submodule add <url> "
        .to_vec();
    out.extend_from_slice(name);
    out.extend_from_slice(
        b"\n\nIf you added this path by mistake, you can remove it from the\n\
          index with:\n\n\tgit rm --cached ",
    );
    out.extend_from_slice(name);
    out.extend_from_slice(b"\n\nSee \"git help submodule\" for more information.");
    out
}

#[allow(clippy::too_many_arguments)]
fn check_embedded_repo(
    path: &[u8],
    options: &Options,
    advice: &Advice,
    notices: &Notices,
    advised: &mut bool,
) {
    if !options.warn_on_embedded_repo || !path.ends_with(b"/") {
        return;
    }
    let name = &path[..path.len() - 1];
    notices.warning(message([&"adding embedded git repository: " as _, &name as _]));
    if !*advised {
        advice.give(Topic::AddEmbeddedRepo, &embedded_advice(name), notices);
        *advised = true;
    }
}

#[allow(clippy::too_many_arguments)]
fn add_files(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &mut Index,
    worktree: &Worktree<'_>,
    sparse: &SparsePaths,
    options: &Options,
    flags: StageFlags,
    untracked: &[Vec<u8>],
    ignored: &[Vec<u8>],
    writer: &loose::Writer<'_>,
    out: &mut dyn Write,
    notices: &Notices,
    advice: &Advice,
) -> Result<u8> {
    let mut exit_status = 0u8;
    if !ignored.is_empty() {
        notices.push(Notice::Plain(
            b"The following paths are ignored by one of your .gitignore files:".to_vec(),
        ));
        for path in ignored {
            notices.push(Notice::Plain(path.clone()));
        }
        advice.give(Topic::AddIgnoredFile, b"Use -f if you really want to add them.", notices);
        exit_status = 1;
    }
    let mut advised_embedded = false;
    let mut matched_sparse_paths = Vec::new();
    for path in untracked {
        if !options.include_sparse && !sparse.contains(path) {
            matched_sparse_paths.push(path.clone());
            continue;
        }
        let ok = stage_file(
            repository,
            environment,
            odb,
            index,
            worktree,
            writer,
            path,
            flags,
            out,
            notices,
        )?;
        if !ok {
            if !options.ignore_add_errors {
                return Err(Error::fatal("adding files failed"));
            }
            exit_status = 1;
            continue;
        }
        check_embedded_repo(path, options, advice, notices, &mut advised_embedded);
    }
    if !matched_sparse_paths.is_empty() {
        sparse_advice(advice, notices, &matched_sparse_paths);
        exit_status = 1;
    }
    Ok(exit_status)
}

#[allow(clippy::too_many_arguments)]
fn refresh_index_subset(
    repository: &Repository,
    odb: &Odb,
    attributes: &Attributes,
    index: &mut Index,
    worktree: &Worktree<'_>,
    pathspec: &Pathspec,
    sparse: &SparsePaths,
    verbose: bool,
    advice: &Advice,
    out: &mut dyn Write,
    notices: &Notices,
) -> Result<u8> {
    let items = pathspec.items.len();
    let mut seen = vec![Match::NONE; items];
    if items != 0 {
        let attrs = Some(attr_lookup(repository, odb, index, attributes));
        for entry in index.entries() {
            if entry.skip_worktree || entry.mode.is_directory() {
                continue;
            }
            pathspec.match_pathspec_with_attrs(
                &entry.path,
                0,
                Some(&mut seen),
                is_dir_mode(entry.mode),
                attrs,
            )?;
        }
    }
    let mut probe = index.clone();
    let stale = probe.refresh(worktree, RefreshOptions::default())?;
    let original: Vec<_> = index.entries().to_vec();
    for (entry, updated) in original.iter().zip(probe.entries()) {
        if entry == updated || entry.skip_worktree || entry.mode.is_directory() {
            continue;
        }
        if items != 0
            && !pathspec
                .match_pathspec_with_attrs(
                    &entry.path,
                    0,
                    None,
                    is_dir_mode(entry.mode),
                    Some(attr_lookup(repository, odb, index, attributes)),
                )?
                .is_matched()
        {
            continue;
        }
        if let Ok(meta) = worktree.lstat(&entry.path) {
            index.record_written(updated, &meta, worktree.settings());
        }
    }
    if verbose && !stale.is_empty() {
        let mut first = true;
        for item in &stale {
            if items != 0
                && !pathspec
                    .match_pathspec_with_attrs(
                        &item.path,
                        0,
                        None,
                        false,
                        Some(attr_lookup(repository, odb, index, attributes)),
                    )?
                    .is_matched()
            {
                continue;
            }
            if first {
                write_out(out, b"Unstaged changes after refreshing the index:\n")?;
                first = false;
            }
            let letter: &[u8] = match item.reason {
                Reason::Unmerged => b"U\t",
                Reason::Deleted => b"D\t",
                Reason::Added => b"A\t",
                Reason::TypeChanged => b"T\t",
                Reason::Modified => b"M\t",
            };
            write_out(out, letter)?;
            write_out(out, &item.path)?;
            write_out(out, b"\n")?;
        }
    }
    let mut only_skip = Vec::new();
    if items != 0 {
        let skip_seen =
            find_matching_skip_worktree(repository, odb, attributes, pathspec, index, sparse)?;
        for (i, item) in pathspec.items.iter().enumerate() {
            if item.magic.contains(Magic::EXCLUDE) || seen[i].is_matched() {
                continue;
            }
            if skip_seen[i].is_matched() || !sparse.contains(&item.original) {
                only_skip.push(item.original.clone());
            } else {
                return Err(Error::fatal(message([
                    &"pathspec '" as _,
                    &item.original.as_slice() as _,
                    &"' did not match any files" as _,
                ])));
            }
        }
    }
    let mut status = 0u8;
    if !only_skip.is_empty() {
        sparse_advice(advice, notices, &only_skip);
        status = 1;
    }
    Ok(status)
}

fn die_in_unpopulated_submodule(index: &Index, prefix: &[u8]) -> Result<()> {
    if prefix.is_empty() {
        return Ok(());
    }
    for entry in index.entries() {
        if entry.mode != Mode::GITLINK {
            continue;
        }
        let len = entry.path.len();
        if prefix.len() <= len || !prefix.starts_with(&entry.path) || prefix[len] != b'/' {
            continue;
        }
        return Err(Error::fatal(message([
            &"in unpopulated submodule '" as _,
            &entry.path as _,
            &"'" as _,
        ])));
    }
    Ok(())
}

fn die_path_inside_submodule(index: &Index, pathspec: &Pathspec) -> Result<()> {
    for entry in index.entries() {
        if entry.mode != Mode::GITLINK {
            continue;
        }
        let len = entry.path.len();
        for item in &pathspec.items {
            if item.pattern.len() <= len
                || item.pattern[len] != b'/'
                || &item.pattern[..len] != entry.path.as_slice()
                || item.pattern.len() == len + 1
            {
                continue;
            }
            return Err(Error::fatal(message([
                &"Pathspec '" as _,
                &item.original.as_slice() as _,
                &"' is in submodule '" as _,
                &entry.path as _,
                &"'" as _,
            ])));
        }
    }
    Ok(())
}

fn is_excluded_missing(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &Index,
    ignored_too: bool,
    path: &[u8],
    notices: &Notices,
) -> Result<bool> {
    if ignored_too {
        return Ok(false);
    }
    let mut dir = Dir::new(environment, repository, index, Some(odb), notices)?;
    dir.setup_standard_excludes()?;
    dir.is_excluded(path, Dtype::Unknown)
}

#[allow(clippy::too_many_arguments)]
pub fn run(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &mut Index,
    worktree: &Worktree<'_>,
    pathspec: &Pathspec,
    options: &Options,
    out: &mut dyn Write,
) -> Result<u8> {
    let notices = odb.notices();
    let advice = Advice::load(environment, &repository.config)?;
    if options.require_pathspec && pathspec.items.is_empty() {
        notices.push(Notice::Plain(b"Nothing specified, nothing added.".to_vec()));
        advice.give(
            Topic::AddEmptyPathspec,
            b"Maybe you wanted to say 'git add .'?",
            notices,
        );
        return Ok(0);
    }
    let sparse = SparsePaths::load(repository, environment, notices)?;
    let gitmodules = Gitmodules::load(repository, odb, index)?;
    let writer = loose::Writer::open(odb, &repository.config, environment)?;
    let attributes = Attributes::load(
        environment,
        &repository.config,
        repository.work_tree.as_deref(),
        Some(repository.common_dir.as_path()),
    )?;
    let add_new_files = !options.take_worktree_changes
        && !options.refresh_only
        && !options.add_renormalize
        && !options.add_resolved;
    let flags = StageFlags {
        announce: options.verbose || options.dry_run,
        pretend: options.dry_run,
        intent: options.intent_to_add,
        renormalize: options.add_renormalize,
    };
    let ignore_removal = !(options.addremove || options.take_worktree_changes);

    die_in_unpopulated_submodule(index, &options.prefix)?;
    die_path_inside_submodule(index, pathspec)?;

    let (untracked, mut ignored, mut seen) = if add_new_files {
        collect_new_files(
            repository,
            environment,
            odb,
            index,
            pathspec,
            &sparse,
            &attributes,
            options.ignored_too,
            notices,
        )?
    } else {
        (Vec::new(), Vec::new(), None)
    };

    if options.refresh_only {
        return refresh_index_subset(
            repository,
            odb,
            &attributes,
            index,
            worktree,
            pathspec,
            &sparse,
            options.verbose,
            &advice,
            out,
            notices,
        );
    }

    let mut exit_status = 0u8;
    if !pathspec.items.is_empty() {
        if seen.is_none() {
            seen = Some(find_matching_index(
                repository,
                odb,
                &attributes,
                pathspec,
                index,
                &sparse,
            )?);
        }
        let seen = seen.as_deref().unwrap_or(&[]);
        let unseen_any = pathspec
            .items
            .iter()
            .enumerate()
            .any(|(i, item)| !item.magic.contains(Magic::EXCLUDE) && !seen[i].is_matched());
        let skip_seen = if !options.include_sparse && unseen_any {
            Some(find_matching_skip_worktree(
                repository,
                odb,
                &attributes,
                pathspec,
                index,
                &sparse,
            )?)
        } else {
            None
        };
        let mut only_skip = Vec::new();
        for (i, item) in pathspec.items.iter().enumerate() {
            if item.magic.contains(Magic::EXCLUDE) || seen[i].is_matched() {
                continue;
            }
            if skip_seen.as_ref().is_some_and(|skip| skip[i].is_matched()) {
                only_skip.push(item.original.clone());
                continue;
            }
            let path = item.pattern.as_slice();
            if path.is_empty() {
                continue;
            }
            let magic_match = item.magic.contains(Magic::GLOB) || item.magic.contains(Magic::ICASE);
            if magic_match || !file_exists(repository, path) {
                if options.ignore_missing {
                    if is_excluded_missing(
                        repository,
                        environment,
                        odb,
                        index,
                        options.ignored_too,
                        path,
                        notices,
                    )? {
                        ignored.push(path.to_vec());
                    }
                } else {
                    return Err(Error::fatal(message([
                        &"pathspec '" as _,
                        &item.original.as_slice() as _,
                        &"' did not match any files" as _,
                    ])));
                }
            }
        }
        if !only_skip.is_empty() {
            sparse_advice(&advice, notices, &only_skip);
            exit_status = 1;
        }
    }

    if options.add_resolved {
        let resolved = add_resolved_files(
            repository,
            environment,
            odb,
            index,
            worktree,
            pathspec,
            &sparse,
            &attributes,
            options,
            flags,
            &writer,
            out,
            notices,
        )?;
        exit_status |= resolved;
    } else if options.add_renormalize {
        let renormalized = renormalize_tracked_files(
            repository,
            environment,
            odb,
            index,
            worktree,
            pathspec,
            &sparse,
            &attributes,
            options,
            flags,
            &writer,
            out,
            notices,
        )?;
        exit_status |= renormalized;
    } else {
        let mut ps_seen = vec![Match::NONE; pathspec.items.len()];
        let cached = stage_worktree_changes(
            repository,
            environment,
            odb,
            index,
            worktree,
            pathspec,
            &sparse,
            &attributes,
            options,
            flags,
            ignore_removal,
            &mut ps_seen,
            &writer,
            out,
            notices,
            &advice,
            &gitmodules,
        )?;
        exit_status |= cached;
        if options.take_worktree_changes
            && !options.add_renormalize
            && !options.ignore_add_errors
            && !pathspec.items.is_empty()
        {
            let unmatched = pathspec.unmatched(&ps_seen);
            if !unmatched.is_empty() {
                for original in unmatched {
                    notices.error(message([
                        &"pathspec '" as _,
                        &original as _,
                        &"' did not match any file(s) known to git" as _,
                    ]));
                }
                return Err(Error::Status(128));
            }
        }
    }

    if add_new_files {
        let added = add_files(
            repository,
            environment,
            odb,
            index,
            worktree,
            &sparse,
            options,
            flags,
            &untracked,
            &ignored,
            &writer,
            out,
            notices,
            &advice,
        )?;
        exit_status |= added;
    }

    if let Some(executable) = options.chmod
        && !pathspec.items.is_empty()
        && chmod_pathspec(
            repository,
            odb,
            &attributes,
            index,
            pathspec,
            &sparse,
            executable,
            options.dry_run,
            options.include_sparse,
            notices,
        )?
    {
        exit_status |= 1;
    }
    Ok(exit_status)
}
