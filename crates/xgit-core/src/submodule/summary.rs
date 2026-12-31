//! `git submodule summary`: commit summaries between a commit and the index or worktree.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::environment::Environment;
use crate::index::{Index, Stage};
use crate::object::{hash_object, ObjectKind};
use crate::object_name::{Answer, ObjectNames, Options as NameOptions};
use crate::odb::Odb;
use crate::oid::Oid;
use crate::pathspec::{Global, Magic, ParseOptions, Pathspec};
use crate::refs::{Refs, Resolution};
use crate::repository::{Discovery, Repository};
use crate::tree::Mode;
use crate::{Error, Result};

use super::RepoState;

#[derive(Clone, Debug)]
pub struct SummaryOptions {
    pub cached: bool,
    pub files: bool,
    pub for_status: bool,
    pub summary_limit: i64,
    pub commit: Option<Vec<u8>>,
    pub paths: Vec<Vec<u8>>,
}

impl Default for SummaryOptions {
    fn default() -> Self {
        Self {
            cached: false,
            files: false,
            for_status: false,
            summary_limit: -1,
            commit: None,
            paths: Vec::new(),
        }
    }
}

struct ModuleEntry {
    mod_src: u16,
    mod_dst: u16,
    oid_src: Oid,
    oid_dst: Oid,
    status: u8,
    sm_path: Vec<u8>,
}

fn is_gitlink_bits(bits: u16) -> bool {
    bits & 0o170_000 == 0o160_000
}

pub fn module_summary(
    state: &RepoState<'_>,
    options: &SummaryOptions,
    out: &mut dyn std::io::Write,
    _err: &mut dyn std::io::Write,
) -> Result<u8> {
    if options.summary_limit == 0 {
        return Ok(0);
    }
    if options.files && options.cached {
        return Err(Error::Fatal(
            b"options '--cached' and '--files' cannot be used together".to_vec(),
        ));
    }
    let mut arguments = options.paths.clone();
    if let Some(commit) = &options.commit {
        arguments.insert(0, commit.clone());
    }
    let hash = state.odb.hash();
    let null = Oid::null(hash);
    let mut head_tree: Option<Oid> = None;
    if !options.files {
        let candidate = arguments.first().cloned().unwrap_or_else(|| b"HEAD".to_vec());
        let names = ObjectNames::new(
            state.repository,
            state.environment,
            &state.work_tree,
            state.refs,
            state.odb,
        );
        if let Some(oid) = resolve_oid(state, &names, &candidate)? {
            head_tree = treeish_of(state, oid)?;
            if !arguments.is_empty() {
                arguments.remove(0);
            }
        } else if arguments.is_empty() || arguments[0] == b"HEAD" {
            head_tree = None;
            if !arguments.is_empty() {
                arguments.remove(0);
            }
        } else {
            let head = resolve_oid(state, &names, b"HEAD")?;
            let Some(head) = head else {
                return Err(Error::Fatal(b"could not fetch a revision for HEAD".to_vec()));
            };
            head_tree = treeish_of(state, head)?;
        }
    }
    let pathspec = parse_pathspec(state, &arguments)?;
    let old_map = if options.files {
        index_map(state.index)
    } else {
        match head_tree {
            Some(tree) => tree_map(state.odb, tree)?,
            None => BTreeMap::new(),
        }
    };
    let mut entries: Vec<ModuleEntry> = Vec::new();
    let mut candidates: BTreeSet<Vec<u8>> = BTreeSet::new();
    if options.files {
        for entry in state.index.entries() {
            if entry.stage == Stage::Merged {
                candidates.insert(entry.path.clone());
            }
        }
    } else if options.cached {
        candidates.extend(old_map.keys().cloned());
        for entry in state.index.entries() {
            if entry.stage == Stage::Merged {
                candidates.insert(entry.path.clone());
            }
        }
    } else {
        candidates.extend(old_map.keys().cloned());
        for entry in state.index.entries() {
            if entry.stage == Stage::Merged {
                candidates.insert(entry.path.clone());
            }
        }
    }
    let new_index = index_map(state.index);
    for path in candidates {
        if !pathspec.items.is_empty()
            && !pathspec.match_pathspec(&path, 0, None, false).is_matched()
        {
            continue;
        }
        let old = old_map.get(&path).copied();
        let index_entry = new_index.get(&path).copied();
        let new = if options.cached {
            index_entry
        } else {
            worktree_side(state, &path, index_entry)?
        };
        let (mod_src, oid_src, mod_dst, oid_dst, status) = match (old, new) {
            (None, None) => continue,
            (None, Some((mode, oid))) => (0, null, mode.bits(), oid, b'A'),
            (Some((mode, oid)), None) => (mode.bits(), oid, 0, null, b'D'),
            (Some((old_mode, old_oid)), Some((new_mode, new_oid))) => {
                if old_mode != new_mode {
                    (old_mode.bits(), old_oid, new_mode.bits(), new_oid, b'T')
                } else if old_oid != new_oid {
                    (old_mode.bits(), old_oid, new_mode.bits(), new_oid, b'M')
                } else {
                    continue;
                }
            }
        };
        if !is_gitlink_bits(mod_src) && !is_gitlink_bits(mod_dst) {
            continue;
        }
        entries.push(ModuleEntry {
            mod_src,
            mod_dst,
            oid_src,
            oid_dst,
            status,
            sm_path: path,
        });
    }
    for mut entry in entries {
        if entry.status != b'D' && entry.status != b'T' {
            if options.for_status
                && entry.status != b'A'
                && let Some(module) = state.submodule_for_path(&entry.sm_path)?
            {
                let ignore_all = super::config_value(&state.repository.config, &module.name, b"ignore")
                    .is_some_and(|value| value == b"all")
                    || module.ignore.as_deref() == Some(b"all");
                if ignore_all {
                    continue;
                }
            }
            if !is_nonbare_repository_dir(state.environment, &state.work_tree, &entry.sm_path)? {
                continue;
            }
        }
        if !options.cached && entry.oid_dst.is_null() && is_gitlink_bits(entry.mod_dst) {
            if let Some(head) = submodule_head(state, &entry.sm_path)? {
                entry.oid_dst = head;
            }
        }
        generate_summary(state, options, &entry, out)?;
    }
    Ok(0)
}

