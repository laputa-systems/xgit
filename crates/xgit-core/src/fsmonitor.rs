//! The file system monitor: hooks, the built-in daemon client, the index refresh that
//! applies its answers, and the daemon itself.
//!
//! Ported from upstream `fsmonitor.c`, `fsmonitor-settings.c`, `fsmonitor-ipc.c` and
//! `builtin/fsmonitor--daemon.c`.

pub mod client;
pub mod daemon;
mod ipc;
mod unicode;
mod watch;

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::{parse_bool, Config};
use crate::environment::Environment;
use crate::index::{Index, Stage};
use crate::odb::Odb;
use crate::repository::Repository;
use crate::run_command::{ChildProcess, Stream};
use crate::trace::TraceKey;
use crate::{Result, trace2};

pub(crate) static TRACE_FSMONITOR: TraceKey = TraceKey::new("GIT_TRACE_FSMONITOR");

pub(crate) fn trace_parts(parts: &[&[u8]]) {
    if !TRACE_FSMONITOR.want() {
        return;
    }
    let joined: Vec<u8> = parts.concat();
    TRACE_FSMONITOR.printf(&joined);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reason {
    Bare,
    Error,
    Remote,
    NoSockets,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mode {
    Disabled,
    Hook(PathBuf),
    Ipc,
    Incompatible(Reason),
}

fn maybe_flag(config: &Config, key: &str) -> Option<bool> {
    config.get(key).and_then(|entry| entry.value.as_deref().map_or(Some(true), parse_bool))
}

/// Upstream `lookup_fsmonitor_settings` followed by the compatibility check.
pub fn mode(repository: &Repository, environment: &Environment) -> Result<Mode> {
    let config = &repository.config;
    let wanted = match config.get("core.fsmonitor") {
        None => match environment.get("GIT_TEST_FSMONITOR") {
            Some(value) if !value.is_empty() => Mode::Hook(PathBuf::from(value)),
            _ => Mode::Disabled,
        },
        Some(entry) => match maybe_flag(config, "core.fsmonitor") {
            Some(true) => Mode::Ipc,
            Some(false) => Mode::Disabled,
            None => match entry.value.as_deref() {
                Some([]) | None => Mode::Disabled,
                Some(_) => match entry.path(environment)? {
                    Some(path) if !path.as_os_str().is_empty() => Mode::Hook(path),
                    _ => Mode::Disabled,
                },
            },
        },
    };
    if matches!(wanted, Mode::Disabled) {
        return Ok(Mode::Disabled);
    }
    match incompatible(repository, matches!(wanted, Mode::Ipc))? {
        Some(reason) => Ok(Mode::Incompatible(reason)),
        None => Ok(wanted),
    }
}

fn incompatible(repository: &Repository, ipc: bool) -> Result<Option<Reason>> {
    let Some(work_tree) = repository.work_tree.as_deref() else {
        return Ok(Some(Reason::Bare));
    };
    #[cfg(target_os = "macos")]
    {
        if fs_is_remote(work_tree)? {
            let allowed = repository.config.flag("fsmonitor.allowremote")?.unwrap_or(false);
            if !allowed {
                return Ok(Some(Reason::Remote));
            }
        }
        if ipc {
            let socket_dir = ipc::socket_path(repository);
            let dir = socket_dir.parent().unwrap_or(work_tree);
            if let Some((remote, typename)) = fs_info(dir) {
                if remote || typename.eq_ignore_ascii_case(b"msdos") || typename.eq_ignore_ascii_case(b"ntfs") {
                    return Ok(Some(Reason::NoSockets));
                }
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = ipc;
    Ok(None)
}

#[cfg(target_os = "macos")]
fn fs_info(path: &std::path::Path) -> Option<(bool, Vec<u8>)> {
    let fs = rustix::fs::statfs(path).ok()?;
    let remote = fs.f_flags & (libc::MNT_LOCAL as u32) == 0;
    let name = fs.f_fstypename.iter().take_while(|&&byte| byte != 0).map(|&byte| byte as u8).collect();
    Some((remote, name))
}

#[cfg(target_os = "macos")]
fn fs_is_remote(path: &std::path::Path) -> Result<bool> {
    Ok(fs_info(path).is_some_and(|(remote, _)| remote))
}

pub fn enabled(repository: &Repository, environment: &Environment) -> bool {
    matches!(mode(repository, environment), Ok(Mode::Hook(_) | Mode::Ipc))
}

/// Upstream `fsm_settings__get_incompatible_msg`.
pub fn incompatible_message(repository: &Repository, reason: &Reason) -> Vec<u8> {
    use crate::error::message;
    let worktree = repository
        .work_tree
        .as_deref()
        .map(|path| path.as_os_str().as_bytes().to_vec())
        .unwrap_or_default();
    match reason {
        Reason::Bare => {
            let cwd = repository.setup.directory.as_os_str().as_bytes();
            message([&"bare repository '" as _, &cwd as _, &"' is incompatible with fsmonitor" as _])
        }
        Reason::Error => {
            message([&"repository '" as _, &worktree as _, &"' is incompatible with fsmonitor due to errors" as _])
        }
        Reason::Remote => {
            message([&"remote repository '" as _, &worktree as _, &"' is incompatible with fsmonitor" as _])
        }
        Reason::NoSockets => {
            let socket = ipc::socket_path(repository);
            let dir = socket.parent().unwrap_or(std::path::Path::new(""));
            message([
                &"socket directory '" as _,
                &dir.as_os_str().as_bytes() as _,
                &"' is incompatible with fsmonitor due to lack of Unix sockets support" as _,
            ])
        }
    }
}

fn now_token() -> Vec<u8> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    nanos.to_string().into_bytes()
}

struct Query {
    token: Vec<u8>,
    paths: Vec<Vec<u8>>,
    trivial: bool,
}

fn run_hook(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    path: &std::path::Path,
    version: &str,
    token: &[u8],
) -> (i32, Vec<u8>) {
    let arguments = vec![
        OsString::from(path.as_os_str()),
        OsString::from(version),
        OsString::from(std::ffi::OsStr::from_bytes(token)),
    ];
    let mut process = ChildProcess::new(environment, arguments);
    process.shell = true;
    process.directory = repository.work_tree.as_deref();
    process.stdin = Stream::Null;
    process.stdout = Stream::Pipe;
    process.stderr = Stream::Inherit;
    let region = trace2::Region::new("fsm_hook", "query", None);
    trace2::region_enter(&region);
    let result = match process.start(odb.notices()) {
        Ok(mut running) => {
            let exchange = running.exchange(b"");
            let code = running.finish();
            if code == 0 {
                trace2::data_integer("fsm_hook", None, "query/response-length", exchange.output.len() as i64);
            } else {
                trace2::data_integer("fsm_hook", None, "query/failed", i64::from(code));
            }
            (code, exchange.output)
        }
        Err(_) => {
            trace2::data_integer("fsm_hook", None, "query/failed", 1);
            (-1, Vec::new())
        }
    };
    trace2::region_leave(&region);
    result
}

fn split_paths(rest: &[u8]) -> (bool, Vec<Vec<u8>>) {
    if rest.first() == Some(&b'/') {
        return (true, Vec::new());
    }
    let paths = rest
        .split(|&b| b == 0)
        .filter(|path| !path.is_empty())
        .map(<[u8]>::to_vec)
        .collect();
    (false, paths)
}

fn query_hook(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    path: &std::path::Path,
    version: Option<i64>,
    token: &[u8],
) -> Option<Query> {
    let try_v2 = || -> Option<Query> {
        let (code, output) = run_hook(repository, environment, odb, path, "2", token);
        if code != 0 {
            return None;
        }
        let end = output.iter().position(|&b| b == 0)?;
        let new_token = &output[..end];
        if new_token.is_empty() {
            return None;
        }
        let rest = output.get(end + 1..).unwrap_or_default();
        let (trivial, paths) = split_paths(rest);
        Some(Query { token: new_token.to_vec(), paths, trivial })
    };
    let try_v1 = || -> Option<Query> {
        let token = now_token();
        let (code, output) = run_hook(repository, environment, odb, path, "1", &token);
        if code != 0 {
            return None;
        }
        let (trivial, paths) = split_paths(&output);
        Some(Query { token, paths, trivial })
    };
    match version {
        Some(1) => try_v1(),
        Some(2) => try_v2(),
        _ => try_v2().or_else(try_v1),
    }
}

fn parse_ipc_answer(answer: &[u8]) -> Option<Query> {
    let end = answer.iter().position(|&b| b == 0)?;
    let token = &answer[..end];
    if token.is_empty() {
        return None;
    }
    let rest = answer.get(end + 1..).unwrap_or_default();
    let (trivial, paths) = split_paths(rest);
    Some(Query { token: token.to_vec(), paths, trivial })
}

fn index_name_pos(index: &Index, name: &[u8]) -> i32 {
    let entries = index.entries();
    let at = entries.partition_point(|entry| entry.path.as_slice() < name);
    if at < entries.len() && entries[at].path == name && entries[at].stage == Stage::Merged {
        at as i32
    } else {
        -(at as i32) - 1
    }
}

fn invalidate_entry(index: &mut Index, at: usize) -> bool {
    let entries = index.fsmonitor_entries_mut();
    let Some(entry) = entries.get_mut(at) else { return false };
    if !entry.fsmonitor_valid {
        return false;
    }
    let path = entry.path.clone();
    entry.fsmonitor_valid = false;
    trace_parts(&[b"fsmonitor_refresh_callback INV: '", &path, b"'"]);
    true
}

fn invalidate_untracked(
    index: &mut Index,
    path: &[u8],
    hash_len: usize,
    settings: &crate::index::Settings,
) {
    let trimmed = path.strip_suffix(b"/").unwrap_or(path);
    if trimmed.is_empty() || !crate::index::verify_path(trimmed, 0, settings) {
        return;
    }
    let Some(data) = index.extension(*b"UNTR") else { return };
    let Some(mut cache) = crate::untracked_cache::UntrackedCache::read(data, hash_len) else {
        return;
    };
    cache.invalidate_path(trimmed);
    let encoded = cache.encode(hash_len);
    if encoded != data {
        index.set_extension(*b"UNTR", encoded);
    }
}

fn handle_trailing_slash(index: &mut Index, name: &[u8], pos: i32) -> usize {
    let entries = index.entries();
    let mut at = if pos < 0 { (-pos - 1) as usize } else { pos as usize };
    let mut count = 0;
    while at < entries.len() && entries[at].path.starts_with(name) {
        at += 1;
        count += 1;
    }
    let start = if pos < 0 { (-pos - 1) as usize } else { pos as usize };
    for index_at in start..start + count {
        invalidate_entry(index, index_at);
    }
    count
}

fn invalidate_reported(
    index: &mut Index,
    name: &[u8],
    pos: i32,
    ignore_case: bool,
    hash_len: usize,
    settings: &crate::index::Settings,
) -> usize {
    if name.is_empty() {
        return 0;
    }
    let pos_text = pos.to_string();
    trace_parts(&[b"fsmonitor_refresh_callback '", name, b"' (pos ", pos_text.as_bytes(), b")"]);
    invalidate_untracked(index, name, hash_len, settings);
    let mut nr = if name.ends_with(b"/") {
        handle_trailing_slash(index, name, pos)
    } else {
        match index_name_pos(index, name) {
            exact if exact >= 0 => usize::from(invalidate_entry(index, exact as usize)),
            _ => {
                let work = [name, b"/"].concat();
                let work_pos = index_name_pos(index, &work);
                handle_trailing_slash(index, &work, work_pos)
            }
        }
    };
    if nr == 0 && ignore_case {
        if let Some((at, canonical)) = index
            .entries()
            .iter()
            .enumerate()
            .find(|(_, entry)| entry.stage == Stage::Merged && as_bytes_eq_ignore_case(&entry.path, name))
            .map(|(at, entry)| (at, entry.path.clone()))
        {
            trace_parts(&[
                b"fsmonitor_refresh_callback MAP: '",
                name,
                b"' '",
                &canonical,
                b"'",
            ]);
            invalidate_untracked(index, &canonical, hash_len, settings);
            invalidate_entry(index, at);
            nr = 1;
        } else if let Some(canonical) = find_icase_directory(index, name) {
            trace_parts(&[
                b"fsmonitor_refresh_callback MAP: '",
                name,
                b"' '",
                &canonical,
                b"'",
            ]);
            invalidate_untracked(index, &canonical, hash_len, settings);
            let dir = [canonical.as_slice(), b"/"].concat();
            let dir_pos = index_name_pos(index, &dir);
            nr = handle_trailing_slash(index, &dir, dir_pos);
        }
    }
    if nr > 0 {
        let count = nr.to_string();
        trace_parts(&[b"fsmonitor_refresh_callback CNT: ", count.as_bytes()]);
    }
    nr
}

fn as_bytes_eq_ignore_case(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len() && left.iter().zip(right).all(|(a, b)| a.eq_ignore_ascii_case(b))
}

fn split_dir(path: &[u8]) -> Option<(&[u8], &[u8])> {
    let slash = path.iter().rposition(|&byte| byte == b'/')?;
    Some((&path[..slash], &path[slash + 1..]))
}

fn find_icase_directory(index: &Index, name: &[u8]) -> Option<Vec<u8>> {
    let trimmed = name.strip_suffix(b"/").unwrap_or(name);
    let wanted_dir = if name.ends_with(b"/") { trimmed } else { split_dir(trimmed)?.0 };
    for entry in index.entries() {
        let Some((canonical_dir, _)) = split_dir(&entry.path) else { continue };
        if canonical_dir.len() == wanted_dir.len() && as_bytes_eq_ignore_case(canonical_dir, wanted_dir) {
            return Some(canonical_dir.to_vec());
        }
    }
    None
}

/// Applies what the file system monitor knows to the entries of an index that was just read.
/// Upstream `tweak_fsmonitor` followed by `refresh_fsmonitor` and `apply_results`.
pub fn refresh_index(
    index: &mut Index,
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
) -> Result<()> {
    let mode = mode(repository, environment)?;
    let token_before = index.fsmonitor_token().map(<[u8]>::to_vec);
    let valid_before: Vec<bool> = index.entries().iter().map(|entry| entry.fsmonitor_valid).collect();
    let ignore_case = repository.config.flag("core.ignorecase")?.unwrap_or(false);
    let settings = crate::index::Settings::from_config(&repository.config)?;
    let hash_len = repository.format.hash.raw_len();

    match &mode {
        Mode::Disabled | Mode::Incompatible(_) => {
            if token_before.is_some() {
                trace_parts(&[b"remove fsmonitor"]);
                index.set_fsmonitor_token(None);
                index.remove_fsmonitor_extension();
            }
            for entry in index.fsmonitor_entries_mut() {
                entry.fsmonitor_valid = false;
            }
            index.set_fsmonitor_refresh(false, Vec::new(), false);
        }
        Mode::Hook(path) => {
            let mut token = token_before.clone();
            let mut added = false;
            if token.is_none() {
                trace_parts(&[b"add fsmonitor"]);
                token = Some(now_token());
                for entry in index.fsmonitor_entries_mut() {
                    entry.fsmonitor_valid = false;
                }
                added = true;
            }
            trace_parts(&[b"refresh fsmonitor"]);
            let sent = token.clone().unwrap_or_default();
            let version = match repository.config.integer("core.fsmonitorhookversion") {
                Ok(Some(1)) => Some(1),
                Ok(Some(2)) => Some(2),
                _ => None,
            };
            let answer = query_hook(repository, environment, odb, path, version, &sent);
            apply_query(
                index,
                answer,
                token,
                token_before,
                Some("fsm_hook"),
                ignore_case,
                hash_len,
                added,
                &settings,
            );
        }
        Mode::Ipc => {
            let mut token = token_before.clone();
            let mut added = false;
            if token.is_none() {
                trace_parts(&[b"add fsmonitor"]);
                token = Some(now_token());
                for entry in index.fsmonitor_entries_mut() {
                    entry.fsmonitor_valid = false;
                }
                added = true;
            }
            trace_parts(&[b"refresh fsmonitor"]);
            let sent = token.clone().unwrap_or_default();
            let answer = client::query_daemon(repository, environment, odb, &sent)
                .and_then(|answer| parse_ipc_answer(&answer));
            apply_query(
                index,
                answer,
                Some(b"builtin:fake".to_vec()),
                token_before,
                Some("fsm_client"),
                ignore_case,
                hash_len,
                added,
                &settings,
            );
        }
    }

    let bits_changed = valid_before
        .iter()
        .zip(index.entries())
        .any(|(before, entry)| *before != entry.fsmonitor_valid);
    if bits_changed {
        index.mark_changed();
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_query(
    index: &mut Index,
    answer: Option<Query>,
    failure_token: Option<Vec<u8>>,
    token_before: Option<Vec<u8>>,
    category: Option<&str>,
    ignore_case: bool,
    hash_len: usize,
    added: bool,
    settings: &crate::index::Settings,
) {
    match answer {
        Some(query) if !query.trivial => {
            for path in &query.paths {
                let pos = index_name_pos(index, path);
                invalidate_reported(index, path, pos, ignore_case, hash_len, settings);
            }
            index.set_fsmonitor_token(Some(query.token));
            index.set_fsmonitor_refresh(true, query.paths, true);
        }
        Some(query) => {
            if category == Some("fsm_client") {
                trace2::data_integer("fsm_client", None, "query/trivial-response", 1);
            } else {
                trace2::data_integer("fsm_hook", None, "query/trivial-response", 1);
            }
            for entry in index.fsmonitor_entries_mut() {
                entry.fsmonitor_valid = false;
            }
            index.set_fsmonitor_token(Some(query.token));
            index.set_fsmonitor_refresh(true, Vec::new(), false);
        }
        None => {
            for entry in index.fsmonitor_entries_mut() {
                entry.fsmonitor_valid = false;
            }
            index.set_fsmonitor_token(failure_token);
            index.set_fsmonitor_refresh(true, Vec::new(), false);
        }
    }
    if added || token_before != index.fsmonitor_token().map(<[u8]>::to_vec) {
        index.mark_changed();
    }
    index.refresh_fsmonitor_extension();
}

/// Removes the file system monitor's extension from an index that is about to be written,
/// as `update-index --no-fsmonitor` does.
pub fn remove_fsmonitor(index: &mut Index) {
    let had_token = index.fsmonitor_token().is_some();
    let had_valid = index.entries().iter().any(|entry| entry.fsmonitor_valid);
    if had_token {
        trace_parts(&[b"remove fsmonitor"]);
    }
    index.set_fsmonitor_token(None);
    index.remove_fsmonitor_extension();
    for entry in index.fsmonitor_entries_mut() {
        entry.fsmonitor_valid = false;
    }
    if had_token || had_valid {
        index.mark_changed();
    }
    index.set_fsmonitor_refresh(false, Vec::new(), false);
}

fn stat_differs(stat: &crate::untracked_cache::StatData, meta: &std::fs::Metadata) -> bool {
    stat.ctime_sec != meta.ctime() as u32
        || stat.ctime_nsec != meta.ctime_nsec() as u32
        || stat.mtime_sec != meta.mtime() as u32
        || stat.mtime_nsec != meta.mtime_nsec() as u32
        || stat.ino != meta.ino() as u32
        || stat.uid != meta.uid()
        || stat.gid != meta.gid()
        || stat.size != meta.size() as u32
}

fn invalidate_stale_nodes(node: &mut crate::untracked_cache::DirNode, path: &Path) -> bool {
    let mut changed = false;
    if node.valid {
        let stale = match std::fs::symlink_metadata(path) {
            Ok(meta) => stat_differs(&node.stat, &meta),
            Err(_) => true,
        };
        if stale {
            node.valid = false;
            node.untracked.clear();
            changed = true;
        }
    }
    for child in &mut node.dirs {
        if !child.recurse {
            continue;
        }
        let child_path = path.join(OsStr::from_bytes(&child.name));
        if invalidate_stale_nodes(child, &child_path) {
            changed = true;
        }
    }
    changed
}

/// Upstream `untracked_cache_invalidate_stale_dirs`: before saving a new monitor token next to
/// an untracked cache that a trivial response did not validate, drop directories whose stat no
/// longer matches the filesystem.
pub(crate) fn invalidate_stale_untracked(index: &mut Index, work_tree: Option<&Path>, hash_len: usize) {
    let Some(data) = index.extension(*b"UNTR").map(<[u8]>::to_vec) else { return };
    let Some(mut cache) = crate::untracked_cache::UntrackedCache::read(&data, hash_len) else { return };
    let mut changed = false;
    if let Some(root) = cache.root.as_mut() {
        match work_tree {
            None => {
                if root.valid {
                    root.valid = false;
                    root.untracked.clear();
                    changed = true;
                }
            }
            Some(base) => changed = invalidate_stale_nodes(root, base),
        }
    }
    if changed {
        let encoded = cache.encode(hash_len);
        if encoded != data {
            index.set_extension(*b"UNTR", encoded);
        }
    }
}

/// Adds the monitor state to an index that is about to be written, as `update-index --fsmonitor`.
pub fn add_fsmonitor(index: &mut Index) {
    if index.fsmonitor_token().is_some() {
        return;
    }
    trace_parts(&[b"add fsmonitor"]);
    index.set_fsmonitor_token(Some(now_token()));
    for entry in index.fsmonitor_entries_mut() {
        entry.fsmonitor_valid = false;
    }
    index.set_fsmonitor_refresh(true, Vec::new(), true);
    index.mark_changed();
    index.refresh_fsmonitor_extension();
}
