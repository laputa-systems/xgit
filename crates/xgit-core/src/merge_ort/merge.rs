//! Core of the ort merge: collect, rename detection and entry processing.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::attributes::{Attributes, Direction as AttributeDirection, Sources, Value as AttrValue};
use crate::convert::Converter;
use crate::date::{self, DateMode};
use crate::diff::{self, FilePair, Options as DiffOptions, DEFAULT_MAX_TREE_DEPTH, DEFAULT_RENAME_SCORE};
use crate::diffcore;
use crate::environment::Environment;
use crate::error::message;
use crate::index::{
    AddOptions, Entry, FullIndex, Index, Settings as IndexSettings, Stage,
};
use crate::loose;
use crate::merge_cmd::match_trees;
use crate::merge_dir_rename::{
    self, CollisionMap, DirRenameMap, DirRenames, NOT_RELEVANT,
    RELEVANT_FOR_ANCESTOR, RELEVANT_FOR_SELF,
};
use crate::object::ObjectKind;
use crate::object_name::{Answer, Hint, ObjectNames, Options as NameOptions};
use crate::odb::Odb;
use crate::oid::{HashKind, Oid};
use crate::pretty::{self, CommitFormat, PrettyCommit, PrettyContext};
use crate::refs::Refs;
use crate::repository::Repository;
use crate::revwalk::{Revision, Walk};
use crate::submodule::{self, Gitmodules};
use crate::tree::{self, Mode};
use crate::xmerge::{self, Favor as XFavor};
use crate::{Error, Result};

use super::{
    DirectoryRenames, Favor, Message, MessageKind, MergeOutput, Settings, ConflictFile,
    SubmoduleConflictFlag, SubmoduleConflictInfo, empty_tree,
};

const S_IFMT: u16 = 0o170_000;
const S_IFREG: u16 = 0o100_000;
const S_IFDIR: u16 = 0o040_000;
const S_IFLNK: u16 = 0o120_000;
const S_IFGITLINK: u16 = 0o160_000;

fn is_dir(mode: u16) -> bool {
    mode & S_IFMT == S_IFDIR
}
fn is_reg(mode: u16) -> bool {
    mode & S_IFMT == S_IFREG
}
fn is_lnk(mode: u16) -> bool {
    mode & S_IFMT == S_IFLNK
}
fn is_gitlink(mode: u16) -> bool {
    mode & S_IFMT == S_IFGITLINK
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Version {
    pub mode: u16,
    pub oid: Oid,
}

impl Version {
    fn absent(hash: HashKind) -> Self {
        Self { mode: 0, oid: Oid::null(hash) }
    }
    fn new(mode: u16, oid: Oid) -> Self {
        Self { mode, oid }
    }
    fn matches(&self, other: &Self) -> bool {
        self.mode == other.mode && self.oid == other.oid
    }
}

#[derive(Clone)]
struct Merged {
    result: Version,
    is_null: bool,
    clean: bool,
    directory_name: Vec<u8>,
    basename_offset: usize,
}

#[derive(Clone)]
struct PathInfo {
    merged: Merged,
    stages: [Version; 3],
    pathnames: [Vec<u8>; 3],
    filemask: u8,
    dirmask: u8,
    df_conflict: bool,
    path_conflict: bool,
    match_mask: u8,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FlatEntry {
    mode: u16,
    oid: Oid,
}

fn parent_dir(path: &[u8]) -> Vec<u8> {
    match path.iter().rposition(|&byte| byte == b'/') {
        Some(at) => path[..at].to_vec(),
        None => Vec::new(),
    }
}

fn basename_offset_for(dir: &[u8]) -> usize {
    if dir.is_empty() { 0 } else { dir.len() + 1 }
}

struct Renormalizer {
    converter: Converter,
    index: Index,
    initialized: bool,
}

struct MergeState<'a> {
    odb: &'a Odb,
    environment: &'a Environment,
    writer: &'a loose::Writer<'a>,
    attributes: &'a Attributes,
    renormalizer: Option<Renormalizer>,
    repository: &'a Repository,
    settings: &'a Settings,
    hash: HashKind,
    call_depth: usize,
    failed: bool,
    branch1: Vec<u8>,
    branch2: Vec<u8>,
    ancestor: Vec<u8>,
    paths: BTreeMap<Vec<u8>, PathInfo>,
    conflicted: BTreeMap<Vec<u8>, PathInfo>,
    conflicts: BTreeMap<Vec<u8>, Vec<Message>>,
    base_tree: BTreeMap<Vec<u8>, FlatEntry>,
    side_trees: [BTreeMap<Vec<u8>, FlatEntry>; 2],
    dirs_removed: [BTreeMap<Vec<u8>, u8>; 2],
    relevant_sources: [BTreeMap<Vec<u8>, u8>; 2],
    dir_rename_count: [DirRenameMap; 2],
    dir_renames: [DirRenames; 2],
    pairs: [Vec<FilePair>; 2],
    base_tree_oid: Oid,
    side_tree_oids: [Oid; 2],
    conflicted_submodules: Vec<SubmoduleConflictInfo>,
}

struct SubmoduleRepo {
    repository: Repository,
    environment: Environment,
    refs: Refs,
    odb: Odb,
    directory: PathBuf,
}

fn submodule_abbreviate(sub: &SubmoduleRepo, oid: &Oid) -> Vec<u8> {
    let names = ObjectNames::new(
        &sub.repository,
        &sub.environment,
        &sub.directory,
        &sub.refs,
        &sub.odb,
    );
    names.abbreviate(oid, Some(diff::DEFAULT_ABBREV)).unwrap_or_else(|_| {
        let text = oid.to_string();
        text.as_bytes()[..diff::DEFAULT_ABBREV.min(text.len())].to_vec()
    })
}

fn format_submodule_commit(sub: &SubmoduleRepo, oid: Oid) -> Result<Vec<u8>> {
    let commit = PrettyCommit::load(&sub.odb, oid, 0)?;
    let names = ObjectNames::new(
        &sub.repository,
        &sub.environment,
        &sub.directory,
        &sub.refs,
        &sub.odb,
    );
    let context = PrettyContext {
        format: CommitFormat::Medium,
        user_format: b"",
        date_mode: DateMode::default(),
        date_mode_explicit: false,
        abbrev: diff::DEFAULT_ABBREV as i32,
        use_color: false,
        expand_tabs_in_log: 0,
        output_encoding: b"UTF-8".to_vec(),
        graph_width: 0,
        mailmap: None,
        decorations: None,
        decoration_full: false,
        sources: None,
        grep: None,
        config: &sub.repository.config,
        repository: &sub.repository,
        environment: &sub.environment,
        directory: &sub.directory,
        odb: &sub.odb,
        refs: &sub.refs,
        names: &names,
        now: date::now(&sub.environment),
        rev_nr: None,
        subject_prefix: b"PATCH".to_vec(),
    };
    let mut out = vec![b' '; 4];
    pretty::format_commit_message(&context, &commit, b"%h %s", &mut out)?;
    out.push(b'\n');
    Ok(out)
}

/// Upstream `find_first_merges`: returns `None` when the submodule history is corrupt.
fn find_first_merges(sub: &SubmoduleRepo, a: Oid, b: Oid) -> Result<Option<Vec<Oid>>> {
    let mut revision = Revision::new(
        &sub.odb,
        &sub.repository,
        &sub.environment,
        &sub.directory,
        &sub.refs,
        &sub.repository.config,
    );
    {
        let options = revision.options_mut();
        options.min_parents = 2;
        options.ancestry_path = true;
        options.simplify_history = false;
        options.limited = true;
        options.ancestry_path_implicit_bottoms = true;
    }
    revision.add_all_refs(0)?;
    let mut exclude = b"^".to_vec();
    exclude.extend_from_slice(a.to_string().as_bytes());
    revision.add_revision_arg(&exclude, 0)?;
    revision.prepare()?;
    let mut walk = Walk::new(&sub.odb, &sub.repository, &sub.environment, &sub.directory);
    let mut merges = Vec::new();
    while let Some(commit) = revision.next_commit()? {
        match walk.is_ancestor(b, commit.oid) {
            Ok(true) => merges.push(commit.oid),
            Ok(false) => {}
            Err(_) => return Ok(None),
        }
    }
    let mut result = Vec::new();
    for (i, m1) in merges.iter().enumerate() {
        let mut contains_another = false;
        for (j, m2) in merges.iter().enumerate() {
            if i == j {
                continue;
            }
            match walk.is_ancestor(*m2, *m1) {
                Ok(true) => {
                    contains_another = true;
                    break;
                }
                Ok(false) => {}
                Err(_) => return Ok(None),
            }
        }
        if !contains_another {
            result.push(*m1);
        }
    }
    Ok(Some(result))
}

pub(crate) struct CoreOutcome {
    pub clean: bool,
    pub failed: bool,
    pub tree: Option<Oid>,
    pub conflicted_files: Vec<ConflictFile>,
    pub messages: Vec<Message>,
    pub conflicted_submodules: Vec<SubmoduleConflictInfo>,
}

pub(crate) struct Runner<'a> {
    odb: &'a Odb,
    environment: &'a Environment,
    writer: &'a loose::Writer<'a>,
    attributes: &'a Attributes,
    settings: Settings,
    repository: &'a Repository,
    subtree_shift: Option<Vec<u8>>,
}

impl<'a> Runner<'a> {
    pub fn new(
        odb: &'a Odb,
        environment: &'a Environment,
        writer: &'a loose::Writer<'a>,
        attributes: &'a Attributes,
        settings: Settings,
        repository: &'a Repository,
        subtree_shift: Option<Vec<u8>>,
    ) -> Self {
        Self { odb, environment, writer, attributes, settings, repository, subtree_shift }
    }
}

fn read_tree_level(odb: &Odb, tree_oid: Option<Oid>) -> Result<BTreeMap<Vec<u8>, FlatEntry>> {
    let mut out = BTreeMap::new();
    let Some(tree_oid) = tree_oid else { return Ok(out) };
    let Some(object) = odb.read(&tree_oid)? else {
        return Err(Error::fatal(format!("unable to read tree ({tree_oid})")));
    };
    if object.kind != ObjectKind::Tree {
        return Err(Error::fatal(format!("unable to read tree ({tree_oid})")));
    }
    for entry in tree::entries(&object.data, tree_oid.kind()) {
        let entry = entry?;
        out.insert(entry.name.to_vec(), FlatEntry { mode: entry.mode.bits(), oid: entry.oid });
    }
    Ok(out)
}

fn count_tree_level(
    odb: &Odb,
    base_oid: Option<Oid>,
    side0_oid: Option<Oid>,
    side1_oid: Option<Oid>,
    dir_rename_mask: u8,
) -> Result<usize> {
    let maps = [
        read_tree_level(odb, base_oid)?,
        read_tree_level(odb, side0_oid)?,
        read_tree_level(odb, side1_oid)?,
    ];
    let mut names: BTreeSet<Vec<u8>> = BTreeSet::new();
    for map in &maps {
        names.extend(map.keys().cloned());
    }
    let mut effective_mask = dir_rename_mask;
    if effective_mask == 2 || effective_mask == 4 {
        for name in &names {
            let mut filemask = 0u8;
            for (index, map) in maps.iter().enumerate() {
                if map.get(name).is_some_and(|entry| !is_dir(entry.mode)) {
                    filemask |= 1 << index;
                }
            }
            if filemask != 0 && filemask == dir_rename_mask {
                effective_mask = 7;
                break;
            }
        }
    }
    let mut count = 0usize;
    for name in names {
        let mut mask = 0u8;
        let mut dirmask = 0u8;
        for (index, map) in maps.iter().enumerate() {
            if let Some(entry) = map.get(&name) {
                mask |= 1 << index;
                if is_dir(entry.mode) {
                    dirmask |= 1 << index;
                }
            }
        }
        let filemask = mask & !dirmask;
        count += 1;
        if dirmask == 0 {
            continue;
        }
        let base = maps[0].get(&name);
        let side0 = maps[1].get(&name);
        let side1 = maps[2].get(&name);
        let side0_matches_base = base.is_some() && side0.is_some() && base == side0;
        let side1_matches_base = base.is_some() && side1.is_some() && base == side1;
        let mut child_mask = effective_mask;
        if child_mask != 7 && (dirmask == 3 || dirmask == 5) {
            child_mask = dirmask & !1;
        }
        let side = if filemask == 0 && (dirmask == 2 || dirmask == 4) {
            dirmask / 2
        } else if side0_matches_base {
            2
        } else if side1_matches_base {
            1
        } else {
            0
        };
        if child_mask != 7 && side != 0 {
            continue;
        }
        let child = |entry: Option<&FlatEntry>| {
            entry.filter(|entry| is_dir(entry.mode)).map(|entry| entry.oid)
        };
        count += count_tree_level(
            odb,
            child(base),
            child(side0),
            child(side1),
            child_mask,
        )?;
    }
    Ok(count)
}

