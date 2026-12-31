//! Reference database checks and the worktree list used by `git fsck`.

use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::error::{errno_text, message};
use crate::fsck_object::{MsgId, MsgType, Options as FsckOptions};
use crate::odb::{Notice, Notices};
use crate::oid::Oid;
use crate::refname::{RefNameOptions, check_refname_format};
use crate::reftable::{RefValue, Stack};
use crate::repository::Repository;
use crate::Result;

use super::{ERROR_OBJECT, ERROR_REACHABLE, ERROR_REFS, Flags, Run, Snapshot};

#[derive(Clone, Debug)]
pub(super) struct Worktree {
    pub id: Option<Vec<u8>>,
    pub git_dir: PathBuf,
    pub display_git_dir: PathBuf,
    pub is_current: bool,
}

impl Worktree {
    pub(super) fn is_main(&self) -> bool {
        self.id.is_none()
    }
}

/// What the reference checks need: the repository, fsck severities and where output goes.
pub(super) struct Check<'a> {
    repository: &'a Repository,
    options: &'a FsckOptions,
    flags: &'a Flags,
    notices: Notices,
}

impl<'a> Check<'a> {
    pub(super) fn new(
        repository: &'a Repository,
        options: &'a FsckOptions,
        flags: &'a Flags,
        notices: Notices,
    ) -> Self {
        Self { repository, options, flags, notices }
    }

    fn error(&self, text: impl Into<Vec<u8>>) {
        self.notices.error(text);
    }

    fn warning(&self, text: impl Into<Vec<u8>>) {
        self.notices.warning(text);
    }

    fn plain(&self, text: impl Into<Vec<u8>>) {
        self.notices.push(Notice::Plain(text.into()));
    }
}

pub(super) fn worktrees(repository: &Repository) -> Result<Vec<Worktree>> {
    let display_common = &repository.setup.common_dir;
    let main_current = repository.git_dir == repository.common_dir;
    let mut list = vec![Worktree {
        id: None,
        git_dir: repository.common_dir.clone(),
        display_git_dir: display_common.clone(),
        is_current: main_current,
    }];
    let linked = repository.common_dir.join("worktrees");
    let mut ids = Vec::new();
    if let Ok(entries) = fs::read_dir(&linked) {
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let Ok(text) = fs::read(entry.path().join("gitdir")) else { continue };
            if text.is_empty() {
                continue;
            }
            ids.push(entry.file_name().as_bytes().to_vec());
        }
    }
    ids.sort();
    for id in ids {
        let name = OsStr::from_bytes(&id);
        let git_dir = linked.join(name);
        let is_current = repository.git_dir == git_dir
            || (fs::canonicalize(&git_dir).ok().is_some_and(|dir| dir == repository.git_dir));
        let display_git_dir = display_common.join("worktrees").join(name);
        list.push(Worktree { id: Some(id), git_dir, display_git_dir, is_current });
    }
    Ok(list)
}

fn report_ref(run: &Check<'_>, path: &[u8], id: MsgId, detail: &[u8]) -> bool {
    let Some(severity) = run.options.effective_type(id) else { return false };
    let mut line = path.to_vec();
    line.extend_from_slice(b": ");
    line.extend_from_slice(id.name().as_bytes());
    line.extend_from_slice(b": ");
    line.extend_from_slice(detail);
    if severity == MsgType::Warn {
        run.warning(line);
        false
    } else {
        run.error(line);
        true
    }
}

fn ref_report(run: &Check<'_>, path: &[u8], id: MsgId, detail: Vec<u8>) -> bool {
    report_ref(run, path, id, &detail)
}

pub(super) fn verify_references(run: &Check<'_>) -> Result<bool> {
    if run.flags.verbose {
        run.plain("Checking references consistency");
    }
    let list = worktrees(run.repository)?;
    let mut errors = false;
    match run.repository.format.refs {
        crate::repository::RefFormat::Files => {
            for wt in &list {
                errors |= verify_files_worktree(run, wt)?;
            }
        }
        crate::repository::RefFormat::Reftable => {
            for wt in &list {
                errors |= verify_reftable_worktree(run, wt)?;
            }
        }
    }
    Ok(!errors)
}

