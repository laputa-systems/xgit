//! Checks of the blobs that trees use as `.gitmodules` and `.gitattributes`.

use crate::error::message;
use crate::{config, url};

use super::{MsgId, Reporter};

/// The limits that attribute parsing has upstream: larger files and longer lines are ignored
/// there, so a repository must not rely on them.
const ATTRIBUTES_FILE: usize = 100 * 1024 * 1024;
const ATTRIBUTES_LINE: usize = 2048;

/// Returns whether the reporter counted an error. `data` is None for a blob that is too large
/// to hold in memory.
pub(super) fn check_attributes(data: Option<&[u8]>, reporter: &mut Reporter<'_>) -> bool {
    let Some(data) = data.filter(|data| data.len() <= ATTRIBUTES_FILE) else {
        return reporter.report(MsgId::GitattributesLarge, b".gitattributes too large to parse");
    };
    let text = data.split(|&byte| byte == 0).next().unwrap_or_default();
    let long = text.split(|&byte| byte == b'\n').any(|line| line.len() >= ATTRIBUTES_LINE);
    long && reporter.report(MsgId::GitattributesLineLength, b".gitattributes has too long lines to parse")
}

/// Returns whether the reporter counted an error.
pub(super) fn check_modules(data: Option<&[u8]>, reporter: &mut Reporter<'_>) -> bool {
    let Some(data) = data else {
        return reporter.report(MsgId::GitmodulesLarge, b".gitmodules too large to parse");
    };
    let (entries, syntax_error) = config::parse_text(data);
    let settings = entries.iter().map(|entry| (entry.key.as_slice(), entry.value.as_deref()));
    check_settings(settings, syntax_error, reporter)
}

/// Checks the settings of a `.gitmodules` file up to its first syntax error, if it has one:
/// each a key with a lowercase section and variable, and a value.
fn check_settings<'a>(
    settings: impl IntoIterator<Item = (&'a [u8], Option<&'a [u8]>)>,
    syntax_error: Option<usize>,
    reporter: &mut Reporter<'_>,
) -> bool {
    let mut failed = false;
    for (key, value) in settings {
        let Some(rest) = key.strip_prefix(b"submodule.") else { continue };
        let Some(dot) = rest.iter().rposition(|&byte| byte == b'.') else { continue };
        let (name, variable) = (&rest[..dot], &rest[dot + 1..]);
        let mut refuse = |id, what: &str, text: &[u8]| {
            failed |= reporter.report(id, &message([&"disallowed submodule " as _, &what as _, &": " as _, &text as _]));
        };
        if !is_safe_name(name) {
            refuse(MsgId::GitmodulesName, "name", name);
        }
        let Some(value) = value else { continue };
        match variable {
            b"url" if !is_safe_url(value) => refuse(MsgId::GitmodulesUrl, "url", value),
            b"path" if value.starts_with(b"-") => refuse(MsgId::GitmodulesPath, "path", value),
            b"update" if value.starts_with(b"!") => refuse(MsgId::GitmodulesUpdate, "update setting", value),
            _ => {}
        }
    }
    if syntax_error.is_some() {
        failed |= reporter.report(MsgId::GitmodulesParse, b"could not parse gitmodules blob");
    }
    failed
}

/// Upstream `check_submodule_name`: the name becomes a path below `.git/modules`.
fn is_safe_name(name: &[u8]) -> bool {
    !name.is_empty() && name.split(|byte| matches!(byte, b'/' | b'\\')).all(|part| part != b"..")
}

/// Upstream `check_submodule_url`.
fn is_safe_url(text: &[u8]) -> bool {
    if text.starts_with(b"-") {
        return false;
    }
    let (climbs, rest) = leading_dots(text);
    if rest.len() < text.len() || text.starts_with(b"git://") {
        return !url::url_decode(text).contains(&b'\n')
            && !(climbs && matches!(rest.first(), Some(b':' | b'/')));
    }
    let helpers: [&[u8]; 4] = [b"http::", b"https::", b"ftp::", b"ftps::"];
    let schemes: [&[u8]; 4] = [b"http://", b"https://", b"ftp://", b"ftps://"];
    let wrapped = helpers.iter().find_map(|helper| text.strip_prefix(*helper));
    let Some(target) = wrapped.or_else(|| schemes.iter().any(|scheme| text.starts_with(scheme)).then_some(text))
    else {
        return true;
    };
    url::url_normalize(target).is_ok_and(|info| !url::url_decode(&info.url).contains(&b'\n'))
}