fn flatten_tree(
    odb: &Odb,
    tree_oid: Oid,
    out: &mut BTreeMap<Vec<u8>, FlatEntry>,
) -> Result<Option<Vec<u8>>> {
    let mut stack = vec![(Vec::new(), tree_oid)];
    while let Some((prefix, oid)) = stack.pop() {
        let Some(object) = odb.read(&oid)? else {
            odb.notices().error(format!("Could not read {oid}"));
            return Err(Error::fatal("failure to merge"));
        };
        if object.kind != ObjectKind::Tree {
            odb.notices().error(format!("Could not read {oid}"));
            return Err(Error::fatal("failure to merge"));
        }
        let mut children = Vec::new();
        for entry in tree::entries(&object.data, oid.kind()) {
            let entry = entry?;
            let mut path = prefix.clone();
            path.extend_from_slice(entry.name);
            if out.insert(path.clone(), FlatEntry { mode: entry.mode.bits(), oid: entry.oid }).is_some() {
                return Ok(Some(path));
            }
            if entry.mode.is_directory() {
                let mut child_prefix = path;
                child_prefix.push(b'/');
                children.push((child_prefix, entry.oid));
            }
        }
        for child in children.into_iter().rev() {
            stack.push(child);
        }
    }
    Ok(None)
}

impl<'a> MergeState<'a> {
    fn new(
        runner: &'a Runner<'a>,
        base_tree_oid: Oid,
        side_tree_oids: [Oid; 2],
        branch1: Vec<u8>,
        branch2: Vec<u8>,
        ancestor: Vec<u8>,
        call_depth: usize,
    ) -> Result<Self> {
        let renormalizer = if runner.settings.renormalize {
            let mut converter = Converter::load(
                runner.environment,
                &runner.repository.config,
                Some(runner.repository),
                runner.odb.notices(),
            )?;
            converter.set_direction(AttributeDirection::Checkout);
            Some(Renormalizer {
                converter,
                index: Index::empty(runner.odb.hash()),
                initialized: false,
            })
        } else {
            None
        };
        Ok(Self {
            odb: runner.odb,
            environment: runner.environment,
            writer: runner.writer,
            attributes: runner.attributes,
            renormalizer,
            repository: runner.repository,
            settings: &runner.settings,
            hash: runner.odb.hash(),
            call_depth,
            failed: false,
            branch1,
            branch2,
            ancestor,
            paths: BTreeMap::new(),
            conflicted: BTreeMap::new(),
            conflicts: BTreeMap::new(),
            base_tree: BTreeMap::new(),
            side_trees: [BTreeMap::new(), BTreeMap::new()],
            dirs_removed: [BTreeMap::new(), BTreeMap::new()],
            relevant_sources: [BTreeMap::new(), BTreeMap::new()],
            dir_rename_count: [BTreeMap::new(), BTreeMap::new()],
            dir_renames: [BTreeMap::new(), BTreeMap::new()],
            pairs: [Vec::new(), Vec::new()],
            base_tree_oid,
            side_tree_oids,
            conflicted_submodules: Vec::new(),
        })
    }

    fn path_msg(&mut self, kind: MessageKind, paths: &[&[u8]], text: Vec<u8>) {
        self.push_path_msg(kind, paths, text);
    }

    fn record_conflicted_submodule(
        &mut self,
        path: &[u8],
        flag: SubmoduleConflictFlag,
        abbrev: Option<Vec<u8>>,
    ) {
        if self.call_depth == 0 {
            self.conflicted_submodules.push(SubmoduleConflictInfo {
                path: path.to_vec(),
                flag,
                abbrev,
            });
        }
    }

    fn submodule_gitdir_from_modules(&self, path: &[u8]) -> Result<Option<PathBuf>> {
        let directory = self
            .repository
            .work_tree
            .as_deref()
            .unwrap_or(self.repository.git_dir.as_path());
        let index_path = Index::path(self.repository, self.environment, directory);
        let Ok(index) = Index::read_with_sparsity(
            self.repository,
            self.environment,
            self.odb,
            &index_path,
            FullIndex::NotRequired,
        ) else {
            return Ok(None);
        };
        let Ok(refs) = Refs::open(self.repository) else { return Ok(None) };
        let Ok(modules) = Gitmodules::load(self.repository, self.odb, &refs, &index) else {
            return Ok(None);
        };
        let Some(module) = modules.by_path(path) else { return Ok(None) };
        submodule::submodule_name_to_gitdir(self.repository, &module.name).map(Some)
    }

    fn open_submodule_repo(&self, path: &[u8]) -> Result<Option<SubmoduleRepo>> {
        let work_tree = self.repository.work_tree.as_deref();
        let mut repository =
            submodule::open_submodule_repository(self.environment, work_tree, path, None)?;
        if repository.is_none()
            && let Some(gitdir) = self.submodule_gitdir_from_modules(path)?
            && submodule::is_git_directory_path(&gitdir)
        {
            repository = submodule::open_submodule_repository(
                self.environment,
                work_tree,
                path,
                Some(&gitdir),
            )?;
        }
        let Some(repository) = repository else { return Ok(None) };
        let environment = submodule::submodule_env(self.environment);
        let directory = repository
            .work_tree
            .clone()
            .unwrap_or_else(|| repository.git_dir.clone());
        let refs = Refs::open(&repository)?;
        let odb = Odb::open(&repository, &environment, &directory, &refs)?;
        Ok(Some(SubmoduleRepo { repository, environment, refs, odb, directory }))
    }

    fn submodule_corrupt(&mut self, path: &[u8]) {
        let text = message([
            &"error: failed to merge submodule " as _,
            &path as _,
            &" (repository corrupt)" as _,
        ]);
        self.path_msg(MessageKind::ErrorSubmoduleCorrupt, &[path], text);
        self.failed = true;
    }

    fn merge_submodule(
        &mut self,
        path: &[u8],
        o: Oid,
        a: Oid,
        b: Oid,
        result: &mut Oid,
    ) -> Result<i32> {
        *result = if self.call_depth > 0 { o } else { a };
        let Some(sub) = self.open_submodule_repo(path)? else {
            let text = message([
                &"Failed to merge submodule " as _,
                &path as _,
                &" (not checked out)" as _,
            ]);
            self.path_msg(MessageKind::ConflictSubmoduleNotInitialized, &[path], text);
            self.record_conflicted_submodule(
                path,
                SubmoduleConflictFlag::NotInitialized,
                None,
            );
            return Ok(0);
        };
        let abbrev = submodule_abbreviate(&sub, &b);
        if o.is_null() {
            let text = message([
                &"Failed to merge submodule " as _,
                &path as _,
                &" (no merge base)" as _,
            ]);
            self.path_msg(MessageKind::ConflictSubmoduleNullMergeBase, &[path], text);
            self.record_conflicted_submodule(
                path,
                SubmoduleConflictFlag::NullMergeBase,
                Some(abbrev),
            );
            return Ok(0);
        }
        let mut present = true;
        for oid in [o, a, b] {
            if sub.odb.read_peeled(&oid, ObjectKind::Commit)?.is_none() {
                present = false;
                break;
            }
        }
        if !present {
            let text = message([
                &"Failed to merge submodule " as _,
                &path as _,
                &" (commits not present)" as _,
            ]);
            self.path_msg(
                MessageKind::ConflictSubmoduleHistoryNotAvailable,
                &[path],
                text,
            );
            self.record_conflicted_submodule(
                path,
                SubmoduleConflictFlag::HistoryNotAvailable,
                Some(abbrev),
            );
            return Ok(0);
        }
        let mut walk =
            Walk::new(&sub.odb, &sub.repository, &sub.environment, &sub.directory);
        let Ok(mut forward) = walk.is_ancestor(o, a) else {
            self.submodule_corrupt(path);
            return Ok(-1);
        };
        if forward {
            match walk.is_ancestor(o, b) {
                Ok(value) => forward = value,
                Err(_) => {
                    self.submodule_corrupt(path);
                    return Ok(-1);
                }
            }
        }
        if !forward {
            let text = message([
                &"Failed to merge submodule " as _,
                &path as _,
                &" (commits don't follow merge-base)" as _,
            ]);
            self.path_msg(MessageKind::ConflictSubmoduleMayHaveRewinds, &[path], text);
            self.record_conflicted_submodule(
                path,
                SubmoduleConflictFlag::MayHaveRewinds,
                Some(abbrev),
            );
            return Ok(0);
        }
        let a_in_b = match walk.is_ancestor(a, b) {
            Ok(value) => value,
            Err(_) => {
                self.submodule_corrupt(path);
                return Ok(-1);
            }
        };
        if a_in_b {
            *result = b;
            let text = message([
                &"Note: Fast-forwarding submodule " as _,
                &path as _,
                &" to " as _,
                &b.to_string() as _,
            ]);
            self.path_msg(MessageKind::InfoSubmoduleFastForwarding, &[path], text);
            return Ok(1);
        }
        let b_in_a = match walk.is_ancestor(b, a) {
            Ok(value) => value,
            Err(_) => {
                self.submodule_corrupt(path);
                return Ok(-1);
            }
        };
        if b_in_a {
            *result = a;
            let text = message([
                &"Note: Fast-forwarding submodule " as _,
                &path as _,
                &" to " as _,
                &a.to_string() as _,
            ]);
            self.path_msg(MessageKind::InfoSubmoduleFastForwarding, &[path], text);
            return Ok(1);
        }
        if self.call_depth > 0 {
            return Ok(0);
        }
        let Some(merges) = find_first_merges(&sub, a, b)? else {
            self.submodule_corrupt(path);
            return Ok(-1);
        };
        let flag = match merges.len() {
            0 => {
                let text = message([
                    &"Failed to merge submodule " as _,
                    &path as _,
                ]);
                self.path_msg(MessageKind::ConflictSubmoduleFailedToMerge, &[path], text);
                SubmoduleConflictFlag::FailedToMerge
            }
            1 => {
                let formatted = format_submodule_commit(&sub, merges[0])?;
                let text = message([
                    &"Failed to merge submodule " as _,
                    &path as _,
                    &", but a possible merge resolution exists: " as _,
                    &formatted as _,
                ]);
                self.path_msg(
                    MessageKind::ConflictSubmoduleFailedToMergeButPossibleResolution,
                    &[path],
                    text,
                );
                SubmoduleConflictFlag::FailedToMergeButPossibleResolution
            }
            _ => {
                let mut formatted = Vec::new();
                for merge in &merges {
                    formatted.extend_from_slice(&format_submodule_commit(&sub, *merge)?);
                }
                let text = message([
                    &"Failed to merge submodule " as _,
                    &path as _,
                    &", but multiple possible merges exist:\n" as _,
                    &formatted as _,
                ]);
                self.path_msg(
                    MessageKind::ConflictSubmoduleFailedToMergeButPossibleResolution,
                    &[path],
                    text,
                );
                SubmoduleConflictFlag::FailedToMergeButPossibleResolution
            }
        };
        self.record_conflicted_submodule(path, flag, Some(abbrev));
        Ok(0)
    }

