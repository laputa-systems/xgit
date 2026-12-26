//! The submodule summary sections of the long status output.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::os::unix::ffi::OsStrExt as _;

use crate::object::ObjectKind;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::pathspec::Pathspec;
use crate::refs::Resolution;
use crate::revwalk::{Revision, SYMMETRIC_LEFT};
use crate::tree::{self, Mode, Visit};
use crate::Result;

use super::submodule::{open_submodule, submodule_env};
use super::Status;

const S_IFMT: u16 = 0o170_000;
const S_IFGITLINK: u16 = 0o160_000;

fn is_gitlink(mode: u16) -> bool {
    mode & S_IFMT == S_IFGITLINK
}

#[derive(Clone, Debug)]
struct Entry {
    path: Vec<u8>,
    mod_src: u16,
    mod_dst: u16,
    oid_src: Oid,
    oid_dst: Oid,
    status: u8,
}

pub fn print_summary(status: &Status<'_>, out: &mut Vec<u8>, uncommitted: bool) -> Result<()> {
    if status.submodule_summary == 0 {
        return Ok(());
    }
    let mut content = Vec::new();
    if uncommitted {
        summary_files(status, &mut content)?;
    } else {
        summary_cached(status, &mut content)?;
    }
    if content.is_empty() {
        return Ok(());
    }
    let mut full = if uncommitted {
        b"Submodules changed but not updated:\n\n".to_vec()
    } else {
        b"Submodule changes to be committed:\n\n".to_vec()
    };
    full.extend_from_slice(&content);
    if status.display_comment_prefix {
        let commented = crate::stripspace::comment(&full, &status.comment_line);
        out.extend_from_slice(&commented);
    } else {
        out.extend_from_slice(&full);
    }
    Ok(())
}

fn null_oid(status: &Status<'_>) -> Oid {
    Oid::null(status.hash())
}

fn tree_leaves(status: &Status<'_>, tree: &Oid) -> Result<BTreeMap<Vec<u8>, (u16, Oid)>> {
    let max_depth = status
        .repository
        .config
        .integer("core.maxtreedepth")?
        .unwrap_or(crate::diff::DEFAULT_MAX_TREE_DEPTH);
    let mut out = BTreeMap::new();
    let mut visit = |entry: &tree::Entry<'_>, _base: &[u8], path: &[u8]| -> Result<Visit> {
        if entry.mode.is_directory() {
            return Ok(Visit::Recurse);
        }
        out.insert(path.to_vec(), (entry.mode.bits(), entry.oid));
        Ok(Visit::Skip)
    };
    tree::read_tree(status.odb, tree, &Pathspec::default(), max_depth, &mut visit)?;
    Ok(out)
}

fn head_tree(status: &Status<'_>) -> Result<Option<Oid>> {
    let Some(head) = status.oid_commit else { return Ok(None) };
    if status.amend {
        let Some(commit) = status.odb.commit(&head)? else { return Ok(None) };
        let Some(parent) = commit.parents.first() else { return Ok(None) };
        let Some(parent) = status.odb.commit(parent)? else { return Ok(None) };
        return Ok(Some(parent.tree));
    }
    let Some(commit) = status.odb.commit(&head)? else { return Ok(None) };
    Ok(Some(commit.tree))
}

fn summary_cached(status: &Status<'_>, out: &mut Vec<u8>) -> Result<()> {
    let tree = match head_tree(status)? {
        Some(tree) => tree_leaves(status, &tree)?,
        None => BTreeMap::new(),
    };
    let mut index = BTreeMap::new();
    for entry in &status.index_entries {
        if entry.stage == crate::index::Stage::Merged {
            index.insert(entry.path.clone(), (entry.mode.bits(), entry.oid));
        }
    }
    let mut paths: Vec<Vec<u8>> = tree.keys().chain(index.keys()).cloned().collect();
    paths.sort();
    paths.dedup();
    let mut entries = Vec::new();
    for path in paths {
        let old = tree.get(&path);
        let new = index.get(&path);
        let (mod_src, oid_src, mod_dst, oid_dst, letter) = match (old, new) {
            (None, Some((mode, oid))) => (0, null_oid(status), *mode, *oid, b'A'),
            (Some((mode, oid)), None) => (*mode, *oid, 0, null_oid(status), b'D'),
            (Some((old_mode, old_oid)), Some((new_mode, new_oid))) => {
                if old_mode == new_mode && old_oid == new_oid {
                    continue;
                }
                let letter = if (old_mode & S_IFMT) != (new_mode & S_IFMT) { b'T' } else { b'M' };
                (*old_mode, *old_oid, *new_mode, *new_oid, letter)
            }
            _ => continue,
        };
        if !is_gitlink(mod_src) && !is_gitlink(mod_dst) {
            continue;
        }
        entries.push(Entry { path, mod_src, mod_dst, oid_src, oid_dst, status: letter });
    }
    generate_all(status, out, true, &entries)
}

