//! Expiring and deleting reflog entries, following upstream `reflog.c`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;

use crate::commit_object::Headers;
use crate::config::{self, Config};
use crate::date;
use crate::object::ObjectKind;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::refs::{ReflogExpiry, Refs, Resolution, UpdateContext};
use crate::repository::Repository;
use crate::tree;
use crate::wildmatch::{self, Flags as WildFlags};
use crate::error::message;
use crate::{Error, Result};

use super::ReflogEntry;

/// Upstream `struct reflog_expire_entry_option`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PatternExpiry {
    pattern: Vec<u8>,
    expire_total: u64,
    expire_unreachable: u64,
}

/// What one ref's entries expire at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RefExpiry {
    pub expire_total: u64,
    pub expire_unreachable: u64,
}

/// Upstream `struct reflog_expire_options`.
#[derive(Clone, Debug)]
pub struct ExpireOptions {
    default_total: u64,
    default_unreachable: u64,
    pub expire_total: u64,
    pub expire_unreachable: u64,
    pub explicit_total: bool,
    pub explicit_unreachable: bool,
    entries: Vec<PatternExpiry>,
    pub stalefix: bool,
    pub rewrite: bool,
    pub update_ref: bool,
    pub dry_run: bool,
    pub verbose: bool,
    pub now: i64,
}

impl ExpireOptions {
    /// Upstream `REFLOG_EXPIRE_OPTIONS_INIT(now)` then `reflog_expire_config`.
    pub fn from_config(config: &Config, now: i64) -> Result<Self> {
        let ago = |seconds: i64| u64::try_from(now.saturating_sub(seconds)).unwrap_or(0);
        let mut options = Self {
            default_total: ago(90 * 24 * 3600),
            default_unreachable: ago(30 * 24 * 3600),
            expire_total: 0,
            expire_unreachable: 0,
            explicit_total: false,
            explicit_unreachable: false,
            entries: Vec::new(),
            stalefix: false,
            rewrite: false,
            update_ref: false,
            dry_run: false,
            verbose: false,
            now,
        };
        for entry in config.entries() {
            let Some((pattern, key)) = config::split_key(&entry.key, "gc") else { continue };
            let slot = match key {
                b"reflogexpire" => 0,
                b"reflogexpireunreachable" => 1,
                _ => continue,
            };
            let value = entry.string()?;
            let Some(expire) = date::parse_expiry_date(value, now) else {
                let text = format!("'{}' for '{}' is not a valid timestamp", String::from_utf8_lossy(value), entry.key.escape_ascii());
                return Err(Error::failed(text.into_bytes()));
            };
            match pattern {
                None if slot == 0 => options.default_total = expire,
                None => options.default_unreachable = expire,
                Some(pattern) => {
                    let at = match options.entries.iter().position(|existing| existing.pattern == pattern) {
                        Some(at) => at,
                        None => {
                            options.entries.push(PatternExpiry {
                                pattern: pattern.to_vec(),
                                expire_total: 0,
                                expire_unreachable: 0,
                            });
                            options.entries.len() - 1
                        }
                    };
                    if slot == 0 {
                        options.entries[at].expire_total = expire;
                    } else {
                        options.entries[at].expire_unreachable = expire;
                    }
                }
            }
        }
        Ok(options)
    }

    /// Upstream `reflog_expire_options_set_refname`.
    pub fn for_ref(&self, refname: &[u8]) -> RefExpiry {
        if self.explicit_total && self.explicit_unreachable {
            return RefExpiry { expire_total: self.expire_total, expire_unreachable: self.expire_unreachable };
        }
        for entry in &self.entries {
            if wildmatch::matches(&entry.pattern, refname, WildFlags::default()) {
                return RefExpiry {
                    expire_total: if self.explicit_total { self.expire_total } else { entry.expire_total },
                    expire_unreachable: if self.explicit_unreachable {
                        self.expire_unreachable
                    } else {
                        entry.expire_unreachable
                    },
                };
            }
        }
        if refname == b"refs/stash" {
            return RefExpiry {
                expire_total: if self.explicit_total { self.expire_total } else { 0 },
                expire_unreachable: if self.explicit_unreachable { self.expire_unreachable } else { 0 },
            };
        }
        RefExpiry {
            expire_total: if self.explicit_total { self.expire_total } else { self.default_total },
            expire_unreachable: if self.explicit_unreachable { self.expire_unreachable } else { self.default_unreachable },
        }
    }
}

/// The flags `git reflog delete` takes, as upstream `EXPIRE_REFLOGS_*`.
#[derive(Clone, Copy, Debug, Default)]
pub struct DeleteFlags {
    pub dry_run: bool,
    pub rewrite: bool,
    pub update_ref: bool,
    pub verbose: bool,
}