/// Upstream `strtoull`/`strtoul` with base 16, which only its end pointer and overflow matter
/// for here: optional space and sign, an optional `0x` prefix, then hex digits.
fn reference_number(rest: &[u8]) -> Option<&[u8]> {
    let mut at = 0;
    while at < rest.len() && is_c_space(rest[at]) {
        at += 1;
    }
    if at < rest.len() && (rest[at] == b'+' || rest[at] == b'-') {
        at += 1;
    }
    let prefix = at + 2 < rest.len()
        && rest[at] == b'0'
        && (rest[at + 1] == b'x' || rest[at + 1] == b'X')
        && rest[at + 2].is_ascii_hexdigit();
    if prefix {
        at += 2;
    }
    let digits = at;
    let mut value: u64 = 0;
    while at < rest.len() {
        let digit = match rest[at] {
            b'0'..=b'9' => rest[at] - b'0',
            b'a'..=b'f' => rest[at] - b'a' + 10,
            b'A'..=b'F' => rest[at] - b'A' + 10,
            _ => break,
        };
        value = value.checked_mul(16)?.checked_add(u64::from(digit))?;
        at += 1;
    }
    Some(if at == digits { rest } else { &rest[at..] })
}

/// Upstream `table_has_valid_name`: three hex numbers separated by `-`, ending in `.ref` or `.log`.
fn table_has_valid_name(name: &[u8]) -> bool {
    let Some(rest) = reference_number(name) else { return false };
    let Some(rest) = rest.strip_prefix(b"-") else { return false };
    let Some(rest) = reference_number(rest) else { return false };
    let Some(rest) = rest.strip_prefix(b"-") else { return false };
    let Some(rest) = reference_number(rest) else { return false };
    rest == b".ref" || rest == b".log"
}

fn verify_reftable_worktree(run: &Check<'_>, wt: &Worktree) -> Result<bool> {
    let directory = match &wt.id {
        None => run.repository.common_dir.join("reftable"),
        Some(id) => run.repository.common_dir.join("worktrees").join(OsStr::from_bytes(id)).join("reftable"),
    };
    let hash = run.repository.format.hash;
    let mut stack = match Stack::open(&directory, hash) {
        Ok(stack) => stack,
        Err(_) => {
            if let Some(id) = &wt.id {
                let text = message([&"reftable stack for worktree '" as _, id as _, &"' is broken" as _]);
                run.error(text);
            }
            return Ok(true);
        }
    };
    let _ = stack.reload();
    let mut errors = false;
    for table in stack.tables() {
        let name = table.name();
        if run.flags.verbose {
            let mut line = b"Checking table: ".to_vec();
            line.extend_from_slice(name);
            run.plain(line);
        }
        if !table_has_valid_name(name) {
            errors |= report_ref(run, name, MsgId::BadReftableTableName, b"invalid reftable table name");
        }
    }
    let mut iter = match stack.merged().refs_from(b"") {
        Ok(iter) => iter,
        Err(_) => return Ok(true),
    };
    loop {
        match iter.read_next() {
            Ok(Some(record)) => {
                let mut path = Vec::new();
                if let Some(id) = &wt.id {
                    path.extend_from_slice(b"worktrees/");
                    path.extend_from_slice(id);
                    path.push(b'/');
                }
                path.extend_from_slice(&record.name);
                match record.value {
                    RefValue::Deletion => {}
                    RefValue::Oid(oid) | RefValue::Peeled { value: oid, .. } => {
                        errors |= check_oid(run, &path, &oid);
                    }
                    RefValue::Symbolic(target) => {
                        errors |= check_symref(run, &path, &record.name, &target);
                    }
                }
            }
            Ok(None) => break,
            Err(_) => {
                run.error("could not read record for worktree");
                errors = true;
                break;
            }
        }
    }
    Ok(errors)
}

fn check_oid(run: &Check<'_>, path: &[u8], oid: &Oid) -> bool {
    if !oid.is_null() {
        return false;
    }
    let detail = message([&"points to invalid object ID '" as _, &oid.to_string() as _, &"'" as _]);
    ref_report(run, path, MsgId::BadRefOid, detail)
}

fn is_root_syntax(name: &[u8]) -> bool {
    name.iter().all(|&b| b.is_ascii_uppercase() || b == b'-' || b == b'_')
}

fn is_pseudo(name: &[u8]) -> bool {
    matches!(name, b"FETCH_HEAD" | b"MERGE_HEAD")
}

fn is_root_ref(name: &[u8]) -> bool {
    if !is_root_syntax(name) || is_pseudo(name) {
        return false;
    }
    if name.ends_with(b"_HEAD") {
        return true;
    }
    matches!(
        name,
        b"HEAD"
            | b"AUTO_MERGE"
            | b"BISECT_EXPECTED_REV"
            | b"NOTES_MERGE_PARTIAL"
            | b"NOTES_MERGE_REF"
            | b"MERGE_AUTOSTASH"
    )
}

