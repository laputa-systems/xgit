//! Interactive path selection for `git checkout -p`.
//!
//! Ported from upstream `add-patch.c` and the checkout patch modes of `builtin/checkout.c`.

use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, Write as _};
use std::os::unix::ffi::OsStrExt as _;

use crate::attributes::{Attributes, Sources};
use crate::diff::{self, DiffEnv, Ignores};
use crate::diff_lib::{self, DiffFilesOptions, DiffIndexOptions};
use crate::index::{AddOptions, Entry, FullIndex, RefreshOptions, Settings, Stage, Worktree};
use crate::lockfile::Lock;
use crate::loose;
use crate::object::ObjectKind;
use crate::oid::Oid;
use crate::tree::{self, Mode};
use crate::{Error, Result};

use super::switch::BranchInfo;
use super::{Options, Session};

struct Hunk {
    _old_start: usize,
    old_count: usize,
    new_start: usize,
    new_count: usize,
    old_lines: Vec<Vec<u8>>,
    new_lines: Vec<Vec<u8>>,
    text: Vec<u8>,
}

struct FilePatch {
    path: Vec<u8>,
    header: Vec<u8>,
    hunks: Vec<Hunk>,
    deleted: bool,
    added: bool,
}

fn parse_range(bytes: &[u8]) -> Option<(usize, usize, &[u8])> {
    let mut number = 0usize;
    let mut at = 0usize;
    while at < bytes.len() && bytes[at].is_ascii_digit() {
        number = number.checked_mul(10)?.checked_add(usize::from(bytes[at] - b'0'))?;
        at += 1;
    }
    let mut count = 1usize;
    let mut rest = &bytes[at..];
    if let Some(tail) = rest.strip_prefix(b",") {
        count = 0;
        let mut index = 0;
        while index < tail.len() && tail[index].is_ascii_digit() {
            count = count.checked_mul(10)?.checked_add(usize::from(tail[index] - b'0'))?;
            index += 1;
        }
        rest = &tail[index..];
    }
    Some((number, count, rest))
}

fn parse_hunk_header(line: &[u8]) -> Option<(usize, usize, usize, usize)> {
    let rest = line.strip_prefix(b"@@ -")?;
    let (old_start, old_count, rest) = parse_range(rest)?;
    let rest = rest.strip_prefix(b" +")?;
    let (new_start, new_count, _) = parse_range(rest)?;
    Some((old_start, old_count, new_start, new_count))
}

fn quoted_path(text: &[u8]) -> Vec<u8> {
    let line = text.strip_suffix(b"\n").unwrap_or(text);
    if line.first() == Some(&b'"') {
        if let Some((unquoted, _)) = crate::quote::unquote_c_style(line) {
            return unquoted;
        }
    }
    line.to_vec()
}

fn parse_patch(data: &[u8]) -> Vec<FilePatch> {
    let lines: Vec<&[u8]> = data.split_inclusive(|&byte| byte == b'\n').collect();
    let mut files = Vec::new();
    let mut at = 0usize;
    while at < lines.len() {
        if !lines[at].starts_with(b"diff --git ") {
            at += 1;
            continue;
        }
        let start = at;
        at += 1;
        while at < lines.len() && !lines[at].starts_with(b"diff --git ") {
            at += 1;
        }
        let block = &lines[start..at];
        let mut path: Option<Vec<u8>> = None;
        let mut old_path: Option<Vec<u8>> = None;
        let mut deleted = false;
        let mut added = false;
        let mut header_end = block.len();
        let mut hunks: Vec<Hunk> = Vec::new();
        let mut index = 0usize;
        while index < block.len() {
            let line = block[index];
            if line.starts_with(b"@@ ") {
                header_end = header_end.min(index);
                let Some((old_start, old_count, new_start, new_count)) = parse_hunk_header(line) else {
                    index += 1;
                    continue;
                };
                let mut hunk = Hunk {
                    _old_start: old_start,
                    old_count,
                    new_start,
                    new_count,
                    old_lines: Vec::new(),
                    new_lines: Vec::new(),
                    text: line.to_vec(),
                };
                index += 1;
                while index < block.len() {
                    let raw = block[index];
                    if raw.starts_with(b"@@ ") {
                        break;
                    }
                    if raw.starts_with(b"\\") {
                        hunk.text.extend_from_slice(raw);
                        index += 1;
                        continue;
                    }
                    let (prefix, content) = raw.split_first().unwrap_or((&b' ', b""));
                    match *prefix {
                        b' ' => {
                            hunk.old_lines.push(content.to_vec());
                            hunk.new_lines.push(content.to_vec());
                        }
                        b'-' => hunk.old_lines.push(content.to_vec()),
                        b'+' => hunk.new_lines.push(content.to_vec()),
                        _ => {}
                    }
                    hunk.text.extend_from_slice(raw);
                    index += 1;
                }
                hunks.push(hunk);
                continue;
            }
            if let Some(rest) = line.strip_prefix(b"+++ ") {
                if rest.starts_with(b"/dev/null") {
                    deleted = true;
                } else if let Some(rest) = rest.strip_prefix(b"b/") {
                    path = Some(quoted_path(rest));
                } else {
                    path = Some(quoted_path(rest));
                }
            } else if let Some(rest) = line.strip_prefix(b"--- ") {
                if rest.starts_with(b"/dev/null") {
                    added = true;
                } else if let Some(rest) = rest.strip_prefix(b"a/") {
                    old_path = Some(quoted_path(rest));
                } else {
                    old_path = Some(quoted_path(rest));
                }
            } else if line.starts_with(b"deleted file mode") {
                deleted = true;
            } else if line.starts_with(b"new file mode") {
                added = true;
            }
            index += 1;
        }
        let header: Vec<u8> = block[..header_end].concat();
        let path = path.or(old_path).unwrap_or_default();
        if !path.is_empty() {
            files.push(FilePatch { path, header, hunks, deleted, added });
        }
    }
    files
}

