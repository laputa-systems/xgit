//! Writing configuration files the way upstream `config.c` does: lock the file, parse
//! every element with byte offsets, copy untouched spans and write the changed pair, then
//! rename the lock over the target.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::Duration;

use super::canonical_key;
use super::parse::{EventType, Parsed, ParsedEntry, parse};
use crate::error::{errno_text, message};
use crate::lockfile::{Lock, LockOptions};
use crate::regex::{Regex, Syntax};
use crate::{Error, Result};

/// The constant the writer compares value patterns against.
pub enum Pattern<'a> {
    /// No value pattern: any value of the key matches.
    None,
    /// `--append` / `CONFIG_REGEX_NONE`: match no existing value so a new one is added.
    Never,
    /// `--fixed-value`: compare the value byte for byte.
    Fixed(&'a [u8]),
    /// An extended regular expression, with a leading `!` negating it.
    Regex(&'a [u8]),
}

/// One configuration value change.
pub struct Change<'a> {
    /// The key as the user wrote it; section and variable may keep their case in output.
    pub key: &'a [u8],
    /// `None` removes matching entries.
    pub value: Option<&'a [u8]>,
    pub pattern: Pattern<'a>,
    /// Already prepared by [`prepare_comment`].
    pub comment: Option<&'a [u8]>,
    /// Replace every matching entry instead of refusing when more than one matches.
    pub multi_replace: bool,
}

/// Validates and formats a comment for the line, as upstream
/// `git_config_prepare_comment_string`.
pub fn prepare_comment(comment: Option<&[u8]>) -> Result<Option<Vec<u8>>> {
    let Some(comment) = comment else { return Ok(None) };
    if comment.contains(&b'\n') {
        return Err(Error::Fatal(message([
            &"no multi-line comment allowed: '" as _,
            &comment as _,
            &"'" as _,
        ])));
    }
    let blanks = comment.iter().take_while(|byte| matches!(byte, b' ' | b'\t')).count();
    let mut out = Vec::new();
    if blanks > 0 && comment.get(blanks) == Some(&b'#') {
        out.extend_from_slice(comment);
    } else if comment.first() == Some(&b'#') {
        out.push(b' ');
        out.extend_from_slice(comment);
    } else {
        out.extend_from_slice(b" # ");
        out.extend_from_slice(comment);
    }
    Ok(Some(out))
}

/// `git config set`/`unset`: replaces or removes values in `path`.
pub fn set_multivar(
    path: &Path,
    display: &[u8],
    change: &Change<'_>,
    timeout: Option<Duration>,
) -> Result<()> {
    let canonical = canonical_key(change.key)?;
    let baselen = canonical.iter().rposition(|&byte| byte == b'.').unwrap_or(0);
    let pattern = compile_pattern(&change.pattern)?;
    check_writable(path, display)?;
    let lock = acquire_lock(path, display, timeout)?;
    let existing = match fs::read(path) {
        Ok(data) => Some(data),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            None
        }
        Err(error) => {
            return Err(Error::Failed {
                message: io_message("opening", display, &error),
                status: 3,
            });
        }
    };
    preserve_permissions(&lock, path);
    let new_contents = match existing {
        None => {
            let Some(value) = change.value else { return Err(Error::Status(5)) };
            let mut out = Vec::new();
            write_section(&mut out, change.key, baselen);
            write_pair(&mut out, change.key, baselen, value, change.comment);
            out
        }
        Some(contents) => {
            let parsed = parse(&contents).map_err(|_| Error::Failed {
                message: message([&"invalid config file " as _, &display as _]),
                status: 3,
            })?;
            let store = analyze(&parsed, &canonical, baselen, change, &pattern)?;
            build_set_content(&contents, &store, change, baselen)?
        }
    };
    commit(lock, &new_contents, display)
}

struct CompiledPattern {
    fixed: Option<Vec<u8>>,
    never: bool,
    regex: Option<(bool, Regex)>,
    has_pattern: bool,
}

