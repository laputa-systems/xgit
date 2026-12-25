//! Changing configuration files as upstream `config.c` does: lock the file, find the spans
//! that change, copy the rest byte for byte and rename the lock over the file.

use std::fs;
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::Duration;

use crate::ctype::is_space;
use super::parse::{EventType, Item, Stop, parse};
use super::{Config, Entry, canonical_key};
use crate::environment::Environment;
use crate::error::{AsBytes, errno_text, message};
use crate::lockfile::{Lock, LockOptions};
use crate::odb::Notices;
use crate::permissions::Sharing;
use crate::regex::{Flags, Regex, Syntax, uses_utf8};
use crate::{Error, Result};

/// The exit statuses of `git config`, from upstream `config.h`.
const NO_LOCK: u8 = 255;
const INVALID_FILE: u8 = 3;
const NO_WRITE: u8 = 4;
/// Nothing matched, or several values did where one may.
pub const NOTHING_SET: u8 = 5;
const INVALID_PATTERN: u8 = 6;

/// The longest line that renaming a section accepts.
const MAX_LINE: usize = 512 * 1024;

/// Which of a key's values a change applies to.
#[derive(Clone, Copy, Debug)]
pub enum Pattern<'a> {
    /// All of them.
    Any,
    /// None of them, so that a value is added.
    Never,
    /// Values equal to this one.
    Fixed(&'a [u8]),
    /// Values that match an extended regular expression, or do not after a leading `!`.
    Regex(&'a [u8]),
}

/// One change to the values of a key.
#[derive(Clone, Copy, Debug)]
pub struct Change<'a> {
    /// The key as the user wrote it: the file gets this spelling.
    pub key: &'a [u8],
    /// `None` removes the matching values.
    pub value: Option<&'a [u8]>,
    pub pattern: Pattern<'a>,
    /// Made by [`prepare_comment`].
    pub comment: Option<&'a [u8]>,
    /// Replace every matching value instead of refusing when there are several.
    pub replace_all: bool,
}

/// How to match values, and how to lock and create config files.
#[derive(Clone, Copy, Debug)]
pub struct WriteOptions {
    /// How long to wait for another writer. `None` waits forever.
    timeout: Option<Duration>,
    sharing: Sharing,
    /// Patterns match characters, not bytes.
    utf8: bool,
}

impl WriteOptions {
    /// Reads `core.configLockTimeout` and `core.sharedRepository`.
    pub fn new(environment: &Environment, config: &Config) -> Result<Self> {
        let timeout = config.get("core.configlocktimeout").map(Entry::small_integer).transpose()?;
        Ok(Self {
            timeout: u64::try_from(timeout.unwrap_or(1000)).ok().map(Duration::from_millis),
            sharing: Sharing::from_config(config)?,
            utf8: uses_utf8(environment),
        })
    }
}

/// A comment as it follows a value, starting with a blank and `#`. Upstream
/// `git_config_prepare_comment_string`.
pub fn prepare_comment(comment: &[u8]) -> Result<Vec<u8>> {
    if comment.contains(&b'\n') {
        return Err(Error::Fatal(message([&"no multi-line comment allowed: '" as _, &comment as _, &"'" as _])));
    }
    let blanks = comment.iter().take_while(|&byte| matches!(byte, b' ' | b'\t')).count();
    let start: &[u8] = match comment.get(blanks) {
        Some(b'#') if blanks > 0 => b"",
        Some(b'#') => b" ",
        _ => b" # ",
    };
    Ok([start, comment].concat())
}

fn failed<'a>(status: u8, parts: impl IntoIterator<Item = &'a dyn AsBytes>) -> Error {
    Error::Failed { message: message(parts), status }
}

/// Upstream `error_errno("<before><name><after>")`.
fn failed_io(status: u8, before: &str, name: &Path, after: &str, error: &io::Error) -> Error {
    failed(status, [&before as _, &name as _, &after as _, &": " as _, &errno_text(error) as _])
}

