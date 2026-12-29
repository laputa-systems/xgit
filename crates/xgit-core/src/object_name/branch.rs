//! Branch names as users write them: `@{-1}` for the branch before this one, `@` for `HEAD`.

use crate::error::message;
use crate::refname::{RefNameOptions, check_refname_format};
use crate::refs::Refs;
use crate::repository::Repository;
use crate::{Error, Result};

use super::tracking;

const MAX_EXPANSIONS: usize = 20;

/// What an expanded name may turn into. Upstream `enum interpret_branch_kind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BranchKind {
    /// Any ref a tracking mark leads to.
    Any,
    /// Only a local branch, so `@` stays as it is.
    Local,
}

/// The ref that a branch name stands for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchRef {
    /// The full name, also when a new branch may not have it.
    pub name: Vec<u8>,
    pub is_valid: bool,
}

/// The branch that a command-line argument names. Outside a repository, without `refs`,
/// nothing is expanded. Upstream `check_branch_ref`.
pub fn branch_ref(refs: Option<&Refs>, name: &[u8]) -> Result<BranchRef> {
    branch_ref_inner(refs, None, name)
}

/// Upstream `check_branch_ref` with the repository a tracking mark needs to expand.
///
/// # Errors
///
/// Fails when the branch name has a tracking mark that cannot be resolved.
pub fn branch_ref_with_repository(
    refs: &Refs,
    repository: &Repository,
    name: &[u8],
) -> Result<BranchRef> {
    branch_ref_inner(Some(refs), Some(repository), name)
}

fn branch_ref_inner(
    refs: Option<&Refs>,
    repository: Option<&Repository>,
    name: &[u8],
) -> Result<BranchRef> {
    let short = match refs {
        Some(refs) => copy_branchname_inner(refs, repository, name, BranchKind::Local)?,
        None => name.to_vec(),
    };
    let is_valid = !name.starts_with(b"-") && short != b"HEAD";
    let name = [b"refs/heads/", &short[..]].concat();
    let is_valid = is_valid && check_refname_format(&name, RefNameOptions::default());
    Ok(BranchRef { name, is_valid })
}

/// The branch name with its first shorthand expanded. Upstream `copy_branchname`.
///
/// # Errors
///
/// Fails when the branch name has a tracking mark that cannot be resolved.
pub fn copy_branchname(
    refs: &Refs,
    repository: &Repository,
    name: &[u8],
    kind: BranchKind,
) -> Result<Vec<u8>> {
    copy_branchname_inner(refs, Some(repository), name, kind)
}

fn copy_branchname_inner(
    refs: &Refs,
    repository: Option<&Repository>,
    name: &[u8],
    kind: BranchKind,
) -> Result<Vec<u8>> {
    match interpret(refs, repository, name, kind, false)? {
        Some(found) => {
            let mut expanded = found.name;
            expanded.extend_from_slice(&name[found.used..]);
            Ok(expanded)
        }
        None => Ok(name.to_vec()),
    }
}

/// The `@{upstream}` or `@{push}` mark at the start of `text`, in any case or short form.
pub(super) fn tracking_mark(text: &[u8]) -> Option<&'static str> {
    let marks = ["@{upstream}", "@{u}", "@{push}", "@{p}"];
    marks.into_iter().find(|mark| {
        text.get(..mark.len()).is_some_and(|start| start.eq_ignore_ascii_case(mark.as_bytes()))
    })
}

/// What replaces the first `used` bytes of a branch name.
pub(super) struct Interpreted {
    pub used: usize,
    pub name: Vec<u8>,
}

pub(super) enum Earlier {
    /// The text does not start with `@{-<count>}`.
    Other,
    /// There were fewer checkouts.
    TooFew,
    Found(Interpreted),
}

/// Expands `@`, `@{-<count>}` and the like at the start of a branch name. Upstream
/// `repo_interpret_branch_name`. `None` when nothing applies.
pub(super) fn interpret(
    refs: &Refs,
    repository: Option<&Repository>,
    name: &[u8],
    allowed: BranchKind,
    nonfatal: bool,
) -> Result<Option<Interpreted>> {
    interpret_at(refs, repository, name, allowed, nonfatal, 0)
}