    fn push_path_msg(&mut self, kind: MessageKind, paths: &[&[u8]], mut text: Vec<u8>) {
        if self.call_depth > 0 && self.settings.verbosity < 5 {
            return;
        }
        if self.call_depth > 0 {
            let mut prefixed = b"  From inner merge:".to_vec();
            prefixed.extend(std::iter::repeat_n(b' ', self.call_depth * 2));
            prefixed.extend_from_slice(&text);
            text = prefixed;
        }
        let Some(primary) = paths.first() else { return };
        let mut all_paths: Vec<Vec<u8>> = Vec::with_capacity(paths.len());
        for path in paths {
            all_paths.push(path.to_vec());
        }
        let message = Message { paths: all_paths, kind, text };
        self.conflicts.entry(primary.to_vec()).or_default().push(message);
    }

    fn collect_merge_info(&mut self, base_tree: Oid, side1_tree: Oid, side2_tree: Oid) -> Result<()> {
        let mut duplicate = flatten_tree(self.odb, base_tree, &mut self.base_tree)?;
        if duplicate.is_none() {
            duplicate = flatten_tree(self.odb, side1_tree, &mut self.side_trees[0])?;
        }
        if duplicate.is_none() {
            duplicate = flatten_tree(self.odb, side2_tree, &mut self.side_trees[1])?;
        }
        if let Some(path) = duplicate {
            let first = message([
                &"error: tree has duplicate entries for '" as _,
                &path as _,
                &"'" as _,
            ]);
            let base = base_tree.to_string();
            let side1 = side1_tree.to_string();
            let side2 = side2_tree.to_string();
            let second = message([
                &"error: collecting merge info failed for trees " as _,
                &base as _,
                &", " as _,
                &side1 as _,
                &", " as _,
                &side2 as _,
            ]);
            let messages = vec![
                Message {
                    paths: vec![path.clone()],
                    kind: MessageKind::ErrorCollectMergeInfo,
                    text: first,
                },
                Message {
                    paths: vec![path.clone()],
                    kind: MessageKind::ErrorCollectMergeInfo,
                    text: second,
                },
            ];
            self.conflicts.insert(path, messages);
            self.failed = true;
            return Ok(());
        }
        let mut all: BTreeSet<Vec<u8>> = BTreeSet::new();
        all.extend(self.base_tree.keys().cloned());
        all.extend(self.side_trees[0].keys().cloned());
        all.extend(self.side_trees[1].keys().cloned());
        for path in all {
            self.collect_path(&path)?;
        }
        self.collect_rename_info();
        Ok(())
    }

    fn collect_path(&mut self, path: &[u8]) -> Result<()> {
        let hash = self.hash;
        let mut stages = [Version::absent(hash); 3];
        let mut mask = 0u8;
        let mut dirmask = 0u8;
        if let Some(entry) = self.base_tree.get(path) {
            mask |= 1;
            if is_dir(entry.mode) {
                dirmask |= 1;
            }
            stages[0] = Version::new(entry.mode, entry.oid);
        }
        for side in 0..2 {
            if let Some(entry) = self.side_trees[side].get(path) {
                let bit = 1 << (side + 1);
                mask |= bit;
                if is_dir(entry.mode) {
                    dirmask |= bit;
                }
                stages[side + 1] = Version::new(entry.mode, entry.oid);
            }
        }
        let filemask = mask & !dirmask;
        let mbase_null = mask & 1 == 0;
        let side1_null = mask & 2 == 0;
        let side2_null = mask & 4 == 0;
        let side1_matches_mbase =
            !side1_null && !mbase_null && stages[1].matches(&stages[0]);
        let side2_matches_mbase =
            !side2_null && !mbase_null && stages[2].matches(&stages[0]);
        let sides_match = !side1_null && !side2_null && stages[1].matches(&stages[2]);
        let dir = parent_dir(path);
        let offset = basename_offset_for(&dir);
        let resolved = |version: Version| PathInfo {
            merged: Merged {
                result: version,
                is_null: false,
                clean: true,
                directory_name: dir.clone(),
                basename_offset: offset,
            },
            stages: [Version::absent(hash); 3],
            pathnames: [Vec::new(), Vec::new(), Vec::new()],
            filemask: 0,
            dirmask: 0,
            df_conflict: false,
            path_conflict: false,
            match_mask: 0,
        };
        let info = if side1_matches_mbase && side2_matches_mbase {
            resolved(stages[0])
        } else if sides_match && filemask == 7 {
            resolved(stages[1])
        } else if side1_matches_mbase && filemask == 7 {
            resolved(stages[2])
        } else if side2_matches_mbase && filemask == 7 {
            resolved(stages[1])
        } else {
            let mut match_mask = 0u8;
            if side1_matches_mbase {
                match_mask = if side2_matches_mbase { 7 } else { 3 };
            } else if side2_matches_mbase {
                match_mask = 5;
            } else if sides_match {
                match_mask = 6;
            }
            let df_conflict = filemask != 0 && dirmask != 0;
            PathInfo {
                merged: Merged {
                    result: Version::absent(hash),
                    is_null: dirmask != 0,
                    clean: false,
                    directory_name: dir,
                    basename_offset: offset,
                },
                stages,
                pathnames: [path.to_vec(), path.to_vec(), path.to_vec()],
                filemask,
                dirmask,
                df_conflict,
                path_conflict: false,
                match_mask,
            }
        };
        self.paths.insert(path.to_vec(), info);
        Ok(())
    }

    /// Upstream `collect_rename_info`: which deleted paths each side's rename detection
    /// wants and why, and which directories were removed on each side and how relevant
    /// directory rename detection is for them.
    fn collect_rename_info(&mut self) {
        let mut all: BTreeSet<Vec<u8>> = BTreeSet::new();
        all.extend(self.base_tree.keys().cloned());
        all.extend(self.side_trees[0].keys().cloned());
        all.extend(self.side_trees[1].keys().cloned());
        let mut entries = Vec::with_capacity(all.len());
        for path in all {
            let base = self.base_tree.get(&path).copied();
            let side0 = self.side_trees[0].get(&path).copied();
            let side1 = self.side_trees[1].get(&path).copied();
            let mut mask = 0u8;
            let mut dirmask = 0u8;
            if let Some(entry) = base {
                mask |= 1;
                if is_dir(entry.mode) {
                    dirmask |= 1;
                }
            }
            if let Some(entry) = side0 {
                mask |= 2;
                if is_dir(entry.mode) {
                    dirmask |= 2;
                }
            }
            if let Some(entry) = side1 {
                mask |= 4;
                if is_dir(entry.mode) {
                    dirmask |= 4;
                }
            }
            let mbase_null = mask & 1 == 0;
            let side0_null = mask & 2 == 0;
            let side1_null = mask & 4 == 0;
            let side0_matches_mbase = !side0_null && !mbase_null && side0 == base;
            let side1_matches_mbase = !side1_null && !mbase_null && side1 == base;
            let sides_match = !side0_null && !side1_null && side0 == side1;
            let match_mask = if side0_matches_mbase {
                if side1_matches_mbase { 7 } else { 3 }
            } else if side1_matches_mbase {
                5
            } else if sides_match {
                6
            } else {
                0
            };
            let filemask = mask & !dirmask;
            entries.push(CollectEntry { path, dirmask, filemask, match_mask });
        }
        let mut children: BTreeMap<Vec<u8>, Vec<usize>> = BTreeMap::new();
        for (index, entry) in entries.iter().enumerate() {
            children.entry(parent_dir(&entry.path)).or_default().push(index);
        }
        let mut dirs_removed = [BTreeMap::new(), BTreeMap::new()];
        let mut relevant_sources = [BTreeMap::new(), BTreeMap::new()];
        walk_rename_level(
            &entries,
            &children,
            b"",
            0,
            &mut dirs_removed,
            &mut relevant_sources,
        );
        self.dirs_removed = dirs_removed;
        self.relevant_sources = relevant_sources;
    }
}

struct CollectEntry {
    path: Vec<u8>,
    dirmask: u8,
    filemask: u8,
    match_mask: u8,
}

/// Mirrors upstream `collect_rename_info` while walking the merged trees: tracks the
/// directory rename mask of the subtree being visited, records removed directories and
/// collects the deleted paths rename detection must consider, with the reason.
fn walk_rename_level(
    entries: &[CollectEntry],
    children: &BTreeMap<Vec<u8>, Vec<usize>>,
    dir_path: &[u8],
    incoming_mask: u8,
    dirs_removed: &mut [BTreeMap<Vec<u8>, u8>; 2],
    relevant_sources: &mut [BTreeMap<Vec<u8>, u8>; 2],
) {
    let Some(list) = children.get(dir_path) else { return };
    for &entry_index in list {
        let entry = &entries[entry_index];
        let dirmask = entry.dirmask;
        let filemask = entry.filemask;
        let match_mask = entry.match_mask;
        let full_path = entry.path.clone();
        let mut current_mask = incoming_mask;
        if current_mask != 7 && (dirmask == 3 || dirmask == 5) {
            current_mask = dirmask & !1;
        }
        if dirmask == 1 || dirmask == 3 || dirmask == 5 {
            let sides = (7 - dirmask) / 2;
            let relevance = if current_mask == 7 {
                RELEVANT_FOR_ANCESTOR
            } else {
                NOT_RELEVANT
            };
            if sides & 1 != 0 {
                dirs_removed[0].insert(full_path.clone(), relevance);
            }
            if sides & 2 != 0 {
                dirs_removed[1].insert(full_path.clone(), relevance);
            }
        }
        if current_mask == 7 && (filemask == 2 || filemask == 4) {
            let side = if filemask == 2 { 1 } else { 0 };
            dirs_removed[side].insert(dir_path.to_vec(), RELEVANT_FOR_SELF);
        }
        if filemask != 0 && filemask != 7 {
            for side in 0..2 {
                let side_mask = 1u8 << (side + 1);
                if filemask & 1 != 0 && filemask & side_mask == 0 {
                    let content_relevant = match_mask & filemask == 0;
                    let location_relevant = current_mask == 7;
                    if content_relevant || location_relevant {
                        let value = if content_relevant {
                            diffcore::RELEVANT_CONTENT
                        } else {
                            diffcore::RELEVANT_LOCATION
                        };
                        relevant_sources[side].insert(full_path.clone(), value);
                    }
                }
            }
        }
        if dirmask != 0 {
            let child_mask = if current_mask == 0 || current_mask == 7 {
                current_mask
            } else {
                let mut trigger = false;
                if let Some(grandchildren) = children.get(full_path.as_slice()) {
                    for &child_index in grandchildren {
                        let child = &entries[child_index];
                        if child.filemask != 0 && child.filemask == current_mask {
                            trigger = true;
                            break;
                        }
                    }
                }
                if trigger { 7 } else { current_mask }
            };
            walk_rename_level(
                entries,
                children,
                &full_path,
                child_mask,
                dirs_removed,
                relevant_sources,
            );
        }
    }
}

