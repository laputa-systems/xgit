//! Branch upstream and push details for `%(upstream)` and `%(push)`.

use crate::config::Config;
use crate::refs::Resolution;
use crate::Result;

use super::atom::{RefnameOption, RefnameSpec, RemoteRefOption, RemoteRefSpec};
use super::graph;
use super::Workspace;

#[derive(Clone, Debug)]
struct RefspecItem {
    src: Vec<u8>,
    dst: Option<Vec<u8>>,
    pattern: bool,
    matching: bool,
}

#[derive(Clone, Debug, Default)]
struct Remote {
    name: Vec<u8>,
    fetch: Vec<RefspecItem>,
    push: Vec<RefspecItem>,
    mirror: bool,
    urls: usize,
}

#[derive(Clone, Debug, Default)]
struct Branch {
    name: Vec<u8>,
    remote: Option<Vec<u8>>,
    pushremote: Option<Vec<u8>>,
    merge: Vec<Vec<u8>>,
}

pub(crate) struct Model {
    branches: Vec<Branch>,
    remotes: Vec<Remote>,
    push_remote_default: Option<Vec<u8>>,
    push_default_mode: PushDefault,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PushDefault {
    Nothing,
    Matching,
    Simple,
    Upstream,
    Current,
    Unspecified,
}

fn parse_refspec(text: &[u8], fetch: bool, hash: crate::oid::HashKind) -> Option<RefspecItem> {
    let rest = if let Some(tail) = text.strip_prefix(b"+") {
        tail
    } else if text.starts_with(b"^") {
        return None;
    } else {
        text
    };
    if !fetch && rest == b":" {
        return Some(RefspecItem { src: Vec::new(), dst: None, pattern: false, matching: true });
    }
    let rhs = rest.iter().rposition(|&byte| byte == b':');
    let (lhs, dst) = match rhs {
        Some(at) => (&rest[..at], Some(rest[at + 1..].to_vec())),
        None => (rest, None),
    };
    let pattern = lhs.contains(&b'*') || dst.as_ref().is_some_and(|dst| dst.contains(&b'*'));
    let src = if lhs == b"@" { b"HEAD".to_vec() } else { lhs.to_vec() };
    let null_oid = crate::oid::Oid::null(hash);
    let _ = null_oid;
    Some(RefspecItem { src, dst, pattern, matching: false })
}

fn match_pattern(pattern: &[u8], name: &[u8], replacement: Option<&[u8]>) -> Option<Option<Vec<u8>>> {
    let star = pattern.iter().position(|&byte| byte == b'*')?;
    let prefix = &pattern[..star];
    let suffix = &pattern[star + 1..];
    if name.len() < prefix.len() + suffix.len() || !name.starts_with(prefix) || !name.ends_with(suffix) {
        return None;
    }
    let Some(replacement) = replacement else { return Some(None) };
    let star = replacement.iter().position(|&byte| byte == b'*')?;
    let middle = &name[prefix.len()..name.len() - suffix.len()];
    Some(Some([&replacement[..star], middle, &replacement[star + 1..]].concat()))
}

fn apply_refspecs(items: &[RefspecItem], name: &[u8]) -> Option<Vec<u8>> {
    for item in items {
        if item.matching && !item.pattern {
            return Some(name.to_vec());
        }
        if item.pattern {
            let key = item.dst.as_deref().unwrap_or(&item.src);
            if key.contains(&b'*') {
                if let Some(Some(expanded)) = match_pattern(key, name, Some(&item.src)) {
                    return Some(expanded);
                }
            }
        } else if item.src == name {
            return item.dst.clone().or_else(|| Some(name.to_vec()));
        }
    }
    for item in items {
        if let Some(dst) = &item.dst {
            if item.pattern {
                if let Some(Some(result)) = match_pattern(&item.src, name, Some(dst)) {
                    return Some(result);
                }
            } else if item.src == name {
                return Some(dst.clone());
            }
        }
    }
    None
}

fn split_key<'a>(key: &'a [u8], section: &str) -> Option<(Option<&'a [u8]>, &'a [u8])> {
    let dot = key.iter().position(|&byte| byte == b'.')?;
    if !key[..dot].eq_ignore_ascii_case(section.as_bytes()) {
        return None;
    }
    let rest = &key[dot + 1..];
    match rest.iter().rposition(|&byte| byte == b'.') {
        Some(last) => Some((Some(&rest[..last]), &rest[last + 1..])),
        None => Some((None, rest)),
    }
}