fn compile_pattern(pattern: &Pattern<'_>) -> Result<CompiledPattern> {
    Ok(match pattern {
        Pattern::None => CompiledPattern {
            fixed: None,
            never: false,
            regex: None,
            has_pattern: false,
        },
        Pattern::Never => CompiledPattern {
            fixed: None,
            never: true,
            regex: None,
            has_pattern: true,
        },
        Pattern::Fixed(value) => CompiledPattern {
            fixed: Some(value.to_vec()),
            never: false,
            regex: None,
            has_pattern: true,
        },
        Pattern::Regex(raw) => {
            let (negate, text) = match raw.strip_prefix(b"!") {
                Some(rest) => (true, rest),
                None => (false, *raw),
            };
            let regex = Regex::compile(text, Syntax::Extended, false, false).map_err(|_| {
                Error::Failed {
                    message: message([&"invalid pattern: " as _, &text as _]),
                    status: 6,
                }
            })?;
            CompiledPattern {
                fixed: None,
                never: false,
                regex: Some((negate, regex)),
                has_pattern: true,
            }
        }
    })
}

struct Store<'a> {
    parsed: Vec<StoreEvent>,
    seen: Vec<usize>,
    seen_nr: usize,
    key_seen: bool,
    section_seen: bool,
    is_keys_section: bool,
    canonical: &'a [u8],
    compiled: &'a CompiledPattern,
}

#[derive(Clone, Copy)]
struct StoreEvent {
    begin: usize,
    end: usize,
    kind: EventType,
    is_keys_section: bool,
}

impl Store<'_> {
    fn matches(&self, key: &[u8], value: Option<&[u8]>) -> bool {
        if key != self.canonical {
            return false;
        }
        if let Some(fixed) = &self.compiled.fixed
            && let Some(value) = value
        {
            return fixed == value;
        }
        if !self.compiled.has_pattern {
            return true;
        }
        if self.compiled.never {
            return false;
        }
        if let Some((negate, regex)) = &self.compiled.regex {
            let is_match = value.is_some_and(|value| regex.is_match(value));
            return *negate ^ is_match;
        }
        false
    }
}

fn analyze<'a>(
    parsed: &Parsed,
    canonical: &'a [u8],
    baselen: usize,
    change: &Change<'_>,
    compiled: &'a CompiledPattern,
) -> Result<Store<'a>> {
    let mut store = Store {
        parsed: Vec::new(),
        seen: Vec::new(),
        seen_nr: 0,
        key_seen: false,
        section_seen: false,
        is_keys_section: false,
        canonical,
        compiled,
    };
    let mut entry_index = 0usize;
    for (index, event) in parsed.events.iter().enumerate() {
        if event.kind == EventType::Entry {
            let entry: &ParsedEntry = &parsed.entries[entry_index];
            entry_index += 1;
            store_aux(&mut store, &entry.key, entry.value.as_deref(), index);
        }
        store.parsed.push(StoreEvent {
            begin: event.begin,
            end: event.end,
            kind: event.kind,
            is_keys_section: false,
        });
        if event.kind == EventType::Section {
            let section = &event.section_name;
            if section.len() >= 2 && section.last() == Some(&b'.') {
                let matches = section.len() - 1 == baselen && {
                    let left = &section[..baselen];
                    let right = &canonical[..baselen];
                    if event.subsection_case_sensitive {
                        left.eq_ignore_ascii_case(right)
                    } else {
                        left == right
                    }
                };
                store.parsed[index].is_keys_section = matches;
                store.is_keys_section = matches;
                if matches {
                    store.section_seen = true;
                    ensure_seen(&mut store.seen, store.seen_nr + 1);
                    store.seen[store.seen_nr] = index;
                }
            } else {
                store.is_keys_section = false;
            }
        }
    }
    let parsed_nr = store.parsed.len();
    if store.seen_nr > 1 && !change.multi_replace {
        return Err(Error::Failed {
            message: message([&change.key as _, &" has multiple values" as _]),
            status: 5,
        });
    }
    if store.seen_nr == 0 && change.value.is_none() {
        return Err(Error::Status(5));
    }
    if store.seen_nr == 0 {
        if store.seen.is_empty() {
            let index = parsed_nr.saturating_sub(usize::from(parsed_nr > 0));
            store.seen.push(index);
        }
        store.seen_nr = 1;
    }
    Ok(store)
}