/// Applies `change` to the file at `path`, which messages call `name`. The status of an error
/// is what `git config` exits with. Upstream `repo_config_set_multivar_in_file_gently`.
pub fn set_multivar(
    path: &Path,
    name: &Path,
    change: &Change<'_>,
    options: WriteOptions,
    notices: &Notices,
) -> Result<()> {
    let key = canonical_key(change.key)?;
    let section = key.iter().rposition(|&byte| byte == b'.').unwrap_or(0);
    match rustix::fs::access(path, rustix::fs::Access::WRITE_OK) {
        Ok(()) | Err(rustix::io::Errno::NOENT) => {}
        Err(error) => return Err(failed_io(NO_WRITE, "file ", name, " unwritable", &error.into())),
    }
    let lock = lock(path, options)
        .map_err(|error| failed_io(NO_LOCK, "could not lock config file ", name, "", &error))?;
    let contents = match fs::File::open(path) {
        Ok(mut file) => {
            let pattern = Matcher::compile(change.pattern, options.utf8)?;
            let mut contents = Vec::new();
            if let Err(error) = file.read_to_end(&mut contents) {
                // Upstream first reads the file as configuration, which warns.
                notices.warning(super::paths::inaccessible(name, &error));
                return Err(failed(INVALID_FILE, [&"invalid config file " as _, &name as _]));
            }
            let store = Store::analyze(&contents, name, &key, section, &pattern, change.replace_all, notices)?;
            let matches = if store.key_seen { store.seen.len() } else { 0 };
            if (matches == 0 && change.value.is_none()) || (matches > 1 && !change.replace_all) {
                return Err(Error::Status(NOTHING_SET));
            }
            keep_mode(&file, name, &lock)?;
            store.apply(&contents, change, section)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let Some(value) = change.value else { return Err(Error::Status(NOTHING_SET)) };
            let mut out = Vec::new();
            write_section(&mut out, &change.key[..section]);
            write_pair(&mut out, &change.key[section + 1..], value, change.comment);
            out
        }
        Err(error) => return Err(failed_io(INVALID_FILE, "opening ", name, "", &error)),
    };
    commit(lock, &contents, name, NO_WRITE)
}

fn lock(path: &Path, options: WriteOptions) -> io::Result<Lock> {
    let WriteOptions { timeout, sharing, .. } = options;
    Lock::try_acquire(path, LockOptions { timeout, sharing, ..LockOptions::default() })
}

fn keep_mode(file: &fs::File, name: &Path, lock: &Lock) -> Result<()> {
    let metadata = file.metadata().map_err(|e| failed_io(INVALID_FILE, "fstat on ", name, " failed", &e))?;
    let mode = fs::Permissions::from_mode(metadata.permissions().mode() & 0o7777);
    fs::set_permissions(lock.path(), mode).map_err(|e| failed_io(NO_WRITE, "chmod on ", lock.path(), " failed", &e))
}

fn commit(mut lock: Lock, contents: &[u8], name: &Path, status: u8) -> Result<()> {
    if lock.write_all(contents).is_err() {
        return Err(failed(NO_WRITE, [&"failed to write new configuration file " as _, &lock.path() as _]));
    }
    lock.commit().map_err(|error| failed_io(status, "could not write config file ", name, "", &error))
}

enum Matcher<'a> {
    Any,
    Never,
    Fixed(&'a [u8]),
    Regex { negate: bool, regex: Regex },
}

impl<'a> Matcher<'a> {
    fn compile(pattern: Pattern<'a>, utf8: bool) -> Result<Self> {
        Ok(match pattern {
            Pattern::Any => Self::Any,
            Pattern::Never => Self::Never,
            Pattern::Fixed(value) => Self::Fixed(value),
            Pattern::Regex(pattern) => {
                let (negate, pattern) = match pattern.strip_prefix(b"!") {
                    Some(rest) => (true, rest),
                    None => (false, pattern),
                };
                let regex = Regex::compile(pattern, Syntax::Extended, Flags { utf8, ..Flags::default() })
                    .map_err(|error| error.into_failure("invalid pattern: ", pattern, INVALID_PATTERN))?;
                Self::Regex { negate, regex }
            }
        })
    }