impl<'a> MergeState<'a> {
    fn detect_regular_renames(&mut self, side: usize) -> Result<()> {
        let mut options = DiffOptions {
            recursive: true,
            detect_rename: 1,
            rename_limit: if self.settings.rename_limit <= 0 {
                7000
            } else {
                self.settings.rename_limit
            },
            rename_score: if self.settings.rename_score == 0 {
                DEFAULT_RENAME_SCORE
            } else {
                self.settings.rename_score
            },
            rename_empty: false,
            output_format: diff::DIFF_FORMAT_NO_OUTPUT,
            ..DiffOptions::default()
        };
        if self.relevant_sources[side].is_empty() {
            options.detect_rename = 0;
            let mut pairs = Vec::new();
            diff::diff_trees(
                self.odb,
                &mut pairs,
                Some(self.base_tree_oid),
                Some(self.side_tree_oids[side]),
                b"",
                &mut options,
                DEFAULT_MAX_TREE_DEPTH,
            )?;
            self.pairs[side] = pairs
                .into_iter()
                .filter(|pair| pair.status == diff::STATUS_ADDED)
                .collect();
            self.dir_rename_count[side] = BTreeMap::new();
            return Ok(());
        }
        let mut pairs = Vec::new();
        diff::diff_trees(
            self.odb,
            &mut pairs,
            Some(self.base_tree_oid),
            Some(self.side_tree_oids[side]),
            b"",
            &mut options,
            DEFAULT_MAX_TREE_DEPTH,
        )?;
        let mut relevant = std::mem::take(&mut self.relevant_sources[side]);
        let mut dirs_removed = std::mem::take(&mut self.dirs_removed[side]);
        let mut counts = std::mem::take(&mut self.dir_rename_count[side]);
        counts.clear();
        let result = diffcore::standard_with(
            &mut options,
            &mut pairs,
            self.odb,
            Some(&mut diffcore::RenameContext {
                relevant_sources: &mut relevant,
                dirs_removed: &mut dirs_removed,
                dir_rename_count: &mut counts,
            }),
        );
        self.relevant_sources[side] = relevant;
        self.dirs_removed[side] = dirs_removed;
        self.dir_rename_count[side] = counts;
        result?;
        self.pairs[side] = pairs
            .into_iter()
            .filter(|pair| {
                pair.status == diff::STATUS_ADDED || pair.status == diff::STATUS_RENAMED
            })
            .collect();
        Ok(())
    }

    fn provisional_directory_renames(&mut self, side: usize) -> bool {
        let (renames, splits) = merge_dir_rename::provisional_renames(&self.dir_rename_count[side]);
        let mut clean = true;
        for source_dir in splits {
            let text = message([
                &"CONFLICT (directory rename split): Unclear where to rename " as _,
                &source_dir as _,
                &" to; it was renamed to multiple other directories, with no destination getting a majority of the files." as _,
            ]);
            self.path_msg(MessageKind::DirectoryRenameSplit, &[&source_dir], text);
            clean = false;
        }
        self.dir_renames[side] = renames;
        clean
    }

    fn handle_directory_level_conflicts(&mut self) {
        merge_dir_rename::handle_directory_level_conflicts(&mut self.dir_renames);
    }
}

fn join_files(files: &BTreeSet<Vec<u8>>) -> Vec<u8> {
    let mut out = Vec::new();
    for (index, file) in files.iter().enumerate() {
        if index > 0 {
            out.extend_from_slice(b", ");
        }
        out.extend_from_slice(file);
    }
    out
}

impl<'a> MergeState<'a> {
    fn path_in_way(&self, path: &[u8], side_bit: u8, pair_one_path: &[u8]) -> bool {
        let Some(info) = self.paths.get(path) else { return false };
        if info.merged.clean {
            return true;
        }
        if side_bit & (info.filemask | info.dirmask) != 0 {
            return true;
        }
        info.filemask & 1 != 0 && pair_one_path != path
    }

    fn handle_path_level_conflicts(
        &mut self,
        path: &[u8],
        side: usize,
        pair: &FilePair,
        rename_info: &(Vec<u8>, Vec<u8>),
        collisions: &mut CollisionMap,
    ) -> Option<Vec<u8>> {
        let new_path = merge_dir_rename::apply_dir_rename(rename_info, path);
        let mut clean = true;
        let side_bit = 1 << (side + 1);
        let (reported, in_way, multiple, sources) = match collisions.get_mut(&new_path) {
            Some(info) => {
                let reported = info.reported_already;
                let in_way = !reported && self.path_in_way(&new_path, side_bit, &pair.one.path);
                let multiple = !reported && !in_way && info.source_files.len() > 1;
                if in_way || multiple {
                    info.reported_already = true;
                }
                (reported, in_way, multiple, info.source_files.clone())
            }
            None => {
                return Some(new_path);
            }
        };
        if reported {
            clean = false;
        } else if in_way {
            let collision_paths = join_files(&sources);
            let text = message([
                &"CONFLICT (implicit dir rename): Existing file/dir at " as _,
                &new_path as _,
                &" in the way of implicit directory rename(s) putting the following path(s) there: " as _,
                &collision_paths as _,
                &"." as _,
            ]);
            let mut paths: Vec<&[u8]> = vec![new_path.as_slice()];
            for file in &sources {
                paths.push(file.as_slice());
            }
            self.path_msg(MessageKind::DirectoryRenameFileInWay, &paths, text);
            clean = false;
        } else if multiple {
            let collision_paths = join_files(&sources);
            let text = message([
                &"CONFLICT (implicit dir rename): Cannot map more than one path to " as _,
                &new_path as _,
                &"; implicit directory renames tried to put these paths there: " as _,
                &collision_paths as _,
            ]);
            let mut paths: Vec<&[u8]> = vec![new_path.as_slice()];
            for file in &sources {
                paths.push(file.as_slice());
            }
            self.path_msg(MessageKind::DirectoryRenameCollision, &paths, text);
            clean = false;
        }
        if clean { Some(new_path) } else { None }
    }

    fn check_for_directory_rename(
        &mut self,
        path: &[u8],
        side: usize,
        pair: &FilePair,
        dir_renames: &DirRenames,
        exclusions: &DirRenames,
        collisions: &mut [CollisionMap; 2],
        clean: &mut bool,
    ) -> Option<Vec<u8>> {
        let other = 1 - side;
        if dir_renames.is_empty() {
            return None;
        }
        if collisions[other].contains_key(path) {
            return None;
        }
        let rename_info = merge_dir_rename::check_dir_renamed(path, dir_renames)?;
        let new_dir = rename_info.1.clone();
        if exclusions.contains_key(&new_dir) {
            let text = message([
                &"WARNING: Avoiding applying " as _,
                &rename_info.0 as _,
                &" -> " as _,
                &new_dir as _,
                &" rename to " as _,
                &path as _,
                &", because " as _,
                &new_dir as _,
                &" itself was renamed." as _,
            ]);
            self.path_msg(
                MessageKind::DirectoryRenameSkipped,
                &[&rename_info.0, path, &new_dir],
                text,
            );
            return None;
        }
        let result = self.handle_path_level_conflicts(
            path,
            side,
            pair,
            &rename_info,
            &mut collisions[side],
        );
        if result.is_none() {
            *clean = false;
        }
        result
    }
}

impl<'a> MergeState<'a> {
    fn apply_directory_rename_modifications(
        &mut self,
        pair: &mut FilePair,
        new_path: Vec<u8>,
    ) {
        let old_path = pair.two.path.clone();
        let Some(mut ci) = self.paths.remove(&old_path) else { return };
        let mut parent_name;
        let mut dirs_to_insert: Vec<Vec<u8>> = Vec::new();
        let mut cur_path = new_path.clone();
        loop {
            let Some(at) = cur_path.iter().rposition(|&byte| byte == b'/') else {
                parent_name = Vec::new();
                break;
            };
            let candidate = cur_path[..at].to_vec();
            if self.paths.contains_key(&candidate) {
                parent_name = candidate;
                break;
            }
            dirs_to_insert.push(candidate.clone());
            cur_path = candidate;
        }
        let hash = self.hash;
        let filemask_for_dir = ci.filemask;
        for cur_dir in dirs_to_insert.iter().rev() {
            let dir_ci = PathInfo {
                merged: Merged {
                    result: Version::absent(hash),
                    is_null: false,
                    clean: false,
                    directory_name: parent_name.clone(),
                    basename_offset: basename_offset_for(&parent_name),
                },
                stages: [Version::absent(hash); 3],
                pathnames: [Vec::new(), Vec::new(), Vec::new()],
                filemask: 0,
                dirmask: filemask_for_dir,
                df_conflict: false,
                path_conflict: false,
                match_mask: 0,
            };
            self.paths.insert(cur_dir.clone(), dir_ci);
            parent_name = cur_dir.clone();
        }
        if ci.dirmask != 0 {
            let mut file_ci = ci.clone();
            file_ci.dirmask = 0;
            file_ci.stages[1] = Version::absent(hash);
            ci.filemask = 0;
            ci.merged.clean = true;
            for index in 0..3 {
                if ci.dirmask & (1 << index) == 0 {
                    ci.stages[index] = Version::absent(hash);
                }
            }
            self.paths.insert(old_path.clone(), ci);
            ci = file_ci;
        }
        let branch1 = self.branch1.clone();
        let branch2 = self.branch2.clone();
        let branch_with_new_path = if ci.filemask == 2 { branch1.clone() } else { branch2.clone() };
        let branch_with_dir_rename = if ci.filemask == 2 { branch2.clone() } else { branch1.clone() };
        ci.merged.directory_name = parent_name;
        ci.merged.basename_offset = basename_offset_for(&ci.merged.directory_name);
        if let Some(existing) = self.paths.remove(&new_path) {
            let mut combined = existing;
            combined.filemask |= ci.filemask;
            if combined.dirmask != 0 {
                combined.df_conflict = true;
            }
            let index = (ci.filemask >> 1) as usize;
            if index < 3 {
                combined.pathnames[index] = ci.pathnames[index].clone();
                combined.stages[index] = ci.stages[index];
            }
            ci = combined;
        }
        let mode_true = self.settings.directory_renames == DirectoryRenames::True;
        if mode_true {
            let text = if pair.status == diff::STATUS_ADDED {
                message([
                    &"Path updated: " as _,
                    &old_path as _,
                    &" added in " as _,
                    &branch_with_new_path as _,
                    &" inside a directory that was renamed in " as _,
                    &branch_with_dir_rename as _,
                    &"; moving it to " as _,
                    &new_path as _,
                    &"." as _,
                ])
            } else {
                message([
                    &"Path updated: " as _,
                    &pair.one.path as _,
                    &" renamed to " as _,
                    &old_path as _,
                    &" in " as _,
                    &branch_with_new_path as _,
                    &", inside a directory that was renamed in " as _,
                    &branch_with_dir_rename as _,
                    &"; moving it to " as _,
                    &new_path as _,
                    &"." as _,
                ])
            };
            self.path_msg(
                MessageKind::PathUpdatedDueToDirectoryRename,
                &[&new_path, &old_path],
                text,
            );
        } else {
            ci.path_conflict = true;
            let text = if pair.status == diff::STATUS_ADDED {
                message([
                    &"CONFLICT (file location): " as _,
                    &old_path as _,
                    &" added in " as _,
                    &branch_with_new_path as _,
                    &" inside a directory that was renamed in " as _,
                    &branch_with_dir_rename as _,
                    &", suggesting it should perhaps be moved to " as _,
                    &new_path as _,
                    &"." as _,
                ])
            } else {
                message([
                    &"CONFLICT (file location): " as _,
                    &pair.one.path as _,
                    &" renamed to " as _,
                    &old_path as _,
                    &" in " as _,
                    &branch_with_new_path as _,
                    &", inside a directory that was renamed in " as _,
                    &branch_with_dir_rename as _,
                    &", suggesting it should perhaps be moved to " as _,
                    &new_path as _,
                    &"." as _,
                ])
            };
            self.path_msg(
                MessageKind::DirectoryRenameSuggested,
                &[&new_path, &old_path],
                text,
            );
        }
        self.paths.insert(new_path.clone(), ci);
        pair.two.path = new_path;
    }

