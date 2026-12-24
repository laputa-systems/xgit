//! Names that HFS+ or NTFS would store as one of Git's own files.

/// A file name that Git gives a meaning, without its leading dot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Special {
    Modules,
    Attributes,
    Ignore,
    Mailmap,
}

impl Special {
    const fn name(self) -> &'static [u8] {
        match self {
            Self::Modules => b"gitmodules",
            Self::Attributes => b"gitattributes",
            Self::Ignore => b"gitignore",
            Self::Mailmap => b"mailmap",
        }
    }

    /// The start of the hashed 8.3 name that NTFS falls back to.
    const fn short_name(self) -> &'static [u8; 6] {
        match self {
            Self::Modules => b"gi7eba",
            Self::Attributes => b"gi7d29",
            Self::Ignore => b"gi250a",
            Self::Mailmap => b"maba30",
        }
    }
}

/// Whether `name` can stand for the special file on HFS+ or NTFS.
pub(super) fn is_special(name: &[u8], special: Special) -> bool {
    is_hfs(name, special.name()) || is_ntfs_special(name, special)
}

/// Whether `name` can stand for `.git` on HFS+ or NTFS.
pub(super) fn is_dotgit(name: &[u8]) -> bool {
    is_hfs(name, b"git") || is_ntfs_dotgit(name)
}

/// Upstream `is_hfs_dot_generic`: HFS+ ignores case and some code points.
fn is_hfs(name: &[u8], wanted: &[u8]) -> bool {
    let mut name = name;
    let mut next = || loop {
        let decoded = first_character(name);
        name = &name[decoded.map_or(name.len(), char::len_utf8)..];
        match decoded {
            Some(
                '\u{200c}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{206a}'..='\u{206f}'
                | '\u{feff}',
            ) => {}
            other => return other,
        }
    };
    next() == Some('.')
        && wanted.iter().all(|&byte| next().is_some_and(|found| found.eq_ignore_ascii_case(&char::from(byte))))
        && matches!(next(), None | Some('/'))
}

/// None at the end and for bytes that are not UTF-8, both of which end the name. Upstream
/// `pick_one_utf8_char` also refuses the two noncharacters.
fn first_character(name: &[u8]) -> Option<char> {
    let start = &name[..name.len().min(4)];
    let valid = match std::str::from_utf8(start) {
        Ok(text) => text,
        Err(error) => std::str::from_utf8(&start[..error.valid_up_to()]).unwrap_or_default(),
    };
    valid.chars().next().filter(|found| !matches!(found, '\0' | '\u{fffe}' | '\u{ffff}'))
}

/// Upstream `is_ntfs_dotgit`.
pub(super) fn is_ntfs_dotgit(name: &[u8]) -> bool {
    let rest = match name.get(..4) {
        Some(start) if start.eq_ignore_ascii_case(b".git") => &name[4..],
        _ => match name.get(..5) {
            Some(start) if start.eq_ignore_ascii_case(b"git~1") => &name[5..],
            _ => return false,
        },
    };
    let end = rest.iter().find(|byte| !matches!(byte, b'.' | b' '));
    matches!(end, None | Some(b'/' | b'\\' | b':'))
}

/// Upstream `is_ntfs_dot_generic`.
pub(super) fn is_ntfs_special(name: &[u8], special: Special) -> bool {
    let long = special.name();
    if let Some((b'.', rest)) = name.split_first()
        && let Some((start, rest)) = rest.split_at_checked(long.len())
        && start.eq_ignore_ascii_case(long)
    {
        return only_spaces_and_periods(rest);
    }
    let Some((short, rest)) = name.split_first_chunk::<8>() else { return false };
    if short[..6].eq_ignore_ascii_case(&long[..6]) && short[6] == b'~' && matches!(short[7], b'1'..=b'4') {
        return only_spaces_and_periods(rest);
    }
    let Some(tilde) = short[..7].iter().position(|&byte| byte == b'~') else { return false };
    let number = &short[tilde + 1..];
    short[..tilde].eq_ignore_ascii_case(&special.short_name()[..tilde])
        && number[0] != b'0'
        && number.iter().all(u8::is_ascii_digit)
        && only_spaces_and_periods(rest)
}

fn only_spaces_and_periods(rest: &[u8]) -> bool {
    matches!(rest.iter().find(|byte| !matches!(byte, b'.' | b' ')), None | Some(b':'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotgit_has_many_spellings() {
        let yes: [&[u8]; 9] = [
            b".git", b".GiT", b".git ", b".git...", b"GIT~1", b"git~1.", b".git:stream", b".git\\x",
            ".g\u{200c}it".as_bytes(),
        ];
        let no: [&[u8]; 8] =
            [b"", b"git", b".gitx", b"git~2", b".git x", b".gi", b".g\xffit", ".g\u{200b}it".as_bytes()];
        for name in yes {
            assert!(is_dotgit(name), "{:?}", name.escape_ascii().to_string());
        }
        for name in no {
            assert!(!is_dotgit(name), "{:?}", name.escape_ascii().to_string());
        }
    }

    #[test]
    fn special_files_have_long_short_and_hashed_names() {
        // From upstream t0060-path-utils.sh.
        let modules: [&[u8]; 16] = [
            b".gitmodules", b".GitModules", b".gitmodules .", b".gitmodules ::$DATA", b"gitmod~1", b"GITMOD~4 . ",
            b"gi7eba~1", b"GI7EBA~9", b"gi7eb~10", b"GI7E~123", b"gi7~1000", b"gi~10000", b"g~100000",
            b"~1000000", b"~9999999", ".gitmod\u{200c}ules".as_bytes(),
        ];
        let others: [&[u8]; 11] = [
            b".gitmodules x", b".gitmodules .x", b" .gitmodules", b"..gitmodules", b"gitmodules", b"gitmod~5",
            b"gi7eba~0", b"gi7eb~01", b"gi7eba~", b"~10000000", b"GI7EBA~1x",
        ];
        for name in modules {
            assert!(is_special(name, Special::Modules), "{:?}", name.escape_ascii().to_string());
        }
        for name in others {
            assert!(!is_special(name, Special::Modules), "{:?}", name.escape_ascii().to_string());
        }
        assert!(is_special(b"gi7d29~1", Special::Attributes));
        assert!(is_special(b"gi250a~1", Special::Ignore));
        assert!(is_special(b"MABA30~1", Special::Mailmap) && is_special(b"mailma~1", Special::Mailmap));
    }
}