fn summary_files(status: &Status<'_>, out: &mut Vec<u8>) -> Result<()> {
    let Some(root) = status.repository.work_tree.as_deref() else { return Ok(()) };
    let mut entries = Vec::new();
    for entry in &status.index_entries {
        if entry.stage != crate::index::Stage::Merged || entry.skip_worktree || entry.mode.is_directory() {
            continue;
        }
        let path = root.join(std::ffi::OsStr::from_bytes(&entry.path));
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(_) => {
                if is_gitlink(entry.mode.bits()) {
                    entries.push(Entry {
                        path: entry.path.clone(),
                        mod_src: entry.mode.bits(),
                        mod_dst: 0,
                        oid_src: entry.oid,
                        oid_dst: null_oid(status),
                        status: b'D',
                    });
                }
                continue;
            }
        };
        if meta.is_dir() {
            if is_gitlink(entry.mode.bits()) {
                let env = submodule_env(status);
                let mut head = None;
                if let Some((_, refs, _)) = open_submodule(status, &entry.path, &env)? {
                    if let Resolution::Found { oid, .. } = refs.resolve(b"HEAD")? {
                        if !oid.is_null() {
                            head = Some(oid);
                        }
                    }
                }
                match head {
                    Some(oid) if oid != entry.oid => entries.push(Entry {
                        path: entry.path.clone(),
                        mod_src: entry.mode.bits(),
                        mod_dst: Mode::GITLINK.bits(),
                        oid_src: entry.oid,
                        oid_dst: null_oid(status),
                        status: b'M',
                    }),
                    _ => {}
                }
            } else if crate::index::checked_out_commit(&path)?.is_some() {
                entries.push(Entry {
                    path: entry.path.clone(),
                    mod_src: entry.mode.bits(),
                    mod_dst: Mode::GITLINK.bits(),
                    oid_src: entry.oid,
                    oid_dst: null_oid(status),
                    status: b'T',
                });
            }
        } else if is_gitlink(entry.mode.bits()) {
            let mode = if meta.is_symlink() {
                Mode::SYMLINK.bits()
            } else if meta.is_file() {
                if std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o100 != 0 {
                    Mode::EXECUTABLE.bits()
                } else {
                    Mode::FILE.bits()
                }
            } else {
                0
            };
            entries.push(Entry {
                path: entry.path.clone(),
                mod_src: entry.mode.bits(),
                mod_dst: mode,
                oid_src: entry.oid,
                oid_dst: null_oid(status),
                status: b'T',
            });
        }
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    generate_all(status, out, false, &entries)
}

fn generate_all(
    status: &Status<'_>,
    out: &mut Vec<u8>,
    cached: bool,
    entries: &[Entry],
) -> Result<()> {
    let work_tree = status.repository.work_tree.clone();
    let gitmodules = work_tree
        .as_deref()
        .map(super::submodule::gitmodules_entries_for_summary)
        .unwrap_or_default();
    for entry in entries {
        if entry.status != b'D' && entry.status != b'T' && entry.status != b'A' {
            let name = super::submodule::submodule_name_for_path(&gitmodules, &entry.path);
            if let Some(name) = name {
                let ignore = super::submodule::ignore_for_summary(status, &gitmodules, &name)?;
                if ignore == Some(super::submodule::Ignore::All) {
                    continue;
                }
            }
        }
        if entry.status != b'D' && entry.status != b'T' {
            let env = submodule_env(status);
            if open_submodule(status, &entry.path, &env)?.is_none() {
                continue;
            }
        }
        generate(status, out, cached, entry)?;
    }
    Ok(())
}