    fn collect_renames(
        &mut self,
        side: usize,
        collisions: &mut [CollisionMap; 2],
        out: &mut Vec<FilePair>,
    ) -> Result<bool> {
        let mut clean = true;
        let side_pairs = std::mem::take(&mut self.pairs[side]);
        let dir_renames_other = self.dir_renames[1 - side].clone();
        let exclusions = self.dir_renames[side].clone();
        for mut pair in side_pairs {
            if pair.status != diff::STATUS_ADDED && pair.status != diff::STATUS_RENAMED {
                continue;
            }
            let mut new_path: Option<Vec<u8>> = None;
            let skip_check =
                self.settings.directory_renames == DirectoryRenames::None
                    && pair.status == diff::STATUS_RENAMED;
            if !skip_check {
                new_path = self.check_for_directory_rename(
                    &pair.two.path,
                    side,
                    &pair,
                    &dir_renames_other,
                    &exclusions,
                    collisions,
                    &mut clean,
                );
            }
            if pair.status != diff::STATUS_RENAMED && new_path.is_none() {
                continue;
            }
            if let Some(new_path) = new_path {
                self.apply_directory_rename_modifications(&mut pair, new_path);
            }
            pair.score = (side + 1) as i32;
            out.push(pair);
        }
        Ok(clean)
    }