    fn matches(&self, value: Option<&[u8]>) -> Result<bool> {
        Ok(match (self, value) {
            // Upstream compares a missing value with no pattern at all, which always matches.
            (Self::Any, _) | (Self::Fixed(_), None) => true,
            (Self::Never, _) => false,
            (Self::Fixed(wanted), Some(value)) => *wanted == value,
            (Self::Regex { negate, .. }, None) => *negate,
            (Self::Regex { negate, regex }, Some(value)) => *negate ^ regex.is_match(value)?,
        })
    }
}

#[derive(Clone, Copy)]
struct Span {
    kind: EventType,
    begin: usize,
    end: usize,
    is_keys_section: bool,
}

/// What a file holds and where a change goes. Upstream `struct config_store_data`.
#[derive(Default)]
struct Store {
    spans: Vec<Span>,
    /// Indices into `spans`: the matching values when `key_seen`, otherwise the last element of
    /// the key's section, if there is one.
    seen: Vec<usize>,
    key_seen: bool,
    section_seen: bool,
    is_keys_section: bool,
}

impl Store {
    fn analyze(
        contents: &[u8],
        name: &Path,
        wanted: &[u8],
        section: usize,
        pattern: &Matcher<'_>,
        replace_all: bool,
        notices: &Notices,
    ) -> Result<Self> {
        let mut store = Self::default();
        let result = parse(contents, &mut |item| match item {
            Item::Entry { key, value, .. } => {
                let matches = key == wanted && pattern.matches(value)?;
                if store.key_seen {
                    if matches {
                        if store.seen.len() == 1 && !replace_all {
                            notices.warning(message([&key as _, &" has multiple values" as _]));
                        }
                        store.seen.push(store.spans.len());
                    }
                } else if store.is_keys_section {
                    store.seen = vec![store.spans.len()];
                    store.section_seen = true;
                    store.key_seen = matches;
                }
                Ok(())
            }
            Item::Span { kind, begin, end, section: header, ignore_case } => {
                if kind == EventType::Section {
                    let Some(header) = header.strip_suffix(b".").filter(|header| !header.is_empty()) else {
                        return Err(failed(INVALID_FILE, [&"invalid section name '" as _, &header as _, &"'" as _]));
                    };
                    let wanted = &wanted[..section];
                    store.is_keys_section =
                        if ignore_case { header.eq_ignore_ascii_case(wanted) } else { header == wanted };
                    if store.is_keys_section {
                        store.section_seen = true;
                        if !store.key_seen {
                            store.seen = vec![store.spans.len()];
                        }
                    }
                }
                let is_keys_section = kind == EventType::Section && store.is_keys_section;
                store.spans.push(Span { kind, begin, end, is_keys_section });
                Ok(())
            }
        });
        match result {
            Ok(()) => Ok(store),
            Err(Stop::Syntax(line)) => {
                Err(Error::Fatal(message([&format!("bad config line {line} in file ") as _, &name as _])))
            }
            Err(Stop::Span(Error::Failed { message: problem, status })) => {
                notices.error(problem);
                Err(failed(status, [&"invalid config file " as _, &name as _]))
            }
            Err(Stop::Span(error) | Stop::Entry(_, error)) => Err(error),
        }
    }

    fn apply(&self, contents: &[u8], change: &Change<'_>, section: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let mut copied = 0;
        let last = self.spans.len().saturating_sub(1);
        let fallback = [last];
        let seen = if self.seen.is_empty() { &fallback[..] } else { &self.seen[..] };
        let mut index = 0;
        while let Some(&at) = seen.get(index) {
            let (mut copy_end, replace_end);
            if self.key_seen {
                let removal = if change.value.is_none() { self.whole_section(index) } else { None };
                (index, copy_end, replace_end) =
                    removal.unwrap_or((index, self.spans[at].begin, self.spans[at].end));
                while copy_end > 0 && is_space(contents[copy_end - 1]) && contents[copy_end - 1] != b'\n' {
                    copy_end -= 1;
                }
            } else {
                copy_end = self.spans.get(at).map_or(0, |span| span.end);
                if copy_end > 0 && contents[copy_end - 1] != b'\n' && contents.get(copy_end) == Some(&b'\n') {
                    copy_end += 1;
                }
                replace_end = copy_end;
            }
            if copy_end > copied {
                out.extend_from_slice(&contents[copied..copy_end]);
                if contents[copy_end - 1] != b'\n' {
                    out.push(b'\n');
                }
            }
            copied = replace_end;
            index += 1;
        }
        if let Some(value) = change.value {
            if !self.section_seen {
                write_section(&mut out, &change.key[..section]);
            }
            write_pair(&mut out, &change.key[section + 1..], value, change.comment);
        }
        out.extend_from_slice(&contents[copied..]);
        out
    }