impl Model {
    fn load(config: &Config, hash: crate::oid::HashKind) -> Result<Self> {
        let mut model = Self {
            branches: Vec::new(),
            remotes: Vec::new(),
            push_remote_default: None,
            push_default_mode: PushDefault::Unspecified,
        };
        for entry in config.entries() {
            if let Some((Some(name), subkey)) = split_key(&entry.key, "branch") {
                if name.is_empty() {
                    continue;
                }
                if !model.branches.iter().any(|branch| branch.name == name) {
                    model.branches.push(Branch { name: name.to_vec(), ..Branch::default() });
                }
                let index = model.branches.iter().position(|branch| branch.name == name).unwrap_or(0);
                let branch = &mut model.branches[index];
                if subkey.eq_ignore_ascii_case(b"remote") {
                    branch.remote = Some(entry.string()?.to_vec());
                } else if subkey.eq_ignore_ascii_case(b"pushremote") {
                    branch.pushremote = Some(entry.string()?.to_vec());
                } else if subkey.eq_ignore_ascii_case(b"merge") {
                    branch.merge.push(entry.string()?.to_vec());
                }
                continue;
            }
            if entry.key.eq_ignore_ascii_case(b"remote.pushdefault") {
                model.push_remote_default = Some(entry.string()?.to_vec());
                continue;
            }
            if entry.key.eq_ignore_ascii_case(b"push.default") {
                let value = entry.string()?.to_vec();
                model.push_default_mode = match value.as_slice() {
                    b"nothing" => PushDefault::Nothing,
                    b"matching" => PushDefault::Matching,
                    b"simple" => PushDefault::Simple,
                    b"upstream" | b"tracking" => PushDefault::Upstream,
                    b"current" => PushDefault::Current,
                    _ => PushDefault::Unspecified,
                };
                continue;
            }
            let Some((Some(name), subkey)) = split_key(&entry.key, "remote") else { continue };
            if name.is_empty() || name.starts_with(b"/") {
                continue;
            }
            let index = match model.remotes.iter().position(|remote| remote.name == name) {
                Some(index) => index,
                None => {
                    model.remotes.push(Remote { name: name.to_vec(), ..Remote::default() });
                    model.remotes.len() - 1
                }
            };
            let remote = &mut model.remotes[index];
            if subkey.eq_ignore_ascii_case(b"url") {
                remote.urls += 1;
            } else if subkey.eq_ignore_ascii_case(b"fetch") {
                if let Some(item) = parse_refspec(entry.string()?, true, hash) {
                    remote.fetch.push(item);
                }
            } else if subkey.eq_ignore_ascii_case(b"push") {
                if let Some(item) = parse_refspec(entry.string()?, false, hash) {
                    remote.push.push(item);
                }
            } else if subkey.eq_ignore_ascii_case(b"mirror") {
                remote.mirror = entry.flag()?;
            }
        }
        Ok(model)
    }

    fn branch(&self, name: &[u8]) -> Option<&Branch> {
        self.branches.iter().find(|branch| branch.name == name)
    }

    fn remote(&self, name: &[u8]) -> Option<&Remote> {
        self.remotes.iter().find(|remote| remote.name == name)
    }

    fn remote_for_branch(&self, branch: Option<&Branch>) -> (Vec<u8>, bool) {
        if let Some(remote) = branch.and_then(|branch| branch.remote.as_ref()) {
            return (remote.clone(), true);
        }
        if self.remotes.len() == 1 {
            return (self.remotes[0].name.clone(), false);
        }
        (b"origin".to_vec(), false)
    }

    fn pushremote_for_branch(&self, branch: Option<&Branch>) -> (Vec<u8>, bool) {
        if let Some(remote) = branch.and_then(|branch| branch.pushremote.as_ref()) {
            return (remote.clone(), true);
        }
        if let Some(remote) = &self.push_remote_default {
            return (remote.clone(), true);
        }
        self.remote_for_branch(branch)
    }
}

