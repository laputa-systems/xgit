//! Refspecs: `[+]src[:dst]`, negative `^src`, and how they map names between two
//! repositories.
//!
//! Ported from upstream `refspec.c`.

use crate::error::message;
use crate::oid::{HashKind, Oid};
use crate::refname::{RefNameOptions, check_refname_format};
use crate::{Error, Result};

/// One parsed refspec. Upstream `struct refspec_item`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RefspecItem {
    pub force: bool,
    pub negative: bool,
    /// The bare `:` (or `+:`) push refspec that matches every branch.
    pub matching: bool,
    pub pattern: bool,
    pub exact_sha1: bool,
    /// `None` only for the bare matching refspec.
    pub src: Option<Vec<u8>>,
    /// `None` when no `:` was present; an empty value means "do not store".
    pub dst: Option<Vec<u8>>,
}

impl RefspecItem {
    /// A query item with only `src` set, as `apply_refspecs` makes.
    pub fn query(src: Option<Vec<u8>>, dst: Option<Vec<u8>>) -> Self {
        Self { src, dst, ..Self::default() }
    }
}

fn refname_ok(name: &[u8], is_glob: bool) -> bool {
    check_refname_format(name, RefNameOptions { allow_onelevel: true, refspec_pattern: is_glob })
}

/// Upstream `parse_refspec`: `None` when the refspec is invalid.
pub fn parse_refspec(refspec: &[u8], hash: HashKind, fetch: bool) -> Option<RefspecItem> {
    let mut item = RefspecItem::default();
    let mut is_glob = false;
    let mut lhs = refspec;
    if let Some(rest) = lhs.strip_prefix(b"+") {
        item.force = true;
        lhs = rest;
    } else if let Some(rest) = lhs.strip_prefix(b"^") {
        item.negative = true;
        lhs = rest;
    }

    let colon = lhs.iter().rposition(|&byte| byte == b':');
    if item.negative && colon.is_some() {
        return None;
    }
    if !fetch && lhs == b":" {
        item.matching = true;
        return Some(item);
    }

    let (src, dst) = match colon {
        Some(at) => (&lhs[..at], Some(&lhs[at + 1..])),
        None => (lhs, None),
    };
    if let Some(rhs) = dst {
        is_glob = rhs.contains(&b'*');
        item.dst = Some(rhs.to_vec());
    }
    if src.contains(&b'*') {
        let rhs_present = dst.is_some();
        if (rhs_present && !is_glob) || (!rhs_present && !item.negative && fetch) {
            return None;
        }
        is_glob = true;
    } else if dst.is_some() && is_glob {
        return None;
    }
    item.pattern = is_glob;
    item.src = Some(if src == b"@" { b"HEAD".to_vec() } else { src.to_vec() });

    if item.negative {
        let src = item.src.as_deref().unwrap_or_default();
        if src.is_empty() {
            return None;
        }
        if src.len() == hash.hex_len() && Oid::from_hex(hash, src).is_some() {
            return None;
        }
        if !refname_ok(src, is_glob) {
            return None;
        }
        return Some(item);
    }

    if fetch {
        let src = item.src.as_deref().unwrap_or_default();
        if !src.is_empty() {
            if src.len() == hash.hex_len() && Oid::from_hex(hash, src).is_some() {
                item.exact_sha1 = true;
            } else if !refname_ok(src, is_glob) {
                return None;
            }
        }
        if let Some(dst) = &item.dst
            && !dst.is_empty()
            && !refname_ok(dst, is_glob)
        {
            return None;
        }
    } else {
        let src = item.src.as_deref().unwrap_or_default();
        if !src.is_empty() && is_glob && !refname_ok(src, is_glob) {
            return None;
        }
        match &item.dst {
            None => {
                if !refname_ok(src, is_glob) {
                    return None;
                }
            }
            Some(dst) if dst.is_empty() => return None,
            Some(dst) => {
                if !refname_ok(dst, is_glob) {
                    return None;
                }
            }
        }
    }
    Some(item)
}

/// A list of refspecs of one direction. Upstream `struct refspec`.
#[derive(Clone, Debug)]
pub struct Refspec {
    pub fetch: bool,
    pub hash: HashKind,
    items: Vec<RefspecItem>,
}