    fn detect_and_process_renames(&mut self) -> Result<bool> {
        if !self.settings.detect_renames {
            return Ok(true);
        }
        self.detect_regular_renames(0)?;
        self.detect_regular_renames(1)?;
        let mut clean = true;
        let need_dir_renames = self.call_depth == 0
            && self.settings.directory_renames != DirectoryRenames::None;
        if need_dir_renames {
            if !self.provisional_directory_renames(0) {
                clean = false;
            }
            if !self.provisional_directory_renames(1) {
                clean = false;
            }
            self.handle_directory_level_conflicts();
        }
        let collision0 = merge_dir_rename::compute_collisions(&self.dir_renames[1], &self.pairs[0]);
        let collision1 = merge_dir_rename::compute_collisions(&self.dir_renames[0], &self.pairs[1]);
        let mut collisions = [collision0, collision1];
        let mut combined = Vec::new();
        if !self.collect_renames(0, &mut collisions, &mut combined)? {
            clean = false;
        }
        if !self.collect_renames(1, &mut collisions, &mut combined)? {
            clean = false;
        }
        combined.sort_by(|a, b| a.one.path.cmp(&b.one.path));
        if !self.process_renames(&mut combined)? {
            clean = false;
        }
        Ok(clean)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MergeStatus {
    Ok,
    Conflict,
    BinaryConflict,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContentResult {
    Clean,
    Conflict,
    Failed,
}

fn parse_marker_size(bytes: &[u8]) -> Option<i64> {
    if bytes.is_empty() {
        return None;
    }
    let mut index = 0usize;
    let mut negative = false;
    if bytes[0] == b'+' || bytes[0] == b'-' {
        negative = bytes[0] == b'-';
        index = 1;
    }
    if index >= bytes.len() {
        return None;
    }
    let mut value: i64 = 0;
    for &byte in &bytes[index..] {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add(i64::from(byte - b'0'))?;
    }
    Some(if negative { -value } else { value })
}

impl<'a> MergeState<'a> {
    fn initialize_attr_index(&mut self) -> Result<()> {
        if self.renormalizer.as_ref().is_none_or(|renormalizer| renormalizer.initialized) {
            return Ok(());
        }
        let mut index = Index::empty(self.hash);
        let settings = IndexSettings::from_config(&self.repository.config)?;
        if let Some(info) = self.paths.get(b".gitattributes".as_slice()) {
            if info.merged.clean {
                if info.merged.result.mode != 0 {
                    let entry = Entry::new(
                        b".gitattributes".to_vec(),
                        Stage::Merged,
                        Mode::from_bits(info.merged.result.mode),
                        info.merged.result.oid,
                    );
                    index.add(entry, AddOptions { add: true, replace: true }, &settings)?;
                }
            } else {
                for stage in 0..3usize {
                    if info.filemask & (1 << stage) == 0 {
                        continue;
                    }
                    // Upstream builds this fake index with create_ce_flags(stage), so the
                    // merge-side indexes become cache stages 0, 1 and 2.
                    let index_stage = match stage {
                        0 => Stage::Merged,
                        1 => Stage::Base,
                        _ => Stage::Ours,
                    };
                    let version = info.stages[stage];
                    let entry = Entry::new(
                        b".gitattributes".to_vec(),
                        index_stage,
                        Mode::from_bits(version.mode),
                        version.oid,
                    );
                    index.add(entry, AddOptions { add: true, replace: true }, &settings)?;
                }
            }
        }
        if let Some(renormalizer) = self.renormalizer.as_mut() {
            renormalizer.index = index;
            renormalizer.initialized = true;
        }
        Ok(())
    }

    fn renormalize(&mut self, path: &[u8], data: Vec<u8>) -> Result<Vec<u8>> {
        self.initialize_attr_index()?;
        let Some(renormalizer) = self.renormalizer.as_ref() else {
            return Err(Error::fatal("missing renormalization state"));
        };
        let sources = Sources {
            repository: Some(self.repository),
            odb: Some(self.odb),
            index: Some(&renormalizer.index),
        };
        renormalizer.converter.renormalize_buffer(sources, path, data)
    }

    fn blob_unchanged(
        &mut self,
        path: &[u8],
        base: &Version,
        side: &Version,
    ) -> Result<bool> {
        if base.mode != side.mode {
            return Ok(false);
        }
        if base.oid == side.oid {
            return Ok(true);
        }
        let base_data = self.read_blob_for_merge(base.oid)?;
        let side_data = self.read_blob_for_merge(side.oid)?;
        let base_data = self.renormalize(path, base_data)?;
        let side_data = self.renormalize(path, side_data)?;
        Ok(base_data == side_data)
    }

    fn merge_driver_and_marker(&mut self, path: &[u8]) -> Result<(Option<AttrValue>, usize)> {
        let (values, warnings) = if self.settings.renormalize {
            self.initialize_attr_index()?;
            let Some(renormalizer) = self.renormalizer.as_ref() else {
                return Err(Error::fatal("missing renormalization state"));
            };
            let sources = Sources {
                repository: Some(self.repository),
                odb: Some(self.odb),
                index: Some(&renormalizer.index),
            };
            renormalizer.converter.attributes().get_with_warnings(sources, path)?
        } else {
            let sources = Sources {
                repository: Some(self.repository),
                odb: Some(self.odb),
                index: None,
            };
            self.attributes.get_with_warnings(sources, path)?
        };
        for warning in warnings {
            self.odb.notices().warning(warning);
        }
        let merge_attr = values.get(b"merge".as_slice()).cloned();
        let mut marker_size = xmerge::DEFAULT_CONFLICT_MARKER_SIZE;
        if let Some(AttrValue::Value(value)) = values.get(b"conflict-marker-size".as_slice()) {
            match parse_marker_size(value) {
                Some(size) if size > 0 => marker_size = size as usize,
                Some(_) => {}
                None => {
                    let text = message([
                        &"invalid marker-size '" as _,
                        value as _,
                        &"', expecting an integer" as _,
                    ]);
                    self.odb.notices().warning(text);
                }
            }
        }
        Ok((merge_attr, marker_size))
    }

    fn read_blob_for_merge(&self, oid: Oid) -> Result<Vec<u8>> {
        if oid.is_null() {
            return Ok(Vec::new());
        }
        let Some(object) = self.odb.read(&oid)? else {
            return Err(Error::fatal(format!("unable to read blob object {oid}")));
        };
        if object.kind != ObjectKind::Blob {
            return Err(Error::fatal(format!("unable to read blob object {oid}")));
        }
        Ok(object.data)
    }

    fn merge_3way(
        &mut self,
        path: &[u8],
        base_oid: Option<Oid>,
        our_oid: Oid,
        their_oid: Oid,
        pathnames: &[Vec<u8>; 3],
        extra_marker_size: usize,
    ) -> Result<(MergeStatus, Vec<u8>)> {
        let (merge_attr, marker_size) = self.merge_driver_and_marker(path)?;
        let base = match base_oid {
            Some(oid) => self.read_blob_for_merge(oid)?,
            None => Vec::new(),
        };
        let mut ours = self.read_blob_for_merge(our_oid)?;
        let mut theirs = self.read_blob_for_merge(their_oid)?;
        let mut base = base;
        if self.settings.renormalize {
            base = self.renormalize(path, base)?;
            ours = self.renormalize(path, ours)?;
            theirs = self.renormalize(path, theirs)?;
        }
        let same_names = pathnames[0] == pathnames[1] && pathnames[1] == pathnames[2];
        let (base_label, name1, name2) = if same_names {
            (self.ancestor.clone(), self.branch1.clone(), self.branch2.clone())
        } else {
            (
                join_label(&self.ancestor, &pathnames[0]),
                join_label(&self.branch1, &pathnames[1]),
                join_label(&self.branch2, &pathnames[2]),
            )
        };
        let variant = if self.call_depth > 0 {
            XFavor::None
        } else {
            match self.settings.favor {
                Favor::Ours => XFavor::Ours,
                Favor::Theirs => XFavor::Theirs,
                Favor::None => XFavor::None,
            }
        };
        let request = crate::xmerge::driver::Request {
            path,
            ancestor: &base,
            ours: &ours,
            theirs: &theirs,
            ancestor_label: Some(&base_label),
            our_label: &name1,
            their_label: &name2,
            virtual_ancestor: self.call_depth > 0,
            favor: variant,
            xdl_flags: self.settings.xdl_flags,
            style: self.settings.conflict_style,
            marker_size,
            extra_marker_size,
        };
        let mut error_sink = Vec::new();
        let (ret, data) = crate::xmerge::driver::merge(
            self.environment,
            &self.repository.config,
            self.odb.notices(),
            merge_attr.as_ref(),
            &request,
            &mut error_sink,
        )?;
        if !error_sink.is_empty() {
            let text = error_sink.strip_suffix(b"\n").unwrap_or(&error_sink);
            self.odb.notices().push(crate::odb::Notice::Plain(text.to_vec()));
        }
        let status = match ret {
            crate::xmerge::driver::LL_MERGE_ERROR => MergeStatus::Failed,
            crate::xmerge::driver::LL_MERGE_BINARY_CONFLICT => MergeStatus::BinaryConflict,
            crate::xmerge::driver::LL_MERGE_CONFLICT => MergeStatus::Conflict,
            _ => MergeStatus::Ok,
        };
        if status == MergeStatus::BinaryConflict {
            let text = message([
                &"warning: Cannot merge binary files: " as _,
                &path as _,
                &" (" as _,
                &name1 as _,
                &" vs. " as _,
                &name2 as _,
                &")" as _,
            ]);
            self.path_msg(MessageKind::BinaryConflict, &[path], text);
        }
        Ok((status, data))
    }

    fn handle_content_merge(
        &mut self,
        path: &[u8],
        o: &Version,
        a: &Version,
        b: &Version,
        pathnames: &[Vec<u8>; 3],
        extra_marker_size: usize,
        record_object: bool,
        result: &mut Version,
    ) -> Result<ContentResult> {
        let mut clean = true;
        if a.mode == b.mode || a.mode == o.mode {
            result.mode = b.mode;
        } else {
            result.mode = a.mode;
            clean = b.mode == o.mode;
        }
        if a.oid == b.oid || a.oid == o.oid {
            result.oid = b.oid;
        } else if b.oid == o.oid {
            result.oid = a.oid;
        } else if is_reg(a.mode) {
            let two_way = (o.mode & S_IFMT) != (a.mode & S_IFMT);
            let base_oid = if two_way { None } else { Some(o.oid) };
            let (status, data) =
                self.merge_3way(path, base_oid, a.oid, b.oid, pathnames, extra_marker_size)?;
            if status == MergeStatus::Failed {
                let text = message([
                    &"error: failed to execute internal merge for " as _,
                    &path as _,
                ]);
                self.path_msg(
                    MessageKind::ErrorThreeWayContentMergeFailed,
                    &[&pathnames[0], &pathnames[1], &pathnames[2]],
                    text,
                );
                self.failed = true;
                return Ok(ContentResult::Failed);
            }
            if record_object {
                let failure = || Error::fatal("failure to merge");
                let oid = self.writer.write(ObjectKind::Blob, &data, failure)?;
                result.oid = oid;
            }
            if status != MergeStatus::Ok {
                clean = false;
            }
            let text = message([&"Auto-merging " as _, &path as _]);
            self.path_msg(MessageKind::AutoMerging, &[path], text);
        } else if is_gitlink(a.mode) {
            let two_way = (o.mode & S_IFMT) != (a.mode & S_IFMT);
            let base = if two_way { Oid::null(self.hash) } else { o.oid };
            let mut merged = result.oid;
            let ret = self.merge_submodule(path, base, a.oid, b.oid, &mut merged)?;
            if ret < 0 {
                return Ok(ContentResult::Failed);
            }
            result.oid = merged;
            clean = ret != 0;
            if self.call_depth > 0 && two_way && !clean {
                result.mode = o.mode;
                result.oid = o.oid;
            }
        } else if is_lnk(a.mode) {
            if self.call_depth > 0 {
                clean = false;
                result.mode = o.mode;
                result.oid = o.oid;
            } else {
                match self.settings.favor {
                    Favor::None => {
                        clean = false;
                        result.oid = a.oid;
                    }
                    Favor::Ours => result.oid = a.oid,
                    Favor::Theirs => result.oid = b.oid,
                }
            }
        } else {
            return Err(Error::unsupported("merging unknown object type"));
        }
        Ok(if clean { ContentResult::Clean } else { ContentResult::Conflict })
    }
}

fn join_label(prefix: &[u8], path: &[u8]) -> Vec<u8> {
    let mut out = prefix.to_vec();
    out.push(b':');
    out.extend_from_slice(path);
    out
}

fn conflict_clone(paths: &BTreeMap<Vec<u8>, PathInfo>, path: &[u8]) -> Result<PathInfo> {
    paths
        .get(path)
        .cloned()
        .ok_or_else(|| Error::fatal("failure to merge"))
}

impl<'a> MergeState<'a> {
    fn process_renames(&mut self, renames: &mut [FilePair]) -> Result<bool> {
        let mut clean_merge = true;
        let mut i = 0usize;
        while i < renames.len() {
            let pair = renames[i].clone();
            let oldpath = pair.one.path.clone();
            let newpath = pair.two.path.clone();
            if oldpath == newpath {
                i += 1;
                continue;
            }
            let Some(old_entry) = self.paths.get(&oldpath) else {
                i += 1;
                continue;
            };
            if old_entry.merged.clean {
                i += 1;
                continue;
            }
            if i + 1 < renames.len() && renames[i + 1].one.path == oldpath {
                let pathnames: [Vec<u8>; 3] = [
                    oldpath.clone(),
                    newpath.clone(),
                    renames[i + 1].two.path.clone(),
                ];
                let mut base = conflict_clone(&self.paths, &pathnames[0])?;
                let mut side1 = conflict_clone(&self.paths, &pathnames[1])?;
                let mut side2 = conflict_clone(&self.paths, &pathnames[2])?;
                if pathnames[1] == pathnames[2] {
                    side1.stages[0] = base.stages[0];
                    side1.filemask |= 1;
                    base.merged.is_null = true;
                    base.merged.clean = true;
                    self.paths.insert(pathnames[0].clone(), base);
                    self.paths.insert(pathnames[1].clone(), side1);
                    i += 2;
                    continue;
                }
                let record_object = true;
                let mut merged = Version::absent(self.hash);
                let clean = match self.handle_content_merge(
                    &oldpath,
                    &base.stages[0],
                    &side1.stages[1],
                    &side2.stages[2],
                    &pathnames,
                    1 + 2 * self.call_depth,
                    record_object,
                    &mut merged,
                )? {
                    ContentResult::Clean => true,
                    ContentResult::Conflict => false,
                    ContentResult::Failed => return Ok(false),
                };
                clean_merge = clean;
                let mut was_binary_blob = false;
                if !clean
                    && merged.mode == side1.stages[1].mode
                    && merged.oid == side1.stages[1].oid
                {
                    was_binary_blob = true;
                }
                side1.stages[1] = merged;
                if was_binary_blob {
                    merged.oid = side2.stages[2].oid;
                    merged.mode = side2.stages[2].mode;
                }
                side2.stages[2] = merged;
                side1.path_conflict = true;
                side2.path_conflict = true;
                base.path_conflict = true;
                let text = message([
                    &"CONFLICT (rename/rename): " as _,
                    &pathnames[0] as _,
                    &" renamed to " as _,
                    &pathnames[1] as _,
                    &" in " as _,
                    &self.branch1 as _,
                    &" and to " as _,
                    &pathnames[2] as _,
                    &" in " as _,
                    &self.branch2 as _,
                    &"." as _,
                ]);
                self.path_msg(
                    MessageKind::RenameRename,
                    &[&pathnames[0], &pathnames[1], &pathnames[2]],
                    text,
                );
                self.paths.insert(pathnames[0].clone(), base);
                self.paths.insert(pathnames[1].clone(), side1);
                self.paths.insert(pathnames[2].clone(), side2);
                i += 2;
                continue;
            }
            let mut oldinfo = conflict_clone(&self.paths, &oldpath)?;
            let mut newinfo = conflict_clone(&self.paths, &newpath)?;
            let target_index = pair.score as usize;
            if target_index != 1 && target_index != 2 {
                return Err(Error::fatal("failure to merge"));
            }
            let other_source_index = 3 - target_index;
            let old_sidemask = 1u8 << other_source_index;
            let source_deleted = oldinfo.filemask == 1;
            let mut collision = newinfo.filemask & old_sidemask != 0;
            let type_changed = !source_deleted
                && is_reg(oldinfo.stages[other_source_index].mode)
                    != is_reg(newinfo.stages[target_index].mode);
            if type_changed && collision {
                collision = false;
            }
            let mut rename_branch: &[u8] = &[];
            let mut delete_branch: &[u8] = &[];
            if source_deleted {
                if target_index == 1 {
                    rename_branch = &self.branch1;
                    delete_branch = &self.branch2;
                } else {
                    rename_branch = &self.branch2;
                    delete_branch = &self.branch1;
                }
            }
            if collision && !source_deleted {
                let mut pathnames: [Vec<u8>; 3] = [
                    oldpath.clone(),
                    oldpath.clone(),
                    oldpath.clone(),
                ];
                pathnames[target_index] = newpath.clone();
                let base = conflict_clone(&self.paths, &pathnames[0])?;
                let side1 = conflict_clone(&self.paths, &pathnames[1])?;
                let side2 = conflict_clone(&self.paths, &pathnames[2])?;
                let mut merged = Version::absent(self.hash);
                let clean = match self.handle_content_merge(
                    &pair.one.path,
                    &base.stages[0],
                    &side1.stages[1],
                    &side2.stages[2],
                    &pathnames,
                    1 + 2 * self.call_depth,
                    true,
                    &mut merged,
                )? {
                    ContentResult::Clean => true,
                    ContentResult::Conflict => false,
                    ContentResult::Failed => return Ok(false),
                };
                newinfo.stages[target_index] = merged;
                if !clean {
                    let text = message([
                        &"CONFLICT (rename involved in collision): rename of " as _,
                        &oldpath as _,
                        &" -> " as _,
                        &newpath as _,
                        &" has content conflicts AND collides with another path; this may result in nested conflict markers." as _,
                    ]);
                    self.path_msg(
                        MessageKind::RenameCollides,
                        &[&newpath, &oldpath],
                        text,
                    );
                }
            } else if collision && source_deleted {
                newinfo.path_conflict = true;
                let text = message([
                    &"CONFLICT (rename/delete): " as _,
                    &oldpath as _,
                    &" renamed to " as _,
                    &newpath as _,
                    &" in " as _,
                    &rename_branch as _,
                    &", but deleted in " as _,
                    &delete_branch as _,
                    &"." as _,
                ]);
                self.path_msg(
                    MessageKind::RenameDelete,
                    &[&newpath, &oldpath],
                    text,
                );
            } else {
                newinfo.stages[0] = oldinfo.stages[0];
                newinfo.filemask |= 1;
                newinfo.pathnames[0] = oldpath.clone();
                if type_changed {
                    oldinfo.stages[0] = Version::absent(self.hash);
                    oldinfo.filemask &= 0x06;
                } else if source_deleted {
                    newinfo.path_conflict = true;
                    let text = message([
                        &"CONFLICT (rename/delete): " as _,
                        &oldpath as _,
                        &" renamed to " as _,
                        &newpath as _,
                        &" in " as _,
                        &rename_branch as _,
                        &", but deleted in " as _,
                        &delete_branch as _,
                        &"." as _,
                    ]);
                    self.path_msg(
                        MessageKind::RenameDelete,
                        &[&newpath, &oldpath],
                        text,
                    );
                } else {
                    newinfo.stages[other_source_index] = oldinfo.stages[other_source_index];
                    newinfo.filemask |= 1 << other_source_index;
                    newinfo.pathnames[other_source_index] = oldpath.clone();
                }
            }
            if !type_changed {
                oldinfo.merged.is_null = true;
                oldinfo.merged.clean = true;
            }
            self.paths.insert(oldpath, oldinfo);
            self.paths.insert(newpath, newinfo);
            i += 1;
        }
        Ok(clean_merge)
    }
}

#[derive(Default)]
struct DirMetadata {
    versions: Vec<(Vec<u8>, Version)>,
    offsets: Vec<(Vec<u8>, usize)>,
    last_directory: Option<Vec<u8>>,
}

impl<'a> MergeState<'a> {
    fn unique_path(&self, path: &[u8], branch: &[u8]) -> Vec<u8> {
        let mut new_path = path.to_vec();
        new_path.push(b'~');
        for &byte in branch {
            new_path.push(if byte == b'/' { b'_' } else { byte });
        }
        let base_len = new_path.len();
        let mut suffix = 0u32;
        while self.paths.contains_key(&new_path) {
            new_path.truncate(base_len);
            new_path.extend_from_slice(format!("_{suffix}").as_bytes());
            suffix += 1;
        }
        new_path
    }

    fn record_entry_for_tree(&self, meta: &mut DirMetadata, path: &[u8], merged: &Merged) {
        if merged.is_null {
            return;
        }
        let offset = merged.basename_offset.min(path.len());
        let basename = path[offset..].to_vec();
        meta.versions.push((basename, merged.result));
    }

    fn write_tree_object(&self, entries: &mut [(Vec<u8>, Version)]) -> Result<Oid> {
        entries.sort_by(|(a_name, a_ver), (b_name, b_ver)| {
            tree::compare_names(
                (a_name, Mode::from_bits(a_ver.mode)),
                (b_name, Mode::from_bits(b_ver.mode)),
            )
        });
        let mut buf = Vec::new();
        for (name, version) in entries.iter() {
            buf.extend_from_slice(format!("{:o} ", version.mode).as_bytes());
            buf.extend_from_slice(name);
            buf.push(0);
            buf.extend_from_slice(version.oid.as_raw());
        }
        let failure = || Error::fatal("failure to merge");
        self.writer.write(ObjectKind::Tree, &buf, failure)
    }

    fn write_completed_directory(
        &mut self,
        new_directory_name: &[u8],
        meta: &mut DirMetadata,
        record_tree: bool,
    ) -> Result<()> {
        if meta.last_directory.as_deref() == Some(new_directory_name) {
            return Ok(());
        }
        let start_new = match &meta.last_directory {
            None => true,
            Some(last) => new_directory_name.starts_with(last.as_slice()),
        };
        if start_new {
            let offset = meta.versions.len();
            meta.last_directory = Some(new_directory_name.to_vec());
            meta.offsets.push((new_directory_name.to_vec(), offset));
            return Ok(());
        }
        let last = meta.last_directory.clone().unwrap_or_default();
        let offset = meta.offsets.last().map(|(_, offset)| *offset).unwrap_or(0);
        let mut entries = meta.versions.split_off(offset.min(meta.versions.len()));
        let empty = entries.is_empty();
        let written_oid = if !empty && record_tree {
            Some(self.write_tree_object(&mut entries)?)
        } else {
            None
        };
        if let Some(dir_info) = self.paths.get_mut(&last) {
            if empty {
                dir_info.merged.is_null = true;
            } else {
                dir_info.merged.is_null = false;
                dir_info.merged.result.mode = Mode::DIRECTORY.bits();
                if let Some(oid) = written_oid {
                    dir_info.merged.result.oid = oid;
                }
            }
        }
        meta.offsets.pop();
        let prev_dir = meta.offsets.last().map(|(dir, _)| dir.clone());
        if prev_dir.as_deref() != Some(new_directory_name) {
            let offset = meta.versions.len();
            meta.offsets.push((new_directory_name.to_vec(), offset));
        }
        meta.last_directory = Some(new_directory_name.to_vec());
        Ok(())
    }
}

fn cmp_dirs_next_to_children(one: &[u8], two: &[u8]) -> std::cmp::Ordering {
    let mut i = 0usize;
    while i < one.len() && i < two.len() && one[i] == two[i] {
        i += 1;
    }
    let c1 = if i < one.len() { one[i] } else { b'/' };
    let c2 = if i < two.len() { two[i] } else { b'/' };
    if c1 == c2 {
        if i < one.len() { std::cmp::Ordering::Greater } else { std::cmp::Ordering::Less }
    } else {
        c1.cmp(&c2)
    }
}

impl<'a> MergeState<'a> {
    fn process_entry(
        &mut self,
        mut path: Vec<u8>,
        mut ci: PathInfo,
        meta: &mut DirMetadata,
    ) -> Result<Option<(Vec<u8>, bool)>> {
        let mut df_file_index = 0usize;
        let hash = self.hash;
        if ci.dirmask != 0 {
            self.record_entry_for_tree(meta, &path, &ci.merged);
            if ci.filemask == 0 {
                self.paths.insert(path.clone(), ci);
                return Ok(Some((path, true)));
            }
        }
        if ci.df_conflict && ci.merged.result.mode == 0 {
            ci.df_conflict = false;
            ci.merged.clean = false;
            ci.merged.is_null = false;
            ci.match_mask &= !ci.dirmask;
            ci.dirmask = 0;
            for index in 0..3 {
                if ci.filemask & (1 << index) == 0 {
                    ci.stages[index] = Version::absent(hash);
                }
            }
        } else if ci.df_conflict && ci.merged.result.mode != 0 {
            if ci.filemask == 1 {
                ci.filemask = 0;
                self.paths.insert(path.clone(), ci);
                return Ok(Some((path, true)));
            }
            let old_path = path.clone();
            let mut new_ci = ci.clone();
            new_ci.match_mask &= !new_ci.dirmask;
            new_ci.dirmask = 0;
            for index in 0..3 {
                if new_ci.filemask & (1 << index) == 0 {
                    new_ci.stages[index] = Version::absent(hash);
                }
            }
            df_file_index = if ci.dirmask & 2 != 0 { 2 } else { 1 };
            let branch = if df_file_index == 1 { self.branch1.clone() } else { self.branch2.clone() };
            let new_path = self.unique_path(&old_path, &branch);
            let text = message([
                &"CONFLICT (file/directory): directory in the way of " as _,
                &old_path as _,
                &" from " as _,
                &branch as _,
                &"; moving it to " as _,
                &new_path as _,
                &" instead." as _,
            ]);
            self.path_msg(
                MessageKind::FileDirectory,
                &[&new_path, &old_path],
                text,
            );
            let mut dir_ci = ci.clone();
            dir_ci.filemask = 0;
            self.paths.insert(old_path, dir_ci);
            self.paths.insert(new_path.clone(), new_ci.clone());
            path = new_path;
            ci = new_ci;
        }
        if ci.match_mask != 0 {
            ci.merged.clean = !ci.df_conflict && !ci.path_conflict;
            if ci.match_mask == 6 {
                ci.merged.result = ci.stages[1];
            } else {
                let othermask = 7 & !ci.match_mask;
                let side = if othermask == 4 { 2 } else { 1 };
                ci.merged.result = ci.stages[side];
                ci.merged.is_null = ci.merged.result.mode == 0;
                if ci.merged.is_null {
                    ci.merged.clean = true;
                }
            }
        } else if ci.filemask >= 6
            && (ci.stages[1].mode & S_IFMT) != (ci.stages[2].mode & S_IFMT)
        {
            if self.call_depth > 0 {
                ci.merged.clean = false;
                ci.merged.result = ci.stages[0];
                ci.merged.is_null = ci.merged.result.mode == 0;
            } else {
                let o_mode = ci.stages[0].mode;
                let a_mode = ci.stages[1].mode;
                let b_mode = ci.stages[2].mode;
                let mut rename_a = false;
                let mut rename_b = false;
                if is_reg(a_mode) {
                    rename_a = true;
                } else if is_reg(b_mode) {
                    rename_b = true;
                } else {
                    rename_a = true;
                    rename_b = true;
                }
                let a_path = if rename_a {
                    Some(self.unique_path(&path, &self.branch1))
                } else {
                    None
                };
                let b_path = if rename_b {
                    Some(self.unique_path(&path, &self.branch2))
                } else {
                    None
                };
                let text = if rename_a && rename_b {
                    message([
                        &"CONFLICT (distinct types): " as _,
                        &path as _,
                        &" had different types on each side; renamed both of them so each can be recorded somewhere." as _,
                    ])
                } else {
                    let renamed = if rename_a {
                        a_path.as_deref().unwrap_or(&path)
                    } else {
                        b_path.as_deref().unwrap_or(&path)
                    };
                    let _ = renamed;
                    message([
                        &"CONFLICT (distinct types): " as _,
                        &path as _,
                        &" had different types on each side; renamed one of them so each can be recorded somewhere." as _,
                    ])
                };
                let mut msg_paths: Vec<&[u8]> = vec![path.as_slice()];
                if let Some(a) = &a_path {
                    msg_paths.push(a.as_slice());
                }
                if let Some(b) = &b_path {
                    msg_paths.push(b.as_slice());
                }
                self.path_msg(MessageKind::DistinctModes, &msg_paths, text);
                ci.merged.clean = false;
                let mut new_ci = ci.clone();
                new_ci.merged.result.mode = ci.stages[2].mode;
                new_ci.merged.result.oid = ci.stages[2].oid;
                new_ci.stages[1] = Version::absent(hash);
                new_ci.filemask = 5;
                if (b_mode & S_IFMT) != (o_mode & S_IFMT) {
                    new_ci.stages[0] = Version::absent(hash);
                    new_ci.filemask = 4;
                }
                ci.merged.result.mode = ci.stages[1].mode;
                ci.merged.result.oid = ci.stages[1].oid;
                ci.stages[2] = Version::absent(hash);
                ci.filemask = 3;
                if (a_mode & S_IFMT) != (o_mode & S_IFMT) {
                    ci.stages[0] = Version::absent(hash);
                    ci.filemask = 2;
                }
                let b_key = if rename_b {
                    b_path.clone().unwrap_or_else(|| path.clone())
                } else {
                    path.clone()
                };
                self.paths.insert(b_key.clone(), new_ci.clone());
                if rename_a && rename_b {
                    self.paths.remove(&path);
                }
                self.conflicted.insert(b_key.clone(), new_ci.clone());
                self.record_entry_for_tree(meta, &b_key, &new_ci.merged);
                if let Some(a) = a_path {
                    path = a;
                }
            }
        } else if ci.filemask >= 6 {
            let record_object = !self.settings.mergeability_only || self.call_depth > 0;
            let mut merged_file = Version::absent(hash);
            let clean_merge = match self.handle_content_merge(
                &path,
                &ci.stages[0],
                &ci.stages[1],
                &ci.stages[2],
                &ci.pathnames,
                self.call_depth * 2,
                record_object,
                &mut merged_file,
            )? {
                ContentResult::Clean => true,
                ContentResult::Conflict => false,
                ContentResult::Failed => return Ok(None),
            };
            ci.merged.clean = clean_merge && !ci.df_conflict && !ci.path_conflict;
            ci.merged.result = merged_file;
            ci.merged.is_null = merged_file.mode == 0;
            if clean_merge && ci.df_conflict {
                ci.filemask = 1u8 << df_file_index;
                ci.stages[df_file_index] = merged_file;
            }
            if !clean_merge {
                let reason: &[u8] = if ci.filemask == 6 {
                    b"add/add"
                } else if is_gitlink(merged_file.mode) {
                    b"submodule"
                } else {
                    b"content"
                };
                let text = message([
                    &"CONFLICT (" as _,
                    &reason as _,
                    &"): Merge conflict in " as _,
                    &path as _,
                ]);
                self.path_msg(MessageKind::ContentConflict, &[&path], text);
            }
        } else if ci.filemask == 3 || ci.filemask == 5 {
            let side = if ci.filemask == 5 { 2 } else { 1 };
            let index = if self.call_depth > 0 { 0 } else { side };
            ci.merged.result = ci.stages[index];
            ci.merged.clean = false;
            let unchanged = self.settings.renormalize
                && self.blob_unchanged(&path, &ci.stages[0], &ci.stages[side])?;
            if unchanged {
                if !ci.path_conflict {
                    ci.merged.is_null = true;
                    ci.merged.clean = true;
                    ci.df_conflict = false;
                }
            } else if !(ci.path_conflict && ci.stages[0].oid == ci.stages[side].oid) {
                let modify_branch = if side == 1 { self.branch1.clone() } else { self.branch2.clone() };
                let delete_branch = if side == 1 { self.branch2.clone() } else { self.branch1.clone() };
                let text = message([
                    &"CONFLICT (modify/delete): " as _,
                    &path as _,
                    &" deleted in " as _,
                    &delete_branch as _,
                    &" and modified in " as _,
                    &modify_branch as _,
                    &".  Version " as _,
                    &modify_branch as _,
                    &" of " as _,
                    &path as _,
                    &" left in tree." as _,
                ]);
                self.path_msg(MessageKind::ModifyDelete, &[&path], text);
            }
        } else if ci.filemask == 2 || ci.filemask == 4 {
            let side = if ci.filemask == 4 { 2 } else { 1 };
            ci.merged.result = ci.stages[side];
            ci.merged.clean = !ci.df_conflict && !ci.path_conflict;
        } else if ci.filemask == 1 {
            ci.merged.is_null = true;
            ci.merged.result = Version::absent(hash);
            ci.merged.clean = !ci.path_conflict;
        }
        if !ci.merged.clean {
            self.conflicted.insert(path.clone(), ci.clone());
        }
        self.record_entry_for_tree(meta, &path, &ci.merged);
        let clean = ci.merged.clean;
        self.paths.insert(path.clone(), ci);
        Ok(Some((path, clean)))
    }
}

impl<'a> MergeState<'a> {
    /// Fetches every missing blob a content merge will read, in one request. Upstream
    /// `prefetch_for_content_merges`.
    fn prefetch_for_content_merges(&self, keys: &[Vec<u8>]) -> Result<()> {
        if !self.odb.has_promisor_remote() {
            return Ok(());
        }
        let mut to_fetch = Vec::new();
        for path in keys.iter().rev() {
            let Some(ci) = self.paths.get(path) else { continue };
            if ci.merged.clean
                || ci.match_mask != 0
                || ci.filemask < 6
                || !is_reg(ci.stages[1].mode)
                || !is_reg(ci.stages[2].mode)
                || ci.stages[1].oid == ci.stages[2].oid
            {
                continue;
            }
            if ci.filemask == 7
                && is_reg(ci.stages[0].mode)
                && (ci.stages[0].oid == ci.stages[1].oid || ci.stages[0].oid == ci.stages[2].oid)
            {
                continue;
            }
            for index in 0..3 {
                let side_mask = 1u8 << index;
                let version = &ci.stages[index];
                if ci.filemask & side_mask == 0 || !is_reg(version.mode) {
                    continue;
                }
                if !matches!(self.odb.info_without_lazy_fetch(&version.oid), Ok(Some(_))) {
                    to_fetch.push(version.oid);
                }
            }
        }
        if !to_fetch.is_empty() {
            self.odb.fetch_promised(&to_fetch)?;
        }
        Ok(())
    }

    fn process_entries(&mut self) -> Result<Option<Oid>> {
        if self.paths.is_empty() {
            return Ok(Some(empty_tree(self.odb)?));
        }
        let mut keys: Vec<Vec<u8>> = self.paths.keys().cloned().collect();
        keys.sort_by(|a, b| cmp_dirs_next_to_children(a, b));
        let record_tree = !self.settings.mergeability_only || self.call_depth > 0;
        if self.settings.renormalize {
            self.initialize_attr_index()?;
        }
        self.prefetch_for_content_merges(&keys)?;
        let mut meta = DirMetadata::default();
        for path in keys.into_iter().rev() {
            let Some(info) = self.paths.get(&path) else { continue };
            let dir_name = info.merged.directory_name.clone();
            self.write_completed_directory(&dir_name, &mut meta, record_tree)?;
            let Some(entry) = self.paths.remove(&path) else { continue };
            if entry.merged.clean {
                self.record_entry_for_tree(&mut meta, &path, &entry.merged);
                self.paths.insert(path, entry);
            } else {
                let Some((_final_path, clean)) = self.process_entry(path, entry, &mut meta)? else {
                    return Ok(None);
                };
                if !clean && self.settings.mergeability_only && self.call_depth == 0 {
                    return Ok(None);
                }
            }
        }
        if record_tree {
            let oid = self.write_tree_object(&mut meta.versions)?;
            Ok(Some(oid))
        } else {
            Ok(None)
        }
    }
}

impl<'a> Runner<'a> {
    fn get_merge_parent(&self, names: &ObjectNames<'_>, name: &[u8]) -> Result<Oid> {
        let oid = match names.resolve(
            name,
            &NameOptions { hint: Hint::Any, quiet: true, ..NameOptions::default() },
        )? {
            Answer::Found(named) => named.oid,
            _ => return Err(super::unknown_ref(self.odb, name, "merge-tree")),
        };
        match self.odb.read_peeled(&oid, ObjectKind::Commit)? {
            Some((commit, _)) => Ok(commit),
            None => Err(super::unknown_ref(self.odb, name, "merge-tree")),
        }
    }

    pub(super) fn nonrecursive(
        &self,
        base_tree: Oid,
        side1_tree: Oid,
        side2_tree: Oid,
        branch1: Vec<u8>,
        branch2: Vec<u8>,
        ancestor: Vec<u8>,
        call_depth: usize,
    ) -> Result<CoreOutcome> {
        let (base_tree, side2_tree) = match self.subtree_shift.as_deref() {
            Some(prefix) if prefix.is_empty() => (
                match_trees::shift_tree(self.odb, self.writer, &side1_tree, &base_tree, 0)?,
                match_trees::shift_tree(self.odb, self.writer, &side1_tree, &side2_tree, 0)?,
            ),
            Some(prefix) => (
                match_trees::shift_tree_by(self.odb, self.writer, &side1_tree, &base_tree, prefix)?,
                match_trees::shift_tree_by(self.odb, self.writer, &side1_tree, &side2_tree, prefix)?,
            ),
            None => (base_tree, side2_tree),
        };
        let repo_id = crate::trace2::enabled().then(|| crate::trace2::RepositoryId::of(self.repository));
        let mut state = MergeState::new(
            self,
            base_tree,
            [side1_tree, side2_tree],
            branch1.clone(),
            branch2.clone(),
            ancestor.clone(),
            call_depth,
        )?;
        let collect = crate::trace2::Region::new("merge", "collect_merge_info", repo_id);
        crate::trace2::region_enter(&collect);
        state.collect_merge_info(base_tree, side1_tree, side2_tree)?;
        crate::trace2::region_leave(&collect);
        if state.settings.detect_renames {
            let before = count_tree_level(self.odb, Some(base_tree), Some(side1_tree), Some(side2_tree), 0)?;
            let after = state.paths.len();
            if before > 0
                && after / before >= 3
                && (!state.relevant_sources[0].is_empty() || !state.relevant_sources[1].is_empty())
            {
                let reset = crate::trace2::Region::new("merge", "reset_maps", repo_id);
                crate::trace2::region_enter(&reset);
                state = MergeState::new(
                    self,
                    base_tree,
                    [side1_tree, side2_tree],
                    branch1,
                    branch2,
                    ancestor,
                    call_depth,
                )?;
                crate::trace2::region_leave(&reset);
                let collect = crate::trace2::Region::new("merge", "collect_merge_info", repo_id);
                crate::trace2::region_enter(&collect);
                state.collect_merge_info(base_tree, side1_tree, side2_tree)?;
                crate::trace2::region_leave(&collect);
            }
        }
        let renames = crate::trace2::Region::new("merge", "renames", repo_id);
        crate::trace2::region_enter(&renames);
        let mut clean = if state.failed { false } else { state.detect_and_process_renames()? };
        crate::trace2::region_leave(&renames);
        let process = crate::trace2::Region::new("merge", "process_entries", repo_id);
        crate::trace2::region_enter(&process);
        let tree = if state.failed { None } else { state.process_entries()? };
        crate::trace2::region_leave(&process);
        let failed = state.failed;
        if failed || !state.conflicted.is_empty() {
            clean = false;
        }
        let mut messages = Vec::new();
        for (_, list) in std::mem::take(&mut state.conflicts) {
            messages.extend(list);
        }
        let conflicted_submodules = std::mem::take(&mut state.conflicted_submodules);
        let mut conflicted_files = Vec::new();
        for (path, info) in &state.conflicted {
            for stage_index in 0..3 {
                if info.filemask & (1 << stage_index) == 0 {
                    continue;
                }
                let version = info.stages[stage_index];
                conflicted_files.push(ConflictFile {
                    path: path.clone(),
                    mode: Mode::from_bits(version.mode),
                    oid: version.oid,
                    stage: (stage_index + 1) as u8,
                });
            }
        }
        Ok(CoreOutcome {
            clean,
            failed,
            tree,
            conflicted_files,
            messages,
            conflicted_submodules,
        })
    }

    fn virtual_merge_base(&self, directory: &Path, bases: &[Oid], call_depth: usize) -> Result<Oid> {
        let mut merged_tree = super::tree_of_commit(self.odb, &bases[0])?;
        let mut processed: Vec<Oid> = vec![bases[0]];
        for &next in &bases[1..] {
            // The virtual merge commit's parents are every processed base; its merge bases
            // with `next` are those of `next` against that union.
            let inner = if processed.len() == 1 {
                super::merge_bases(
                    self.repository,
                    self.environment,
                    directory,
                    self.odb,
                    processed[0],
                    next,
                )?
            } else {
                let mut walk = Walk::new(self.odb, self.repository, self.environment, directory);
                walk.merge_bases_many(next, &processed)?
            };
            let inner: Vec<Oid> = inner.into_iter().rev().collect();
            let (inner_tree, inner_ancestor) = match inner.len() {
                0 => (super::empty_tree(self.odb)?, b"empty tree".to_vec()),
                1 => {
                    let hex = inner[0].to_string();
                    let digits = self.odb.unique_digits(&inner[0], crate::diff::DEFAULT_ABBREV)?;
                    (super::tree_of_commit(self.odb, &inner[0])?, hex.into_bytes()[..digits].to_vec())
                }
                _ => (
                    self.virtual_merge_base(directory, &inner, call_depth + 1)?,
                    b"merged common ancestors".to_vec(),
                ),
            };
            let left_tree = merged_tree;
            let right_tree = super::tree_of_commit(self.odb, &next)?;
            let outcome = self.nonrecursive(
                inner_tree,
                left_tree,
                right_tree,
                b"Temporary merge branch 1".to_vec(),
                b"Temporary merge branch 2".to_vec(),
                inner_ancestor,
                call_depth,
            )?;
            if outcome.failed {
                return Err(Error::fatal("failure to merge"));
            }
            merged_tree = outcome.tree.ok_or_else(|| Error::fatal("failure to merge"))?;
            processed.push(next);
        }
        Ok(merged_tree)
    }

    pub fn run(
        &mut self,
        repository: &Repository,
        environment: &Environment,
        directory: &Path,
        names: &ObjectNames<'_>,
        merge_base: Option<&[u8]>,
        branch1: &[u8],
        branch2: &[u8],
        allow_unrelated: bool,
    ) -> Result<MergeOutput> {
        if let Some(spec) = merge_base {
            let base_tree = super::resolve_treeish(names, self.odb, spec, "tree")?;
            let side1_tree = super::resolve_treeish(names, self.odb, branch1, "tree")?;
            let side2_tree = super::resolve_treeish(names, self.odb, branch2, "tree")?;
            let outcome = self.nonrecursive(
                base_tree,
                side1_tree,
                side2_tree,
                branch1.to_vec(),
                branch2.to_vec(),
                spec.to_vec(),
                0,
            )?;
            return Ok(MergeOutput {
                clean: outcome.clean,
                failed: outcome.failed,
                tree: outcome.tree,
                conflicted_files: outcome.conflicted_files,
                messages: outcome.messages,
                conflicted_submodules: outcome.conflicted_submodules,
            });
        }
        let parent1 = self.get_merge_parent(names, branch1)?;
        let parent2 = self.get_merge_parent(names, branch2)?;
        let mut bases =
            super::merge_bases(repository, environment, directory, self.odb, parent1, parent2)?;
        if bases.is_empty() && !allow_unrelated {
            return Err(Error::fatal("refusing to merge unrelated histories"));
        }
        bases.reverse();
        let side1_tree = super::tree_of_commit(self.odb, &parent1)?;
        let side2_tree = super::tree_of_commit(self.odb, &parent2)?;
        let (base_tree, ancestor) = if bases.is_empty() {
            (empty_tree(self.odb)?, b"empty tree".to_vec())
        } else if bases.len() == 1 {
            let oid = bases[0];
            let hex = oid.to_string();
            let digits = self.odb.unique_digits(&oid, crate::diff::DEFAULT_ABBREV)?;
            let short = hex.as_bytes()[..digits].to_vec();
            (super::tree_of_commit(self.odb, &oid)?, short)
        } else {
            (self.virtual_merge_base(directory, &bases, 1)?, b"merged common ancestors".to_vec())
        };
        let outcome = self.nonrecursive(
            base_tree,
            side1_tree,
            side2_tree,
            branch1.to_vec(),
            branch2.to_vec(),
            ancestor,
            0,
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
}