fn branch_exists(workspace: &Workspace, name: &[u8]) -> Result<bool> {
    let full = [b"refs/heads/".as_slice(), name].concat();
    Ok(matches!(workspace.refs().resolve(&full)?, Resolution::Found { .. }))
}

pub(crate) fn upstream_for(workspace: &Workspace, model: &Model, name: &[u8]) -> Option<Vec<u8>> {
    let branch = model.branch(name);
    let remote = branch.and_then(|branch| branch.remote.as_ref());
    let merges = branch.map(|branch| &branch.merge[..]).unwrap_or_default();
    let (Some(remote), Some(src)) = (remote, merges.first()) else {
        let _ = branch_exists(workspace, name);
        return None;
    };
    let mut dst = None;
    if let Some(remote_config) = model.remote(remote) {
        dst = apply_refspecs(&remote_config.fetch, src);
    }
    if dst.is_none() && remote == b"." {
        let mut found = Vec::new();
        for candidate in crate::refs::candidates(src) {
            if let Ok(Resolution::Found { name: target, .. }) = workspace.refs().resolve(&candidate) {
                found.push(target);
            }
        }
        dst = if found.len() == 1 { Some(found.remove(0)) } else { Some(src.clone()) };
    }
    dst
}

pub(crate) fn push_for(workspace: &Workspace, model: &Model, name: &[u8]) -> Option<Vec<u8>> {
    let branch = model.branch(name);
    let (remote_name, explicit) = model.pushremote_for_branch(branch);
    let empty = Remote { name: remote_name.clone(), ..Remote::default() };
    let remote = match model.remote(&remote_name) {
        Some(remote) if explicit || remote.urls > 0 => remote,
        _ if explicit => &empty,
        _ => return None,
    };
    let refname = [b"refs/heads/".as_slice(), name].concat();
    if !remote.push.is_empty() {
        let dst = apply_refspecs(&remote.push, &refname)?;
        return apply_refspecs(&remote.fetch, &dst);
    }
    if remote.mirror {
        return apply_refspecs(&remote.fetch, &refname);
    }
    match model.push_default_mode {
        PushDefault::Nothing => None,
        PushDefault::Matching | PushDefault::Current => apply_refspecs(&remote.fetch, &refname),
        PushDefault::Upstream => upstream_for(workspace, model, name),
        PushDefault::Simple | PushDefault::Unspecified => {
            let mut up = None;
            if remote.name == model.remote_for_branch(branch).0 {
                up = upstream_for(workspace, model, name);
                if up.is_none() {
                    return None;
                }
            }
            let cur = apply_refspecs(&remote.fetch, &refname)?;
            if let Some(up) = up
                && cur != up
            {
                return None;
            }
            Some(cur)
        }
    }
}

fn remote_ref_for_branch(model: &Model, name: &[u8], for_push: bool) -> Option<Vec<u8>> {
    let branch = model.branch(name)?;
    if !for_push {
        return branch.merge.first().cloned();
    }
    let (remote_name, _) = model.pushremote_for_branch(Some(branch));
    let remote = model.remote(&remote_name)?;
    if remote.push.is_empty() {
        return None;
    }
    let refname = [b"refs/heads/".as_slice(), name].concat();
    apply_refspecs(&remote.push, &refname)
}

fn tracking_remote<'m>(model: &'m Model, branch: &[u8], for_push: bool) -> (Vec<u8>, bool) {
    let branch = model.branch(branch);
    if for_push {
        model.pushremote_for_branch(branch)
    } else {
        model.remote_for_branch(branch)
    }
}

pub fn strip_ref_components(refname: &[u8], spec: &RefnameSpec, workspace: &Workspace) -> Vec<u8> {
    match spec.option {
        RefnameOption::Normal => refname.to_vec(),
        RefnameOption::Short => {
            let strict = workspace
                .repository
                .config
                .flag("core.warnambiguousrefs")
                .ok()
                .flatten()
                .unwrap_or(true);
            workspace.refs().shorten(refname, strict).unwrap_or_else(|_| refname.to_vec())
        }
        RefnameOption::Lstrip => lstrip_components(refname, spec.lstrip),
        RefnameOption::Rstrip => rstrip_components(refname, spec.rstrip),
    }
}