/// Replaces the selected hunks' new side in `content` with their old side.
/// `None` when the new side does not occur where the hunk expects it.
fn apply_reverse(content: Option<&[u8]>, hunks: &[Hunk], selected: &[bool]) -> Option<Vec<u8>> {
    let lines: Vec<&[u8]> = content
        .map(|content| content.split_inclusive(|&byte| byte == b'\n').collect())
        .unwrap_or_default();
    let mut out = Vec::new();
    let mut pos = 0usize;
    let mut delta = 0isize;
    for (index, hunk) in hunks.iter().enumerate() {
        if !selected[index] {
            continue;
        }
        let base = if hunk.new_count == 0 {
            hunk.new_start
        } else {
            hunk.new_start.saturating_sub(1)
        };
        let at = base as isize + delta;
        if at < 0 {
            return None;
        }
        let at = at as usize;
        if at < pos || at > lines.len() {
            return None;
        }
        if content.is_none() && hunk.new_count > 0 {
            if hunk.new_lines.len() != hunk.new_count || hunk.old_count != 0 {
                return None;
            }
            continue;
        }
        for line in &lines[pos..at] {
            out.extend_from_slice(line);
        }
        if hunk.new_count > 0 {
            if at + hunk.new_count > lines.len() || hunk.new_lines.len() != hunk.new_count {
                return None;
            }
            for offset in 0..hunk.new_count {
                if lines[at + offset] != hunk.new_lines[offset].as_slice() {
                    return None;
                }
            }
        }
        for line in &hunk.old_lines {
            out.extend_from_slice(line);
        }
        pos = at + hunk.new_count;
        delta += hunk.old_count as isize - hunk.new_count as isize;
    }
    for line in &lines[pos..] {
        out.extend_from_slice(line);
    }
    Some(out)
}

fn read_answer(input: &mut dyn BufRead) -> Option<u8> {
    let mut line = Vec::new();
    let read = input.read_until(b'\n', &mut line).ok()?;
    if read == 0 {
        return None;
    }
    let trimmed = line.iter().copied().find(|&byte| !matches!(byte, b' ' | b'\t' | b'\r' | b'\n'));
    trimmed
}

fn write_blob(session: &Session<'_, '_>, oid: &Oid) -> Result<Option<Vec<u8>>> {
    if oid.is_null() {
        return Ok(None);
    }
    match session.odb.read(oid)? {
        Some(object) if object.kind == ObjectKind::Blob => Ok(Some(object.data)),
        _ => Ok(None),
    }
}

fn tree_blob(session: &Session<'_, '_>, tree_oid: &Oid, path: &[u8]) -> Result<Option<(Vec<u8>, Mode)>> {
    let Some(located) = tree::find(session.odb, tree_oid, path)? else { return Ok(None) };
    let Some(mode) = located.mode else { return Ok(None) };
    let Some(data) = write_blob(session, &located.oid)? else { return Ok(None) };
    Ok(Some((data, mode)))
}

fn read_worktree(session: &Session<'_, '_>, path: &[u8]) -> Option<Vec<u8>> {
    let root = session.repository.work_tree.as_deref()?;
    let full = root.join(OsStr::from_bytes(path));
    match fs::symlink_metadata(&full) {
        Ok(meta) if meta.file_type().is_symlink() => fs::read_link(&full)
            .ok()
            .map(|target| target.as_os_str().as_bytes().to_vec()),
        Ok(_) => fs::read(&full).ok(),
        Err(_) => None,
    }
}