fn stripped_worktree_ref(name: &[u8]) -> &[u8] {
    if let Some(rest) = name.strip_prefix(b"worktrees/")
        && let Some(slash) = rest.iter().position(|&b| b == b'/')
        && is_per_worktree(&rest[slash + 1..])
    {
        return &rest[slash + 1..];
    }
    if let Some(rest) = name.strip_prefix(b"main-worktree/")
        && is_per_worktree(rest)
    {
        return rest;
    }
    name
}

fn is_per_worktree(name: &[u8]) -> bool {
    is_root_syntax(name)
        || [&b"refs/worktree/"[..], b"refs/bisect/", b"refs/rewritten/"]
            .iter()
            .any(|start| name.starts_with(start))
}

fn check_symref(run: &Check<'_>, path: &[u8], refname: &[u8], target: &[u8]) -> bool {
    let stripped = stripped_worktree_ref(refname);
    let quote = |text: &[u8], before: &[u8], after: &[u8]| -> Vec<u8> {
        message([&before as _, &text as _, &after as _])
    };
    if stripped == b"HEAD"
        && !target.starts_with(b"refs/heads/")
        && ref_report(
            run,
            path,
            MsgId::BadHeadTarget,
            quote(target, b"HEAD points to non-branch '", b"'"),
        )
    {
        return true;
    }
    if is_root_ref(target) {
        return false;
    }
    if !check_refname_format(target, RefNameOptions::default())
        && ref_report(
            run,
            path,
            MsgId::BadReferentName,
            quote(target, b"points to invalid refname '", b"'"),
        )
    {
        return true;
    }
    if !target.starts_with(b"refs/")
        && !target.starts_with(b"worktrees/")
        && ref_report(
            run,
            path,
            MsgId::SymrefTargetIsNotARef,
            quote(target, b"points to non-ref target '", b"'"),
        )
    {
        return true;
    }
    false
}

fn is_c_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

fn rtrim_len(bytes: &[u8]) -> usize {
    let mut end = bytes.len();
    while end > 0 && is_c_space(bytes[end - 1]) {
        end -= 1;
    }
    end
}

