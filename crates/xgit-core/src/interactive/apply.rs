//! Applying the unified patch that the interactive hunk selector builds, and the patch from
//! `git add --edit`, to the index. Upstream delegates this to `apply.c`; only the subset that
//! those patches use is implemented here.

use crate::environment::Environment;
use crate::index::{AddOptions, Entry, Index, Stage, Worktree, entry_mode};
use crate::tree::Mode;
use crate::loose;
use crate::object::ObjectKind;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::quote;
use crate::repository::Repository;
use crate::{Error, Result};

struct FilePatch {
    path: Option<Vec<u8>>,
    is_new: bool,
    is_delete: bool,
    old_mode: Option<u32>,
    new_mode: Option<u32>,
    hunks: Vec<Hunk>,
}

struct Hunk {
    old_offset: usize,
    new_offset: usize,
    preimage: Vec<Vec<u8>>,
    postimage: Vec<Vec<u8>>,
    trailing: usize,
}

pub(crate) fn lines_of(data: &[u8]) -> Vec<&[u8]> {
    let mut lines = Vec::new();
    let mut start = 0usize;
    while start < data.len() {
        let end = data[start..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(data.len(), |offset| start + offset + 1);
        lines.push(&data[start..end]);
        start = end;
    }
    lines
}

fn split_image(data: &[u8]) -> Vec<Vec<u8>> {
    lines_of(data).into_iter().map(<[u8]>::to_vec).collect()
}

fn unquote_path(text: &[u8]) -> Option<Vec<u8>> {
    let text = text.strip_suffix(b"\n").unwrap_or(text);
    if text.first() == Some(&b'"') {
        let (path, _) = quote::unquote_c_style(text)?;
        return Some(path);
    }
    let end = text.iter().position(|&byte| byte == b'\t').unwrap_or(text.len());
    Some(text[..end].to_vec())
}

/// Removes the side's mnemonic prefix, or the other one when the diff was generated reversed,
/// as `git reset -p <tree>` does: the old side then reads `b/` and the new side `a/`.
fn strip_side(path: Vec<u8>, preferred: &[u8], other: &[u8]) -> Vec<u8> {
    match path.strip_prefix(preferred).or_else(|| path.strip_prefix(other)) {
        Some(rest) => rest.to_vec(),
        None => path,
    }
}

pub(crate) fn parse_diff_git(line: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let rest = line.strip_prefix(b"diff --git ")?;
    let rest = rest.strip_suffix(b"\n").unwrap_or(rest);
    if rest.first() == Some(&b'"') {
        let (one, used) = quote::unquote_c_style(rest)?;
        let rest = rest.get(used..)?.strip_prefix(b" ")?;
        let (two, _) = quote::unquote_c_style(rest)?;
        return Some((strip_side(one, b"a/", b"b/"), strip_side(two, b"b/", b"a/")));
    }
    let space = rest.iter().position(|&byte| byte == b' ')?;
    let one = &rest[..space];
    let two = &rest[space + 1..];
    Some((strip_side(one.to_vec(), b"a/", b"b/"), strip_side(two.to_vec(), b"b/", b"a/")))
}

fn parse_range(text: &[u8]) -> Option<(usize, usize, &[u8])> {
    let digits = text.iter().take_while(|byte| byte.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let offset: usize = std::str::from_utf8(&text[..digits]).ok()?.parse().ok()?;
    let rest = &text[digits..];
    if let Some(after) = rest.strip_prefix(b",") {
        let count_digits = after.iter().take_while(|byte| byte.is_ascii_digit()).count();
        if count_digits == 0 {
            return None;
        }
        let count: usize = std::str::from_utf8(&after[..count_digits]).ok()?.parse().ok()?;
        Some((offset, count, &after[count_digits..]))
    } else {
        Some((offset, 1, rest))
    }
}

fn parse_hunk_header(line: &[u8]) -> Option<(usize, usize, usize, usize)> {
    let rest = line.strip_prefix(b"@@ -")?;
    let (old_offset, old_count, rest) = parse_range(rest)?;
    let rest = rest.strip_prefix(b" +")?;
    let (new_offset, new_count, rest) = parse_range(rest)?;
    let _ = rest.strip_prefix(b" @@")?;
    Some((old_offset, old_count, new_offset, new_count))
}

fn recount_diff(lines: &[&[u8]], start: usize) -> Option<(usize, usize)> {
    let mut oldlines = 0usize;
    let mut newlines = 0usize;
    let mut at = start;
    while at < lines.len() {
        let line = lines[at];
        match line.first() {
            Some(b' ') | Some(b'\n') => {
                newlines += 1;
                oldlines += 1;
            }
            Some(b'-') => {
                oldlines += 1;
            }
            Some(b'+') => {
                newlines += 1;
            }
            Some(b'\\') => {}
            Some(b'@') if line.starts_with(b"@@ ") => break,
            Some(b'd') if line.starts_with(b"diff ") => break,
            _ => return None,
        }
        at += 1;
    }
    Some((oldlines, newlines))
}

#[allow(clippy::too_many_arguments)]
fn parse_hunk_body(
    lines: &[&[u8]],
    start: &mut usize,
    old_offset: usize,
    new_offset: usize,
    mut old_rem: usize,
    mut new_rem: usize,
    recount: bool,
) -> Option<Hunk> {
    let mut preimage: Vec<Vec<u8>> = Vec::new();
    let mut postimage: Vec<Vec<u8>> = Vec::new();
    let mut trailing = 0usize;
    let mut changed = false;
    while old_rem > 0 || new_rem > 0 {
        let line = *lines.get(*start)?;
        if line.starts_with(b"@@ ") || line.starts_with(b"diff --git ") {
            return None;
        }
        let marker = if line.first() == Some(&b'\n') || line.starts_with(b"\r\n") {
            b' '
        } else {
            line.first().copied().unwrap_or(0)
        };
        let mut content: Vec<u8> = match marker {
            b' ' => {
                if line.first() == Some(&b'\n') || line.starts_with(b"\r\n") {
                    line.to_vec()
                } else {
                    line[1..].to_vec()
                }
            }
            b'-' | b'+' => line[1..].to_vec(),
            _ => return None,
        };
        let incomplete = lines.get(*start + 1).is_some_and(|next| next.starts_with(b"\\"));
        if incomplete && content.last() == Some(&b'\n') {
            content.pop();
        }
        match marker {
            b' ' => {
                if old_rem == 0 || new_rem == 0 {
                    return None;
                }
                old_rem -= 1;
                new_rem -= 1;
                trailing += 1;
                preimage.push(content.clone());
                postimage.push(content);
            }
            b'-' => {
                if old_rem == 0 {
                    return None;
                }
                old_rem -= 1;
                preimage.push(content);
                changed = true;
                trailing = 0;
            }
            b'+' => {
                if new_rem == 0 {
                    return None;
                }
                new_rem -= 1;
                postimage.push(content);
                changed = true;
                trailing = 0;
            }
            _ => return None,
        }
        *start += if incomplete { 2 } else { 1 };
    }
    if !changed && !recount {
        return None;
    }
    Some(Hunk { old_offset, new_offset, preimage, postimage, trailing })
}

fn parse_patch(patch: &[u8], recount: bool) -> Option<Vec<FilePatch>> {
    let lines = lines_of(patch);
    let mut files = Vec::new();
    let mut at = 0usize;
    while at < lines.len() {
        let line = lines[at];
        let mut file = FilePatch {
            path: None,
            is_new: false,
            is_delete: false,
            old_mode: None,
            new_mode: None,
            hunks: Vec::new(),
        };
        if line.starts_with(b"diff --git ") {
            let (old_path, new_path) = parse_diff_git(line)?;
            file.path = Some(new_path.clone());
            let _ = old_path;
            at += 1;
        } else if line.starts_with(b"--- ") && lines.get(at + 1).is_some_and(|l| l.starts_with(b"+++ ")) {
            // Traditional patch header.
        } else if line.starts_with(b"@@ ") {
            // A file section without a header cannot be applied.
            return None;
        } else {
            at += 1;
            continue;
        }
        while at < lines.len() && !lines[at].starts_with(b"@@ ") {
            let line = lines[at];
            if line.starts_with(b"diff --git ") {
                break;
            }
            if let Some(rest) = line.strip_prefix(b"new file mode ") {
                file.is_new = true;
                file.new_mode = Some(parse_octal(rest)?);
            } else if let Some(rest) = line.strip_prefix(b"deleted file mode ") {
                file.is_delete = true;
                file.old_mode = Some(parse_octal(rest)?);
            } else if let Some(rest) = line.strip_prefix(b"old mode ") {
                file.old_mode = Some(parse_octal(rest)?);
            } else if let Some(rest) = line.strip_prefix(b"new mode ") {
                file.new_mode = Some(parse_octal(rest)?);
            } else if let Some(rest) = line.strip_prefix(b"--- ") {
                let path = unquote_path(rest)?;
                if path == b"/dev/null" {
                    file.is_new = true;
                } else {
                    file.path = Some(strip_side(path, b"a/", b"b/"));
                }
            } else if let Some(rest) = line.strip_prefix(b"+++ ") {
                let path = unquote_path(rest)?;
                if path == b"/dev/null" {
                    file.is_delete = true;
                } else {
                    file.path = Some(strip_side(path, b"b/", b"a/"));
                }
            } else if line.starts_with(b"Binary files ") || line.starts_with(b"GIT binary patch") {
                return None;
            }
            at += 1;
        }
        while at < lines.len() && lines[at].starts_with(b"@@ ") {
            let (old_offset, old_count, new_offset, new_count) = parse_hunk_header(lines[at])?;
            at += 1;
            let (old_count, new_count) = if recount {
                recount_diff(&lines, at).unwrap_or((old_count, new_count))
            } else {
                (old_count, new_count)
            };
            let hunk = parse_hunk_body(
                &lines,
                &mut at,
                old_offset,
                new_offset,
                old_count,
                new_count,
                recount,
            )?;
            file.hunks.push(hunk);
        }
        files.push(file);
    }
    Some(files)
}

fn parse_octal(text: &[u8]) -> Option<u32> {
    let text = text.strip_suffix(b"\n").unwrap_or(text);
    let digits = text.iter().take_while(|byte| (b'0'..=b'7').contains(byte)).count();
    if digits == 0 || digits != text.len() {
        return None;
    }
    u32::from_str_radix(std::str::from_utf8(text).ok()?, 8).ok()
}

fn matches_at(image: &[Vec<u8>], at: usize, preimage: &[Vec<u8>]) -> bool {
    at + preimage.len() <= image.len()
        && image[at..at + preimage.len()]
            .iter()
            .zip(preimage)
            .all(|(left, right)| left == right)
}

fn find_position(
    image: &[Vec<u8>],
    hunk: &Hunk,
    new_offset: usize,
    old_offset: usize,
) -> Option<usize> {
    let pos = new_offset.saturating_sub(1);
    let pos = pos.min(image.len());
    let match_beginning = old_offset <= 1;
    let match_end = hunk.trailing == 0;
    let check = |at: usize| -> bool {
        if match_beginning && at != 0 {
            return false;
        }
        if match_end && at + hunk.preimage.len() != image.len() {
            return false;
        }
        matches_at(image, at, &hunk.preimage)
    };
    let mut forward = pos;
    let mut backward = pos;
    let mut step = 0usize;
    loop {
        if check(forward) {
            return Some(forward);
        }
        if step % 2 == 0 {
            if forward < image.len() {
                forward += 1;
                if check(forward) {
                    return Some(forward);
                }
            }
        } else {
            if backward == 0 {
                step += 1;
                continue;
            }
            backward -= 1;
            if check(backward) {
                return Some(backward);
            }
        }
        if forward == image.len() && backward == 0 {
            break;
        }
        step += 1;
    }
    None
}

fn apply_hunks(content: &[u8], hunks: &[Hunk]) -> Option<Vec<u8>> {
    let mut image = split_image(content);
    for hunk in hunks {
        let at = find_position(&image, hunk, hunk.new_offset, hunk.old_offset)?;
        image.splice(at..at + hunk.preimage.len(), hunk.postimage.iter().cloned());
    }
    Some(image.into_iter().flatten().collect())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_cached(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &mut Index,
    worktree: &Worktree<'_>,
    patch: &[u8],
    check_only: bool,
    reverse: bool,
    recount: bool,
) -> Result<bool> {
    let Some(files) = parse_patch(patch, recount) else { return Ok(false) };
    if files.is_empty() {
        return Ok(false);
    }
    let mut checked_index = if check_only { Some(index.clone()) } else { None };
    let writer = if check_only { None } else { Some(loose::Writer::open(odb, &repository.config, environment)?) };
    let icase = repository.config.flag("core.ignorecase")?.unwrap_or(false);
    for mut file in files {
        if reverse {
            std::mem::swap(&mut file.is_new, &mut file.is_delete);
            std::mem::swap(&mut file.old_mode, &mut file.new_mode);
            for hunk in &mut file.hunks {
                std::mem::swap(&mut hunk.old_offset, &mut hunk.new_offset);
                std::mem::swap(&mut hunk.preimage, &mut hunk.postimage);
            }
        }
        let Some(path) = file.path.clone() else { return Ok(false) };
        let target: &mut Index = match &mut checked_index {
            Some(index) => index,
            None => index,
        };
        target.expand_to_path(repository, environment, odb, &path, icase)?;
        let existing = target.find(&path, Stage::Merged)?.cloned();
        let old_content = if file.is_new {
            Vec::new()
        } else {
            let Some(entry) = &existing else { return Ok(false) };
            if entry.mode == Mode::GITLINK {
                format!("Subproject commit {}\n", entry.oid).into_bytes()
            } else {
                let Some(object) = odb.read(&entry.oid)? else { return Ok(false) };
                object.data
            }
        };
        let Some(new_content) = apply_hunks(&old_content, &file.hunks) else {
            return Ok(false);
        };
        if check_only {
            continue;
        }
        if file.is_delete {
            target.remove(&path)?;
            continue;
        }
        let mode = match file.new_mode {
            Some(bits) => entry_mode(bits),
            None => existing.as_ref().map_or(entry_mode(0o100644), |entry| entry.mode),
        };
        let oid = if mode == Mode::GITLINK {
            let mut oid = None;
            for line in lines_of(&new_content) {
                if let Some(rest) = line.strip_prefix(b"Subproject commit ") {
                    let hex = rest.strip_suffix(b"\n").unwrap_or(rest);
                    let hex = hex.strip_suffix(b"\r").unwrap_or(hex);
                    oid = Oid::from_hex(odb.hash(), hex);
                }
            }
            let Some(oid) = oid else { return Ok(false) };
            oid
        } else {
            let writer = writer.as_ref().ok_or_else(|| Error::fatal("object writer unavailable"))?;
            writer.write(ObjectKind::Blob, &new_content, || {
                Error::failed(b"unable to write blob".to_vec())
            })?
        };
        let mut entry = Entry::new(path.clone(), Stage::Merged, mode, oid);
        entry.assume_valid = false;
        match target.add(entry, AddOptions { add: true, replace: true }, worktree.settings()) {
            Ok(true) => {}
            Ok(false) | Err(Error::Failed { .. }) => return Ok(false),
            Err(error) => return Err(error),
        }
    }
    Ok(true)
}