fn ensure_seen(seen: &mut Vec<usize>, length: usize) {
    while seen.len() < length {
        seen.push(0);
    }
}

fn store_aux(store: &mut Store<'_>, key: &[u8], value: Option<&[u8]>, event_index: usize) {
    if store.key_seen {
        if store.matches(key, value) {
            ensure_seen(&mut store.seen, store.seen_nr + 1);
            store.seen[store.seen_nr] = event_index;
            store.seen_nr += 1;
        }
    } else if store.is_keys_section {
        ensure_seen(&mut store.seen, store.seen_nr + 1);
        store.seen[store.seen_nr] = event_index;
        store.section_seen = true;
        if store.matches(key, value) {
            store.seen_nr += 1;
            store.key_seen = true;
        }
    }
}

fn build_set_content(
    contents: &[u8],
    store: &Store<'_>,
    change: &Change<'_>,
    baselen: usize,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut copy_begin = 0usize;
    let mut index = 0usize;
    while index < store.seen_nr {
        let mut new_line = false;
        let (copy_end, replace_end) = if !store.key_seen {
            let mut end = store.parsed.get(store.seen[index]).map_or(contents.len(), |event| event.end);
            if end > 0
                && end < contents.len()
                && contents[end - 1] != b'\n'
                && contents[end] == b'\n'
            {
                end += 1;
            }
            (end, end)
        } else {
            let mut replace_end_value = store.parsed[store.seen[index]].end;
            let mut copy_end_value = store.parsed[store.seen[index]].begin;
            if change.value.is_none() {
                maybe_remove_section(
                    store,
                    &mut copy_end_value,
                    &mut replace_end_value,
                    &mut index,
                );
            }
            while copy_end_value > 0
                && matches!(
                    contents[copy_end_value - 1],
                    b' ' | b'\t' | 0x0b | 0x0c | b'\r'
                )
            {
                copy_end_value -= 1;
            }
            (copy_end_value, replace_end_value)
        };
        if copy_end > 0 && contents[copy_end - 1] != b'\n' {
            new_line = true;
        }
        if copy_end > copy_begin {
            out.extend_from_slice(&contents[copy_begin..copy_end]);
            if new_line {
                out.push(b'\n');
            }
        }
        copy_begin = replace_end;
        index += 1;
    }
    if let Some(value) = change.value {
        if !store.section_seen {
            write_section(&mut out, change.key, baselen);
        }
        write_pair(&mut out, change.key, baselen, value, change.comment);
    }
    if copy_begin < contents.len() {
        out.extend_from_slice(&contents[copy_begin..]);
    }
    Ok(out)
}

fn maybe_remove_section(
    store: &Store<'_>,
    begin_offset: &mut usize,
    end_offset: &mut usize,
    seen_ptr: &mut usize,
) {
    let mut seen = *seen_ptr;
    let mut section_seen = false;
    let mut i = store.seen[seen];
    while i > 0 {
        let kind = store.parsed[i - 1].kind;
        if kind == EventType::Comment {
            return;
        }
        if kind == EventType::Entry {
            if !section_seen {
                return;
            }
            break;
        }
        if kind == EventType::Section {
            if !store.parsed[i - 1].is_keys_section {
                break;
            }
            section_seen = true;
        }
        i -= 1;
    }
    let begin = store.parsed.get(i).map_or(0, |event| event.begin);
    let mut scan = store.seen[seen] + 1;
    while scan < store.parsed.len() {
        let kind = store.parsed[scan].kind;
        if kind == EventType::Comment {
            return;
        }
        if kind == EventType::Section {
            if store.parsed[scan].is_keys_section {
                scan += 1;
                continue;
            }
            break;
        }
        if kind == EventType::Entry {
            seen += 1;
            if seen < store.seen_nr && scan == store.seen[seen] {
                scan += 1;
                continue;
            }
            return;
        }
        scan += 1;
    }
    *seen_ptr = seen;
    *begin_offset = begin;
    *end_offset = if scan < store.parsed.len() {
        store.parsed[scan].begin
    } else {
        store.parsed.last().map_or(0, |event| event.end)
    };
}

