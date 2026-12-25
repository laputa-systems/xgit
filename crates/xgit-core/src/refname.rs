//! Which ref names are well formed: upstream `check_refname_format`.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;

use crate::config::Config;
use crate::environment::Environment;
use crate::error::message;
use crate::{BREAKING_CHANGES, Error, Result};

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

fn forced_branch(environment: &Environment) -> Option<&OsStr> {
    environment.get("GIT_TEST_DEFAULT_INITIAL_BRANCH_NAME").filter(|name| !name.is_empty())
}

/// Whether [`default_branch`] is a choice of the user rather than the built-in name.
pub fn is_default_branch_chosen(environment: &Environment, config: &Config) -> bool {
    forced_branch(environment).is_some() || config.get("init.defaultbranch").is_some()
}

/// The branch a new repository starts on. Upstream `repo_default_branch_name`.
pub fn default_branch(environment: &Environment, config: &Config) -> Result<Vec<u8>> {
    let name = match (forced_branch(environment), config.get("init.defaultbranch")) {
        (Some(name), _) => name.as_bytes().to_vec(),
        (None, Some(entry)) => entry.string()?.to_vec(),
        (None, None) if BREAKING_CHANGES => b"main".to_vec(),
        (None, None) => b"master".to_vec(),
    };
    if !check_refname_format(&[b"refs/heads/", &name[..]].concat(), RefNameOptions::default()) {
        return Err(Error::Fatal(message([&"invalid branch name: init.defaultBranch = " as _, &name as _])));
    }
    Ok(name)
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
    fn a_new_repository_starts_on_a_valid_branch() {
        let mut environment = Environment::default();
        let built_in = if BREAKING_CHANGES { "main" } else { "master" };
        assert_eq!(default_branch(&environment, &Config::default()).unwrap(), built_in.as_bytes());
        environment.set("GIT_TEST_DEFAULT_INITIAL_BRANCH_NAME", "not valid");
        let error = Error::fatal("invalid branch name: init.defaultBranch = not valid");
        assert_eq!(default_branch(&environment, &Config::default()), Err(error));
    }
}
