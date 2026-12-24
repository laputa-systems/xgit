//! Ref-name rules from upstream `refs.c`: `check_refname_format` and the `--branch`
//! shorthand check.
//!
//! Names are bytes, as they arrive from the command line and from reflogs.

use std::fs;

use crate::repository::{RefFormat, Repository};
use crate::{Error, Result};

/// Upstream `REFNAME_*` flags for `check_refname_format`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RefNameOptions {
    /// Accept a name with fewer than two `/`-separated components.
    pub allow_onelevel: bool,
    /// Accept one `*` anywhere in the name (a refspec pattern).
    pub refspec_pattern: bool,
}

/// Upstream `check_refname_format`: whether `refname` is a well-formed ref name.
pub fn check_refname_format(refname: &[u8], mut options: RefNameOptions) -> bool {
    if refname == b"@" {
        return false;
    }
    let mut component_count = 0usize;
    let mut rest = refname;
    loop {
        let Some(length) = check_component(rest, &mut options) else {
            return false;
        };
        if length == 0 {
            return false;
        }
        component_count += 1;
        if length == rest.len() {
            // Upstream checks the last byte of the final component, so only the whole
            // name's trailing dot is rejected.
            if rest[length - 1] == b'.' {
                return false;
            }
            break;
        }
        rest = &rest[length + 1..];
    }
    options.allow_onelevel || component_count >= 2
}

/// Upstream `collapse_slashes`: remove leading slashes and collapse runs of slashes.
pub fn collapse_slashes(refname: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(refname.len());
    let mut previous = b'/';
    for &byte in refname {
        if previous == b'/' && byte == b'/' {
            continue;
        }
        result.push(byte);
        previous = byte;
    }
    result
}

/// Checks a short branch name as `check_branch_ref` does, returning the part under
/// `refs/heads/` when it is valid.
///
/// With a repository, `@{-N}` is expanded from the repository's `HEAD` reflog first.
/// `Ok(None)` means upstream's `check_branch_ref` rejected the name.
pub fn check_branch_name(name: &[u8], repository: Option<&Repository>) -> Result<Option<Vec<u8>>> {
    let expanded = match repository {
        Some(repository) => expand_branch_shorthand(name, repository)?,
        None => name.to_vec(),
    };
    if name.first() == Some(&b'-') {
        return Ok(None);
    }
    let mut full = b"refs/heads/".to_vec();
    full.extend_from_slice(&expanded);
    if full == b"refs/heads/HEAD" {
        return Ok(None);
    }
    if !check_refname_format(&full, RefNameOptions::default()) {
        return Ok(None);
    }
    Ok(Some(expanded))
}

/// Returns the length of the component at the start of `rest`, or `None` when illegal.
fn check_component(rest: &[u8], options: &mut RefNameOptions) -> Option<usize> {
    let mut last = 0u8;
    let mut length = 0usize;
    while let Some(&byte) = rest.get(length) {
        if byte == b'/' {
            break;
        }
        match byte {
            b'.' if last == b'.' => return None,
            b'{' if last == b'@' => return None,
            0x00..=0x1f | 0x7f | b' ' | b':' | b'?' | b'[' | b'\\' | b'^' | b'~' => {
                return None;
            }
            b'*' => {
                if !options.refspec_pattern {
                    return None;
                }
                // Only one asterisk is accepted for the whole name.
                options.refspec_pattern = false;
            }
            _ => {}
        }
        last = byte;
        length += 1;
    }
    if length == 0 {
        return Some(0);
    }
    let component = &rest[..length];
    if component[0] == b'.' {
        return None;
    }
    if component.len() >= 5 && &component[component.len() - 5..] == b".lock" {
        return None;
    }
    Some(length)
}

/// Expands a leading `@{-N}` shorthand using the nth previous checkout in `HEAD`'s reflog.
fn expand_branch_shorthand(name: &[u8], repository: &Repository) -> Result<Vec<u8>> {
    let Some((nth, consumed)) = parse_nth_prior_checkout(name) else {
        return Ok(name.to_vec());
    };
    let Some(previous) = nth_prior_checkout(repository, nth)? else {
        return Ok(name.to_vec());
    };
    let mut expanded = previous;
    expanded.extend_from_slice(&name[consumed..]);
    Ok(expanded)
}

/// Parses the `@{-N}` prefix: the requested N and how many bytes it occupies.
///
/// This follows upstream's `strtol` use: optional whitespace and sign, decimal digits,
/// and the number must end exactly at the first `}`.
fn parse_nth_prior_checkout(name: &[u8]) -> Option<(i64, usize)> {
    if name.len() < 4 || !name.starts_with(b"@{-") {
        return None;
    }
    let brace = name.iter().position(|&byte| byte == b'}')?;
    let mut index = 3usize;
    while index < brace && name[index].is_ascii_whitespace() {
        index += 1;
    }
    let negative = if index < brace && matches!(name[index], b'+' | b'-') {
        let negative = name[index] == b'-';
        index += 1;
        negative
    } else {
        false
    };
    let digits_start = index;
    let mut value: i64 = 0;
    while index < brace && name[index].is_ascii_digit() {
        value = value.saturating_mul(10).saturating_add((name[index] - b'0') as i64);
        index += 1;
    }
    if index == digits_start || index != brace {
        return None;
    }
    let nth = if negative { -value } else { value };
    if nth <= 0 {
        return None;
    }
    Some((nth, brace + 1))
}