fn parse_pathspec(state: &RepoState<'_>, words: &[Vec<u8>]) -> Result<Pathspec> {
    if words.is_empty() {
        return Ok(Pathspec::default());
    }
    let options = ParseOptions {
        flags: crate::pathspec::ParseFlags::default(),
        globals: Global::from_environment(state.environment)?,
        prefix: (!state.prefix.is_empty()).then_some(state.prefix.as_slice()),
        work_tree: Some(&state.work_tree),
        git_dir: Some(&state.repository.common_dir),
    };
    let borrowed: Vec<&[u8]> = words.iter().map(Vec::as_slice).collect();
    Pathspec::parse(&options, Magic::NONE, &borrowed)
}

fn resolve_oid(state: &RepoState<'_>, names: &ObjectNames<'_>, name: &[u8]) -> Result<Option<Oid>> {
    match names.resolve(name, &NameOptions::default())? {
        Answer::Found(named) => Ok(Some(named.oid)),
        _ => {
            let _ = state;
            Ok(None)
        }
    }
}

fn treeish_of(state: &RepoState<'_>, oid: Oid) -> Result<Option<Oid>> {
    if let Some(headers) = state.odb.commit(&oid).map_err(Error::from)? {
        return Ok(Some(headers.tree));
    }
    if let Some((_, object)) = state.odb.read_peeled(&oid, ObjectKind::Tree).map_err(Error::from)? {
        let _ = object;
        return Ok(Some(oid));
    }
    Ok(None)
}

type LeafMap = BTreeMap<Vec<u8>, (Mode, Oid)>;

fn index_map(index: &Index) -> LeafMap {
    let mut map = LeafMap::new();
    for entry in index.entries() {
        if entry.stage == Stage::Merged {
            map.insert(entry.path.clone(), (entry.mode, entry.oid));
        }
    }
    map
}

fn tree_map(odb: &Odb, tree: Oid) -> Result<LeafMap> {
    let mut map = LeafMap::new();
    let mut stack = vec![(Vec::new(), tree)];
    while let Some((prefix, oid)) = stack.pop() {
        let Some(object) = odb.read(&oid).map_err(Error::from)? else { continue };
        if object.kind != ObjectKind::Tree {
            continue;
        }
        for entry in crate::tree::entries(&object.data, odb.hash()) {
            let entry = entry?;
            let mut path = prefix.clone();
            path.extend_from_slice(entry.name);
            if entry.mode.is_directory() {
                stack.push((path, entry.oid));
            } else {
                map.insert(path, (entry.mode, entry.oid));
            }
        }
    }
    Ok(map)
}