fn fallback_abbrev(oid: &Oid) -> Vec<u8> {
    let text = oid.to_string();
    text.as_bytes()[..7.min(text.len())].to_vec()
}

fn exists_commit(odb: &Odb, oid: &Oid) -> bool {
    matches!(odb.read(oid), Ok(Some(object)) if object.kind == ObjectKind::Commit)
}

fn verify_abbrev(sub_odb: Option<&Odb>, oid: &Oid) -> Option<Vec<u8>> {
    let odb = sub_odb?;
    if !exists_commit(odb, oid) {
        return None;
    }
    let digits = odb.unique_digits(oid, 7).unwrap_or(7);
    let text = oid.to_string();
    Some(text.as_bytes()[..digits.min(text.len())].to_vec())
}

fn first_parent_chain(odb: &Odb, start: Oid) -> HashSet<Oid> {
    let mut chain = HashSet::new();
    let mut current = Some(start);
    while let Some(oid) = current {
        if !chain.insert(oid) {
            break;
        }
        current = match odb.commit(&oid) {
            Ok(Some(commit)) => commit.parents.first().copied(),
            _ => None,
        };
    }
    chain
}

fn chain_len(odb: &Odb, start: Oid) -> usize {
    first_parent_chain(odb, start).len()
}

fn symmetric_first_parent_count(odb: &Odb, a: Oid, b: Oid) -> usize {
    let left = first_parent_chain(odb, a);
    let right = first_parent_chain(odb, b);
    left.symmetric_difference(&right).count()
}

fn subject(data: &[u8]) -> Vec<u8> {
    let mut lines: Vec<Vec<u8>> = Vec::new();
    for line in data.split(|&b| b == b'\n') {
        let text = crate::ctype::trim(line);
        if text.is_empty() {
            if lines.is_empty() {
                continue;
            }
            break;
        }
        lines.push(text.to_vec());
    }
    let mut out = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            out.push(b' ');
        }
        out.extend_from_slice(line);
    }
    out
}

fn commit_subject(odb: &Odb, oid: &Oid) -> Result<Option<Vec<u8>>> {
    let Some(object) = odb.read(oid).map_err(crate::Error::from)? else { return Ok(None) };
    if object.kind != ObjectKind::Commit {
        return Ok(None);
    }
    let Some(end) = object.data.windows(2).position(|window| window == b"\n\n") else {
        return Ok(Some(Vec::new()));
    };
    Ok(Some(subject(&object.data[end + 2..])))
}

