//! Branch configuration, upstream resolution and tracking setup.
//!
//! Ported from upstream `branch.c` and the branch and remote parts of `remote.c`.

use crate::config::{Config, Entry};
use crate::oid::{HashKind, Oid};
use crate::refs::{Refs, Resolution};
use crate::refspec::{Refspec, RefspecItem};
use crate::repository::Repository;
use crate::{Error, Result};

/// How a new branch should track its start point. Upstream `enum branch_track`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Track {
    Never,
    Remote,
    Always,
    Explicit,
    Override,
    Inherit,
    Simple,
}

/// How `branch.autoSetupRebase` turns tracking into rebasing. Upstream `enum autorebase`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoRebase {
    Never,
    Local,
    Remote,
    Always,
}

impl AutoRebase {
    pub(crate) fn rebases(self, origin: Option<&[u8]>) -> bool {
        match self {
            Self::Never => false,
            Self::Local => origin.is_none(),
            Self::Remote => origin.is_some(),
            Self::Always => true,
        }
    }
}

/// One configured remote. Upstream `struct remote`.
#[derive(Debug)]
pub(crate) struct Remote {
    pub name: Vec<u8>,
    pub fetch: Refspec,
    pub push: Refspec,
    pub urls: usize,
    pub mirror: bool,
    pub configured: bool,
}

/// One configured or synthesized branch. Upstream `struct branch`.
#[derive(Clone, Debug)]
pub(crate) struct Branch {
    pub name: Vec<u8>,
    pub refname: Vec<u8>,
    pub remote: Option<Vec<u8>>,
    pub pushremote: Option<Vec<u8>>,
    pub merge: Vec<Vec<u8>>,
    pub dst: Vec<Option<Vec<u8>>>,
    pub set_merge: bool,
}

impl Branch {
    fn new(name: Vec<u8>) -> Self {
        let refname = [b"refs/heads/".as_slice(), &name].concat();
        Self { name, refname, remote: None, pushremote: None, merge: Vec::new(), dst: Vec::new(), set_merge: false }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PushDefault {
    Nothing,
    Matching,
    Simple,
    Upstream,
    Current,
    Unspecified,
}

/// Every branch and remote setting the branch command reads. Upstream `remote_state` plus the
/// current branch.
#[derive(Debug)]
pub(crate) struct Model {
    pub remotes: Vec<Remote>,
    pub branches: Vec<Branch>,
    pub current: Option<usize>,
    pub pushremote: Option<Vec<u8>>,
    pub push_default: PushDefault,
}

/// Splits `section.subsection.name` or `section.name` the way `parse_config_key` does.
pub(crate) fn split_key<'a>(key: &'a [u8], section: &[u8]) -> Option<(Option<&'a [u8]>, &'a [u8])> {
    let dot = key.iter().position(|&byte| byte == b'.')?;
    if !key[..dot].eq_ignore_ascii_case(section) {
        return None;
    }
    let rest = &key[dot + 1..];
    match rest.iter().rposition(|&byte| byte == b'.') {
        Some(last) => Some((Some(&rest[..last]), &rest[last + 1..])),
        None => Some((None, rest)),
    }
}

/// The ref name `refs_resolve_ref_unsafe` returns for `HEAD` with flags 0, or `None` when it
/// cannot be read. The second value is true when a symbolic ref was followed.
pub(crate) fn head_ref(refs: &Refs, hash: HashKind) -> Result<Option<(Vec<u8>, Oid, bool)>> {
    let mut name = b"HEAD".to_vec();
    let mut symref = false;
    for _ in 0..5 {
        match refs.read(&name)? {
            Some(crate::refs::Target::Symbolic(next)) => {
                symref = true;
                name = next;
            }
            Some(crate::refs::Target::Oid(oid)) => return Ok(Some((name, oid, symref))),
            Some(crate::refs::Target::Broken) => return Ok(None),
            None => return Ok(Some((name, Oid::null(hash), symref))),
        }
    }
    Ok(None)
}

impl Model {
    /// Reads every branch and remote setting, with `HEAD`'s branch created first as
    /// `read_config` does.
    pub(crate) fn load(repository: &Repository, refs: &Refs) -> Result<Self> {
        let mut model = Self {
            remotes: Vec::new(),
            branches: Vec::new(),
            current: None,
            pushremote: None,
            push_default: PushDefault::Unspecified,
        };
        let hash = repository.format.hash;
        if let Some((name, _, true)) = head_ref(refs, hash)?
            && let Some(short) = name.strip_prefix(b"refs/heads/")
        {
            model.branches.push(Branch::new(short.to_vec()));
            model.current = Some(0);
        }
        for entry in repository.config.entries() {
            model.apply_entry(entry, hash)?;
        }
        model.set_merges(refs);
        Ok(model)
    }