/// Reads the nth `checkout: moving from ... to ...` entry, newest first, from `logs/HEAD`.
fn nth_prior_checkout(repository: &Repository, nth: i64) -> Result<Option<Vec<u8>>> {
    if repository.format.refs != RefFormat::Files {
        return Err(Error::unsupported("check-ref-format --branch @{-N} with reftable reflogs"));
    }
    let path = repository.git_dir.join("logs").join("HEAD");
    let data = match fs::read(&path) {
        Ok(data) => data,
        Err(_) => return Ok(None),
    };
    let hash_len = repository.format.hash.hex_len();
    let mut remaining = nth;
    for line in data.split_inclusive(|&byte| byte == b'\n').rev() {
        let Some(message) = reflog_message(line, hash_len) else {
            continue;
        };
        let Some(rest) = message.strip_prefix(b"checkout: moving from ") else {
            continue;
        };
        let Some(target) = find(rest, b" to ") else {
            continue;
        };
        remaining -= 1;
        if remaining == 0 {
            return Ok(Some(rest[..target].to_vec()));
        }
    }
    Ok(None)
}

/// The message portion of one reflog line, after the same field checks upstream performs.
fn reflog_message(line: &[u8], hash_len: usize) -> Option<&[u8]> {
    if line.last() != Some(&b'\n') {
        return None;
    }
    let mut cursor = 0usize;
    for _ in 0..2 {
        let id = line.get(cursor..cursor + hash_len)?;
        if !id.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        cursor += hash_len;
        if line.get(cursor) != Some(&b' ') {
            return None;
        }
        cursor += 1;
    }
    let email_end = cursor + line.get(cursor..)?.iter().position(|&byte| byte == b'>')?;
    if line.get(email_end + 1) != Some(&b' ') {
        return None;
    }
    cursor = email_end + 2;
    let timestamp_start = cursor;
    while line.get(cursor).is_some_and(u8::is_ascii_digit) {
        cursor += 1;
    }
    if cursor == timestamp_start {
        return None;
    }
    let timestamp = std::str::from_utf8(&line[timestamp_start..cursor]).ok()?.parse::<u64>().ok()?;
    if timestamp == 0 {
        return None;
    }
    if line.get(cursor) != Some(&b' ') {
        return None;
    }
    if !matches!(line.get(cursor + 1), Some(b'+' | b'-')) {
        return None;
    }
    for offset in 2..6 {
        if !line.get(cursor + offset).is_some_and(u8::is_ascii_digit) {
            return None;
        }
    }
    let after_timezone = cursor + 6;
    if line.get(after_timezone) == Some(&b'\t') {
        line.get(after_timezone + 1..)
    } else {
        line.get(after_timezone..)
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid(name: &[u8], options: RefNameOptions) {
        assert!(check_refname_format(name, options), "expected {:?} valid with {options:?}", String::from_utf8_lossy(name));
    }

    fn invalid(name: &[u8], options: RefNameOptions) {
        assert!(
            !check_refname_format(name, options),
            "expected {:?} invalid with {options:?}",
            String::from_utf8_lossy(name)
        );
    }

    #[test]
    fn basic_rules_match_upstream() {
        let default = RefNameOptions::default();
        valid(b"refs/heads/main", default);
        valid(b"foo/bar/baz", default);
        invalid(b"", default);
        invalid(b"/", default);
        invalid(b"foo", default);
        valid(b"foo", RefNameOptions { allow_onelevel: true, ..default });
        invalid(b"@", RefNameOptions { allow_onelevel: true, ..default });
        valid(b"refs/@", default);
        invalid(b"refs///heads/foo", default);
        invalid(b"heads/foo/", default);
        invalid(b"./foo", default);
        invalid(b".refs/foo", default);
        invalid(b"foo/./bar", default);
        valid(b"foo./bar", default);
        invalid(b"refs/heads/foo.", default);
        invalid(b"heads/foo.lock", default);
        invalid(b"foo.lock/bar", default);
        invalid(b"foo.lock///bar", default);
        invalid(b"heads/v@{ation", default);
        invalid(b"heads/foo..bar", default);
        for byte in [b' ', b'~', b'^', b':', b'*', b'[', b'\\', b'?', 0x09, 0x7f] {
            let mut name = b"heads/foo".to_vec();
            name.push(byte);
            name.extend_from_slice(b"bar");
            invalid(&name, default);
        }
        valid("heads/fu\u{00df}".as_bytes(), default);
    }

    #[test]
    fn refspec_pattern_allows_one_asterisk() {
        let default = RefNameOptions::default();
        let pattern = RefNameOptions { refspec_pattern: true, ..default };
        valid(b"heads/*foo/bar", pattern);
        valid(b"heads/foo*/bar", pattern);
        valid(b"heads/f*o/bar", pattern);
        invalid(b"heads/f*o*/bar", pattern);
        invalid(b"heads/foo*/bar*", pattern);
        invalid(b"foo/*/*", pattern);
        invalid(b"foo/*", default);
        valid(b"foo/*", pattern);
        valid(b"*/foo", pattern);
        invalid(b"*", pattern);
        valid(b"*", RefNameOptions { refspec_pattern: true, allow_onelevel: true });
    }

    #[test]
    fn leading_and_repeated_slashes_collapse() {
        assert_eq!(collapse_slashes(b"///heads/foo"), b"heads/foo");
        assert_eq!(collapse_slashes(b"refs///heads/foo"), b"refs/heads/foo");
        assert_eq!(collapse_slashes(b"/heads/foo"), b"heads/foo");
        assert_eq!(collapse_slashes(b"heads/foo"), b"heads/foo");
        assert_eq!(collapse_slashes(b"/"), b"");
        let options = RefNameOptions::default();
        valid(&collapse_slashes(b"/heads/foo"), options);
        valid(&collapse_slashes(b"refs///heads/foo"), options);
        invalid(&collapse_slashes(b"/"), options);
        invalid(&collapse_slashes(b"/foo"), options);
        valid(&collapse_slashes(b"/foo"), RefNameOptions { allow_onelevel: true, ..options });
    }

    #[test]
    fn branch_names_validate_without_a_repository() {
        assert_eq!(check_branch_name(b"main", None).unwrap(), Some(b"main".to_vec()));
        assert_eq!(check_branch_name(b"refs/heads/xyzzy", None).unwrap(), Some(b"refs/heads/xyzzy".to_vec()));
        assert_eq!(check_branch_name(b"-nain", None).unwrap(), None);
        assert_eq!(check_branch_name(b"HEAD", None).unwrap(), None);
        assert_eq!(check_branch_name(b"@{-1}", None).unwrap(), None);
        assert_eq!(check_branch_name(b"", None).unwrap(), None);
    }

    fn repository_with_reflog(name: &str, messages: &[&str]) -> (std::path::PathBuf, Repository) {
        let root = std::env::temp_dir().join(format!("xgit-refname-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for directory in ["work/.git/objects", "work/.git/refs", "work/.git/logs"] {
            fs::create_dir_all(root.join(directory)).unwrap();
        }
        fs::write(root.join("work/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(
            root.join("work/.git/config"),
            "[core]\n\trepositoryformatversion = 0\n\tbare = false\n",
        )
        .unwrap();
        let mut reflog = String::new();
        for message in messages {
            reflog.push_str(
                "0000000000000000000000000000000000000000 \
                 1111111111111111111111111111111111111111 \
                 A U Thor <author@example.com> 1700000000 +0000\t",
            );
            reflog.push_str(message);
            reflog.push('\n');
        }
        fs::write(root.join("work/.git/logs/HEAD"), reflog).unwrap();
        let mut environment = crate::environment::Environment::default();
        environment.set("GIT_CONFIG_NOSYSTEM", "1");
        let directory = fs::canonicalize(root.join("work")).unwrap();
        let repository = match Repository::discover(&environment, &directory).unwrap() {
            crate::repository::Discovery::Found(repository) => repository,
            crate::repository::Discovery::NotFound(error) => panic!("not found: {error:?}"),
        };
        (root, repository)
    }

    #[test]
    fn branch_expands_nth_prior_checkout() {
        let (root, repository) = repository_with_reflog(
            "nth",
            &[
                "commit: first",
                "checkout: moving from initial to main",
                "checkout: moving from main to origin/main",
                "checkout: moving from 1111111111111111111111111111111111111111 to main",
            ],
        );
        assert_eq!(
            check_branch_name(b"@{-1}", Some(&repository)).unwrap(),
            Some(b"1111111111111111111111111111111111111111".to_vec())
        );
        assert_eq!(check_branch_name(b"@{-2}", Some(&repository)).unwrap(), Some(b"main".to_vec()));
        assert_eq!(check_branch_name(b"@{-9}", Some(&repository)).unwrap(), None);
        assert_eq!(check_branch_name(b"main", Some(&repository)).unwrap(), Some(b"main".to_vec()));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn branch_shorthand_parse_handles_signs_and_suffix() {
        let (root, repository) =
            repository_with_reflog("parse", &["checkout: moving from main to other"]);
        assert_eq!(check_branch_name(b"@{-1}x", Some(&repository)).unwrap(), Some(b"mainx".to_vec()));
        assert_eq!(check_branch_name(b"@{-+1}", Some(&repository)).unwrap(), Some(b"main".to_vec()));
        assert_eq!(check_branch_name(b"@{-0}", Some(&repository)).unwrap(), None);
        assert_eq!(check_branch_name(b"@{--1}", Some(&repository)).unwrap(), None);
        let _ = fs::remove_dir_all(root);
    }
}