fn generate(status: &Status<'_>, out: &mut Vec<u8>, cached: bool, entry: &Entry) -> Result<()> {
    let env = submodule_env(status);
    let sub = open_submodule(status, &entry.path, &env)?;
    let sub_odb = sub.as_ref().map(|(_, _, odb)| odb);
    let mut oid_dst = entry.oid_dst;
    if !cached && oid_dst.is_null() && is_gitlink(entry.mod_dst) {
        if let Some((_, refs, _)) = &sub {
            if let Resolution::Found { oid, .. } = refs.resolve(b"HEAD")? {
                oid_dst = oid;
            }
        }
    }
    let mut missing_src = false;
    let mut missing_dst = false;
    let src_abbrev = if is_gitlink(entry.mod_src) {
        if entry.status != b'D' {
            match verify_abbrev(sub_odb, &entry.oid_src) {
                Some(abbrev) => abbrev,
                None => {
                    missing_src = true;
                    fallback_abbrev(&entry.oid_src)
                }
            }
        } else {
            missing_src = true;
            fallback_abbrev(&entry.oid_src)
        }
    } else {
        fallback_abbrev(&entry.oid_src)
    };
    let dst_abbrev = if is_gitlink(entry.mod_dst) {
        match verify_abbrev(sub_odb, &oid_dst) {
            Some(abbrev) => abbrev,
            None => {
                missing_dst = true;
                fallback_abbrev(&oid_dst)
            }
        }
    } else {
        fallback_abbrev(&oid_dst)
    };
    let mut total_commits: i32 = -1;
    if !missing_src && !missing_dst {
        if let Some(odb) = sub_odb {
            if is_gitlink(entry.mod_src) && is_gitlink(entry.mod_dst) {
                total_commits = symmetric_first_parent_count(odb, entry.oid_src, oid_dst) as i32;
            } else if is_gitlink(entry.mod_src) {
                total_commits = chain_len(odb, entry.oid_src) as i32;
            } else if is_gitlink(entry.mod_dst) {
                total_commits = chain_len(odb, oid_dst) as i32;
            }
        }
    }
    let mut errmsg = Vec::new();
    if (missing_src || missing_dst) && is_gitlink(entry.mod_dst) {
        if missing_src && missing_dst {
            errmsg.extend_from_slice(b"  Warn: ");
            errmsg.extend_from_slice(&entry.path);
            errmsg.extend_from_slice(b" doesn't contain commits ");
            errmsg.extend_from_slice(entry.oid_src.to_string().as_bytes());
            errmsg.extend_from_slice(b" and ");
            errmsg.extend_from_slice(oid_dst.to_string().as_bytes());
            errmsg.push(b'\n');
        } else {
            errmsg.extend_from_slice(b"  Warn: ");
            errmsg.extend_from_slice(&entry.path);
            errmsg.extend_from_slice(b" doesn't contain commit ");
            let oid = if missing_src { &entry.oid_src } else { &oid_dst };
            errmsg.extend_from_slice(oid.to_string().as_bytes());
            errmsg.push(b'\n');
        }
    }
    let mut line = b"* ".to_vec();
    line.extend_from_slice(&entry.path);
    if entry.status == b'T' {
        line.push(b' ');
        line.extend_from_slice(&src_abbrev);
        if is_gitlink(entry.mod_dst) {
            line.extend_from_slice(b"(blob)->");
            line.extend_from_slice(&dst_abbrev);
            line.extend_from_slice(b"(submodule)");
        } else {
            line.extend_from_slice(b"(submodule)->");
            line.extend_from_slice(&dst_abbrev);
            line.extend_from_slice(b"(blob)");
        }
    } else {
        line.push(b' ');
        line.extend_from_slice(&src_abbrev);
        line.extend_from_slice(b"...");
        line.extend_from_slice(&dst_abbrev);
    }
    if total_commits < 0 {
        line.extend_from_slice(b":\n");
    } else {
        line.extend_from_slice(format!(" ({total_commits}):\n").as_bytes());
    }
    out.extend_from_slice(&line);
    if !errmsg.is_empty() {
        out.extend_from_slice(&errmsg);
    } else if total_commits > 0 {
        if let Some(odb) = sub_odb {
            if is_gitlink(entry.mod_src) && is_gitlink(entry.mod_dst) {
                if let Some((sub_repo, sub_refs, _)) = &sub {
                    let mut revision = Revision::new(
                        odb,
                        sub_repo,
                        &env,
                        sub_repo.git_dir.as_path(),
                        sub_refs,
                        &sub_repo.config,
                    );
                    revision.options_mut().first_parent_only = true;
                    revision.options_mut().left_right = true;
                    let range = format!("{}...{}", entry.oid_src, oid_dst);
                    let mut printed = 0i64;
                    if revision.add_revision_arg(range.as_bytes(), 0)? {
                        revision.prepare()?;
                        while let Some(commit) = revision.next_commit()? {
                            if status.submodule_summary > 0 && printed >= status.submodule_summary {
                                break;
                            }
                            let side = if commit.flags & SYMMETRIC_LEFT != 0 { '<' } else { '>' };
                            if let Some(text) = commit_subject(odb, &commit.oid)? {
                                out.extend_from_slice(b"  ");
                                out.push(side as u8);
                                out.push(b' ');
                                out.extend_from_slice(&text);
                                out.push(b'\n');
                                printed += 1;
                            }
                        }
                    }
                }
            } else {
                let oid = if is_gitlink(entry.mod_src) { entry.oid_src } else { oid_dst };
                let side = if is_gitlink(entry.mod_src) { '<' } else { '>' };
                if let Some(text) = commit_subject(odb, &oid)? {
                    out.extend_from_slice(b"  ");
                    out.push(side as u8);
                    out.push(b' ');
                    out.extend_from_slice(&text);
                    out.push(b'\n');
                }
            }
        }
    }
    out.push(b'\n');
    Ok(())
}