fn interpret_at(
    refs: &Refs,
    repository: Option<&Repository>,
    name: &[u8],
    allowed: BranchKind,
    nonfatal: bool,
    depth: usize,
) -> Result<Option<Interpreted>> {
    match earlier_checkout(refs, name)? {
        Earlier::Other => {}
        Earlier::TooFew => return Ok(None),
        Earlier::Found(found) if found.used == name.len() => return Ok(Some(found)),
        Earlier::Found(found) => {
            return reinterpret(refs, repository, name, found, allowed, nonfatal, depth).map(Some);
        }
    }
    let is_head = allowed == BranchKind::Any && match name {
        [b'@'] => true,
        [b'@', b'@', rest @ ..] => rest.starts_with(b"{"),
        _ => false,
    };
    if is_head {
        let head = Interpreted { used: 1, name: b"HEAD".to_vec() };
        return reinterpret(refs, repository, name, head, allowed, nonfatal, depth).map(Some);
    }
    let end = name.iter().position(|&byte| byte == b':').unwrap_or(name.len());
    for at in 0..end {
        let Some(mark) = tracking_mark(&name[at..]) else { continue };
        let Some(repository) = repository else { continue };
        let mark_length = mark.len().min(name.len() - at);
        let branch_name = if at > 0 { Some(&name[..at]) } else { None };
        let expanded = tracking::expand(
            refs,
            &repository.config,
            repository.format.hash,
            &name[at..at + mark_length],
            branch_name,
        );
        let value = match expanded {
            Ok(value) => value,
            Err(_) if nonfatal => continue,
            Err(error) => return Err(error),
        };
        let is_allowed = match allowed {
            BranchKind::Any => true,
            BranchKind::Local => value.starts_with(b"refs/heads/"),
        };
        if !is_allowed {
            continue;
        }
        let short = refs.shorten(&value, false)?;
        return Ok(Some(Interpreted { used: at + mark_length, name: short }));
    }
    Ok(None)
}

/// Expands what the first expansion and the rest of the text make together. The reflog may
/// hold any text, also a name that expands to itself, so the depth has a limit.
fn reinterpret(
    refs: &Refs,
    repository: Option<&Repository>,
    name: &[u8],
    first: Interpreted,
    allowed: BranchKind,
    nonfatal: bool,
    depth: usize,
) -> Result<Interpreted> {
    if depth == MAX_EXPANSIONS {
        return Err(Error::Fatal(message([&"too many expansions in branch name " as _, &name as _])));
    }
    let joined = [&first.name, &name[first.used..]].concat();
    match interpret_at(refs, repository, &joined, allowed, nonfatal, depth + 1)? {
        Some(second) if second.used >= first.name.len() => {
            Ok(Interpreted { used: second.used - first.name.len() + first.used, name: second.name })
        }
        _ => Ok(first),
    }
}

/// Upstream `interpret_nth_prior_checkout`.
pub(super) fn earlier_checkout(refs: &Refs, name: &[u8]) -> Result<Earlier> {
    let Some(rest) = name.strip_prefix(b"@{-") else { return Ok(Earlier::Other) };
    let digits = rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
    if digits == 0 || rest.get(digits) != Some(&b'}') {
        return Ok(Earlier::Other);
    }
    let count = std::str::from_utf8(&rest[..digits]).ok().and_then(|text| text.parse::<usize>().ok());
    let Some(skip) = count.unwrap_or(usize::MAX).checked_sub(1) else { return Ok(Earlier::Other) };
    let log = refs.reflog(b"HEAD")?.unwrap_or_default();
    let mut branches = log.entries.iter().rev().filter_map(|entry| {
        let moved = entry.message.strip_prefix(b"checkout: moving from ")?;
        let end = moved.windows(4).position(|window| window == b" to ")?;
        Some(&moved[..end])
    });
    Ok(match branches.nth(skip) {
        Some(branch) => Earlier::Found(Interpreted { used: digits + 4, name: branch.to_vec() }),
        None => Earlier::TooFew,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branch_names_are_checked_without_a_repository() {
        let check = |name: &[u8]| branch_ref(None, name).unwrap();
        assert_eq!(check(b"a/b"), BranchRef { name: b"refs/heads/a/b".to_vec(), is_valid: true });
        assert_eq!(check(b"-a"), BranchRef { name: b"refs/heads/-a".to_vec(), is_valid: false });
        assert!(!check(b"HEAD").is_valid && !check(b"@{-1}").is_valid && !check(b"a..b").is_valid);
    }
}
