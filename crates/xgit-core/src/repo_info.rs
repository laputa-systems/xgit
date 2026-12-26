//! `git repo info` and `git repo structure`. Upstream `builtin/repo.c`.

use std::collections::HashSet;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::environment::Environment;
use crate::index::Index;
use crate::object::ObjectKind;
use crate::odb::{Notices, Odb, ReadError, Tag};
use crate::oid::{HashKind, Oid};
use crate::path::relative_path;
use crate::refs::Refs;
use crate::revwalk::Revision;
use crate::repository::{Discovery, Repository};
use crate::tree::{self, Mode};
use crate::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Table,
    Lines,
    Nul,
}

/// One key of `git repo info`, with the value it reports. Keys are in the order upstream
/// prints them for `--all`, which is lexicographical.
pub struct InfoField {
    pub key: &'static str,
    get: fn(&Repository, &Environment, &Path) -> Vec<u8>,
}

impl InfoField {
    pub fn value(&self, repository: &Repository, environment: &Environment, directory: &Path) -> Vec<u8> {
        (self.get)(repository, environment, directory)
    }
}

pub const INFO_FIELDS: &[InfoField] = &[
    InfoField { key: "layout.bare", get: layout_bare },
    InfoField { key: "layout.shallow", get: layout_shallow },
    InfoField { key: "object.format", get: object_format },
    InfoField { key: "objects.storageFormat", get: objects_storage_format },
    InfoField { key: "path.commondir.absolute", get: commondir_absolute },
    InfoField { key: "path.commondir.relative", get: commondir_relative },
    InfoField { key: "path.gitdir.absolute", get: gitdir_absolute },
    InfoField { key: "path.gitdir.relative", get: gitdir_relative },
    InfoField { key: "path.index.absolute", get: index_absolute },
    InfoField { key: "path.index.relative", get: index_relative },
    InfoField { key: "path.prefix", get: path_prefix },
    InfoField { key: "path.superprojectworkingtree.absolute", get: superproject_absolute },
    InfoField { key: "path.superprojectworkingtree.relative", get: superproject_relative },
    InfoField { key: "path.workingtree.absolute", get: workingtree_absolute },
    InfoField { key: "path.workingtree.relative", get: workingtree_relative },
    InfoField { key: "references.storageFormat", get: references_storage_format },
];

pub fn find_info_field(key: &[u8]) -> Option<&'static InfoField> {
    INFO_FIELDS
        .binary_search_by(|field| field.key.as_bytes().cmp(key))
        .ok()
        .map(|at| &INFO_FIELDS[at])
}

/// Appends one key and value in an `info` output format. Upstream `print_field`.
pub fn append_info_field(key: &[u8], value: &[u8], format: Format, out: &mut Vec<u8>) {
    match format {
        Format::Lines => {
            out.extend_from_slice(key);
            out.push(b'=');
            crate::quote::quote_c_style(value, false, out);
            out.push(b'\n');
        }
        Format::Nul => {
            out.extend_from_slice(key);
            out.push(b'\n');
            out.extend_from_slice(value);
            out.push(0);
        }
        Format::Table => {}
    }
}

/// Appends the keys of `--keys` in the given format. Never called for `table`.
pub fn append_info_keys(format: Format, out: &mut Vec<u8>) {
    let separator = match format {
        Format::Nul => 0,
        _ => b'\n',
    };
    for field in INFO_FIELDS {
        out.extend_from_slice(field.key.as_bytes());
        out.push(separator);
    }
}

fn bool_bytes(value: bool) -> Vec<u8> {
    if value { b"true".to_vec() } else { b"false".to_vec() }
}

fn bytes(path: &Path) -> Vec<u8> {
    path.as_os_str().as_bytes().to_vec()
}