fn worktree_side(
    state: &RepoState<'_>,
    path: &[u8],
    index_entry: Option<(Mode, Oid)>,
) -> Result<Option<(Mode, Oid)>> {
    let full = state.work_tree.join(OsStr::from_bytes(path));
    let Ok(meta) = fs::symlink_metadata(&full) else { return Ok(None) };
    if meta.file_type().is_symlink() {
        let Ok(target) = fs::read_link(&full) else { return Ok(None) };
        let oid = hash_object(state.odb.hash(), ObjectKind::Blob, target.as_os_str().as_bytes())?;
        return Ok(Some((Mode::SYMLINK, oid)));
    }
    if meta.is_dir() {
        if fs::symlink_metadata(full.join(".git")).is_err() {
            return Ok(index_entry.filter(|(mode, _)| *mode == Mode::GITLINK));
        }
        let env = super::submodule_env(state.environment);
        let Ok(Discovery::Found(repository)) = Repository::discover(&env, &full) else {
            return Ok(index_entry.filter(|(mode, _)| *mode == Mode::GITLINK));
        };
        let refs = Refs::open(&repository)?;
        let Resolution::Found { oid, .. } = refs.resolve(b"HEAD")? else {
            return Ok(index_entry.filter(|(mode, _)| *mode == Mode::GITLINK));
        };
        return Ok(Some((Mode::GITLINK, oid)));
    }
    if meta.is_file() {
        let Ok(data) = fs::read(&full) else { return Ok(None) };
        let oid = hash_object(state.odb.hash(), ObjectKind::Blob, &data)?;
        use std::os::unix::fs::PermissionsExt as _;
        let mode = if meta.permissions().mode() & 0o111 != 0 { Mode::EXECUTABLE } else { Mode::FILE };
        return Ok(Some((mode, oid)));
    }
    Ok(None)
}

fn is_nonbare_repository_dir(
    environment: &Environment,
    work_tree: &Path,
    path: &[u8],
) -> Result<bool> {
    let full = work_tree.join(OsStr::from_bytes(path));
    if !fs::metadata(&full).is_ok_and(|meta| meta.is_dir()) {
        return Ok(false);
    }
    if fs::symlink_metadata(full.join(".git")).is_err() {
        return Ok(false);
    }
    let env = super::submodule_env(environment);
    match Repository::discover(&env, &full)? {
        Discovery::Found(repository) => Ok(repository.work_tree.is_some()),
        Discovery::NotFound(_) => Ok(false),
    }
}

fn open_submodule(state: &RepoState<'_>, sm_path: &[u8]) -> Option<(Repository, Environment, Refs, Odb)> {
    let work = state.work_tree.join(OsStr::from_bytes(sm_path));
    if fs::metadata(&work).is_err() {
        return None;
    }
    let env = super::submodule_env(state.environment);
    let Ok(Discovery::Found(repository)) = Repository::discover(&env, &work) else { return None };
    let refs = Refs::open(&repository).ok()?;
    let odb = Odb::open(&repository, &env, &work, &refs).ok()?;
    Some((repository, env, refs, odb))
}

fn submodule_head(state: &RepoState<'_>, sm_path: &[u8]) -> Result<Option<Oid>> {
    let Some((_repository, _environment, refs, _odb)) = open_submodule(state, sm_path) else {
        return Ok(None);
    };
    match refs.resolve(b"HEAD")? {
        Resolution::Found { oid, .. } => Ok(Some(oid)),
        _ => Ok(None),
    }
}

fn short_fallback(oid: &Oid) -> Vec<u8> {
    let text = oid.to_string();
    text.as_bytes()[..7.min(text.len())].to_vec()
}

fn verify_committish(state: &RepoState<'_>, sm_path: &[u8], oid: &Oid) -> Result<Option<Vec<u8>>> {
    let Some((repository, environment, refs, odb)) = open_submodule(state, sm_path) else {
        return Ok(None);
    };
    let Some((commit, _)) = odb.read_peeled(oid, ObjectKind::Commit).map_err(Error::from)? else {
        return Ok(None);
    };
    let work = state.work_tree.join(OsStr::from_bytes(sm_path));
    let names = ObjectNames::new(&repository, &environment, &work, &refs, &odb);
    Ok(Some(names.abbreviate(&commit, None)?))
}

fn first_parent_chain(odb: &Odb, oid: Oid) -> Result<Vec<(Oid, i64, Vec<u8>)>> {
    let mut chain = Vec::new();
    let mut seen = BTreeSet::new();
    let mut current = Some(oid);
    while let Some(oid) = current {
        if !seen.insert(oid) {
            break;
        }
        let Some(headers) = odb.commit(&oid).map_err(Error::from)? else { break };
        let subject = commit_subject(odb, &oid)?;
        chain.push((oid, headers.date, subject));
        current = headers.parents.first().copied();
    }
    Ok(chain)
}