fn cut_nul(bytes: &[u8]) -> &[u8] {
    match bytes.iter().position(|&b| b == 0) {
        Some(at) => &bytes[..at],
        None => bytes,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RefFile {
    Regular,
    Symlink,
    Other,
}

fn verify_files_worktree(run: &Check<'_>, wt: &Worktree) -> Result<bool> {
    let mut errors = false;
    let mut prefix = Vec::new();
    if let Some(id) = &wt.id {
        prefix.extend_from_slice(b"worktrees/");
        prefix.extend_from_slice(id);
        prefix.push(b'/');
    }
    let refs_dir = wt.git_dir.join("refs");
    let display_refs = wt.display_git_dir.join("refs");
    match fs::read_dir(&refs_dir) {
        Ok(entries) => {
            let mut list: Vec<_> = entries.flatten().collect();
            list.sort_by_key(|entry| entry.file_name());
            for entry in list {
                let name = entry.file_name().as_bytes().to_vec();
                let actual = refs_dir.join(OsStr::from_bytes(&name));
                let display = display_refs.join(OsStr::from_bytes(&name));
                errors |= scan_refs_entry(run, &prefix, &actual, &display, &name);
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound || error.kind() == std::io::ErrorKind::NotADirectory => {
            if wt.id.is_none() {
                run.error(format!("cannot open directory {}: {}", display_refs.display(), errno_text(&error)));
                errors = true;
            }
        }
        Err(error) => {
            run.error(format!("cannot open directory {}: {}", display_refs.display(), errno_text(&error)));
            errors = true;
        }
    }
    // Root refs: regular files directly in the worktree's git directory.
    match fs::read_dir(&wt.git_dir) {
        Ok(entries) => {
            let mut names: Vec<Vec<u8>> = entries
                .flatten()
                .filter_map(|entry| {
                    let name = entry.file_name().as_bytes().to_vec();
                    if name.starts_with(b".") || name.ends_with(b".lock") {
                        return None;
                    }
                    if !is_root_ref(&name) {
                        return None;
                    }
                    let meta = fs::metadata(entry.path()).ok()?;
                    meta.is_file().then_some(name)
                })
                .collect();
            names.sort();
            for name in names {
                let mut report = prefix.clone();
                report.extend_from_slice(&name);
                let actual = wt.git_dir.join(OsStr::from_bytes(&name));
                let display = wt.display_git_dir.join(OsStr::from_bytes(&name));
                errors |= files_fsck_ref(run, &report, &display, &actual, RefFile::Regular);
            }
        }
        Err(error) => {
            run.error(format!("cannot open directory {}: {}", wt.display_git_dir.display(), errno_text(&error)));
            errors = true;
        }
    }
    if wt.is_main() {
        errors |= verify_packed_refs(run, &wt.git_dir)?;
    }
    Ok(errors)
}

fn scan_refs_entry(
    run: &Check<'_>,
    prefix: &[u8],
    actual: &Path,
    display: &Path,
    relative: &[u8],
) -> bool {
    let metadata = match fs::symlink_metadata(actual) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(error) => {
            run.error(format!("cannot read ref file '{}': {}", display.display(), errno_text(&error)));
            return true;
        }
    };
    if metadata.is_dir() {
        let mut errors = false;
        let mut entries: Vec<_> = match fs::read_dir(actual) {
            Ok(entries) => entries.flatten().collect(),
            Err(error) => {
                run.error(format!("failed to iterate over '{}': {}", display.display(), errno_text(&error)));
                return true;
            }
        };
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let name = entry.file_name().as_bytes().to_vec();
            let mut next_relative = relative.to_vec();
            if !next_relative.is_empty() {
                next_relative.push(b'/');
            }
            next_relative.extend_from_slice(&name);
            let child_actual = actual.join(entry.file_name());
            let child_display = display.join(entry.file_name());
            errors |= scan_refs_entry(run, prefix, &child_actual, &child_display, &next_relative);
        }
        return errors;
    }
    let filename = relative.rsplit(|&b| b == b'/').next().unwrap_or(relative);
    if !filename.starts_with(b".") && filename.ends_with(b".lock") {
        return false;
    }
    let mut refname = prefix.to_vec();
    refname.extend_from_slice(b"refs/");
    refname.extend_from_slice(relative);
    let kind = if metadata.file_type().is_symlink() {
        RefFile::Symlink
    } else if metadata.is_file() {
        RefFile::Regular
    } else {
        RefFile::Other
    };
    files_fsck_ref(run, &refname, display, actual, kind)
}

fn files_fsck_ref(run: &Check<'_>, refname: &[u8], display: &Path, actual: &Path, file: RefFile) -> bool {
    if run.flags.verbose {
        let mut line = b"Checking ".to_vec();
        line.extend_from_slice(refname);
        run.plain(line);
    }
    if file == RefFile::Other {
        return ref_report(run, refname, MsgId::BadRefFiletype, b"unexpected file type".to_vec());
    }
    let mut errors = false;
    if !is_root_ref(refname) && !check_refname_format(refname, RefNameOptions::default()) {
        errors |= ref_report(run, refname, MsgId::BadRefName, b"invalid refname format".to_vec());
    }
    if file == RefFile::Symlink {
        errors |= ref_report(run, refname, MsgId::SymlinkRef, b"use deprecated symbolic link for symref".to_vec());
        let real = resolved_symlink_path(actual);
        let git_dir = run.repository.git_dir.as_os_str().as_bytes();
        let mut prefix = git_dir.to_vec();
        while prefix.last() == Some(&b'/') {
            prefix.pop();
        }
        prefix.push(b'/');
        let referent = match real.strip_prefix(prefix.as_slice()) {
            Some(relative) => relative.to_vec(),
            None => real,
        };
        errors |= check_symref(run, refname, refname, &referent);
        return errors;
    }
    let bytes = match fs::read(actual) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return errors,
        Err(error) => {
            run.error(format!("cannot read ref file '{}': {}", display.display(), errno_text(&error)));
            return true;
        }
    };
    errors |= files_fsck_content(run, refname, &bytes);
    errors
}

fn next_component(remaining: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut at = 0;
    while at < remaining.len() && remaining[at] == b'/' {
        at += 1;
    }
    let end = remaining[at..]
        .iter()
        .position(|&byte| byte == b'/')
        .map_or(remaining.len(), |offset| at + offset);
    (remaining[at..end].to_vec(), remaining[end..].to_vec())
}

fn strip_last_component(resolved: &mut Vec<u8>) {
    if resolved == b"/" {
        return;
    }
    match resolved.iter().rposition(|&byte| byte == b'/') {
        Some(0) => resolved.truncate(1),
        Some(at) => resolved.truncate(at),
        None => resolved.clear(),
    }
}

fn join_remaining(target: &[u8], remaining: &[u8]) -> Vec<u8> {
    let mut combined = target.to_vec();
    if !remaining.is_empty() {
        if !combined.is_empty() && !combined.ends_with(b"/") {
            combined.push(b'/');
        }
        combined.extend_from_slice(remaining);
    }
    combined
}

/// Resolves symlinks and `.`/`..` in `path`, allowing a missing final component, as
/// upstream `strbuf_realpath` does for the refs check.
fn resolved_symlink_path(path: &Path) -> Vec<u8> {
    let bytes = path.as_os_str().as_bytes();
    let mut resolved;
    let mut remaining;
    if bytes.first() == Some(&b'/') {
        resolved = b"/".to_vec();
        remaining = bytes[1..].to_vec();
    } else {
        resolved = std::env::current_dir()
            .map(|dir| dir.as_os_str().as_bytes().to_vec())
            .unwrap_or_else(|_| b"/".to_vec());
        remaining = bytes.to_vec();
    }
    let mut links = 0usize;
    loop {
        let (component, rest) = next_component(&remaining);
        remaining = rest;
        if component.is_empty() || component == b"." {
            if remaining.is_empty() {
                break;
            }
            continue;
        }
        if component == b".." {
            strip_last_component(&mut resolved);
            if remaining.is_empty() {
                break;
            }
            continue;
        }
        if !resolved.ends_with(b"/") {
            resolved.push(b'/');
        }
        resolved.extend_from_slice(&component);
        let candidate = Path::new(OsStr::from_bytes(&resolved));
        match fs::symlink_metadata(candidate) {
            Ok(metadata) if metadata.file_type().is_symlink() && links < 40 => {
                links += 1;
                let Ok(target) = fs::read_link(candidate) else { break };
                let target = target.as_os_str().as_bytes();
                if target.first() == Some(&b'/') {
                    resolved = b"/".to_vec();
                    remaining = join_remaining(&target[1..], &remaining);
                } else {
                    strip_last_component(&mut resolved);
                    remaining = join_remaining(target, &remaining);
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {
                if !remaining.is_empty() {
                    break;
                }
            }
            Err(_) => break,
        }
        if remaining.is_empty() {
            break;
        }
    }
    resolved
}

fn files_fsck_content(run: &Check<'_>, refname: &[u8], bytes: &[u8]) -> bool {
    let content = cut_nul(bytes);
    if let Some(rest) = content.strip_prefix(b"ref:") {
        let mut at = 0;
        while at < rest.len() && is_c_space(rest[at]) {
            at += 1;
        }
        let referent = rest[at..].to_vec();
        return symref_target(run, refname, &referent, false);
    }
    let hash = run.repository.format.hash;
    let hex_len = hash.hex_len();
    let parsed = content
        .get(..hex_len)
        .and_then(|hex| Oid::from_hex(hash, hex))
        .filter(|_| content.len() == hex_len || is_c_space(content[hex_len]));
    let Some(oid) = parsed else {
        let trimmed = &content[..rtrim_len(content)];
        let mut detail = b"".to_vec();
        detail.extend_from_slice(trimmed);
        return ref_report(run, refname, MsgId::BadRefContent, detail);
    };
    let trailing = &content[hex_len..];
    if trailing.is_empty() {
        return ref_report(run, refname, MsgId::RefMissingNewline, b"misses LF at the end".to_vec());
    }
    if trailing[0] != b'\n' || trailing.len() > 1 {
        return ref_report(
            run,
            refname,
            MsgId::TrailingRefContent,
            message([&"has trailing garbage: '" as _, &trailing as _, &"'" as _]),
        );
    }
    check_oid(run, refname, &oid)
}

fn symref_target(run: &Check<'_>, refname: &[u8], referent: &[u8], symbolic_link: bool) -> bool {
    let mut errors = false;
    let trimmed = &referent[..rtrim_len(referent)];
    if !symbolic_link {
        let orig_len = referent.len();
        let orig_last = referent.last().copied().unwrap_or(0);
        if trimmed.len() == orig_len || (trimmed.len() < orig_len && orig_last != b'\n') {
            errors |= ref_report(run, refname, MsgId::RefMissingNewline, b"misses LF at the end".to_vec());
        }
        if trimmed.len() != orig_len && trimmed.len() + 1 != orig_len {
            errors |= ref_report(
                run,
                refname,
                MsgId::TrailingRefContent,
                b"has trailing whitespaces or newlines".to_vec(),
            );
        }
    }
    errors |= check_symref(run, refname, refname, trimmed);
    errors
}

fn verify_packed_refs(run: &Check<'_>, common_dir: &Path) -> Result<bool> {
    let path = common_dir.join("packed-refs");
    if run.flags.verbose {
        let mut line = b"Checking packed-refs file ".to_vec();
        line.extend_from_slice(path.as_os_str().as_bytes());
        run.plain(line);
    }
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            run.error(format!("unable to open '{}': {}", path.display(), errno_text(&error)));
            return Ok(true);
        }
    };
    if metadata.file_type().is_symlink() {
        return Ok(report_ref(run, b"packed-refs", MsgId::BadRefFiletype, b"not a regular file but a symlink"));
    }
    if !metadata.is_file() {
        return Ok(report_ref(run, b"packed-refs", MsgId::BadRefFiletype, b"not a regular file"));
    }
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) => {
            run.error(format!("unable to open '{}': {}", path.display(), errno_text(&error)));
            return Ok(true);
        }
    };
    if bytes.is_empty() {
        return Ok(report_ref(run, b"packed-refs", MsgId::EmptyPackedRefsFile, b"file is empty"));
    }
    let (errors, sorted) = packed_content(run, &bytes);
    if !errors && sorted {
        return Ok(packed_sorted(run, &bytes));
    }
    Ok(errors)
}