/// Upstream `strbuf_realpath_forgiving` with missing trailing components allowed.
fn canonical_forgiving(path: &Path) -> PathBuf {
    if let Ok(resolved) = fs::canonicalize(path) {
        return resolved;
    }
    let joined;
    let path = if path.is_absolute() {
        path
    } else {
        joined = std::env::current_dir().unwrap_or_default().join(path);
        &joined
    };
    let mut resolved = PathBuf::from("/");
    for component in path.components() {
        match component {
            std::path::Component::RootDir => {}
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                resolved.pop();
            }
            std::path::Component::Normal(name) => {
                resolved.push(name);
                if let Ok(real) = fs::canonicalize(&resolved) {
                    resolved = real;
                }
            }
            std::path::Component::Prefix(_) => {}
        }
    }
    resolved
}

fn canonical_bytes(path: &Path) -> Vec<u8> {
    bytes(&canonical_forgiving(path))
}

/// Upstream `format_path` with `PATH_FORMAT_RELATIVE`: paths are relative to the current
/// directory, which is what upstream's canonicalized prefix resolves to.
fn relative_bytes(path: &Path, directory: &Path) -> Vec<u8> {
    let target = if path.is_absolute() { path.to_path_buf() } else { canonical_forgiving(path) };
    let cwd = canonical_forgiving(directory);
    relative_path(&bytes(&target), &bytes(&cwd))
}

fn layout_bare(repository: &Repository, _: &Environment, _: &Path) -> Vec<u8> {
    bool_bytes(repository.is_bare())
}

fn layout_shallow(repository: &Repository, environment: &Environment, directory: &Path) -> Vec<u8> {
    let path = match environment.get("GIT_SHALLOW_FILE") {
        Some(value) => {
            if value.is_empty() {
                return bool_bytes(false);
            }
            directory.join(value)
        }
        None => repository.common_dir.join("shallow"),
    };
    bool_bytes(fs::File::open(path).is_ok())
}

fn object_format(repository: &Repository, _: &Environment, _: &Path) -> Vec<u8> {
    repository.format.hash.name().as_bytes().to_vec()
}

fn objects_storage_format(repository: &Repository, _: &Environment, _: &Path) -> Vec<u8> {
    let mut out = b"files".to_vec();
    if let Some(location) = &repository.format.object_location {
        out.extend_from_slice(b"://");
        out.extend_from_slice(location.as_os_str().as_bytes());
    }
    out
}

fn commondir_absolute(repository: &Repository, _: &Environment, _: &Path) -> Vec<u8> {
    canonical_bytes(&repository.common_dir)
}

fn commondir_relative(repository: &Repository, _: &Environment, directory: &Path) -> Vec<u8> {
    relative_bytes(&repository.common_dir, directory)
}

fn gitdir_absolute(repository: &Repository, _: &Environment, _: &Path) -> Vec<u8> {
    canonical_bytes(&repository.git_dir)
}

fn gitdir_relative(repository: &Repository, _: &Environment, directory: &Path) -> Vec<u8> {
    relative_bytes(&repository.git_dir, directory)
}

fn index_path(repository: &Repository, environment: &Environment, directory: &Path) -> PathBuf {
    Index::path(repository, environment, directory)
}

fn index_absolute(repository: &Repository, environment: &Environment, directory: &Path) -> Vec<u8> {
    canonical_bytes(&index_path(repository, environment, directory))
}

fn index_relative(repository: &Repository, environment: &Environment, directory: &Path) -> Vec<u8> {
    relative_bytes(&index_path(repository, environment, directory), directory)
}

fn path_prefix(repository: &Repository, _: &Environment, directory: &Path) -> Vec<u8> {
    repository.prefix(directory).map_or_else(Vec::new, |prefix| prefix.as_bytes().to_vec())
}