fn commit_subject(odb: &Odb, oid: &Oid) -> Result<Vec<u8>> {
    let Some(object) = odb.read(oid).map_err(Error::from)? else { return Ok(Vec::new()) };
    let commit = crate::commit_object::Commit::parse(&object.data, oid.kind())
        .map_err(|_| Error::fatal("bad commit"))?;
    let mut lines = commit.message.split(|&byte| byte == b'\n');
    let mut subject: Vec<u8> = Vec::new();
    for line in lines.by_ref() {
        let line = crate::ctype::trim_end(line);
        if line.is_empty() {
            if subject.is_empty() {
                continue;
            }
            break;
        }
        if !subject.is_empty() {
            subject.push(b' ');
        }
        subject.extend_from_slice(line);
    }
    Ok(subject)
}

fn open_submodule_odb(state: &RepoState<'_>, sm_path: &[u8]) -> Option<Odb> {
    open_submodule(state, sm_path).map(|(_, _, _, odb)| odb)
}

fn relative_oid(state: &RepoState<'_>, sm_path: &[u8], oid: &Oid) -> Result<Option<(Oid, Odb)>> {
    let Some(odb) = open_submodule_odb(state, sm_path) else { return Ok(None) };
    let Some((commit, _)) = odb.read_peeled(oid, ObjectKind::Commit).map_err(Error::from)? else {
        return Ok(None);
    };
    Ok(Some((commit, odb)))
}

fn count_first_parent(odb: &Odb, oid: Oid) -> Result<i64> {
    let chain = first_parent_chain(odb, oid)?;
    Ok(chain.len() as i64)
}

fn count_symmetric(odb: &Odb, one: Oid, two: Oid) -> Result<i64> {
    let left: BTreeSet<Oid> = first_parent_chain(odb, one)?.into_iter().map(|(oid, _, _)| oid).collect();
    let right: BTreeSet<Oid> = first_parent_chain(odb, two)?.into_iter().map(|(oid, _, _)| oid).collect();
    Ok(left.symmetric_difference(&right).count() as i64)
}