fn packed_line_path(number: usize) -> Vec<u8> {
    format!("packed-refs line {number}").into_bytes()
}

fn packed_next_line(
    run: &Check<'_>,
    bytes: &[u8],
    start: usize,
    line_number: usize,
) -> (usize, bool) {
    match bytes[start..].iter().position(|&b| b == b'\n') {
        Some(at) => (start + at, false),
        None => {
            let detail = message([
                &"'" as _,
                &(&bytes[start..]) as _,
                &"' is not terminated with a newline" as _,
            ]);
            let errors = report_ref(run, &packed_line_path(line_number), MsgId::PackedRefEntryNotTerminated, &detail);
            (bytes.len(), errors)
        }
    }
}

fn packed_content(run: &Check<'_>, bytes: &[u8]) -> (bool, bool) {
    let mut errors = false;
    let mut sorted = false;
    let mut start = 0usize;
    let mut line_number = 1usize;
    let (eol, first_err) = packed_next_line(run, bytes, start, line_number);
    errors |= first_err;
    if start < bytes.len() && bytes[start] == b'#' {
        let line = &bytes[start..eol.min(bytes.len())];
        if let Some(rest) = line.strip_prefix(b"# pack-refs with: ") {
            sorted = rest.split(|&b| b == b' ').any(|trait_| trait_ == b"sorted");
        } else {
            let detail = message([
                &"'" as _,
                &line as _,
                &"' does not start with '# pack-refs with: '" as _,
            ]);
            errors |= report_ref(run, b"packed-refs.header", MsgId::BadPackedRefHeader, &detail);
        }
        start = (eol + 1).min(bytes.len());
        line_number += 1;
    }
    while start < bytes.len() {
        let (eol, line_err) = packed_next_line(run, bytes, start, line_number);
        errors |= line_err;
        let line = &bytes[start..eol.min(bytes.len())];
        let mut refname = Vec::new();
        errors |= packed_main_line(run, line, line_number, &mut refname);
        start = (eol + 1).min(bytes.len());
        line_number += 1;
        if bytes[start..].first() == Some(&b'^') {
            let (eol, line_err) = packed_next_line(run, bytes, start, line_number);
            errors |= line_err;
            let line = &bytes[start..eol.min(bytes.len())];
            errors |= packed_peeled_line(run, line, line_number);
            start = (eol + 1).min(bytes.len());
            line_number += 1;
        }
    }
    (errors, sorted)
}