const SUBMODULE_ENVIRONMENT: &[&str] = &[
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

/// Upstream `get_superproject_working_tree`: the working tree of the superproject whose index
/// has this repository's worktree as a gitlink, if there is one.
fn superproject_working_tree(
    repository: &Repository,
    environment: &Environment,
    _directory: &Path,
) -> Option<Vec<u8>> {
    let worktree = repository.work_tree.as_deref()?;
    let target = fs::canonicalize(worktree).ok()?;
    let target_bytes = bytes(&target);
    let one_up = fs::canonicalize(target.join("..")).ok()?;
    let subpath = relative_path(&target_bytes, &bytes(&one_up));

    let mut clean = environment.clone();
    for name in SUBMODULE_ENVIRONMENT {
        clean.remove(name);
    }
    let Discovery::Found(parent) = Repository::discover(&clean, &one_up).ok()? else { return None };
    let parent_prefix = parent.prefix(&one_up)?;
    let mut full = parent_prefix.as_bytes().to_vec();
    full.extend_from_slice(&subpath);

    let index_file = Index::path(&parent, &clean, &one_up);
    let notices = Notices::default();
    let index = Index::read(&index_file, parent.format.hash, &notices).ok()?;
    let entry = index.entries().iter().find(|entry| entry.path == full)?;
    if entry.mode != Mode::GITLINK {
        return None;
    }
    if !target_bytes.ends_with(&full) || full.len() > target_bytes.len() {
        return None;
    }
    let super_tree = Path::new(std::ffi::OsStr::from_bytes(
        &target_bytes[..target_bytes.len() - full.len()],
    ));
    Some(canonical_bytes(super_tree))
}

fn superproject_absolute(repository: &Repository, environment: &Environment, directory: &Path) -> Vec<u8> {
    superproject_working_tree(repository, environment, directory).unwrap_or_default()
}

fn superproject_relative(repository: &Repository, environment: &Environment, directory: &Path) -> Vec<u8> {
    let Some(tree) = superproject_working_tree(repository, environment, directory) else {
        return Vec::new();
    };
    let cwd = canonical_forgiving(directory);
    relative_path(&tree, &bytes(&cwd))
}

fn workingtree_absolute(repository: &Repository, _: &Environment, _: &Path) -> Vec<u8> {
    repository.work_tree.as_deref().map_or_else(Vec::new, canonical_bytes)
}

fn workingtree_relative(repository: &Repository, _: &Environment, directory: &Path) -> Vec<u8> {
    repository
        .work_tree
        .as_deref()
        .map_or_else(Vec::new, |tree| relative_bytes(tree, directory))
}

fn references_storage_format(repository: &Repository, _: &Environment, _: &Path) -> Vec<u8> {
    repository.format.refs.name().as_bytes().to_vec()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RefCounts {
    pub branches: u64,
    pub tags: u64,
    pub remotes: u64,
    pub others: u64,
}

impl RefCounts {
    pub fn total(&self) -> u64 {
        self.branches + self.tags + self.remotes + self.others
    }
}

pub struct PendingRefs {
    pub counts: RefCounts,
    pub targets: Vec<Oid>,
}

/// Counts every ref under `refs/`, with the object each one leads to. Upstream
/// `structure_count_references`.
pub fn count_references(refs: &Refs, update: &mut dyn FnMut(u64)) -> Result<PendingRefs> {
    let mut counts = RefCounts::default();
    let mut targets = Vec::new();
    for reference in refs.list(b"refs/")? {
        if reference.name.starts_with(b"refs/heads/") {
            counts.branches += 1;
        } else if reference.name.starts_with(b"refs/remotes/") {
            counts.remotes += 1;
        } else if reference.name.starts_with(b"refs/tags/") {
            counts.tags += 1;
        } else {
            counts.others += 1;
        }
        targets.push(reference.oid);
        update(counts.total());
    }
    Ok(PendingRefs { counts, targets })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObjectData {
    pub oid: Oid,
    pub value: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ObjectValues {
    pub commits: u64,
    pub trees: u64,
    pub blobs: u64,
    pub tags: u64,
}

impl ObjectValues {
    pub fn total(&self) -> u64 {
        self.commits + self.trees + self.blobs + self.tags
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LargestObjects {
    pub commit_size: ObjectData,
    pub tree_size: ObjectData,
    pub blob_size: ObjectData,
    pub tag_size: ObjectData,
    pub parent_count: ObjectData,
    pub tree_entries: ObjectData,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObjectStats {
    pub type_counts: ObjectValues,
    pub inflated_sizes: ObjectValues,
    pub disk_sizes: ObjectValues,
    pub largest: LargestObjects,
}

impl ObjectStats {
    fn new(hash: HashKind) -> Self {
        let null = ObjectData { oid: Oid::null(hash), value: 0 };
        Self {
            type_counts: ObjectValues::default(),
            inflated_sizes: ObjectValues::default(),
            disk_sizes: ObjectValues::default(),
            largest: LargestObjects {
                commit_size: null,
                tree_size: null,
                blob_size: null,
                tag_size: null,
                parent_count: null,
                tree_entries: null,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Structure {
    pub refs: RefCounts,
    pub objects: ObjectStats,
}

fn check_largest(data: &mut ObjectData, oid: &Oid, value: u64) {
    if value > data.value || data.oid.is_null() {
        data.oid = *oid;
        data.value = value;
    }
}

fn read_error(error: ReadError) -> Error {
    match error {
        ReadError::Corrupt(text) => Error::Fatal(text),
        ReadError::Failed(error) => error,
    }
}

/// The inflated and on-disk sizes of an object, as `odb_read_object_info_extended` reports.
fn object_sizes(odb: &Odb, oid: &Oid) -> Result<Option<(u64, u64)>> {
    let info = match odb.info(oid) {
        Ok(Some(info)) => info,
        Ok(None) => return Ok(None),
        Err(error) => return Err(read_error(error)),
    };
    let disk = match odb.storage(oid) {
        Ok(Some(storage)) => storage.size,
        Ok(None) => 0,
        Err(error) => return Err(read_error(error)),
    };
    Ok(Some((info.size, disk)))
}

fn disk_size(odb: &Odb, oid: &Oid) -> Result<u64> {
    match odb.storage(oid) {
        Ok(Some(storage)) => Ok(storage.size),
        Ok(None) => Ok(0),
        Err(error) => Err(read_error(error)),
    }
}

enum Visit {
    Tree(Oid),
    Blob(Oid),
}

fn count_blob(odb: &Odb, stats: &mut ObjectStats, oid: &Oid) -> Result<()> {
    let Some((inflated, disk)) = object_sizes(odb, oid)? else { return Ok(()) };
    stats.type_counts.blobs += 1;
    stats.inflated_sizes.blobs += inflated;
    stats.disk_sizes.blobs += disk;
    check_largest(&mut stats.largest.blob_size, oid, inflated);
    Ok(())
}

/// Counts every object reachable from the refs, with sizes and largest-object statistics.
/// Upstream `walk_objects_by_path` with `count_objects`.
pub fn count_objects(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    odb: &Odb,
    refs: &Refs,
    pending: &PendingRefs,
    update: &mut dyn FnMut(u64),
) -> Result<ObjectStats> {
    let hash = repository.format.hash;
    let mut stats = ObjectStats::new(hash);
    let mut revision = Revision::new(odb, repository, environment, directory, refs, &repository.config);
    revision.add_all_refs(0)?;
    revision.prepare()?;

    let mut seen: HashSet<Oid> = HashSet::new();
    let mut root_trees: Vec<Oid> = Vec::new();
    let mut commits = 0u64;
    while let Some(commit) = revision.next_commit()? {
        if let Some((inflated, disk)) = object_sizes(odb, &commit.oid)? {
            stats.type_counts.commits += 1;
            stats.inflated_sizes.commits += inflated;
            stats.disk_sizes.commits += disk;
            commits += 1;
            check_largest(&mut stats.largest.commit_size, &commit.oid, inflated);
            check_largest(&mut stats.largest.parent_count, &commit.oid, commit.parents.len() as u64);
        }
        if seen.insert(commit.tree) {
            root_trees.push(commit.tree);
        }
    }
    if commits > 0 {
        update(stats.type_counts.total());
    }

    let mut tag_oids: Vec<Oid> = Vec::new();
    let mut tagged_blobs: Vec<Oid> = Vec::new();
    let mut tagged_trees: Vec<Oid> = Vec::new();
    for start in &pending.targets {
        let mut oid = *start;
        let mut kind = match odb.info(&oid) {
            Ok(Some(info)) => info.kind,
            Ok(None) => continue,
            Err(error) => return Err(read_error(error)),
        };
        let mut skip = false;
        while kind == ObjectKind::Tag {
            if !seen.insert(oid) {
                skip = true;
                break;
            }
            tag_oids.push(oid);
            let object = match odb.read(&oid) {
                Ok(Some(object)) => object,
                Ok(None) => break,
                Err(error) => return Err(read_error(error)),
            };
            let Some(tag) = Tag::parse(&oid, &object.data)? else {
                return Err(Error::Fatal(format!("bogus tag object {oid}").into_bytes()));
            };
            oid = tag.target;
            kind = tag.kind;
        }
        if skip || kind == ObjectKind::Commit {
            continue;
        }
        if !seen.insert(oid) {
            continue;
        }
        match kind {
            ObjectKind::Tree => tagged_trees.push(oid),
            ObjectKind::Blob => tagged_blobs.push(oid),
            _ => {}
        }
    }

    if !tag_oids.is_empty() {
        for oid in &tag_oids {
            if let Some((inflated, disk)) = object_sizes(odb, oid)? {
                stats.type_counts.tags += 1;
                stats.inflated_sizes.tags += inflated;
                stats.disk_sizes.tags += disk;
                check_largest(&mut stats.largest.tag_size, oid, inflated);
            }
        }
        update(stats.type_counts.total());
    }
    for oid in &tagged_blobs {
        count_blob(odb, &mut stats, oid)?;
        update(stats.type_counts.total());
    }
    root_trees.extend(tagged_trees);

    let mut stack: Vec<Visit> = root_trees.iter().rev().map(|oid| Visit::Tree(*oid)).collect();
    while let Some(visit) = stack.pop() {
        let oid = match visit {
            Visit::Blob(oid) => {
                count_blob(odb, &mut stats, &oid)?;
                update(stats.type_counts.total());
                continue;
            }
            Visit::Tree(oid) => oid,
        };
        let object = match odb.read(&oid) {
            Ok(Some(object)) => object,
            Ok(None) => continue,
            Err(error) => return Err(read_error(error)),
        };
        let inflated = object.data.len() as u64;
        let disk = disk_size(odb, &oid)?;
        let mut entries = 0u64;
        let mut children: Vec<Visit> = Vec::new();
        for entry in tree::entries(&object.data, hash) {
            let entry = entry?;
            entries += 1;
            if entry.mode == Mode::GITLINK {
                continue;
            }
            if !seen.insert(entry.oid) {
                continue;
            }
            if entry.mode.is_directory() {
                children.push(Visit::Tree(entry.oid));
            } else {
                children.push(Visit::Blob(entry.oid));
            }
        }
        stats.type_counts.trees += 1;
        stats.inflated_sizes.trees += inflated;
        stats.disk_sizes.trees += disk;
        check_largest(&mut stats.largest.tree_size, &oid, inflated);
        check_largest(&mut stats.largest.tree_entries, &oid, entries);
        stack.extend(children.into_iter().rev());
        update(stats.type_counts.total());
    }
    Ok(stats)
}

fn push_key_value(out: &mut Vec<u8>, key: &str, key_delim: u8, value: u64, value_delim: u8) {
    out.extend_from_slice(key.as_bytes());
    out.push(key_delim);
    out.extend_from_slice(value.to_string().as_bytes());
    out.push(value_delim);
}

fn push_object_values(out: &mut Vec<u8>, key: &str, key_delim: u8, data: &ObjectData, value_delim: u8) {
    push_key_value(out, key, key_delim, data.value, value_delim);
    out.extend_from_slice(key.as_bytes());
    out.extend_from_slice(b"_oid");
    out.push(key_delim);
    out.extend_from_slice(data.oid.to_string().as_bytes());
    out.push(value_delim);
}

fn structure_lines(stats: &Structure, key_delim: u8, value_delim: u8) -> Vec<u8> {
    let mut out = Vec::new();
    let refs = &stats.refs;
    let objects = &stats.objects;
    push_key_value(&mut out, "references.branches.count", key_delim, refs.branches, value_delim);
    push_key_value(&mut out, "references.tags.count", key_delim, refs.tags, value_delim);
    push_key_value(&mut out, "references.remotes.count", key_delim, refs.remotes, value_delim);
    push_key_value(&mut out, "references.others.count", key_delim, refs.others, value_delim);
    push_key_value(&mut out, "objects.commits.count", key_delim, objects.type_counts.commits, value_delim);
    push_key_value(&mut out, "objects.trees.count", key_delim, objects.type_counts.trees, value_delim);
    push_key_value(&mut out, "objects.blobs.count", key_delim, objects.type_counts.blobs, value_delim);
    push_key_value(&mut out, "objects.tags.count", key_delim, objects.type_counts.tags, value_delim);
    push_key_value(&mut out, "objects.commits.inflated_size", key_delim, objects.inflated_sizes.commits, value_delim);
    push_key_value(&mut out, "objects.trees.inflated_size", key_delim, objects.inflated_sizes.trees, value_delim);
    push_key_value(&mut out, "objects.blobs.inflated_size", key_delim, objects.inflated_sizes.blobs, value_delim);
    push_key_value(&mut out, "objects.tags.inflated_size", key_delim, objects.inflated_sizes.tags, value_delim);
    push_key_value(&mut out, "objects.commits.disk_size", key_delim, objects.disk_sizes.commits, value_delim);
    push_key_value(&mut out, "objects.trees.disk_size", key_delim, objects.disk_sizes.trees, value_delim);
    push_key_value(&mut out, "objects.blobs.disk_size", key_delim, objects.disk_sizes.blobs, value_delim);
    push_key_value(&mut out, "objects.tags.disk_size", key_delim, objects.disk_sizes.tags, value_delim);
    let largest = &objects.largest;
    for (key, data) in [
        ("objects.commits.max_size", &largest.commit_size),
        ("objects.trees.max_size", &largest.tree_size),
        ("objects.blobs.max_size", &largest.blob_size),
        ("objects.tags.max_size", &largest.tag_size),
    ] {
        push_object_values(&mut out, key, key_delim, data, value_delim);
    }
    push_object_values(&mut out, "objects.commits.max_parents", key_delim, &largest.parent_count, value_delim);
    push_object_values(&mut out, "objects.trees.max_entries", key_delim, &largest.tree_entries, value_delim);
    out
}

fn humanise_count(count: u64) -> (String, Option<&'static str>) {
    if count >= 1_000_000_000 {
        let x = count + 5_000_000;
        (format!("{}.{:02}", x / 1_000_000_000, (x % 1_000_000_000) / 10_000_000), Some("G"))
    } else if count >= 1_000_000 {
        let x = count + 5000;
        (format!("{}.{:02}", x / 1_000_000, (x % 1_000_000) / 10_000), Some("M"))
    } else if count >= 1000 {
        let x = count + 5;
        (format!("{}.{:02}", x / 1000, (x % 1000) / 10), Some("k"))
    } else {
        (count.to_string(), None)
    }
}

fn humanise_bytes_compact(bytes: u64) -> (String, &'static str) {
    if bytes > 1 << 30 {
        (
            format!("{}.{:02}", bytes >> 30, (bytes & ((1 << 30) - 1)) / 10_737_419),
            "GiB",
        )
    } else if bytes > 1 << 20 {
        let x = bytes + 5243;
        (format!("{}.{:02}", x >> 20, ((x & ((1 << 20) - 1)) * 100) >> 20), "MiB")
    } else if bytes > 1 << 10 {
        let x = bytes + 5;
        (format!("{}.{:02}", x >> 10, ((x & ((1 << 10) - 1)) * 100) >> 10), "KiB")
    } else {
        (bytes.to_string(), "B")
    }
}

struct TableRow {
    name: String,
    value: Option<String>,
    unit: Option<&'static str>,
    annotation: Option<usize>,
}

struct TableBuilder {
    rows: Vec<TableRow>,
    annotations: Vec<Oid>,
    name_width: usize,
    value_width: usize,
    unit_width: usize,
}

impl TableBuilder {
    fn new() -> Self {
        Self { rows: Vec::new(), annotations: Vec::new(), name_width: 0, value_width: 0, unit_width: 0 }
    }

    fn push(&mut self, name: String, value: Option<String>, unit: Option<&'static str>, oid: Option<&Oid>) {
        self.name_width = self.name_width.max(name.len());
        let mut annotation = None;
        if let Some(oid) = oid.filter(|oid| !oid.is_null()) {
            self.annotations.push(*oid);
            annotation = Some(self.annotations.len());
        }
        if let Some(value) = &value {
            self.value_width = self.value_width.max(value.len());
        }
        if let Some(unit) = unit {
            self.unit_width = self.unit_width.max(unit.len());
        }
        self.rows.push(TableRow { name, value, unit, annotation });
    }

    fn label(&mut self, name: &str) {
        self.push(name.to_string(), None, None, None);
    }

    fn count(&mut self, name: &str, value: u64) {
        let (text, unit) = humanise_count(value);
        self.push(name.to_string(), Some(text), unit, None);
    }

    fn size(&mut self, name: &str, value: u64) {
        let (text, unit) = humanise_bytes_compact(value);
        self.push(name.to_string(), Some(text), Some(unit), None);
    }

    fn object_size(&mut self, name: &str, data: &ObjectData) {
        let (text, unit) = humanise_bytes_compact(data.value);
        self.push(name.to_string(), Some(text), Some(unit), Some(&data.oid));
    }

    fn object_count(&mut self, name: &str, data: &ObjectData) {
        let (text, unit) = humanise_count(data.value);
        self.push(name.to_string(), Some(text), unit, Some(&data.oid));
    }
}

fn push_align_left(out: &mut Vec<u8>, width: usize, text: &[u8]) {
    out.extend_from_slice(text);
    if text.len() < width {
        out.extend(std::iter::repeat_n(b' ', width - text.len()));
    }
}

fn push_align_right(out: &mut Vec<u8>, width: usize, text: &[u8]) {
    if text.len() < width {
        out.extend(std::iter::repeat_n(b' ', width - text.len()));
    }
    out.extend_from_slice(text);
}

fn render_table(stats: &Structure) -> Vec<u8> {
    let mut table = TableBuilder::new();
    let refs = &stats.refs;
    let objects = &stats.objects;
    table.label("* References");
    table.count("  * Count", refs.total());
    table.count("    * Branches", refs.branches);
    table.count("    * Tags", refs.tags);
    table.count("    * Remotes", refs.remotes);
    table.count("    * Others", refs.others);
    table.label("");
    table.label("* Reachable objects");
    table.count("  * Count", objects.type_counts.total());
    table.count("    * Commits", objects.type_counts.commits);
    table.count("    * Trees", objects.type_counts.trees);
    table.count("    * Blobs", objects.type_counts.blobs);
    table.count("    * Tags", objects.type_counts.tags);
    table.size("  * Inflated size", objects.inflated_sizes.total());
    table.size("    * Commits", objects.inflated_sizes.commits);
    table.size("    * Trees", objects.inflated_sizes.trees);
    table.size("    * Blobs", objects.inflated_sizes.blobs);
    table.size("    * Tags", objects.inflated_sizes.tags);
    table.size("  * Disk size", objects.disk_sizes.total());
    table.size("    * Commits", objects.disk_sizes.commits);
    table.size("    * Trees", objects.disk_sizes.trees);
    table.size("    * Blobs", objects.disk_sizes.blobs);
    table.size("    * Tags", objects.disk_sizes.tags);
    table.label("");
    table.label("* Largest objects");
    table.label("  * Commits");
    table.object_size("    * Maximum size", &objects.largest.commit_size);
    table.object_count("    * Maximum parents", &objects.largest.parent_count);
    table.label("  * Trees");
    table.object_size("    * Maximum size", &objects.largest.tree_size);
    table.object_count("    * Maximum entries", &objects.largest.tree_entries);
    table.label("  * Blobs");
    table.object_size("    * Maximum size", &objects.largest.blob_size);
    table.label("  * Tags");
    table.object_size("    * Maximum size", &objects.largest.tag_size);

    const INDEX_WIDTH: usize = 4;
    let title_name_width = "Repository structure".len();
    let title_value_width = "Value".len();
    let name_col_width = table.name_width.max(title_name_width);
    let mut value_col_width = table.value_width;
    let unit_col_width = table.unit_width;
    if title_value_width > value_col_width + unit_col_width + 1 {
        value_col_width = title_value_width - unit_col_width;
    }

    let mut out = Vec::new();
    out.extend_from_slice(b"| ");
    push_align_left(&mut out, name_col_width + INDEX_WIDTH, b"Repository structure");
    out.extend_from_slice(b" | ");
    push_align_left(&mut out, value_col_width + unit_col_width + 1, b"Value");
    out.extend_from_slice(b" |\n");
    out.extend_from_slice(b"| ");
    out.extend(std::iter::repeat_n(b'-', name_col_width + INDEX_WIDTH));
    out.extend_from_slice(b" | ");
    out.extend(std::iter::repeat_n(b'-', value_col_width + unit_col_width + 1));
    out.extend_from_slice(b" |\n");
    for row in &table.rows {
        out.extend_from_slice(b"| ");
        push_align_left(&mut out, name_col_width, row.name.as_bytes());
        match row.annotation {
            Some(index) => out.extend_from_slice(format!(" [{index}]").as_bytes()),
            None => out.extend(std::iter::repeat_n(b' ', INDEX_WIDTH)),
        }
        out.extend_from_slice(b" | ");
        push_align_right(&mut out, value_col_width, row.value.as_deref().unwrap_or("").as_bytes());
        out.push(b' ');
        push_align_left(&mut out, unit_col_width, row.unit.unwrap_or("").as_bytes());
        out.extend_from_slice(b" |\n");
    }
    if !table.annotations.is_empty() {
        out.push(b'\n');
        for (index, oid) in table.annotations.iter().enumerate() {
            out.extend_from_slice(format!("[{}] {}\n", index + 1, oid).as_bytes());
        }
    }
    out
}

pub fn render_structure(stats: &Structure, format: Format) -> Vec<u8> {
    match format {
        Format::Table => render_table(stats),
        Format::Lines => structure_lines(stats, b'=', b'\n'),
        Format::Nul => structure_lines(stats, b'\n', 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_humanise_like_upstream() {
        let text = |count: u64| {
            let (value, unit) = humanise_count(count);
            format!("{value}{}", unit.unwrap_or(""))
        };
        assert_eq!(text(0), "0");
        assert_eq!(text(999), "999");
        assert_eq!(text(1000), "1.00k");
        assert_eq!(text(1006), "1.01k");
        assert_eq!(text(3019), "3.02k");
        assert_eq!(text(999_999), "1000.00k");
        assert_eq!(text(1_000_000), "1.00M");
        assert_eq!(text(1_234_567), "1.23M");
        assert_eq!(text(1_500_000_000), "1.50G");
    }

    #[test]
    fn bytes_humanise_compactly() {
        let text = |bytes: u64| {
            let (value, unit) = humanise_bytes_compact(bytes);
            format!("{value} {unit}")
        };
        assert_eq!(text(0), "0 B");
        assert_eq!(text(1024), "1024 B");
        assert_eq!(text(1025), "1.00 KiB");
        assert_eq!(text(132), "132 B");
        assert_eq!(text(1 << 20), "1024.00 KiB");
        assert_eq!(text((1 << 20) + 1), "1.00 MiB");
        assert_eq!(text(16 * (1 << 20)), "16.00 MiB");
        assert_eq!(text((1 << 30) + 1), "1.00 GiB");
    }

    #[test]
    fn info_fields_are_sorted_and_findable() {
        assert!(INFO_FIELDS.windows(2).all(|pair| pair[0].key < pair[1].key));
        for field in INFO_FIELDS {
            assert_eq!(find_info_field(field.key.as_bytes()).map(|found| found.key), Some(field.key));
        }
        assert!(find_info_field(b"foo").is_none());
    }

    #[test]
    fn info_fields_quote_only_in_lines_format() {
        let mut lines = Vec::new();
        append_info_field(b"k", b"a\tb", Format::Lines, &mut lines);
        assert_eq!(lines, b"k=\"a\\tb\"\n");
        let mut nul = Vec::new();
        append_info_field(b"k", b"a\tb", Format::Nul, &mut nul);
        assert_eq!(nul, b"k\na\tb\0");
    }
}