fn write_section(out: &mut Vec<u8>, key: &[u8], baselen: usize) {
    let section_key = &key[..baselen.min(key.len())];
    if let Some(dot) = section_key.iter().position(|&byte| byte == b'.') {
        out.push(b'[');
        out.extend_from_slice(&section_key[..dot]);
        out.extend_from_slice(b" \"");
        for &byte in &section_key[dot + 1..] {
            if byte == b'"' || byte == b'\\' {
                out.push(b'\\');
            }
            out.push(byte);
        }
        out.extend_from_slice(b"\"]\n");
    } else {
        out.push(b'[');
        out.extend_from_slice(section_key);
        out.extend_from_slice(b"]\n");
    }
}

fn write_pair(
    out: &mut Vec<u8>,
    key: &[u8],
    baselen: usize,
    value: &[u8],
    comment: Option<&[u8]>,
) {
    let mut quote = false;
    if value.first() == Some(&b' ') {
        quote = true;
    }
    if value.iter().any(|byte| matches!(byte, b';' | b'#' | b'\r')) {
        quote = true;
    }
    if value.last() == Some(&b' ') {
        quote = true;
    }
    out.push(b'\t');
    if baselen < key.len() {
        out.extend_from_slice(&key[baselen + 1..]);
    }
    out.extend_from_slice(b" = ");
    if quote {
        out.push(b'"');
    }
    for &byte in value {
        match byte {
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\t' => out.extend_from_slice(b"\\t"),
            b'"' | b'\\' => {
                out.push(b'\\');
                out.push(byte);
            }
            _ => out.push(byte),
        }
    }
    if quote {
        out.push(b'"');
    }
    if let Some(comment) = comment {
        out.extend_from_slice(comment);
    }
    out.push(b'\n');
}

fn io_message(action: &str, display: &[u8], error: &std::io::Error) -> Vec<u8> {
    message([
        &format!("{action} '") as _,
        &display as _,
        &"': " as _,
        &errno_text(error) as _,
    ])
}

fn check_writable(path: &Path, display: &[u8]) -> Result<()> {
    if let Err(error) = rustix::fs::access(path, rustix::fs::Access::WRITE_OK) {
        if error == rustix::io::Errno::NOENT || error == rustix::io::Errno::NOTDIR {
            return Ok(());
        }
        let io_error = std::io::Error::from_raw_os_error(error.raw_os_error());
        return Err(Error::Failed {
            message: message([
                &"file " as _,
                &display as _,
                &" unwritable: " as _,
                &errno_text(&io_error) as _,
            ]),
            status: 4,
        });
    }
    Ok(())
}

fn acquire_lock(path: &Path, display: &[u8], timeout: Option<Duration>) -> Result<Lock> {
    let options = LockOptions {
        timeout: Some(timeout.unwrap_or(Duration::from_millis(1000))),
        ..LockOptions::default()
    };
    match Lock::try_acquire(path, options) {
        Ok(lock) => Ok(lock),
        Err(error) => Err(Error::Failed {
            message: message([
                &"could not lock config file " as _,
                &display as _,
                &": " as _,
                &errno_text(&error) as _,
            ]),
            status: 1,
        }),
    }
}