fn packed_main_line(run: &Check<'_>, line: &[u8], line_number: usize, _refname: &mut Vec<u8>) -> bool {
    let hash = run.repository.format.hash;
    let hex_len = hash.hex_len();
    let path = packed_line_path(line_number);
    let oid = line.get(..hex_len).and_then(|hex| Oid::from_hex(hash, hex));
    let Some(oid) = oid else {
        let detail = message([&"'" as _, &line as _, &"' has invalid oid" as _]);
        return report_ref(run, &path, MsgId::BadPackedRefEntry, &detail);
    };
    if line.len() <= hex_len || !is_c_space(line[hex_len]) {
        let rest = &line[hex_len.min(line.len())..];
        let detail = message([
            &"has no space after oid '" as _,
            &oid.to_string() as _,
            &"' but with '" as _,
            &rest as _,
            &"'" as _,
        ]);
        return report_ref(run, &path, MsgId::BadPackedRefEntry, &detail);
    }
    let refname = &line[hex_len + 1..];
    let mut errors = false;
    if refname.contains(&0) {
        let detail = message([&"refname '" as _, &refname as _, &"' contains NULL binaries" as _]);
        errors |= report_ref(run, &path, MsgId::BadPackedRefEntry, &detail);
    }
    if !check_refname_format(refname, RefNameOptions::default()) {
        let detail = message([&"has bad refname '" as _, &refname as _, &"'" as _]);
        errors |= report_ref(run, &path, MsgId::BadRefName, &detail);
    }
    errors
}

