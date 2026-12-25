//! Which paths may enter the index. A path that a checkout could turn into a file below `.git`
//! on some file system is refused everywhere.

use super::Settings;
use crate::tree::Mode;

const TYPE_MASK: u32 = 0o170_000;
const DIRECTORY: u32 = 0o040_000;
const SYMLINK: u32 = 0o120_000;
const GITLINK: u32 = 0o160_000;

/// Whether `path` may be an entry with these mode bits, 0 when they are not known.
pub fn verify_path(path: &[u8], mode: u32, settings: &Settings) -> bool {
    check_path(path, mode, settings) == Verdict::Good
}

/// Like [`verify_path`], but also accepts a directory entry with a trailing slash as sparse
/// index directories have. Upstream checks `verify_path_internal(...) == PATH_INVALID` in
/// `add_index_entry`.
pub fn verify_index_path(path: &[u8], mode: u32, settings: &Settings) -> bool {
    check_path(path, mode, settings) != Verdict::Bad
}

/// The mode an entry gets from the mode bits of a file, a tree or the user. Upstream
/// `create_ce_mode`.
pub fn entry_mode(bits: u32) -> Mode {
    match bits & TYPE_MASK {
        SYMLINK => Mode::SYMLINK,
        DIRECTORY if bits == DIRECTORY => Mode::DIRECTORY,
        DIRECTORY | GITLINK => Mode::GITLINK,
        _ if bits & 0o100 != 0 => Mode::EXECUTABLE,
        _ => Mode::FILE,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    Good,
    /// Only a sparse directory may end in a slash.
    DirectoryWithSlash,
    Bad,
}

/// Upstream `verify_path_internal`. It looks for a backslash everywhere but in the first byte
/// of a component.
pub(super) fn check_path(path: &[u8], mode: u32, settings: &Settings) -> Verdict {
    if path.len() > settings.max_path_length {
        return Verdict::Bad;
    }
    let is_symlink = mode & TYPE_MASK == SYMLINK;
    let is_forbidden_on_ntfs = |rest: &[u8]| {
        settings.protect_ntfs && (is_ntfs_dotgit(rest) || is_symlink && is_ntfs_dotgitmodules(rest))
    };
    let mut rest = path;
    loop {
        if settings.protect_hfs && (is_hfs_dot(rest, b"git") || is_symlink && is_hfs_dot(rest, b"gitmodules"))
            || is_forbidden_on_ntfs(rest)
        {
            return Verdict::Bad;
        }
        match rest.split_first() {
            None if mode & TYPE_MASK == DIRECTORY => return Verdict::DirectoryWithSlash,
            None | Some((b'/', _)) => return Verdict::Bad,
            Some((b'.', tail)) if is_forbidden_after_dot(tail, is_symlink) => return Verdict::Bad,
            Some((_, tail)) => rest = tail,
        }
        loop {
            let Some((&byte, tail)) = rest.split_first() else { return Verdict::Good };
            rest = tail;
            if byte == b'/' {
                break;
            }
            if byte == b'\\' && is_forbidden_on_ntfs(rest) {
                return Verdict::Bad;
            }
        }
    }
}

/// Whether `.`, `..`, `.git` or, for a symlink, `.gitmodules` is a component whose first dot
/// was read. Upstream `verify_dotfile`.
fn is_forbidden_after_dot(rest: &[u8], is_symlink: bool) -> bool {
    let end = rest.iter().position(|&byte| byte == b'/').unwrap_or(rest.len());
    let name = &rest[..end];
    matches!(name, b"" | b".")
        || name.eq_ignore_ascii_case(b"git")
        || is_symlink && name.eq_ignore_ascii_case(b"gitmodules")
}

fn starts_with_ignoring_case(text: &[u8], prefix: &[u8]) -> bool {
    text.get(..prefix.len()).is_some_and(|start| start.eq_ignore_ascii_case(prefix))
}

/// `.git` or its short name, with anything NTFS drops from the end of a name, or a stream name.
/// Upstream `is_ntfs_dotgit`.
fn is_ntfs_dotgit(path: &[u8]) -> bool {
    let length = if starts_with_ignoring_case(path, b".git") {
        b".git".len()
    } else if starts_with_ignoring_case(path, b"git~1") {
        b"git~1".len()
    } else {
        return false;
    };
    let next = path[length..].iter().find(|byte| !matches!(byte, b'.' | b' '));
    matches!(next, None | Some(b'/' | b'\\' | b':'))
}

/// Upstream `is_ntfs_dotgitmodules`.
fn is_ntfs_dotgitmodules(path: &[u8]) -> bool {
    let is_short_name = starts_with_ignoring_case(path, b"gitmod~") && matches!(path.get(7), Some(b'1'..=b'4'));
    let length = if starts_with_ignoring_case(path, b".gitmodules") {
        b".gitmodules".len()
    } else if is_short_name || is_fallback_short_name(path, b"gi7eba") {
        8
    } else {
        return false;
    };
    let next = path[length..].iter().find(|byte| !matches!(byte, b'.' | b' '));
    matches!(next, None | Some(b':'))
}

/// Whether the first 8 bytes are a prefix of `hashed`, a tilde and a number, the name NTFS picks
/// when the first four short names are taken.
fn is_fallback_short_name(path: &[u8], hashed: &[u8]) -> bool {
    let Some(name) = path.get(..8) else { return false };
    let Some(tilde) = name.iter().position(|&byte| byte == b'~') else { return false };
    hashed.get(..tilde).is_some_and(|prefix| name[..tilde].eq_ignore_ascii_case(prefix))
        && matches!(name.get(tilde + 1), Some(b'1'..=b'9'))
        && name[tilde + 1..].iter().all(u8::is_ascii_digit)
}

/// Whether HFS+ takes the first component for `.<name>`. Upstream `is_hfs_dot_generic`.
fn is_hfs_dot(path: &[u8], name: &[u8]) -> bool {
    let mut rest = path;
    let matches = [b"."].into_iter().flatten().chain(name).all(|&expected| {
        next_hfs_char(&mut rest).is_some_and(|found| found.to_ascii_lowercase() == char::from(expected))
    });
    matches && matches!(next_hfs_char(&mut rest), None | Some('/'))
}

/// The next character that HFS+ does not ignore. `None` at the end and at malformed UTF-8, where
/// upstream sees the end of the name too.
fn next_hfs_char(rest: &mut &[u8]) -> Option<char> {
    loop {
        let length = (1..=rest.len().min(4)).find(|&length| std::str::from_utf8(&rest[..length]).is_ok())?;
        let (bytes, tail) = rest.split_at(length);
        let found = std::str::from_utf8(bytes).ok()?.chars().next()?;
        *rest = tail;
        match found {
            '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}' => {}
            '\0' | '\u{fffe}' | '\u{ffff}' => return None,
            found => return Some(found),
        }
    }
}