fn generate_summary(
    state: &RepoState<'_>,
    options: &SummaryOptions,
    entry: &ModuleEntry,
    out: &mut dyn std::io::Write,
) -> Result<()> {
    let hash = state.odb.hash();
    let null = Oid::null(hash);
    let oid_src = entry.oid_src;
    let mut oid_dst = entry.oid_dst;
    let mut missing_src = false;
    let mut missing_dst = false;
    let src_abbrev = if is_gitlink_bits(entry.mod_src) {
        let mut abbrev = if entry.status != b'D' {
            verify_committish(state, &entry.sm_path, &oid_src)?
        } else {
            None
        };
        if abbrev.is_none() {
            missing_src = true;
            abbrev = Some(short_fallback(&oid_src));
        }
        abbrev.unwrap_or_default()
    } else {
        short_fallback(&oid_src)
    };
    let dst_abbrev = if is_gitlink_bits(entry.mod_dst) {
        if oid_dst.is_null() && !options.cached {
            if let Some(head) = submodule_head(state, &entry.sm_path)? {
                oid_dst = head;
            }
        }
        let mut abbrev = verify_committish(state, &entry.sm_path, &oid_dst)?;
        if abbrev.is_none() {
            missing_dst = true;
            abbrev = Some(short_fallback(&oid_dst));
        }
        abbrev.unwrap_or_default()
    } else {
        short_fallback(&oid_dst)
    };
    let displaypath = state.display(&entry.sm_path);
    let mut total_commits: i64 = -1;
    let mut errmsg: Vec<u8> = Vec::new();
    if !missing_src && !missing_dst {
        let both_gitlink = is_gitlink_bits(entry.mod_src) && is_gitlink_bits(entry.mod_dst);
        if both_gitlink {
            if let (Some((src, odb)), Some((dst, _))) = (
                relative_oid(state, &entry.sm_path, &oid_src)?,
                relative_oid(state, &entry.sm_path, &oid_dst)?,
            ) {
                total_commits = count_symmetric(&odb, src, dst)?;
            }
        } else if is_gitlink_bits(entry.mod_src) {
            if let Some((src, odb)) = relative_oid(state, &entry.sm_path, &oid_src)? {
                total_commits = count_first_parent(&odb, src)?;
            }
        } else if let Some((dst, odb)) = relative_oid(state, &entry.sm_path, &oid_dst)? {
            total_commits = count_first_parent(&odb, dst)?;
        }
    } else if is_gitlink_bits(entry.mod_dst) {
        errmsg.extend_from_slice(b"  Warn: ");
        errmsg.extend_from_slice(&displaypath);
        if missing_src && missing_dst {
            errmsg.extend_from_slice(b" doesn't contain commits ");
            errmsg.extend_from_slice(oid_src.to_string().as_bytes());
            errmsg.extend_from_slice(b" and ");
            errmsg.extend_from_slice(oid_dst.to_string().as_bytes());
            errmsg.push(b'\n');
        } else {
            errmsg.extend_from_slice(b" doesn't contain commit ");
            let missing = if missing_src { &oid_src } else { &oid_dst };
            errmsg.extend_from_slice(missing.to_string().as_bytes());
            errmsg.push(b'\n');
        }
    }
    let mut header = b"* ".to_vec();
    header.extend_from_slice(&displaypath);
    header.push(b' ');
    if entry.status == b'T' {
        header.extend_from_slice(&src_abbrev);
        if is_gitlink_bits(entry.mod_dst) {
            header.extend_from_slice(b"(blob)->");
            header.extend_from_slice(&dst_abbrev);
            header.extend_from_slice(b"(submodule)");
        } else {
            header.extend_from_slice(b"(submodule)->");
            header.extend_from_slice(&dst_abbrev);
            header.extend_from_slice(b"(blob)");
        }
    } else {
        header.extend_from_slice(&src_abbrev);
        header.extend_from_slice(b"...");
        header.extend_from_slice(&dst_abbrev);
    }
    if total_commits < 0 {
        header.extend_from_slice(b":\n");
    } else {
        header.extend_from_slice(format!(" ({total_commits}):\n").as_bytes());
    }
    out.write_all(&header).map_err(super::write_failure)?;
    if !errmsg.is_empty() {
        out.write_all(&errmsg).map_err(super::write_failure)?;
    } else if total_commits > 0 {
        let mut lines: Vec<Vec<u8>> = Vec::new();
        if is_gitlink_bits(entry.mod_src) && is_gitlink_bits(entry.mod_dst) {
            if let (Some((src, odb)), Some((dst, _))) = (
                relative_oid(state, &entry.sm_path, &oid_src)?,
                relative_oid(state, &entry.sm_path, &oid_dst)?,
            ) {
                let left = first_parent_chain(&odb, src)?;
                let right = first_parent_chain(&odb, dst)?;
                let left_set: BTreeSet<Oid> = left.iter().map(|(oid, _, _)| *oid).collect();
                let right_set: BTreeSet<Oid> = right.iter().map(|(oid, _, _)| *oid).collect();
                let mut all: Vec<(i64, u8, Vec<u8>)> = Vec::new();
                for (oid, date, subject) in left {
                    if !right_set.contains(&oid) {
                        all.push((date, b'<', subject));
                    }
                }
                for (oid, date, subject) in right {
                    if !left_set.contains(&oid) {
                        all.push((date, b'>', subject));
                    }
                }
                all.sort_by(|a, b| b.0.cmp(&a.0));
                for (_, side, subject) in all {
                    let mut line = b"  ".to_vec();
                    line.push(side);
                    line.push(b' ');
                    line.extend_from_slice(&subject);
                    line.push(b'\n');
                    lines.push(line);
                }
            }
        } else if is_gitlink_bits(entry.mod_dst) {
            if let Some((dst, odb)) = relative_oid(state, &entry.sm_path, &oid_dst)? {
                let subject = commit_subject(&odb, &dst)?;
                let mut line = b"  > ".to_vec();
                line.extend_from_slice(&subject);
                line.push(b'\n');
                lines.push(line);
            }
        } else if is_gitlink_bits(entry.mod_src) {
            if let Some((src, odb)) = relative_oid(state, &entry.sm_path, &oid_src)? {
                let subject = commit_subject(&odb, &src)?;
                let mut line = b"  < ".to_vec();
                line.extend_from_slice(&subject);
                line.push(b'\n');
                lines.push(line);
            }
        }
        if options.summary_limit > 0 {
            lines.truncate(options.summary_limit as usize);
        }
        for line in lines {
            out.write_all(&line).map_err(super::write_failure)?;
        }
    }
    out.write_all(b"\n").map_err(super::write_failure)?;
    let _ = null;
    let _ = hash;
    let _ = oid_src;
    let _ = oid_dst;
    Ok(())
}