fn packed_peeled_line(run: &Check<'_>, line: &[u8], line_number: usize) -> bool {
    let hash = run.repository.format.hash;
    let hex_len = hash.hex_len();
    let rest = &line[1.min(line.len())..];
    let path = packed_line_path(line_number);
    let oid = rest.get(..hex_len).and_then(|hex| Oid::from_hex(hash, hex));
    let Some(_) = oid else {
        let detail = message([&"'" as _, &rest as _, &"' has invalid peeled oid" as _]);
        return report_ref(run, &path, MsgId::BadPackedRefEntry, &detail);
    };
    if rest.len() > hex_len {
        let tail = &rest[hex_len..];
        let detail = message([&"has trailing garbage after peeled oid '" as _, &tail as _, &"'" as _]);
        return report_ref(run, &path, MsgId::BadPackedRefEntry, &detail);
    }
    false
}

fn packed_sorted(run: &Check<'_>, bytes: &[u8]) -> bool {
    let hash = run.repository.format.hash;
    let hex_len = hash.hex_len();
    let mut line_number = 1usize;
    let mut start = 0usize;
    if bytes.first() == Some(&b'#') {
        start = bytes.iter().position(|&b| b == b'\n').map_or(bytes.len(), |at| at + 1);
        line_number += 1;
    }
    let mut former: Option<&[u8]> = None;
    while start < bytes.len() {
        let eol = bytes[start..].iter().position(|&b| b == b'\n').map_or(bytes.len(), |at| start + at);
        let line = &bytes[start..eol];
        if line.first() == Some(&b'^') {
            start = (eol + 1).min(bytes.len());
            line_number += 1;
            continue;
        }
        let refname = line.get(hex_len + 1..).unwrap_or(&[]);
        if let Some(previous) = former
            && refname <= previous
        {
            let path = packed_line_path(line_number);
            let detail = message([
                &"refname '" as _,
                &refname as _,
                &"' is less than previous refname '" as _,
                &previous as _,
                &"'" as _,
            ]);
            return report_ref(run, &path, MsgId::PackedRefUnsorted, &detail);
        }
        former = Some(refname);
        start = (eol + 1).min(bytes.len());
        line_number += 1;
    }
    false
}

fn is_branch(name: &[u8]) -> bool {
    name == b"HEAD" || name.starts_with(b"refs/heads/")
}

pub(super) fn snapshot_refs(
    run: &mut Run,
    arguments: &[Vec<u8>],
    include_reflogs: &mut bool,
) -> Result<Snapshot> {
    let mut snapshot = Vec::new();
    if !arguments.is_empty() {
        let resolved: Vec<std::result::Result<Oid, ()>> = {
            let names = crate::object_name::ObjectNames::new(
                run.repository,
                run.environment,
                run.directory,
                &run.refs,
                &run.odb,
            );
            let options = crate::object_name::Options { quiet: true, ..Default::default() };
            let mut resolved = Vec::new();
            for argument in arguments {
                match names.resolve(argument, &options)? {
                    crate::object_name::Answer::Found(found) => resolved.push(Ok(found.oid)),
                    _ => resolved.push(Err(())),
                }
            }
            resolved
        };
        for (argument, result) in arguments.iter().zip(resolved) {
            match result {
                Ok(oid) => {
                    if snapshot_one(run, argument, &oid)? {
                        snapshot.push((argument.clone(), oid));
                    }
                }
                Err(()) => {
                    let text = message([
                        &"invalid parameter: expected sha1, got '" as _,
                        &argument.as_slice() as _,
                        &"'" as _,
                    ]);
                    run.error(text);
                    run.errors |= ERROR_OBJECT;
                }
            }
        }
        *include_reflogs = false;
        return Ok(Snapshot { refs: snapshot, now: 0 });
    }
    let listed = run.refs.list_all(b"refs/")?;
    for item in listed {
        if let Ok(reference) = item
            && snapshot_one(run, &reference.name, &reference.oid)?
        {
            snapshot.push((reference.name, reference.oid));
        }
    }
    for wt in worktrees(run.repository)? {
        let name = if wt.is_current {
            b"HEAD".to_vec()
        } else if wt.is_main() {
            b"main-worktree/HEAD".to_vec()
        } else {
            let mut name = b"worktrees/".to_vec();
            name.extend_from_slice(wt.id.as_deref().unwrap_or_default());
            name.extend_from_slice(b"/HEAD");
            name
        };
        if let crate::refs::Resolution::Found { oid, .. } = run.refs.resolve(&name)?
            && !oid.is_null()
            && snapshot_one(run, &name, &oid)?
        {
            snapshot.push((name, oid));
        }
    }
    Ok(Snapshot { refs: snapshot, now: crate::date::current_time() })
}