fn preserve_permissions(lock: &Lock, path: &Path) {
    if let Ok(metadata) = fs::metadata(path) {
        let mode = metadata.permissions().mode() & 0o7777;
        let _ = fs::set_permissions(lock.path(), fs::Permissions::from_mode(mode));
    }
}

fn commit(mut lock: Lock, contents: &[u8], display: &[u8]) -> Result<()> {
    lock.write_all(contents).map_err(|error| Error::Failed {
        message: message([
            &"failed to write new configuration file " as _,
            &display as _,
            &": " as _,
            &errno_text(&error) as _,
        ]),
        status: 4,
    })?;
    lock.commit().map_err(|error| Error::Failed {
        message: io_message("could not write config file", display, &error),
        status: 4,
    })
}

/// Renames a section, or removes it when `new_name` is `None`. Returns how many headers
/// matched.
pub fn rename_section(
    path: &Path,
    display: &[u8],
    old_name: &[u8],
    new_name: Option<&[u8]>,
    timeout: Option<Duration>,
) -> Result<usize> {
    if let Some(new_name) = new_name
        && !section_name_is_ok(new_name)
    {
        return Err(Error::Failed {
            message: message([&"invalid section name: " as _, &new_name as _]),
            status: 1,
        });
    }
    check_writable(path, display)?;
    let lock = acquire_lock(path, display, timeout)?;
    let contents = match fs::read(path) {
        Ok(contents) => contents,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(0);
        }
        Err(error) => {
            return Err(Error::Failed {
                message: io_message("unable to read", display, &error),
                status: 3,
            });
        }
    };
    preserve_permissions(&lock, path);
    let mut out = Vec::new();
    let mut count = 0usize;
    let mut remove = false;
    let mut line_nr = 0u64;
    for line in contents.split_inclusive(|&byte| byte == b'\n') {
        line_nr += 1;
        if line.len() >= 512 * 1024 {
            return Err(Error::Failed {
                message: message([
                    &"refusing to work with overly long line in '" as _,
                    &display as _,
                    &format!("' on line {line_nr}") as _,
                ]),
                status: 1,
            });
        }
        let mut i = 0usize;
        while i < line.len() && line[i].is_ascii_whitespace() {
            i += 1;
        }
        let is_section = line.get(i) == Some(&b'[');
        let mut output: Vec<u8> = line.to_vec();
        if is_section {
            let offset = section_name_match(&line[i..], old_name);
            remove = false;
            if offset > 0 {
                count += 1;
                if new_name.is_none() {
                    remove = true;
                    continue;
                }
                let new_name = new_name.unwrap_or_default();
                write_section(&mut out, new_name, new_name.len());
                let mut rest = line[i + offset..].to_vec();
                if !rest.is_empty() {
                    rest.insert(0, b'\t');
                }
                output = rest;
            }
        } else if remove {
            continue;
        }
        out.extend_from_slice(&output);
    }
    commit(lock, &out, display)?;
    Ok(count)
}

fn section_name_is_ok(name: &[u8]) -> bool {
    if name.is_empty() {
        return false;
    }
    for &byte in name {
        if byte == b'.' {
            break;
        }
        if byte != b'-' && !byte.is_ascii_alphanumeric() {
            return false;
        }
    }
    true
}

fn section_name_match(buf: &[u8], name: &[u8]) -> usize {
    let mut j = 0usize;
    let mut dot = false;
    if buf.first() != Some(&b'[') {
        return 0;
    }
    let mut i = 1usize;
    while i < buf.len() && buf[i] != b']' {
        if !dot && buf[i].is_ascii_whitespace() {
            dot = true;
            if name.get(j) != Some(&b'.') {
                break;
            }
            j += 1;
            i += 1;
            while i < buf.len() && buf[i].is_ascii_whitespace() {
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
            while i < buf.len() && buf[i].is_ascii_whitespace() {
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
        while i < buf.len() && buf[i].is_ascii_whitespace() {
            i += 1;
        }
        return i;
    }
    0
}