impl Refspec {
    pub fn new_fetch(hash: HashKind) -> Self {
        Self { fetch: true, hash, items: Vec::new() }
    }

    pub fn new_push(hash: HashKind) -> Self {
        Self { fetch: false, hash, items: Vec::new() }
    }

    /// Parses one refspec and appends it, or dies as upstream `refspec_append` does.
    pub fn append(&mut self, refspec: &[u8]) -> Result<()> {
        let Some(item) = parse_refspec(refspec, self.hash, self.fetch) else {
            return Err(Error::fatal(message([
                &"invalid refspec '" as _,
                &refspec as _,
                &"'" as _,
            ])));
        };
        self.items.push(item);
        Ok(())
    }

    pub fn items(&self) -> &[RefspecItem] {
        &self.items
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }

    /// The ref prefixes to ask a server for. Upstream `refspec_ref_prefixes`.
    pub fn ref_prefixes(&self) -> Vec<Vec<u8>> {
        let mut prefixes = Vec::new();
        for item in &self.items {
            if item.negative {
                continue;
            }
            let prefix = if self.fetch {
                if item.exact_sha1 {
                    continue;
                }
                item.src.as_deref()
            } else if let Some(dst) = &item.dst {
                Some(dst.as_slice())
            } else {
                item.src.as_deref().filter(|_| !item.exact_sha1)
            };
            let Some(prefix) = prefix else { continue };
            if item.pattern {
                let star = prefix.iter().position(|&byte| byte == b'*').unwrap_or(prefix.len());
                prefixes.push(prefix[..star].to_vec());
            } else {
                expand_ref_prefix(&mut prefixes, prefix);
            }
        }
        prefixes
    }

    pub fn find_all_matches(&self, query: &mut RefspecItem, results: &mut Vec<Vec<u8>>) -> Result<()> {
        let find_src = query.src.is_none();
        let Some(needle) = (if find_src { &query.dst } else { &query.src }).clone() else {
            return Err(Error::failed("refspec query needs a source or destination"));
        };
        if self.find_negative_match(&needle)? {
            return Ok(());
        }
        for item in &self.items {
            let key = if find_src { &item.dst } else { &item.src };
            let value = if find_src { &item.src } else { &item.dst };
            if item.dst.is_none() || item.negative {
                continue;
            }
            let Some(key) = key.as_deref() else { continue };
            if item.pattern {
                if let Some(result) = match_refname_with_pattern(key, &needle, value.as_deref())? {
                    if find_src {
                        query.src = Some(result.clone());
                    } else {
                        query.dst = Some(result.clone());
                    }
                    results.push(result);
                }
            } else if needle == key
                && let Some(value) = value
            {
                results.push(value.clone());
            }
        }
        Ok(())
    }