    fn apply_entry(&mut self, entry: &Entry, hash: HashKind) -> Result<()> {
        if let Some((Some(name), subkey)) = split_key(&entry.key, b"branch") {
            if name.is_empty() {
                return Err(Error::failed(message_missing(&entry.key)));
            }
            let index = match self.branches.iter().position(|branch| branch.name == name) {
                Some(index) => index,
                None => {
                    self.branches.push(Branch::new(name.to_vec()));
                    self.branches.len() - 1
                }
            };
            let branch = &mut self.branches[index];
            if subkey.eq_ignore_ascii_case(b"remote") {
                branch.remote = Some(entry.string()?.to_vec());
            } else if subkey.eq_ignore_ascii_case(b"pushremote") {
                branch.pushremote = Some(entry.string()?.to_vec());
            } else if subkey.eq_ignore_ascii_case(b"merge") {
                branch.merge.push(entry.string()?.to_vec());
            }
            return Ok(());
        }
        if entry.key.eq_ignore_ascii_case(b"push.default") {
            let value = entry.string()?;
            self.push_default = match value {
                b"nothing" => PushDefault::Nothing,
                b"matching" => PushDefault::Matching,
                b"simple" => PushDefault::Simple,
                b"upstream" | b"tracking" => PushDefault::Upstream,
                b"current" => PushDefault::Current,
                _ => PushDefault::Unspecified,
            };
            return Ok(());
        }
        let Some((name, subkey)) = split_key(&entry.key, b"remote") else {
            return Ok(());
        };
        let Some(name) = name else {
            if subkey.eq_ignore_ascii_case(b"pushdefault") {
                self.pushremote = Some(entry.string()?.to_vec());
            }
            return Ok(());
        };
        if name.is_empty() || name.first() == Some(&b'/') {
            return Ok(());
        }
        let index = match self.remotes.iter().position(|remote| remote.name == name) {
            Some(index) => index,
            None => {
                self.remotes.push(Remote {
                    name: name.to_vec(),
                    fetch: Refspec::new_fetch(hash),
                    push: Refspec::new_push(hash),
                    urls: 0,
                    mirror: false,
                    configured: true,
                });
                self.remotes.len() - 1
            }
        };
        let remote = &mut self.remotes[index];
        if subkey.eq_ignore_ascii_case(b"url") {
            let value = entry.string()?;
            if !value.is_empty() {
                remote.urls += 1;
            }
        } else if subkey.eq_ignore_ascii_case(b"pushurl") {
            let _ = entry.string()?;
        } else if subkey.eq_ignore_ascii_case(b"fetch") {
            remote.fetch.append(entry.string()?)?;
        } else if subkey.eq_ignore_ascii_case(b"push") {
            remote.push.append(entry.string()?)?;
        } else if subkey.eq_ignore_ascii_case(b"mirror") {
            remote.mirror = entry.flag()?;
        }
        Ok(())
    }

    fn set_merges(&mut self, refs: &Refs) {
        let remotes = &self.remotes;
        for branch in &mut self.branches {
            branch.dst = vec![None; branch.merge.len()];
            let Some(remote_name) = branch.remote.clone() else { continue };
            if branch.merge.is_empty() {
                continue;
            }
            branch.set_merge = true;
            for (index, source) in branch.merge.iter().enumerate() {
                let mut query = RefspecItem::query(Some(source.clone()), None);
                let found = remotes
                    .iter()
                    .find(|remote| remote.name == remote_name)
                    .is_some_and(|remote| remote.fetch.find_match(&mut query).unwrap_or(false));
                if found {
                    branch.dst[index] = query.dst;
                } else if remote_name == b"." {
                    branch.dst[index] = Some(dwim_ref_name(refs, source).unwrap_or_else(|| source.clone()));
                }
            }
        }
    }

    pub(crate) fn remote_configured(&self, name: &[u8]) -> bool {
        self.remotes.iter().any(|remote| remote.name == name && remote.configured)
    }

    pub(crate) fn remote(&self, name: &[u8]) -> Option<&Remote> {
        self.remotes.iter().find(|remote| remote.name == name)
    }

    /// Upstream `branch_get`: `None` means `HEAD` or an empty name, and returns `None` when
    /// `HEAD` does not point to a branch.
    pub(crate) fn branch(&self, name: Option<&[u8]>) -> Option<&Branch> {
        match name {
            None => self.current.and_then(|index| self.branches.get(index)),
            Some(name) if name.is_empty() || name == b"HEAD" => {
                self.current.and_then(|index| self.branches.get(index))
            }
            Some(name) => self.branches.iter().find(|branch| branch.name == name),
        }
    }