    /// When removing the value `seen[index]` and those after it empties a section that no
    /// comment is about: the last value removed with it, and the span of the section. Upstream
    /// `maybe_remove_section`.
    fn whole_section(&self, mut index: usize) -> Option<(usize, usize, usize)> {
        let mut first = self.seen[index];
        let mut section_seen = false;
        while first > 0 {
            let before = self.spans[first - 1];
            match before.kind {
                EventType::Comment => return None,
                EventType::Entry if !section_seen => return None,
                EventType::Entry => break,
                EventType::Section if !before.is_keys_section => break,
                EventType::Section => section_seen = true,
                EventType::Whitespace => {}
            }
            first -= 1;
        }
        let begin = self.spans[first].begin;
        for (at, span) in self.spans.iter().enumerate().skip(self.seen[index] + 1) {
            match span.kind {
                EventType::Comment => return None,
                EventType::Section if !span.is_keys_section => return Some((index, begin, span.begin)),
                EventType::Entry => {
                    index += 1;
                    if self.seen.get(index) != Some(&at) {
                        return None;
                    }
                }
                EventType::Section | EventType::Whitespace => {}
            }
        }
        Some((index, begin, self.spans.last()?.end))
    }
}

/// Writes the header for `section`, or `section.subsection`.
fn write_section(out: &mut Vec<u8>, name: &[u8]) {
    out.push(b'[');
    match name.iter().position(|&byte| byte == b'.') {
        None => out.extend_from_slice(name),
        Some(dot) => {
            out.extend_from_slice(&name[..dot]);
            out.extend_from_slice(b" \"");
            for &byte in &name[dot + 1..] {
                if matches!(byte, b'"' | b'\\') {
                    out.push(b'\\');
                }
                out.push(byte);
            }
            out.push(b'"');
        }
    }
    out.extend_from_slice(b"]\n");
}

fn write_pair(out: &mut Vec<u8>, name: &[u8], value: &[u8], comment: Option<&[u8]>) {
    let quote: &[u8] = if value.starts_with(b" ")
        || value.ends_with(b" ")
        || value.iter().any(|byte| matches!(byte, b';' | b'#' | b'\r'))
    {
        b"\""
    } else {
        b""
    };
    out.push(b'\t');
    out.extend_from_slice(name);
    out.extend_from_slice(b" = ");
    out.extend_from_slice(quote);
    for &byte in value {
        match byte {
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\t' => out.extend_from_slice(b"\\t"),
            b'"' | b'\\' => out.extend_from_slice(&[b'\\', byte]),
            _ => out.push(byte),
        }
    }
    out.extend_from_slice(quote);
    out.extend_from_slice(comment.unwrap_or_default());
    out.push(b'\n');
}