/// Whether `url` starts by leaving directories, and what follows its leading `./` and `../`.
fn leading_dots(mut url: &[u8]) -> (bool, &[u8]) {
    let mut climbs = false;
    loop {
        match url {
            [b'.', b'.', b'/' | b'\\', rest @ ..] => (climbs, url) = (true, rest),
            [b'.', b'/' | b'\\', rest @ ..] => url = rest,
            _ => return (climbs, url),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{MsgType, Options};
    use super::*;
    use crate::oid::HashKind;

    fn reported(check: impl FnOnce(&mut Reporter<'_>) -> bool) -> (Vec<String>, bool) {
        let options = Options::new(HashKind::Sha1, true);
        let mut seen = Vec::new();
        let mut callback = |problem: &super::super::Problem<'_>| {
            seen.push(format!("{}: {}", problem.id.name(), String::from_utf8_lossy(problem.message)));
            problem.msg_type == MsgType::Error
        };
        let failed = check(&mut Reporter { options: &options, oid: None, callback: &mut callback });
        (seen, failed)
    }

    fn settings(entries: &[(&str, Option<&str>)], syntax_error: Option<usize>) -> (Vec<String>, bool) {
        let entries = entries.iter().map(|(key, value)| (key.as_bytes(), value.map(str::as_bytes)));
        reported(|reporter| check_settings(entries, syntax_error, reporter))
    }

    #[test]
    fn harmless_settings_pass() {
        let entries = [
            ("core.bare", Some("true")),
            ("submodule.url", Some("-x")),
            ("submodule.a/b.url", Some("../ok.git")),
            ("submodule.a..b.path", Some("lib/x")),
            ("submodule.a.update", Some("rebase")),
            ("submodule.a.url", None),
        ];
        assert_eq!(settings(&entries, None), (vec![], false));
    }

    #[test]
    fn dangerous_settings_are_errors_and_bad_syntax_is_a_warning() {
        let entries = [
            ("submodule.../x.path", Some("ok")),
            ("submodule.a.url", Some("-u./x")),
            ("submodule.a.path", Some("--all")),
            ("submodule.a.update", Some("!sh")),
        ];
        let expected = [
            "gitmodulesName: disallowed submodule name: ../x",
            "gitmodulesUrl: disallowed submodule url: -u./x",
            "gitmodulesPath: disallowed submodule path: --all",
            "gitmodulesUpdate: disallowed submodule update setting: !sh",
        ];
        let (seen, failed) = settings(&entries, None);
        assert_eq!((seen, failed), (expected.map(String::from).to_vec(), true));
        let (seen, failed) = settings(&[], Some(3));
        assert_eq!((seen, failed), (vec!["gitmodulesParse: could not parse gitmodules blob".to_owned()], false));
    }

    #[test]
    fn names_and_urls_follow_upstream() {
        // From upstream t7450-bad-git-dotfiles.sh.
        for name in ["..", "../foo", "..\\foo", "foo/..", "foo\\..", "foo/../bar", ""] {
            assert!(!is_safe_name(name.as_bytes()), "{name}");
        }
        for name in ["a", "a/b", "a..b", "...", "a/...b"] {
            assert!(is_safe_name(name.as_bytes()), "{name}");
        }
        let bad = [
            "-foo", "./%0ahost=example.com/foo.git", "https://one.example.com?%0ahost=two.example.com/foo.git",
            "https:///example.com/foo.git", "http::https:///example.com/foo.git", "https::example.com/foo.git",
            "https:::example.com/foo.git", "http::http://example.com%0A/", "../../../../:localhost:8080/foo.git",
            "..//example.com/foo.git", "./..//example.com/foo.git", "git://host%0a/x",
        ];
        let good = [
            "../foo.git", "../../foo/bar.git", "./foo", "https://example.com/foo.git", "git://example.com/foo",
            "ssh://host/x%0a", "/absolute", "http::https://example.com/foo.git", "",
        ];
        for url in bad {
            assert!(!is_safe_url(url.as_bytes()), "{url}");
        }
        for url in good {
            assert!(is_safe_url(url.as_bytes()), "{url}");
        }
    }

    #[test]
    fn attribute_files_have_limits() {
        let check = |data: Option<&[u8]>| reported(|reporter| check_attributes(data, reporter)).0.len();
        let long = [&[b'a'; ATTRIBUTES_LINE - 1][..], b"\n"].concat();
        assert_eq!(check(Some(&long)), 0);
        assert_eq!(check(Some(&[&long[..], &[b'b'; ATTRIBUTES_LINE]].concat())), 1);
        assert_eq!(check(Some(&[&b"x\0"[..], &[b'b'; ATTRIBUTES_LINE]].concat())), 0);
        assert_eq!(check(None), 1);
    }
}