fn normalize_component_count(refname: &[u8], len: i32) -> i32 {
    if len < 0 {
        let slashes = refname.iter().filter(|&&byte| byte == b'/').count() as i32;
        slashes + len + 1
    } else {
        len
    }
}

fn lstrip_components(refname: &[u8], len: i32) -> Vec<u8> {
    let mut remaining = normalize_component_count(refname, len);
    let mut at = 0usize;
    while remaining > 0 {
        match refname.get(at) {
            None => return Vec::new(),
            Some(b'/') => {
                remaining -= 1;
                at += 1;
            }
            Some(_) => at += 1,
        }
    }
    refname.get(at..).unwrap_or_default().to_vec()
}

fn rstrip_components(refname: &[u8], len: i32) -> Vec<u8> {
    let mut remaining = normalize_component_count(refname, len);
    let mut end = refname.len();
    while remaining > 0 {
        if end == 0 {
            return Vec::new();
        }
        end -= 1;
        if refname[end] == b'/' {
            remaining -= 1;
        }
    }
    refname[..end].to_vec()
}

pub fn show_ref(workspace: &Workspace, spec: &RefnameSpec, refname: &[u8]) -> Vec<u8> {
    strip_ref_components(refname, spec, workspace)
}

fn stat_tracking(
    workspace: &Workspace,
    model: &Model,
    branch_name: &[u8],
    for_push: bool,
) -> Option<(u32, u32)> {
    let base = if for_push {
        push_for(workspace, model, branch_name)
    } else {
        upstream_for(workspace, model, branch_name)
    }?;
    let upstream_oid = match workspace.refs().resolve(&base).ok()? {
        Resolution::Found { oid, .. } => oid,
        _ => return None,
    };
    let ours_ref = [b"refs/heads/".as_slice(), branch_name].concat();
    let ours_oid = match workspace.refs().resolve(&ours_ref).ok()? {
        Resolution::Found { oid, .. } => oid,
        _ => return None,
    };
    let theirs = graph::peel_commit(workspace, upstream_oid)?;
    let ours = graph::peel_commit(workspace, ours_oid)?;
    if ours == theirs {
        return Some((0, 0));
    }
    let counts = graph::counts_between(workspace, ours, theirs).ok()?;
    Some((counts.0, counts.1))
}

pub(crate) fn fill_remote_ref_details(
    workspace: &Workspace,
    model: &Model,
    spec: &RemoteRefSpec,
    refname: &mut Option<Vec<u8>>,
    branch_name: &[u8],
) -> Option<Vec<u8>> {
    let _ = workspace;
    Some(match spec.option {
        RemoteRefOption::Ref => {
            let name = refname.as_deref()?;
            show_ref(workspace, &spec.refname, name)
        }
        RemoteRefOption::Track => {
            let value = match stat_tracking(workspace, model, branch_name, spec.push) {
                None => b"gone".to_vec(),
                Some((0, 0)) => Vec::new(),
                Some((ahead, 0)) => format!("ahead {ahead}").into_bytes(),
                Some((0, behind)) => format!("behind {behind}").into_bytes(),
                Some((ahead, behind)) => format!("ahead {ahead}, behind {behind}").into_bytes(),
            };
            if !spec.nobracket && !value.is_empty() {
                [b"[".as_slice(), &value, b"]"].concat()
            } else {
                value
            }
        }
        RemoteRefOption::TrackShort => {
            match stat_tracking(workspace, model, branch_name, spec.push) {
                None => Vec::new(),
                Some((0, 0)) => b"=".to_vec(),
                Some((0, _)) => b"<".to_vec(),
                Some((_, 0)) => b">".to_vec(),
                Some(_) => b"<>".to_vec(),
            }
        }
        RemoteRefOption::RemoteName => {
            let (remote, explicit) = tracking_remote(model, branch_name, spec.push);
            if explicit { remote } else { Vec::new() }
        }
        RemoteRefOption::RemoteRef => {
            remote_ref_for_branch(model, branch_name, spec.push).unwrap_or_default()
        }
    })
}

pub(crate) fn model(workspace: &Workspace) -> Model {
    Model::load(&workspace.repository.config, workspace.hash()).unwrap_or(Model {
        branches: Vec::new(),
        remotes: Vec::new(),
        push_remote_default: None,
        push_default_mode: PushDefault::Unspecified,
    })
}