/// Renames a section, or removes it when `new_name` is `None`, in the file at `path`, which
/// messages call `name`. Returns how many headers matched. Upstream
/// `repo_config_copy_or_rename_section_in_file`.
pub fn rename_section(
    path: &Path,
    name: &Path,
    old_name: &[u8],
    new_name: Option<&[u8]>,
    options: WriteOptions,
    notices: &Notices,
) -> Result<usize> {
    const FAILED: u8 = 255;
    if let Some(new_name) = new_name.filter(|name| !section_name_is_ok(name)) {
        return Err(failed(FAILED, [&"invalid section name: " as _, &new_name as _]));
    }
    let lock = lock(path, options)
        .map_err(|_| failed(FAILED, [&"could not lock config file " as _, &name as _]))?;
    let mut contents = Vec::new();
    let inaccessible = |error: io::Error| {
        notices.warning(super::paths::inaccessible(name, &error));
        Error::Status(FAILED)
    };
    match fs::File::open(path) {
        Ok(mut file) => {
            keep_mode(&file, name, &lock).map_err(|error| match error {
                Error::Failed { message, .. } => Error::Failed { message, status: FAILED },
                other => other,
            })?;
            file.read_to_end(&mut contents).map_err(inaccessible)?;
        }
        Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {}
        Err(error) => return Err(inaccessible(error)),
    }
    if contents.contains(&0) {
        return Err(Error::unsupported("changing sections of a config file that holds a NUL byte"));
    }
    let mut out = Vec::new();
    let mut count = 0;
    let mut remove = false;
    for (number, line) in contents.split_inclusive(|&byte| byte == b'\n').enumerate() {
        if line.len() >= MAX_LINE {
            let end = format!("' on line {}", number + 1);
            let start = "refusing to work with overly long line in '";
            return Err(failed(FAILED, [&start as _, &name as _, &end as _]));
        }
        let blanks = line.iter().take_while(|&&byte| is_space(byte)).count();
        let text = &line[blanks..];
        if text.starts_with(b"[") {
            let matched = section_name_match(text, old_name);
            count += usize::from(matched > 0);
            remove = matched > 0 && new_name.is_none();
            if let Some(new_name) = new_name.filter(|_| matched > 0) {
                write_section(&mut out, new_name);
                if matched < text.len() {
                    out.push(b'\t');
                    out.extend_from_slice(&text[matched..]);
                }
                continue;
            }
        }
        if !remove {
            out.extend_from_slice(line);
        }
    }
    commit(lock, &out, name, FAILED)?;
    Ok(count)
}

/// Before a dot, only letters, digits and dashes; after it, anything.
fn section_name_is_ok(name: &[u8]) -> bool {
    let end = name.iter().position(|&byte| byte == b'.').unwrap_or(name.len());
    !name.is_empty() && name[..end].iter().all(|&byte| byte == b'-' || byte.is_ascii_alphanumeric())
}