    /// Maps `query`'s given side through the refspecs. Returns whether one matched.
    /// Upstream `refspec_find_match`.
    pub fn find_match(&self, query: &mut RefspecItem) -> Result<bool> {
        let find_src = query.src.is_none();
        let Some(needle) = (if find_src { &query.dst } else { &query.src }).clone() else {
            return Err(Error::failed("refspec query needs a source or destination"));
        };
        if self.find_negative_match(&needle)? {
            return Ok(false);
        }
        for item in &self.items {
            let key = if find_src { &item.dst } else { &item.src };
            let value = if find_src { &item.src } else { &item.dst };
            if item.dst.is_none() || item.negative {
                continue;
            }
            let Some(key) = key.as_deref() else { continue };
            let Some(value) = value.as_deref() else { continue };
            if item.pattern {
                if let Some(result) = match_refname_with_pattern(key, &needle, Some(value))? {
                    if find_src {
                        query.src = Some(result);
                    } else {
                        query.dst = Some(result);
                    }
                    query.force = item.force;
                    return Ok(true);
                }
            } else if needle == key {
                if find_src {
                    query.src = Some(value.to_vec());
                } else {
                    query.dst = Some(value.to_vec());
                }
                query.force = item.force;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Upstream `apply_refspecs`: the destination for `name`, if any.
    pub fn apply(&self, name: &[u8]) -> Result<Option<Vec<u8>>> {
        let mut query = RefspecItem::query(Some(name.to_vec()), None);
        if !self.find_match(&mut query)? {
            return Ok(None);
        }
        Ok(query.dst)
    }

    fn find_negative_match(&self, needle: &[u8]) -> Result<bool> {
        let mut reversed = Vec::new();
        for item in &self.items {
            if item.negative {
                continue;
            }
            if item.pattern {
                let key = item.dst.as_deref().unwrap_or_else(|| item.src.as_deref().unwrap_or_default());
                if let Some(expanded) = match_refname_with_pattern(key, needle, item.src.as_deref())? {
                    reversed.push(expanded);
                }
            } else if item.matching {
                reversed.push(needle.to_vec());
            } else {
                let Some(src) = &item.src else {
                    return Err(Error::failed("refspec has no source"));
                };
                if needle == src.as_slice() {
                    reversed.push(src.clone());
                }
            }
        }
        Ok(reversed.iter().any(|name| refname_matches_negative_refspec_item(name, self)))
    }
}

/// Upstream `expand_ref_prefix` from `refs.c`.
fn expand_ref_prefix(prefixes: &mut Vec<Vec<u8>>, prefix: &[u8]) {
    const RULES: [(&[u8], &[u8]); 6] = [
        (b"", b""),
        (b"refs/", b""),
        (b"refs/tags/", b""),
        (b"refs/heads/", b""),
        (b"refs/remotes/", b""),
        (b"refs/remotes/", b"/HEAD"),
    ];
    for (before, after) in RULES {
        let mut expanded = before.to_vec();
        expanded.extend_from_slice(prefix);
        expanded.extend_from_slice(after);
        prefixes.push(expanded);
    }
}

/// Upstream `valid_fetch_refspec`.
pub fn valid_fetch_refspec(refspec: &[u8], hash: HashKind) -> bool {
    parse_refspec(refspec, hash, true).is_some()
}

/// Matches a ref name against a glob refspec pattern. Returns the expanded result when
/// `replacement` is given. Upstream `match_refname_with_pattern`.
pub fn match_refname_with_pattern(
    pattern: &[u8],
    refname: &[u8],
    replacement: Option<&[u8]>,
) -> Result<Option<Vec<u8>>> {
    let Some(star) = pattern.iter().position(|&byte| byte == b'*') else {
        return Err(Error::fatal(message([
            &"pattern '" as _,
            &pattern as _,
            &"' has no '*'" as _,
        ])));
    };
    let (prefix, suffix) = (&pattern[..star], &pattern[star + 1..]);
    let matches = refname.starts_with(prefix)
        && refname.len() >= prefix.len() + suffix.len()
        && refname[refname.len() - suffix.len()..] == *suffix;
    if !matches {
        return Ok(None);
    }
    let Some(replacement) = replacement else { return Ok(Some(Vec::new())) };
    let Some(star) = replacement.iter().position(|&byte| byte == b'*') else {
        return Err(Error::fatal(message([
            &"replacement '" as _,
            &replacement as _,
            &"' has no '*'" as _,
        ])));
    };
    let mut result = replacement[..star].to_vec();
    result.extend_from_slice(&refname[prefix.len()..refname.len() - suffix.len()]);
    result.extend_from_slice(&replacement[star + 1..]);
    Ok(Some(result))
}

/// Upstream `refname_matches_negative_refspec_item`.
pub fn refname_matches_negative_refspec_item(refname: &[u8], rs: &Refspec) -> bool {
    rs.items.iter().any(|item| {
        if !item.negative {
            return false;
        }
        let src = item.src.as_deref().unwrap_or_default();
        if item.pattern {
            match_refname_with_pattern(src, refname, None).ok().flatten().is_some()
        } else {
            refname == src
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fetch(spec: &[u8]) -> bool {
        parse_refspec(spec, HashKind::Sha1, true).is_some()
    }

    fn push(spec: &[u8]) -> bool {
        parse_refspec(spec, HashKind::Sha1, false).is_some()
    }

    #[test]
    fn refspecs_follow_upstream_validation() {
        for spec in [
            b":".as_slice(),
            b"+:",
            b"refs/heads/*:refs/remotes/frotz/*",
            b"refs/heads/main:refs/remotes/frotz/xyzzy",
            b"main~1:refs/remotes/frotz/backup",
            b"HEAD~4:refs/remotes/frotz/new",
            b"HEAD",
            b"@",
            b":refs/remotes/frotz/deleteme",
            b"refs/heads/*/for-linus:refs/remotes/mine/*",
            b"refs/heads/*/for-linus:refs/remotes/mine/*-blah",
            b"refs/heads*/for-linus:refs/remotes/mine/*",
            b"refs/heads/maste :refs/remotes/frotz/xyzzy",
            b"refs/heads/main::refs/remotes/frotz/xyzzy",
        ] {
            assert!(push(spec), "push {}", String::from_utf8_lossy(spec));
        }
        for spec in [
            b"".as_slice(),
            b"::",
            b"refs/heads/*:refs/remotes/frotz",
            b"refs/heads:refs/remotes/frotz/*",
            b"refs/heads/ nitfol",
            b"HEAD:",
            b"refs/heads/ nitfol:",
            b":refs/remotes/frotz/delete me",
            b"refs/heads/*/*/for-linus:refs/remotes/mine/*",
            b"refs/heads/*g*/for-linus:refs/remotes/mine/*",
            b"refs/heads/\x09tab",
        ] {
            assert!(!push(spec), "push rejects {}", String::from_utf8_lossy(spec));
        }
        for spec in [
            b"".as_slice(),
            b":",
            b"refs/heads/*:refs/remotes/frotz/*",
            b"refs/heads/main:refs/remotes/frotz/xyzzy",
            b"HEAD",
            b"@",
            b"HEAD:",
            b":refs/remotes/frotz/HEAD-to-me",
            b"refs/heads/*/for-linus:refs/remotes/mine/*-blah",
            b"refs/heads*/for-linus:refs/remotes/mine/*",
        ] {
            assert!(fetch(spec), "fetch {}", String::from_utf8_lossy(spec));
        }
        for spec in [
            b"::".as_slice(),
            b"refs/heads/*:refs/remotes/frotz",
            b"refs/heads:refs/remotes/frotz/*",
            b"refs/heads/main::refs/remotes/frotz/xyzzy",
            b"refs/heads/maste :refs/remotes/frotz/xyzzy",
            b"main~1:refs/remotes/frotz/backup",
            b"HEAD~4:refs/remotes/frotz/new",
            b"refs/heads/ nitfol",
            b"refs/heads/ nitfol:",
            b":refs/remotes/frotz/HEAD to me",
            b"refs/heads/*/*/for-linus:refs/remotes/mine/*",
        ] {
            assert!(!fetch(spec), "fetch rejects {}", String::from_utf8_lossy(spec));
        }
    }

    #[test]
    fn negative_and_matching_forms() {
        let item = parse_refspec(b"^refs/heads/foo", HashKind::Sha1, true).unwrap();
        assert!(item.negative);
        assert_eq!(item.src.as_deref(), Some(b"refs/heads/foo".as_slice()));
        assert!(parse_refspec(b"^", HashKind::Sha1, true).is_none());
        let matching = parse_refspec(b":", HashKind::Sha1, false).unwrap();
        assert!(matching.matching);
        assert!(matching.src.is_none());
        assert!(!parse_refspec(b":", HashKind::Sha1, true).unwrap().matching);
    }

    #[test]
    fn refspecs_rewrite_names() {
        let mut rs = Refspec::new_fetch(HashKind::Sha1);
        rs.append(b"+refs/heads/*:refs/remotes/origin/*").unwrap();
        assert_eq!(
            rs.apply(b"refs/heads/main").unwrap().as_deref(),
            Some(b"refs/remotes/origin/main".as_slice())
        );
        assert_eq!(rs.apply(b"refs/tags/v1").unwrap(), None);
        let prefixes = rs.ref_prefixes();
        assert!(prefixes.contains(&b"refs/heads/".to_vec()));
        assert!(rs.items()[0].force);

        let mut rs = Refspec::new_fetch(HashKind::Sha1);
        rs.append(b"refs/heads/*:refs/remotes/origin/*").unwrap();
        rs.append(b"^refs/heads/secret").unwrap();
        let mut blocked = RefspecItem::query(None, Some(b"refs/remotes/origin/secret".to_vec()));
        assert!(!rs.find_match(&mut blocked).unwrap());
        let mut allowed = RefspecItem::query(None, Some(b"refs/remotes/origin/main".to_vec()));
        assert!(rs.find_match(&mut allowed).unwrap());
        assert_eq!(allowed.src.as_deref(), Some(b"refs/heads/main".as_slice()));
    }
}