fn read_commit_headers(odb: &Odb, oid: &Oid) -> Option<Headers> {
    let Ok(Some(object)) = odb.read(oid) else { return None };
    if object.kind != ObjectKind::Commit {
        return None;
    }
    Headers::parse(oid, &object.data).ok()
}

/// Follows tags from `oid` to a commit, silently as `lookup_commit_reference_gently(..., 1)`.
fn resolve_commit(odb: &Odb, oid: &Oid) -> Option<Oid> {
    let mut current = *oid;
    let mut seen = HashSet::new();
    for _ in 0..64 {
        if !seen.insert(current) {
            return None;
        }
        let Ok(Some(object)) = odb.read(&current) else { return None };
        match object.kind {
            ObjectKind::Commit => return Some(current),
            ObjectKind::Tag => {
                let tag = crate::odb::Tag::parse(&current, &object.data).ok().flatten()?;
                current = tag.target;
            }
            ObjectKind::Tree | ObjectKind::Blob => return None,
        }
    }
    None
}

fn commit_of_origin(odb: &Odb, oid: &Oid) -> Option<Oid> {
    if oid.is_null() {
        return None;
    }
    resolve_commit(odb, oid)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnreachableKind {
    Normal,
    Always,
    Head,
}

struct ReachState {
    kind: UnreachableKind,
    reachable: HashSet<Oid>,
}

fn is_current_worktree_name(name: &[u8]) -> bool {
    let root = !name.is_empty() && name.iter().all(|&byte| byte.is_ascii_uppercase() || byte == b'-' || byte == b'_');
    root || [&b"refs/worktree/"[..], b"refs/bisect/", b"refs/rewritten/"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

fn bare_ref(name: &[u8]) -> &[u8] {
    if let Some(rest) = name.strip_prefix(b"worktrees/")
        && let Some(slash) = rest.iter().position(|&byte| byte == b'/')
        && is_current_worktree_name(&rest[slash + 1..])
    {
        return &rest[slash + 1..];
    }
    if let Some(bare) = name.strip_prefix(b"main-worktree/")
        && is_current_worktree_name(bare)
    {
        return bare;
    }
    name
}

fn collect_reachable(odb: &Odb, tips: impl IntoIterator<Item = Oid>) -> HashSet<Oid> {
    let mut reachable = HashSet::new();
    let mut failed = HashSet::new();
    let mut pending: Vec<Oid> = tips.into_iter().collect();
    while let Some(oid) = pending.pop() {
        if reachable.contains(&oid) || failed.contains(&oid) {
            continue;
        }
        let Some(headers) = read_commit_headers(odb, &oid) else {
            failed.insert(oid);
            continue;
        };
        reachable.insert(oid);
        for parent in headers.parents {
            if !parent.is_null() && !reachable.contains(&parent) {
                pending.push(parent);
            }
        }
    }
    reachable
}

fn reach_state(refs: &Refs, odb: &Odb, name: &[u8], expiry: RefExpiry) -> Result<ReachState> {
    let always = || ReachState { kind: UnreachableKind::Always, reachable: HashSet::new() };
    if expiry.expire_unreachable == 0 || expiry.expire_unreachable <= expiry.expire_total {
        return Ok(always());
    }
    if bare_ref(name) == b"HEAD" {
        let mut tips = Vec::new();
        for reference in refs.list(b"refs/")? {
            if reference.is_symbolic {
                continue;
            }
            if let Some(commit) = resolve_commit(odb, &reference.oid) {
                tips.push(commit);
            }
        }
        return Ok(ReachState { kind: UnreachableKind::Head, reachable: collect_reachable(odb, tips) });
    }
    let Resolution::Found { oid, .. } = refs.resolve(name)? else { return Ok(always()) };
    let Some(commit) = resolve_commit(odb, &oid) else { return Ok(always()) };
    Ok(ReachState { kind: UnreachableKind::Normal, reachable: collect_reachable(odb, [commit]) })
}

impl ReachState {
    fn is_unreachable(&self, odb: &Odb, oid: &Oid) -> bool {
        match self.kind {
            UnreachableKind::Always => true,
            UnreachableKind::Normal | UnreachableKind::Head => match commit_of_origin(odb, oid) {
                Some(commit) => !self.reachable.contains(&commit),
                None => false,
            },
        }
    }
}

struct StaleCache {
    commits: HashMap<Oid, bool>,
    trees: HashMap<Oid, bool>,
    visiting: HashSet<Oid>,
}

impl StaleCache {
    fn new() -> Self {
        Self { commits: HashMap::new(), trees: HashMap::new(), visiting: HashSet::new() }
    }

    fn tree_complete(&mut self, odb: &Odb, oid: &Oid) -> bool {
        if let Some(&done) = self.trees.get(oid) {
            return done;
        }
        let complete = (|| -> bool {
            let Ok(Some(object)) = odb.read(oid) else { return false };
            if object.kind != ObjectKind::Tree {
                return false;
            }
            for entry in tree::entries(&object.data, oid.kind()) {
                let Ok(entry) = entry else { return false };
                match odb.exists(&entry.oid) {
                    Ok(true) => {}
                    _ => return false,
                }
                if entry.mode.is_directory() && !self.tree_complete(odb, &entry.oid) {
                    return false;
                }
            }
            true
        })();
        self.trees.insert(*oid, complete);
        complete
    }

    fn commit_complete(&mut self, odb: &Odb, oid: &Oid) -> bool {
        if let Some(&done) = self.commits.get(oid) {
            return done;
        }
        if !self.visiting.insert(*oid) {
            return false;
        }
        let complete = (|| -> bool {
            let Some(headers) = read_commit_headers(odb, oid) else { return false };
            if !self.tree_complete(odb, &headers.tree) {
                return false;
            }
            for parent in headers.parents {
                if !parent.is_null() && !self.commit_complete(odb, &parent) {
                    return false;
                }
            }
            true
        })();
        self.visiting.remove(oid);
        self.commits.insert(*oid, complete);
        complete
    }

    fn keep_entry(&mut self, odb: &Odb, oid: &Oid) -> bool {
        if oid.is_null() {
            return true;
        }
        match resolve_commit(odb, oid) {
            Some(commit) => self.commit_complete(odb, &commit),
            None => false,
        }
    }
}

fn should_expire(
    entry: &ReflogEntry,
    expiry: RefExpiry,
    odb: &Odb,
    reach: &ReachState,
    stale: Option<&mut StaleCache>,
) -> bool {
    let timestamp = u64::try_from(entry.time).unwrap_or(0);
    if timestamp < expiry.expire_total {
        return true;
    }
    if let Some(cache) = stale
        && (!cache.keep_entry(odb, &entry.old) || !cache.keep_entry(odb, &entry.new))
    {
        return true;
    }
    if timestamp < expiry.expire_unreachable {
        match reach.kind {
            UnreachableKind::Always => return true,
            UnreachableKind::Normal | UnreachableKind::Head => {
                if reach.is_unreachable(odb, &entry.old) || reach.is_unreachable(odb, &entry.new) {
                    return true;
                }
            }
        }
    }
    false
}

fn note_verbose(out: &mut Vec<u8>, expire: bool, dry_run: bool, message: &[u8]) {
    let prefix: &[u8] = if !expire {
        b"keep "
    } else if dry_run {
        b"would prune "
    } else {
        b"prune "
    };
    out.extend_from_slice(prefix);
    out.extend_from_slice(message);
    out.push(b'\n');
}

/// Expires one reflog, as upstream `refs_reflog_expire` with `reflog_expiry_prepare` and
/// `should_expire_reflog_ent` does.
pub fn expire_ref(
    refs: &Refs,
    update: &UpdateContext<'_>,
    name: &[u8],
    options: &ExpireOptions,
    out: &mut Vec<u8>,
) -> Result<()> {
    let expiry = options.for_ref(name);
    let reach = reach_state(refs, update.odb, name, expiry)?;
    let mut stale = options.stalefix.then(StaleCache::new);
    let verbose = options.verbose;
    let dry_run = options.dry_run;
    let mut drops = |entry: &ReflogEntry| -> bool {
        let expire = should_expire(entry, expiry, update.odb, &reach, stale.as_mut());
        if verbose {
            note_verbose(out, expire, dry_run, &entry.message);
        }
        expire
    };
    refs.expire_reflog(name, ReflogExpiry {
        drops: &mut drops,
        rewrite: options.rewrite,
        update_ref: options.update_ref,
        dry_run: options.dry_run,
    }, update)
}

/// Deletes entries named by `<ref>@{<specifier>}`, as upstream `reflog_delete`.
pub fn delete_rev(
    refs: &Refs,
    update: &UpdateContext<'_>,
    rev: &[u8],
    flags: DeleteFlags,
    out: &mut Vec<u8>,
) -> Result<()> {
    let Some(at) = rev.windows(2).position(|pair| pair == b"@{") else {
        return Err(Error::failed(message([&"not a reflog: " as _, &rev as _])));
    };
    let Some(name) = super::walk::dwim_log(refs, &rev[..at])? else {
        return Err(Error::failed(message([&"no reflog for '" as _, &rev as _, &"'" as _])));
    };
    let rest = &rev[at + 2..];
    let entries = refs.reflog(&name)?.map_or_else(Vec::new, |log| log.entries);
    let mut digits = 0;
    while rest.get(digits).is_some_and(u8::is_ascii_digit) {
        digits += 1;
    }
    let remaining = if rest.get(digits) == Some(&b'}') {
        let recno = rest[..digits]
            .iter()
            .fold(0i64, |value, &digit| value.saturating_mul(10).saturating_add(i64::from(digit - b'0')));
        i64::try_from(entries.len()).unwrap_or(i64::MAX).saturating_sub(recno)
    } else {
        let when = date::approxidate(rest, date::now(update.environment));
        let limit = u64::try_from(when).unwrap_or(0);
        entries
            .iter()
            .filter(|entry| limit == 0 || u64::try_from(entry.time).unwrap_or(0) < limit)
            .count() as i64
    };
    let dry_run = flags.dry_run;
    let verbose = flags.verbose;
    let mut remaining = remaining;
    let mut drops = |entry: &ReflogEntry| -> bool {
        let expire = if remaining != 0 {
            remaining -= 1;
            remaining == 0
        } else {
            false
        };
        if verbose {
            note_verbose(out, expire, dry_run, &entry.message);
        }
        expire
    };
    refs.expire_reflog(&name, ReflogExpiry {
        drops: &mut drops,
        rewrite: flags.rewrite,
        update_ref: flags.update_ref,
        dry_run: flags.dry_run,
    }, update)
}

fn is_shared_log_name(name: &[u8]) -> bool {
    !is_current_worktree_name(name)
}

fn worktree_view(repository: &Repository, git_dir: PathBuf) -> Repository {
    Repository {
        git_dir: git_dir.clone(),
        common_dir: repository.common_dir.clone(),
        work_tree: repository.work_tree.clone(),
        worktree_config_is_bogus: repository.worktree_config_is_bogus,
        format: repository.format.clone(),
        config: repository.config.clone(),
        setup: crate::repository::SetupPaths {
            directory: repository.setup.directory.clone(),
            git_dir,
            common_dir: repository.setup.common_dir.clone(),
        },
    }
}

/// Every reflog name that `--all` processes, prefixed for other worktrees as upstream
/// `collect_reflog` does.
pub fn all_reflog_names(repository: &Repository, refs: &Refs, single_worktree: bool) -> Result<Vec<Vec<u8>>> {
    struct Tree {
        id: Option<Vec<u8>>,
        git_dir: PathBuf,
        is_current: bool,
    }
    let main_current = repository.git_dir == repository.common_dir;
    let mut trees = vec![Tree { id: None, git_dir: repository.common_dir.clone(), is_current: main_current }];
    let worktrees = repository.common_dir.join("worktrees");
    if let Ok(entries) = fs::read_dir(&worktrees) {
        let mut ids: Vec<Vec<u8>> = Vec::new();
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let id = entry.file_name().as_bytes().to_vec();
            let gitdir = entry.path().join("gitdir");
            if !fs::read(&gitdir).is_ok_and(|text| !text.is_empty()) {
                continue;
            }
            ids.push(id);
        }
        ids.sort();
        for id in ids {
            let dir = worktrees.join(std::ffi::OsStr::from_bytes(&id));
            let is_current = repository.git_dir == dir
                || (fs::canonicalize(&dir).ok().is_some_and(|dir| dir == repository.git_dir));
            trees.push(Tree { id: Some(id), git_dir: dir, is_current });
        }
    }
    let mut names = Vec::new();
    for tree in trees {
        if single_worktree && !tree.is_current {
            continue;
        }
        if tree.is_current {
            names.extend(refs.reflog_names()?);
            continue;
        }
        let view = worktree_view(repository, tree.git_dir);
        let view_refs = Refs::open(&view)?;
        for name in view_refs.reflog_names()? {
            if is_shared_log_name(&name) {
                continue;
            }
            let mut full = match &tree.id {
                None => b"main-worktree/".to_vec(),
                Some(id) => [&b"worktrees/"[..], id, b"/"].concat(),
            };
            full.extend_from_slice(&name);
            names.push(full);
        }
    }
    let mut seen = BTreeSet::new();
    names.retain(|name| seen.insert(name.clone()));
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_of_special_refs_are_recognized() {
        assert_eq!(bare_ref(b"worktrees/w/HEAD"), b"HEAD");
        assert_eq!(bare_ref(b"main-worktree/HEAD"), b"HEAD");
        assert_eq!(bare_ref(b"refs/heads/main"), b"refs/heads/main");
        assert!(!is_shared_log_name(b"refs/worktree/foo"));
        assert!(is_shared_log_name(b"refs/heads/main"));
    }
}