    /// Upstream `branch_get`: `None` when HEAD does not point to a branch, otherwise a
    /// configured branch or one synthesized as if it were configured.
    pub(crate) fn branch_get(&self, name: Option<&[u8]>) -> Option<Branch> {
        match name {
            None => self.current.and_then(|index| self.branches.get(index)).cloned(),
            Some(name) if name.is_empty() || name == b"HEAD" => {
                self.current.and_then(|index| self.branches.get(index)).cloned()
            }
            Some(name) => Some(self.branch_or_new(name)),
        }
    }

    /// A branch that is configured, or synthesized when absent, as `branch_get` makes it.
    pub(crate) fn branch_or_new(&self, name: &[u8]) -> Branch {
        if name.is_empty() || name == b"HEAD" {
            return self
                .current
                .and_then(|index| self.branches.get(index))
                .cloned()
                .unwrap_or_else(|| Branch::new(Vec::new()));
        }
        self.branches
            .iter()
            .find(|branch| branch.name == name)
            .cloned()
            .unwrap_or_else(|| Branch::new(name.to_vec()))
    }

    /// Upstream `branch_has_merge_config`.
    pub(crate) fn has_merge_config(&self, name: &[u8]) -> bool {
        self.branch_or_new(name).set_merge
    }

    /// Upstream `branch_get_upstream` when no error text is asked for.
    pub(crate) fn upstream(&self, name: &[u8]) -> Option<Vec<u8>> {
        let branch = self.branch_or_new(name);
        if branch.merge.is_empty() {
            return None;
        }
        branch.dst.first().and_then(|dst| dst.clone())
    }
}

fn message_missing(key: &[u8]) -> Vec<u8> {
    [b"missing value for '".as_slice(), key, b"'"].concat()
}

fn dwim_ref_name(refs: &Refs, short: &[u8]) -> Option<Vec<u8>> {
    let mut found = Vec::new();
    for full in crate::refs::candidates(short) {
        if let Resolution::Found { name, .. } = refs.resolve(&full).ok()? {
            found.push(name);
        }
    }
    if found.len() == 1 { Some(found.remove(0)) } else { None }
}

/// Upstream `remote_for_branch`, with `None` for a branch that has no remote setting and no
/// unique remote.
pub(crate) fn remote_for_branch(model: &Model, branch: &Branch) -> Vec<u8> {
    if let Some(remote) = &branch.remote {
        return remote.clone();
    }
    if model.remotes.len() == 1 {
        return model.remotes[0].name.clone();
    }
    b"origin".to_vec()
}

/// Upstream `branch_pushes_to_upstream`.
pub(crate) fn branch_pushes_to_upstream(model: &Model, branch: &Branch, upstream: &[u8]) -> bool {
    let remote_name = remote_for_branch(model, branch);
    let Some(remote) = model.remote(&remote_name) else { return false };
    let push_refname = if !remote.push.is_empty() {
        match remote.push.apply(&branch.refname) {
            Ok(Some(name)) => name,
            _ => return false,
        }
    } else {
        branch.refname.clone()
    };
    match remote.fetch.apply(&push_refname) {
        Ok(Some(tracking)) => tracking == upstream,
        _ => false,
    }
}

/// The parsed `branch.autosetupmerge` and `branch.autosetuprebase` settings.
pub(crate) fn load_auto_settings(config: &Config) -> Result<(Track, AutoRebase)> {
    let mut track = Track::Remote;
    let mut rebase = AutoRebase::Never;
    for entry in config.entries() {
        if entry.key == b"branch.autosetupmerge" {
            track = match entry.value.as_deref() {
                Some(b"always") => Track::Always,
                Some(b"inherit") => Track::Inherit,
                Some(b"simple") => Track::Simple,
                Some(_) => {
                    if entry.flag()? {
                        Track::Remote
                    } else {
                        Track::Never
                    }
                }
                None => Track::Remote,
            };
        } else if entry.key == b"branch.autosetuprebase" {
            let Some(value) = entry.value.as_deref() else {
                return Err(Error::fatal("missing value for 'branch.autosetuprebase'"));
            };
            rebase = match value {
                b"never" => AutoRebase::Never,
                b"local" => AutoRebase::Local,
                b"remote" => AutoRebase::Remote,
                b"always" => AutoRebase::Always,
                _ => {
                    return Err(Error::fatal("malformed value for branch.autosetuprebase"));
                }
            };
        }
    }
    Ok((track, rebase))
}
