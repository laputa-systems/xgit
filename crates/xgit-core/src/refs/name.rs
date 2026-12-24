/// The rules that turn a short name into full ones, in order of precedence. Upstream
/// `ref_rev_parse_rules`.
const RULES: [(&[u8], &[u8]); 6] = [
    (b"", b""),
    (b"refs/", b""),
    (b"refs/tags/", b""),
    (b"refs/heads/", b""),
    (b"refs/remotes/", b""),
    (b"refs/remotes/", b"/HEAD"),
];

/// Every full name that `short` can stand for, in order of precedence.
pub fn candidates(short: &[u8]) -> Vec<Vec<u8>> {
    RULES.iter().map(|(start, end)| [start, short, end].concat()).collect()
}

/// The short names that can stand for `full`, shortest first, each with the position of its
/// rule in [`candidates`].
pub(super) fn short_forms(full: &[u8]) -> impl Iterator<Item = (usize, &[u8])> {
    RULES.iter().enumerate().skip(1).rev().filter_map(move |(at, (start, end))| {
        let short = full.strip_prefix(*start)?.strip_suffix(*end)?;
        (!short.is_empty()).then_some((at, short))
    })
}

/// Whether `name` may be read as a ref: upstream `check_refname_format` with one-level names
/// allowed. The `refname` module will own the full rules and options.
pub(crate) fn is_valid(name: &[u8]) -> bool {
    name != b"@" && !name.ends_with(b".") && name.split(|&byte| byte == b'/').all(is_component)
}

fn is_component(part: &[u8]) -> bool {
    let forbidden = |byte: &u8| *byte <= b' ' || b"*:?[\\^~\x7f".contains(byte);
    !(part.is_empty()
        || part.starts_with(b".")
        || part.ends_with(b".lock")
        || part.iter().any(forbidden)
        || part.windows(2).any(|pair| pair == b".." || pair == b"@{"))
}

/// Whether a badly formed name still stays inside `refs/`, or is a root ref. Upstream
/// `refname_is_safe`.
pub(super) fn is_safe(name: &[u8]) -> bool {
    match name.strip_prefix(b"refs/") {
        Some(rest) => {
            rest.split(|&byte| byte == b'/').all(|part| !part.is_empty() && part != b"." && part != b"..")
        }
        None => !name.is_empty() && name.iter().all(|&byte| byte.is_ascii_uppercase() || byte == b'_'),
    }
}

/// Which worktree a ref name belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Owner<'a> {
    /// The worktree that is in use: `HEAD`, other root refs, and `refs/bisect/` and the like.
    Current,
    /// Another worktree, named by `worktrees/<id>/<ref>`, with the bare ref name.
    Linked { id: &'a [u8], name: &'a [u8] },
    /// The main worktree, named by `main-worktree/<ref>`, with the bare ref name.
    Main { name: &'a [u8] },
    /// All worktrees.
    Shared,
}

/// Upstream `parse_worktree_ref`.
pub(super) fn owner(name: &[u8]) -> Owner<'_> {
    if let Some(rest) = name.strip_prefix(b"worktrees/")
        && let Some(slash) = rest.iter().position(|&byte| byte == b'/')
        && is_per_worktree(&rest[slash + 1..])
    {
        return Owner::Linked { id: &rest[..slash], name: &rest[slash + 1..] };
    }
    match name.strip_prefix(b"main-worktree/") {
        Some(bare) if is_per_worktree(bare) => Owner::Main { name: bare },
        _ if is_per_worktree(name) => Owner::Current,
        _ => Owner::Shared,
    }
}

fn is_per_worktree(name: &[u8]) -> bool {
    let is_root = |byte: &u8| byte.is_ascii_uppercase() || *byte == b'-' || *byte == b'_';
    name.iter().all(is_root)
        || [&b"refs/worktree/"[..], b"refs/bisect/", b"refs/rewritten/"].iter().any(|start| name.starts_with(start))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_follow_the_upstream_format_rules() {
        for good in [&b"HEAD"[..], b"refs/heads/a.b", b"refs/heads/a./b", b"a@b", b"refs/\xff"] {
            assert!(is_valid(good), "{}", good.escape_ascii());
        }
        let bad: [&[u8]; 15] = [
            b"", b"@", b"/a", b"a/", b"a//b", b"a..b", b".a", b"a/.b", b"a.lock", b"a.lock/b", b"a.", b"a b", b"a@{b",
            b"a*", b"a\x7f",
        ];
        for bad in bad {
            assert!(!is_valid(bad), "{}", bad.escape_ascii());
        }
        assert!(is_safe(b"refs/a b") && is_safe(b"BAD_NAME"));
        assert!(!is_safe(b"refs/../config") && !is_safe(b"config") && !is_safe(b"refs/a/"));
    }

    #[test]
    fn names_belong_to_a_worktree_or_to_all() {
        assert_eq!(owner(b"HEAD"), Owner::Current);
        assert_eq!(owner(b"refs/bisect/bad"), Owner::Current);
        assert_eq!(owner(b"refs/heads/main"), Owner::Shared);
        assert_eq!(owner(b"main-worktree/HEAD"), Owner::Main { name: b"HEAD" });
        assert_eq!(owner(b"worktrees/w/HEAD"), Owner::Linked { id: b"w", name: b"HEAD" });
        assert_eq!(owner(b"worktrees/w/refs/heads/x"), Owner::Shared);
    }
}
