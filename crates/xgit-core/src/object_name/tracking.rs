//! Branch upstream and push targets: `@{upstream}` and `@{push}`.

use crate::config::Config;
use crate::error::message;
use crate::oid::HashKind;
use crate::refname::{RefNameOptions, check_refname_format};
use crate::refs::{Refs, Resolution, Target};
use crate::{Error, Result};

#[derive(Clone, Debug)]
struct RefspecItem {
    src: Vec<u8>,
    dst: Option<Vec<u8>>,
    pattern: bool,
    negative: bool,
    matching: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PushDefault {
    Nothing,
    Matching,
    Simple,
    Upstream,
    Current,
    Unspecified,
}

struct Remote {
    name: Vec<u8>,
    fetch: Vec<RefspecItem>,
    push: Vec<RefspecItem>,
    mirror: bool,
    urls: usize,
}

struct BranchConfig {
    name: Vec<u8>,
    remote: Option<Vec<u8>>,
    pushremote: Option<Vec<u8>>,
    merge: Vec<Vec<u8>>,
}

struct Model {
    branches: Vec<BranchConfig>,
    remotes: Vec<Remote>,
    push_remote_default: Option<Vec<u8>>,
    push_default_mode: PushDefault,
}

fn parse_refspec(text: &[u8], fetch: bool, hash: HashKind) -> Result<RefspecItem> {
    let invalid = || Error::Fatal(message([&"invalid refspec '" as _, &text as _, &"'" as _]));
    let (mut negative, mut rest) = (false, text);
    if let Some(tail) = rest.strip_prefix(b"+") {
        rest = tail;
    } else if let Some(tail) = rest.strip_prefix(b"^") {
        negative = true;
        rest = tail;
    }
    let rhs = rest.iter().rposition(|&byte| byte == b':').map(|at| at + 1);
    if negative && rhs.is_some() {
        return Err(invalid());
    }
    if !fetch && rest == b":" {
        return Ok(RefspecItem { src: Vec::new(), dst: None, pattern: false, negative: false, matching: true });
    }
    let dst = rhs.map(|at| rest[at..].to_vec());
    let lhs_len = rhs.map_or(rest.len(), |at| at - 1);
    let lhs = &rest[..lhs_len];
    let mut is_glob = dst.as_ref().is_some_and(|dst| dst.contains(&b'*'));
    if lhs.contains(&b'*') {
        if (dst.is_some() && !is_glob) || (dst.is_none() && !negative && fetch) {
            return Err(invalid());
        }
        is_glob = true;
    } else if dst.is_some() && is_glob {
        return Err(invalid());
    }
    let src = if lhs == b"@" { b"HEAD".to_vec() } else { lhs.to_vec() };
    let name_options = RefNameOptions { allow_onelevel: true, refspec_pattern: is_glob };
    if negative {
        let exact_id = src.len() == hash.hex_len() && src.iter().all(u8::is_ascii_hexdigit);
        if src.is_empty() || exact_id || !check_refname_format(&src, name_options) {
            return Err(invalid());
        }
        return Ok(RefspecItem { src, dst: None, pattern: is_glob, negative: true, matching: false });
    }
    if fetch {
        if !src.is_empty() {
            let exact_id = src.len() == hash.hex_len() && src.iter().all(u8::is_ascii_hexdigit);
            if !exact_id && !check_refname_format(&src, name_options) {
                return Err(invalid());
            }
        }
        if let Some(dst) = &dst
            && !dst.is_empty()
            && !check_refname_format(dst, name_options)
        {
            return Err(invalid());
        }
    } else {
        if !src.is_empty() && is_glob && !check_refname_format(&src, name_options) {
            return Err(invalid());
        }
        match &dst {
            None => {
                if !check_refname_format(&src, name_options) {
                    return Err(invalid());
                }
            }
            Some(dst) if dst.is_empty() => return Err(invalid()),
            Some(dst) => {
                if !check_refname_format(dst, name_options) {
                    return Err(invalid());
                }
            }
        }
    }
    Ok(RefspecItem { src, dst, pattern: is_glob, negative, matching: false })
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

fn matches_negative(items: &[RefspecItem], name: &[u8]) -> bool {
    items.iter().any(|item| {
        item.negative
            && if item.pattern {
                match_pattern(&item.src, name, None).is_some()
            } else {
                item.src == name
            }
    })
}

fn apply_refspecs(items: &[RefspecItem], name: &[u8]) -> Option<Vec<u8>> {
    let mut reversed: Vec<Vec<u8>> = Vec::new();
    for item in items.iter().filter(|item| !item.negative) {
        if item.pattern {
            let key = item.dst.as_deref().unwrap_or(&item.src);
            let value = &item.src;
            if let Some(Some(expanded)) = match_pattern(key, name, Some(value)) {
                reversed.push(expanded);
            }
        } else if item.matching {
            reversed.push(name.to_vec());
        } else if item.src == name {
            reversed.push(item.src.clone());
        }
    }
    if reversed.iter().any(|candidate| matches_negative(items, candidate)) {
        return None;
    }
    for item in items {
        if item.negative {
            continue;
        }
        let Some(dst) = &item.dst else { continue };
        if item.pattern {
            if let Some(Some(result)) = match_pattern(&item.src, name, Some(dst)) {
                return Some(result);
            }
        } else if item.src == name {
            return Some(dst.clone());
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
    fn load(config: &Config, hash: HashKind) -> Result<Self> {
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
                    model.branches.push(BranchConfig {
                        name: name.to_vec(),
                        remote: None,
                        pushremote: None,
                        merge: Vec::new(),
                    });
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
            let Some((section, subkey)) = split_key(&entry.key, "remote") else {
                if let Some((Some(name), subkey)) = split_key(&entry.key, "url") {
                    let _ = (name, subkey);
                } else if entry.key.eq_ignore_ascii_case(b"push.default") {
                    let value = entry.string()?.to_vec();
                    model.push_default_mode = match value.as_slice() {
                        b"nothing" => PushDefault::Nothing,
                        b"matching" => PushDefault::Matching,
                        b"simple" => PushDefault::Simple,
                        b"upstream" | b"tracking" => PushDefault::Upstream,
                        b"current" => PushDefault::Current,
                        _ => PushDefault::Unspecified,
                    };
                    let _ = value;
                }
                continue;
            };
            let _ = section;
            if subkey == b"pushdefault" {
                model.push_remote_default = Some(entry.string()?.to_vec());
                continue;
            }
            let Some(name) = split_key(&entry.key, "remote").and_then(|(name, _)| name) else {
                continue;
            };
            if name.is_empty() || name.starts_with(b"/") {
                continue;
            }
            let index = match model.remotes.iter().position(|remote| remote.name == name) {
                Some(index) => index,
                None => {
                    model.remotes.push(Remote {
                        name: name.to_vec(),
                        fetch: Vec::new(),
                        push: Vec::new(),
                        mirror: false,
                        urls: 0,
                    });
                    model.remotes.len() - 1
                }
            };
            let remote = &mut model.remotes[index];
            if subkey.eq_ignore_ascii_case(b"fetch") {
                remote.fetch.push(parse_refspec(entry.string()?, true, hash)?);
            } else if subkey.eq_ignore_ascii_case(b"push") {
                remote.push.push(parse_refspec(entry.string()?, false, hash)?);
            } else if subkey.eq_ignore_ascii_case(b"mirror") {
                remote.mirror = entry.flag()?;
            } else if subkey.eq_ignore_ascii_case(b"url") {
                let value = entry.string()?;
                if value.is_empty() {
                    remote.urls = 0;
                } else {
                    remote.urls += 1;
                }
            }
        }
        Ok(model)
    }

    fn branch(&self, name: &[u8]) -> Option<&BranchConfig> {
        self.branches.iter().find(|branch| branch.name == name)
    }

    fn remote(&self, name: &[u8]) -> Option<&Remote> {
        self.remotes.iter().find(|remote| remote.name == name)
    }

    fn remote_for_branch(&self, branch: Option<&BranchConfig>) -> Vec<u8> {
        if let Some(remote) = branch.and_then(|branch| branch.remote.as_ref()) {
            return remote.clone();
        }
        if self.remotes.len() == 1 {
            return self.remotes[0].name.clone();
        }
        b"origin".to_vec()
    }

    fn pushremote_for_branch(&self, branch: Option<&BranchConfig>) -> (Vec<u8>, bool) {
        if let Some(remote) = branch.and_then(|branch| branch.pushremote.as_ref()) {
            return (remote.clone(), true);
        }
        if let Some(remote) = &self.push_remote_default {
            return (remote.clone(), true);
        }
        (self.remote_for_branch(branch), false)
    }
}

fn current_branch(refs: &Refs) -> Result<Option<Vec<u8>>> {
    let mut current = b"HEAD".to_vec();
    let mut target = None;
    for _ in 0..5 {
        match refs.read(&current)? {
            Some(Target::Symbolic(next)) => {
                current = next.clone();
                target = Some(next);
            }
            _ => break,
        }
    }
    Ok(target.and_then(|name| name.strip_prefix(b"refs/heads/").map(<[u8]>::to_vec)))
}

fn branch_name(refs: &Refs, name: Option<&[u8]>) -> Result<Vec<u8>> {
    match name {
        Some(name) if !name.is_empty() && name != b"HEAD" => Ok(name.to_vec()),
        _ => current_branch(refs)?.ok_or_else(|| Error::fatal("HEAD does not point to a branch")),
    }
}

fn branch_exists(refs: &Refs, name: &[u8]) -> Result<bool> {
    let full = [b"refs/heads/".as_slice(), name].concat();
    Ok(matches!(refs.resolve(&full)?, Resolution::Found { .. }))
}

fn dwim_single(refs: &Refs, name: &[u8]) -> Result<Option<Vec<u8>>> {
    let mut found = Vec::new();
    for candidate in crate::refs::candidates(name) {
        if let Resolution::Found { name, .. } = refs.resolve(&candidate)? {
            found.push(name);
        }
    }
    Ok((found.len() == 1).then(|| found.remove(0)))
}

fn upstream_for(refs: &Refs, model: &Model, name: Option<&[u8]>) -> Result<Vec<u8>> {
    let name = branch_name(refs, name)?;
    let branch = model.branch(&name);
    let remote = branch.and_then(|branch| branch.remote.as_ref());
    let merges = branch.map(|branch| &branch.merge[..]).unwrap_or_default();
    let (Some(remote), true) = (remote, !merges.is_empty()) else {
        if !branch_exists(refs, &name)? {
            return Err(Error::Fatal(message([&"no such branch: '" as _, &name as _, &"'" as _])));
        }
        return Err(Error::Fatal(message([
            &"no upstream configured for branch '" as _,
            &name as _,
            &"'" as _,
        ])));
    };
    let src = merges[0].clone();
    let mut dst = None;
    if let Some(remote_config) = model.remote(remote)
        && let Some(found) = apply_refspecs(&remote_config.fetch, &src)
    {
        dst = Some(found);
    }
    if dst.is_none() && remote == b"." {
        dst = Some(match dwim_single(refs, &src)? {
            Some(found) => found,
            None => src.clone(),
        });
    }
    match dst {
        Some(dst) => Ok(dst),
        None => Err(Error::Fatal(message([&"upstream branch '" as _, &src as _, &"' not stored as a remote-tracking branch" as _]))),
    }
}

fn tracking_for_push_dest(remote: &Remote, refname: &[u8]) -> Result<Vec<u8>> {
    apply_refspecs(&remote.fetch, refname).ok_or_else(|| {
        Error::Fatal(message([
            &"push destination '" as _,
            &refname as _,
            &"' on remote '" as _,
            &remote.name as _,
            &"' has no local tracking branch" as _,
        ]))
    })
}

fn push_for(refs: &Refs, model: &Model, name: Option<&[u8]>) -> Result<Vec<u8>> {
    let name = branch_name(refs, name)?;
    let branch = model.branch(&name);
    let (remote_name, explicit) = model.pushremote_for_branch(branch);
    let empty = Remote { name: remote_name.clone(), fetch: Vec::new(), push: Vec::new(), mirror: false, urls: 0 };
    let remote = match model.remote(&remote_name) {
        Some(remote) if explicit || remote.urls > 0 => remote,
        _ if explicit => &empty,
        _ => {
            return Err(Error::Fatal(message([
                &"branch '" as _,
                &name as _,
                &"' has no remote for pushing" as _,
            ])));
        }
    };
    let refname = [b"refs/heads/".as_slice(), &name].concat();
    if !remote.push.is_empty() {
        let Some(dst) = apply_refspecs(&remote.push, &refname) else {
            return Err(Error::Fatal(message([
                &"push refspecs for '" as _,
                &remote.name as _,
                &"' do not include '" as _,
                &name as _,
                &"'" as _,
            ])));
        };
        return tracking_for_push_dest(remote, &dst);
    }
    if remote.mirror {
        return tracking_for_push_dest(remote, &refname);
    }
    match model.push_default_mode {
        PushDefault::Nothing => Err(Error::fatal("push has no destination (push.default is 'nothing')")),
        PushDefault::Matching | PushDefault::Current => tracking_for_push_dest(remote, &refname),
        PushDefault::Upstream => upstream_for(refs, model, Some(&name)),
        PushDefault::Simple | PushDefault::Unspecified => {
            let mut up = None;
            if remote.name == model.remote_for_branch(branch) {
                up = Some(upstream_for(refs, model, Some(&name))?);
            }
            let cur = tracking_for_push_dest(remote, &refname)?;
            if let Some(up) = up
                && cur != up
            {
                return Err(Error::fatal("cannot resolve 'simple' push to a single destination"));
            }
            Ok(cur)
        }
    }
}

pub(super) fn expand(
    refs: &Refs,
    config: &Config,
    hash: HashKind,
    mark: &[u8],
    branch: Option<&[u8]>,
) -> Result<Vec<u8>> {
    let model = Model::load(config, hash)?;
    if is_upstream_mark(mark) {
        return upstream_for(refs, &model, branch);
    }
    push_for(refs, &model, branch)
}

pub(super) fn is_upstream_mark(mark: &[u8]) -> bool {
    mark.eq_ignore_ascii_case(b"@{upstream}") || mark.eq_ignore_ascii_case(b"@{u}")
}