fn snapshot_one(run: &mut Run, name: &[u8], oid: &Oid) -> Result<bool> {
    let found = match run.odb.read_verified(oid) {
        Ok(found) => found,
        Err(crate::odb::ReadError::Corrupt(_)) => None,
        Err(crate::odb::ReadError::Failed(error)) => return Err(error),
    };
    let object = match found {
        Some(object) => object,
        None => {
            if run.is_promised(oid)? {
                run.default_refs += 1;
                return Ok(false);
            }
            let text = message([
                &name as _,
                &": invalid sha1 pointer " as _,
                &oid.to_string() as _,
            ]);
            run.error(text);
            run.errors |= ERROR_REACHABLE;
            return Ok(false);
        }
    };
    let conflict = {
        let state = run.states.entry(*oid).or_default();
        match state.kind {
            None => {
                state.kind = Some(object.kind);
                false
            }
            Some(existing) if existing == object.kind => false,
            Some(existing) => {
                let text = format!("object {oid} is a {}, not a {}", existing.name(), object.kind.name());
                run.notices.error(text);
                true
            }
        }
    };
    if conflict {
        let text = message([&name as _, &": invalid sha1 pointer " as _, &oid.to_string() as _]);
        run.error(text);
        run.errors |= ERROR_REACHABLE;
        return Ok(false);
    }
    if object.kind != crate::object::ObjectKind::Commit && is_branch(name) {
        let text = message([&name as _, &": not a commit" as _]);
        run.error(text);
        run.errors |= ERROR_REFS;
    }
    run.default_refs += 1;
    Ok(true)
}

impl Run<'_> {
    pub(super) fn verify_references(&mut self) -> Result<bool> {
        let check = Check::new(self.repository, &self.options, &self.flags, self.notices.clone());
        verify_references(&check)
    }

    pub(super) fn snapshot_refs(
        &mut self,
        arguments: &[Vec<u8>],
        include_reflogs: &mut bool,
    ) -> Result<Snapshot> {
        snapshot_refs(self, arguments, include_reflogs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_refs_and_worktree_names_follow_upstream() {
        for good in [&b"HEAD"[..], b"ORIG_HEAD", b"MERGE_AUTOSTASH", b"AUTO_MERGE"] {
            assert!(is_root_ref(good), "{}", good.escape_ascii());
        }
        for bad in [&b"FETCH_HEAD"[..], b"MERGE_HEAD", b"COMMIT_EDITMSG", b"refs/heads/x"] {
            assert!(!is_root_ref(bad), "{}", bad.escape_ascii());
        }
        assert_eq!(stripped_worktree_ref(b"worktrees/other/HEAD"), b"HEAD");
        assert_eq!(stripped_worktree_ref(b"main-worktree/HEAD"), b"HEAD");
        assert_eq!(stripped_worktree_ref(b"worktrees/other/refs/heads/x"), b"worktrees/other/refs/heads/x");
    }

    #[test]
    fn reftable_table_names_follow_upstream() {
        for good in [
            &b"0x000000000001-0x000000000002-e4d12d59.ref"[..],
            b"0x1-0x2-3.log",
            b" 0x1-0x2-3.ref",
        ] {
            assert!(table_has_valid_name(good), "{}", good.escape_ascii());
        }
        for bad in [
            &b"foo-bar-e4d12d59.ref"[..],
            b"0x00000000zzzz-0x00000000zzzz-e4d12d59.ref",
            b"0x000000000001-0x000000000002-e4d12d59.abc",
            b"0x000000000001-0x000000000002-e4d12d59.refabc",
            b"broken.ref",
            b"0x1-0x2",
            b"10000000000000000-1-2.ref",
        ] {
            assert!(!table_has_valid_name(bad), "{}", bad.escape_ascii());
        }
    }
}