fn remove_worktree(session: &Session<'_, '_>, path: &[u8]) {
    let Some(root) = session.repository.work_tree.as_deref() else { return };
    let full = root.join(OsStr::from_bytes(path));
    let _ = fs::remove_file(&full);
}

/// Upstream `run_add_p` in the modes `git checkout -p` uses.
pub fn checkout_patch(session: &mut Session<'_, '_>, options: &mut Options, _info: &BranchInfo) -> Result<u8> {
    let policy = crate::index::WritePolicy::load(
        session.repository,
        session.environment,
        OsStr::from_bytes(&session.prefix),
        session.odb.notices(),
    )?;
    let lock = Lock::acquire(session.index_path, policy.lock_options())?;
    let mut index = crate::index::Index::read_with_sparsity(
        session.repository,
        session.environment,
        session.odb,
        session.index_path,
        FullIndex::NotRequired,
    )
    .map_err(|_| Error::failed("index file corrupt"))?;
    policy.prepare(&mut index)?;
    let settings = Settings::from_config(&session.repository.config)?;
    let worktree = Worktree::open(session.repository, session.environment, session.odb)?;
    index.refresh(
        &worktree,
        RefreshOptions { ignore_missing: true, ..RefreshOptions::default() },
    )?;
    let config = &session.repository.config;
    let mut diff_options = diff::Options::new();
    diff_options.read_basic_config(config)?;
    diff_options.output_format = diff::DIFF_FORMAT_PATCH;
    diff_options.recursive = true;
    diff_options.rotate_to_strict = true;
    diff_options.ignore_submodule_set = true;
    diff_options.ignore_submodules = Ignores::Dirty;
    diff_options.pathspec = options.pathspec.clone();
    if options.patch_context >= 0 {
        diff_options.context = options.patch_context as usize;
    } else if let Some(value) = config.integer("diff.context")? {
        diff_options.context = value.max(0) as usize;
    }
    if options.patch_interhunk_context >= 0 {
        diff_options.interhunkcontext = options.patch_interhunk_context as usize;
    } else if let Some(value) = config.integer("diff.interhunkcontext")? {
        diff_options.interhunkcontext = value.max(0) as usize;
    }
    diff_options.finalize(session.odb.hash(), config)?;
    let attributes = Attributes::load(
        session.environment,
        config,
        session.repository.work_tree.as_deref(),
        Some(&session.repository.common_dir),
    )?;
    let quote_path = config.flag("core.quotepath")?.unwrap_or(true);
    let sources = Sources {
        repository: Some(session.repository),
        odb: Some(session.odb),
        index: Some(&index),
    };
    let diff_env = DiffEnv {
        odb: session.odb,
        config,
        attributes: Some(&attributes),
        sources,
        quote_path,
        ellipsis: false,
    };
    let mut patch_text = Vec::new();
    if let Some(tree_oid) = options.source_tree {
        let flags = DiffIndexOptions::default();
        diff_lib::run_diff_index(
            session.repository,
            session.environment,
            session.odb,
            &index,
            &tree_oid,
            b"",
            &flags,
            &mut diff_options,
            &diff_env,
            &mut patch_text,
        )?;
    } else {
        let flags = DiffFilesOptions {
            unmerged_stage: 2,
            ita_invisible_in_index: false,
            combine_merges: false,
            dense_combined: false,
            combined_all_paths: false,
        };
        diff_lib::run_diff_files(
            session.repository,
            session.environment,
            session.odb,
            &index,
            &flags,
            &mut diff_options,
            &diff_env,
            &mut patch_text,
        )?;
    }
    let files = parse_patch(&patch_text);
    if files.is_empty() {
        let _ = session.err.write_all(b"No changes.\n");
        drop(lock);
        return Ok(0);
    }
    let source_tree = options.source_tree;
    let mut index_changed = false;
    let repository = session.repository;
    let config = &repository.config;
    let writer = loose::Writer::open(session.odb, config, session.environment)?;
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    for file in &files {
        if file.hunks.is_empty() {
            continue;
        }
        let source = if let Some(tree_oid) = source_tree {
            tree_blob(session, &tree_oid, &file.path)?
        } else {
            match index.find(&file.path, Stage::Merged)?.cloned() {
                Some(entry) => {
                    let data = write_blob(session, &entry.oid)?.unwrap_or_default();
                    Some((data, entry.mode))
                }
                None => None,
            }
        };
        let worktree_content = read_worktree(session, &file.path);
        let mut selected = vec![false; file.hunks.len()];
        let mut remaining = file.hunks.len();
        let mut skip_file = false;
        let mut selected_count = 0usize;
        session.write_out(&file.header);
        for (index_in_file, hunk) in file.hunks.iter().enumerate() {
            if skip_file {
                break;
            }
            session.write_out(&hunk.text);
            loop {
                let place = if source_tree.is_some() { "index and worktree" } else { "worktree" };
                let prompt = format!(
                    "({}/{}) Discard this hunk from {} [y,n,q,a,d,e,p,P,?]? ",
                    index_in_file + 1,
                    file.hunks.len(),
                    place
                );
                session.write_out(prompt.as_bytes());
                let _ = session.out.flush();
                let Some(answer) = read_answer(&mut input) else {
                    skip_file = true;
                    break;
                };
                match answer {
                    b'y' | b'Y' => {
                        selected[index_in_file] = true;
                        selected_count += 1;
                        remaining -= 1;
                        break;
                    }
                    b'n' | b'N' => {
                        remaining -= 1;
                        break;
                    }
                    b'q' | b'Q' => {
                        skip_file = true;
                        break;
                    }
                    b'a' | b'A' => {
                        for slot in index_in_file..file.hunks.len() {
                            if !selected[slot] {
                                selected[slot] = true;
                                selected_count += 1;
                                remaining -= 1;
                            }
                        }
                        break;
                    }
                    b'd' | b'D' => {
                        skip_file = true;
                        break;
                    }
                    b'?' => {
                        let help = b"y - discard this hunk\nn - do not discard this hunk\nq - quit\na - discard this hunk and all later hunks in the file\nd - do not discard this hunk or any of the later hunks in the file\n";
                        session.write_out(help);
                    }
                    _ => {}
                }
            }
        }
        let _ = remaining;
        if selected_count == 0 {
            continue;
        }
        let mut apply_index = source_tree.is_some() && options.checkout_index != 0;
        let mut index_result: Option<Option<Vec<u8>>> = None;
        if apply_index {
            let index_entry = index.find(&file.path, Stage::Merged)?.cloned();
            let index_content = match &index_entry {
                Some(entry) => write_blob(session, &entry.oid)?,
                None => None,
            };
            match apply_reverse(index_content.as_deref(), &file.hunks, &selected) {
                Some(result) => {
                    index_result = Some(if source.is_none() { None } else { Some(result) });
                }
                None => {
                    session.write_out(b"The selected hunks do not apply to the index!\nApply them to the worktree anyway? ");
                    let _ = session.out.flush();
                    match read_answer(&mut input) {
                        Some(b'y') | Some(b'Y') => apply_index = false,
                        _ => {
                            session.write_out(b"Nothing was applied.\n");
                            continue;
                        }
                    }
                }
            }
        }
        let source_mode = source.as_ref().map(|(_, mode)| *mode).unwrap_or(Mode::FILE);
        let mode = index
            .find(&file.path, Stage::Merged)?
            .map(|entry| entry.mode)
            .unwrap_or(source_mode);
        if apply_index && let Some(Some(new_content)) = &index_result {
            let oid = writer.write(ObjectKind::Blob, new_content, || {
                Error::fatal(format!("Unable to add merge result for '{}'", String::from_utf8_lossy(&file.path)))
            })?;
            let entry = Entry::new(file.path.clone(), Stage::Merged, source_mode, oid);
            index.add(entry.clone(), AddOptions { add: true, replace: true }, &settings)?;
            index_changed = true;
            if let Ok(meta) = worktree.lstat(&file.path) {
                index.record_written(&entry, &meta, &settings);
            }
        } else if apply_index && let Some(None) = &index_result {
            index.remove(&file.path)?;
            index_changed = true;
        }
        if options.checkout_worktree != 0 {
            let transformed = apply_reverse(worktree_content.as_deref(), &file.hunks, &selected);
            if let Some(new_content) = transformed {
                let source_missing = source.is_none();
                if source_missing || (new_content.is_empty() && file.added) {
                    remove_worktree(session, &file.path);
                } else {
                    super::paths::write_worktree(session, &file.path, &new_content, mode)?;
                }
                if apply_index && source_tree.is_some() && index_changed {
                    if let Ok(meta) = worktree.lstat(&file.path)
                        && let Some(entry) = index.find(&file.path, Stage::Merged)?.cloned()
                    {
                        index.record_written(&entry, &meta, &settings);
                    }
                }
            } else {
                let _ = session.err.write_all(b"error: patch does not apply\n");
                drop(lock);
                return Ok(1);
            }
        }
    }
    if index_changed {
        let worktree = Worktree::open(session.repository, session.environment, session.odb)?;
        index.write(lock, &policy, &worktree, session.odb.notices(), || {
            Error::fatal("unable to write new index file")
        })?;
    } else {
        drop(lock);
    }
    Ok(0)
}