/// The length of the header and the blanks after it when `buf` starts with the header of
/// section `name`, otherwise 0.
fn section_name_match(buf: &[u8], name: &[u8]) -> usize {
    let mut j = 0;
    let mut dot = false;
    if buf.first() != Some(&b'[') {
        return 0;
    }
    let mut i = 1;
    while i < buf.len() && buf[i] != b']' {
        if !dot && is_space(buf[i]) {
            dot = true;
            if name.get(j) != Some(&b'.') {
                break;
            }
            j += 1;
            i += 1;
            while i < buf.len() && is_space(buf[i]) {
                i += 1;
            }
            if buf.get(i) != Some(&b'"') {
                break;
            }
            i += 1;
            continue;
        }
        if buf.get(i) == Some(&b'\\') && dot {
            i += 1;
            if i >= buf.len() {
                break;
            }
        } else if buf.get(i) == Some(&b'"') && dot {
            i += 1;
            while i < buf.len() && is_space(buf[i]) {
                i += 1;
            }
            break;
        }
        if name.get(j) != buf.get(i) {
            break;
        }
        j += 1;
        i += 1;
    }
    if buf.get(i) == Some(&b']') && name.get(j).is_none() {
        i += 1;
        while i < buf.len() && is_space(buf[i]) {
            i += 1;
        }
        return i;
    }
    0
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;
    use crate::odb::tests::Scratch;

    fn change<'a>(key: &'a str, value: Option<&'a str>) -> Change<'a> {
        Change {
            key: key.as_bytes(),
            value: value.map(str::as_bytes),
            pattern: Pattern::Any,
            comment: None,
            replace_all: false,
        }
    }

    fn options() -> WriteOptions {
        WriteOptions { timeout: Some(Duration::ZERO), sharing: Sharing::Umask, utf8: false }
    }

    fn edited(text: &str, change: &Change<'_>) -> Result<String> {
        let scratch = Scratch::new("config-write");
        let path = scratch.path().join("config");
        fs::write(&path, text).unwrap();
        set_multivar(&path, Path::new("config"), change, options(), &Notices::default())?;
        Ok(fs::read_to_string(path).unwrap())
    }

    #[test]
    fn changes_leave_other_text_alone() {
        let text = "; first\n[a] b = 1 ; one\n\tc = 2\n[z]\n";
        assert_eq!(edited(text, &change("A.C", Some("3"))).unwrap(), "; first\n[a] b = 1 ; one\n\tC = 3\n[z]\n");
        assert_eq!(edited(text, &change("a.b", Some(" x"))).unwrap(), "; first\n[a]\n\tb = \" x\"\n\tc = 2\n[z]\n");
        assert_eq!(edited("[a]\n\tb\n[c]\n\td\n", &change("a.b", None)).unwrap(), "[c]\n\td\n");
        assert_eq!(edited("[a]\n# why\n\tb\n", &change("a.b", None)).unwrap(), "[a]\n# why\n");
        assert_eq!(edited("", &change("a.b\"c.d", Some("x\ty"))).unwrap(), "[a \"b\\\"c\"]\n\td = x\\ty\n");
    }

    #[test]
    fn several_values_need_replace_all() {
        let text = "[a]\n\tb = 1\n\tb = 2\n";
        assert_eq!(edited(text, &change("a.b", Some("3"))), Err(Error::Status(NOTHING_SET)));
        let all = Change { replace_all: true, ..change("a.b", Some("3")) };
        assert_eq!(edited(text, &all).unwrap(), "[a]\n\tb = 3\n");
        let one = Change { pattern: Pattern::Regex(b"!^1$"), ..change("a.b", Some("3")) };
        assert_eq!(edited(text, &one).unwrap(), "[a]\n\tb = 1\n\tb = 3\n");
    }

    #[test]
    fn a_change_keeps_the_mode_and_follows_a_symlink() {
        let scratch = Scratch::new("config-link");
        fs::create_dir(scratch.path().join("real")).unwrap();
        let real = scratch.path().join("real/config");
        fs::write(&real, "[a]\n\tb = 1\n").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o640)).unwrap();
        let link = scratch.path().join("link");
        symlink("real/config", &link).unwrap();
        let held = scratch.path().join("real/config.lock");
        fs::write(&held, "").unwrap();
        let set = || set_multivar(&link, Path::new("link"), &change("a.b", Some("2")), options(), &Notices::default());
        let refused = set().unwrap_err();
        assert_eq!(refused, Error::Failed { message: b"could not lock config file link: File exists".to_vec(), status: NO_LOCK });
        fs::remove_file(&held).unwrap();
        set().unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(fs::read_to_string(&real).unwrap(), "[a]\n\tb = 2\n");
        assert_eq!(fs::metadata(&real).unwrap().permissions().mode() & 0o7777, 0o640);
    }

    #[test]
    fn sections_rename_where_the_header_matches() {
        let scratch = Scratch::new("config-rename");
        let path = scratch.path().join("config");
        let rename = |text: &str, old: &str, new: Option<&str>| {
            fs::write(&path, text).unwrap();
            let new = new.map(str::as_bytes);
            let count = rename_section(&path, Path::new("config"), old.as_bytes(), new, options(), &Notices::default());
            (count.unwrap(), fs::read_to_string(&path).unwrap())
        };
        let text = "[a \"B\"] x = 1\n[a.b]\n\ty\n";
        assert_eq!(rename(text, "a.B", Some("c.D")), (1, "[c \"D\"]\n\tx = 1\n[a.b]\n\ty\n".to_owned()));
        assert_eq!(rename(text, "a.B", None), (1, "[a.b]\n\ty\n".to_owned()));
        assert_eq!(rename(text, "z", None), (0, text.to_owned()));
    }
}
