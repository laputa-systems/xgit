use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::environment::Environment;
use crate::error::message;
use crate::{Error, Result, quote};

const MAX_INCLUDE_DEPTH: usize = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scope {
    System,
    Global,
    Local,
    Worktree,
    Command,
}

impl Scope {
    /// Settings such as `safe.directory` only count where a repository cannot write them.
    pub fn is_protected(self) -> bool {
        matches!(self, Self::System | Self::Global | Self::Command)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Global => "global",
            Self::Local => "local",
            Self::Worktree => "worktree",
            Self::Command => "command",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Origin {
    File { path: Rc<Path>, line: usize },
    CommandLine,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// `section.subsection.name`; only the subsection keeps its case.
    pub key: Vec<u8>,
    /// `None` for a name without `=`, which reads as true.
    pub value: Option<Vec<u8>>,
    pub scope: Scope,
    pub origin: Origin,
}

/// Where the repository keeps its own configuration.
#[derive(Clone, Copy, Debug)]
pub struct RepositoryFiles<'a> {
    pub git_dir: &'a Path,
    pub common_dir: &'a Path,
    pub worktree_config: bool,
}

/// Every setting in effect, in the order Git applies them; later entries win.
#[derive(Clone, Debug, Default)]
pub struct Config {
    entries: Vec<Entry>,
}

impl Config {
    pub fn load(environment: &Environment, repository: Option<RepositoryFiles<'_>>) -> Result<Self> {
        let mut config = Self::default();
        if !environment.flag("GIT_CONFIG_NOSYSTEM", false)? {
            let system = system_config_path(environment);
            config.read_optional(environment, &system, Scope::System)?;
        }
        for path in global_config_paths(environment) {
            config.read_optional(environment, &path, Scope::Global)?;
        }
        if let Some(files) = repository {
            config.read_optional(environment, &files.common_dir.join("config"), Scope::Local)?;
            if files.worktree_config {
                config.read_optional(environment, &files.git_dir.join("config.worktree"), Scope::Worktree)?;
            }
        }
        config.read_command_line(environment)?;
        Ok(config)
    }

    /// Reads one file and its includes, as repository format checks need.
    pub fn from_file(environment: &Environment, path: &Path, scope: Scope) -> Result<Self> {
        let mut config = Self::default();
        config.read_optional(environment, path, scope)?;
        Ok(config)
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn append(&mut self, other: Self) {
        self.entries.extend(other.entries);
    }

    /// The last entry for `key`, which must be spelled canonically.
    pub fn get(&self, key: &str) -> Option<&Entry> {
        self.entries.iter().rev().find(|entry| entry.key == key.as_bytes())
    }

    pub fn get_all<'a>(&'a self, key: &'a str) -> impl DoubleEndedIterator<Item = &'a Entry> {
        self.entries.iter().filter(move |entry| entry.key == key.as_bytes())
    }

    pub fn flag(&self, key: &str) -> Result<Option<bool>> {
        self.get(key).map(Entry::flag).transpose()
    }

    pub fn integer(&self, key: &str) -> Result<Option<i64>> {
        self.get(key).map(Entry::integer).transpose()
    }

    /// A setting whose value is a string; a bare name is an error.
    pub fn string(&self, key: &str) -> Result<Option<&[u8]>> {
        self.get(key).map(Entry::string).transpose()
    }

    fn read_optional(&mut self, environment: &Environment, path: &Path, scope: Scope) -> Result<()> {
        self.read_file(environment, path, scope, 0)
    }

    fn read_file(&mut self, environment: &Environment, path: &Path, scope: Scope, depth: usize) -> Result<()> {
        let text = match std::fs::read(path) {
            Ok(text) => text,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && scope <= Scope::Global => return Ok(()),
            Err(e) => return Err(Error::io("unable to access", path, &e)),
        };
        let shared: Rc<Path> = path.into();
        let parsed = parse(&text).map_err(|line| {
            Error::Fatal(message([&format!("bad config line {line} in file ") as _, &path as _]))
        })?;
        for (line, key, value) in parsed {
            let entry =
                Entry { key, value, scope, origin: Origin::File { path: Rc::clone(&shared), line } };
            let include = include_target(environment, &entry, path)?;
            self.entries.push(entry);
            if let Some(target) = include {
                if depth >= MAX_INCLUDE_DEPTH {
                    return Err(Error::Fatal(message([
                        &format!("exceeded maximum include depth ({MAX_INCLUDE_DEPTH}) while including\n\t") as _,
                        &target.as_path() as _,
                        &"\nfrom\n\t" as _,
                        &path as _,
                        &"\nThis might be due to circular includes." as _,
                    ])));
                }
                self.read_file(environment, &target, scope, depth + 1)?;
            }
        }
        Ok(())
    }

    fn read_command_line(&mut self, environment: &Environment) -> Result<()> {
        let bogus = |what: &str| Error::fatal(format!("{what}\nfatal: unable to parse command-line config"));
        let mut pairs: Vec<(Vec<u8>, Option<Vec<u8>>)> = Vec::new();
        if let Some(count) = environment.get("GIT_CONFIG_COUNT").filter(|count| !count.is_empty()) {
            let count = count.to_str().and_then(|count| count.parse::<u32>().ok());
            let count = count.ok_or_else(|| bogus("bogus count in GIT_CONFIG_COUNT"))?;
            for index in 0..count {
                let read = |kind: &str| {
                    let name = format!("GIT_CONFIG_{}_{index}", kind.to_uppercase());
                    let value = environment.get(&name).map(|value| value.as_bytes().to_vec());
                    value.ok_or_else(|| bogus(&format!("missing config {kind} {name}")))
                };
                pairs.push((read("key")?, Some(read("value")?)));
            }
        }
        if let Some(parameters) = environment.get("GIT_CONFIG_PARAMETERS") {
            let parsed = parse_parameters(parameters.as_bytes());
            pairs.extend(parsed.ok_or_else(|| bogus("bogus format in GIT_CONFIG_PARAMETERS"))?);
        }
        for (key, value) in pairs {
            let key = canonical_key(&key)?;
            let entry = Entry { key, value, scope: Scope::Command, origin: Origin::CommandLine };
            let include = include_target(environment, &entry, Path::new(""))?;
            self.entries.push(entry);
            if let Some(target) = include {
                self.read_file(environment, &target, Scope::Command, 1)?;
            }
        }
        Ok(())
    }
}

impl Entry {
    pub fn flag(&self) -> Result<bool> {
        match &self.value {
            None => Ok(true),
            Some(value) => parse_bool(value).ok_or_else(|| {
                Error::Fatal(message([
                    &"bad boolean config value '" as _,
                    value as _,
                    &"' for '" as _,
                    &self.key as _,
                    &"'" as _,
                ]))
            }),
        }
    }

    pub fn integer(&self) -> Result<i64> {
        let value = self.string()?;
        parse_integer(value).ok_or_else(|| {
            let place = match &self.origin {
                Origin::File { path, .. } => message([&" in file " as _, &&**path as _]),
                Origin::CommandLine => b" in command line".to_vec(),
            };
            Error::Fatal(message([
                &"bad numeric config value '" as _,
                &value as _,
                &"' for '" as _,
                &self.key as _,
                &"'" as _,
                &place as _,
                &": invalid unit" as _,
            ]))
        })
    }

    pub fn string(&self) -> Result<&[u8]> {
        self.value.as_deref().ok_or_else(|| {
            let line = match &self.origin {
                Origin::File { path, line } => message([
                    &"bad config variable '" as _,
                    &self.key as _,
                    &"' in file '" as _,
                    &&**path as _,
                    &format!("' at line {line}") as _,
                ]),
                Origin::CommandLine => {
                    message([&"unable to parse '" as _, &self.key as _, &"' from command-line config" as _])
                }
            };
            Error::Fatal(message([&"missing value for '" as _, &self.key as _, &"'\nfatal: " as _, &line as _]))
        })
    }

    /// The path a value names after `~` expansion.
    pub fn path(&self, environment: &Environment) -> Result<PathBuf> {
        interpolate_path(environment, self.string()?)
    }
}

/// Upstream `git_parse_maybe_bool`, including integers.
pub fn parse_bool(value: &[u8]) -> Option<bool> {
    let is = |word: &str| value.eq_ignore_ascii_case(word.as_bytes());
    if is("true") || is("yes") || is("on") {
        Some(true)
    } else if value.is_empty() || is("false") || is("no") || is("off") {
        Some(false)
    } else {
        parse_integer(value).map(|number| number != 0)
    }
}

/// A decimal, hexadecimal or octal integer with an optional `k`, `m` or `g` suffix.
pub fn parse_integer(value: &[u8]) -> Option<i64> {
    let text = std::str::from_utf8(value).ok()?.trim_ascii_start();
    let (text, factor) = match text.as_bytes().last()? {
        b'k' | b'K' => (&text[..text.len() - 1], 1 << 10),
        b'm' | b'M' => (&text[..text.len() - 1], 1 << 20),
        b'g' | b'G' => (&text[..text.len() - 1], 1 << 30),
        _ => (text, 1),
    };
    let (negative, digits) = match text.as_bytes().first()? {
        b'-' => (true, &text[1..]),
        b'+' => (false, &text[1..]),
        _ => (false, text),
    };
    let (digits, radix) = match digits.as_bytes() {
        [b'0', b'x' | b'X', _, ..] => (&digits[2..], 16),
        [b'0', _, ..] => (&digits[1..], 8),
        _ => (digits, 10),
    };
    if digits.starts_with(['+', '-']) {
        return None;
    }
    let magnitude = i128::from_str_radix(digits, radix).ok()?.checked_mul(factor)?;
    i64::try_from(if negative { -magnitude } else { magnitude }).ok()
}

/// Checks a dotted name and lowercases everything but the subsection.
pub fn canonical_key(name: &[u8]) -> Result<Vec<u8>> {
    let refuse = |what: &str| Error::Fatal(message([&format!("{what}: ") as _, &name as _]));
    let first = name.iter().position(|&byte| byte == b'.');
    let last = name.iter().rposition(|&byte| byte == b'.');
    let (Some(first), Some(last)) = (first.filter(|&dot| dot > 0), last) else {
        return Err(refuse("key does not contain a section"));
    };
    let variable = &name[last + 1..];
    if variable.is_empty() {
        return Err(refuse("key does not contain variable name"));
    }
    let is_name = |byte: &u8| byte.is_ascii_alphanumeric() || *byte == b'-';
    if !name[..first].iter().all(is_name) || !variable.iter().all(is_name) || !variable[0].is_ascii_alphabetic() {
        return Err(refuse("invalid key"));
    }
    if name[first..last].contains(&b'\n') {
        return Err(refuse("invalid key (newline)"));
    }
    let mut key = name.to_vec();
    key[..first].make_ascii_lowercase();
    key[last..].make_ascii_lowercase();
    Ok(key)
}

/// The system configuration path, honoring `GIT_CONFIG_SYSTEM`.
pub fn system_config_path(environment: &Environment) -> PathBuf {
    match environment.get("GIT_CONFIG_SYSTEM") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from("/etc/gitconfig"),
    }
}

/// `GIT_CONFIG_GLOBAL` if set, otherwise `$XDG_CONFIG_HOME/git/config` and
/// `$HOME/.gitconfig`. Order is from lowest to highest precedence, as config reads them.
pub fn global_config_paths(environment: &Environment) -> Vec<PathBuf> {
    if let Some(path) = environment.get("GIT_CONFIG_GLOBAL") {
        return if path.is_empty() {
            Vec::new()
        } else {
            vec![PathBuf::from(path)]
        };
    }
    let xdg = xdg_config_home(environment, b"config");
    let user = environment.get("HOME").map(|home| {
        let mut path = home.as_bytes().to_vec();
        path.extend_from_slice(b"/.gitconfig");
        PathBuf::from(OsString::from_vec(path))
    });
    xdg.into_iter().chain(user).collect()
}

/// `$XDG_CONFIG_HOME/git/<name>`, falling back to `$HOME/.config/git/<name>`.
pub fn xdg_config_home(environment: &Environment, name: &[u8]) -> Option<PathBuf> {
    let mut path = match environment.get("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
        Some(config) => config.as_bytes().to_vec(),
        None => {
            let mut home = environment.get("HOME")?.as_bytes().to_vec();
            home.extend_from_slice(b"/.config");
            home
        }
    };
    path.extend_from_slice(b"/git/");
    path.extend_from_slice(name);
    Some(PathBuf::from(OsString::from_vec(path)))
}

/// Lexical path normalization matching upstream `normalize_path_copy`: duplicate slashes,
/// `.` components and resolvable `..` components disappear, without touching the filesystem.
/// Config files are opened with the paths as given; this is for display.
pub fn normalize_path(path: &Path) -> PathBuf {
    let bytes = path.as_os_str().as_bytes();
    if bytes.is_empty() {
        return PathBuf::new();
    }
    let absolute = bytes[0] == b'/';
    let mut parts: Vec<&[u8]> = Vec::new();
    for part in bytes.split(|&byte| byte == b'/') {
        match part {
            b"" | b"." => {}
            b".." => {
                if parts.last().is_some_and(|last| *last != b"..") {
                    parts.pop();
                } else if !absolute {
                    parts.push(part);
                }
            }
            _ => parts.push(part),
        }
    }
    let mut out = Vec::new();
    if absolute {
        out.push(b'/');
    }
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            out.push(b'/');
        }
        out.extend_from_slice(part);
    }
    PathBuf::from(OsString::from_vec(out))
}

fn interpolate_path(environment: &Environment, value: &[u8]) -> Result<PathBuf> {
    let Some(rest) = value.strip_prefix(b"~") else {
        return Ok(PathBuf::from(OsStr::from_bytes(value)));
    };
    if !(rest.is_empty() || rest.starts_with(b"/")) {
        return Err(Error::Unsupported(message([&"home directory of another user in " as _, &value as _])));
    }
    let home = environment.get("HOME").ok_or_else(|| Error::fatal("$HOME not set"))?;
    let mut path = home.as_bytes().to_vec();
    path.extend_from_slice(rest);
    Ok(PathBuf::from(std::ffi::OsString::from_vec(path)))
}

fn include_target(environment: &Environment, entry: &Entry, from: &Path) -> Result<Option<PathBuf>> {
    if entry.key.starts_with(b"includeif.") && entry.key.ends_with(b".path") {
        let condition = &entry.key[b"includeif.".len()..entry.key.len() - b".path".len()];
        return Err(Error::Unsupported(message([&"conditional include " as _, &condition as _])));
    }
    if entry.key != b"include.path" {
        return Ok(None);
    }
    let target = entry.path(environment)?;
    if target.is_absolute() {
        return Ok(Some(target));
    }
    if entry.origin == Origin::CommandLine {
        return Err(Error::fatal("relative config includes must come from files"));
    }
    Ok(Some(from.with_file_name("").join(target)))
}

type Setting = (Vec<u8>, Option<Vec<u8>>);

fn parse_parameters(mut text: &[u8]) -> Option<Vec<Setting>> {
    let mut pairs = Vec::new();
    loop {
        text = text.trim_ascii_start();
        if text.is_empty() {
            return Some(pairs);
        }
        let (key, rest) = quote::shell_unquote(text)?;
        let (pair, rest) = match rest {
            [b'=', b'\'', ..] => {
                let (value, rest) = quote::shell_unquote(&rest[1..])?;
                ((key, Some(value)), rest)
            }
            [b'=', rest @ ..] => ((key, None), rest),
            _ => match key.iter().position(|&byte| byte == b'=') {
                Some(at) => ((key[..at].to_vec(), Some(key[at + 1..].to_vec())), rest),
                None => ((key, None), rest),
            },
        };
        if !rest.first().is_none_or(u8::is_ascii_whitespace) {
            return None;
        }
        pairs.push(pair);
        text = rest;
    }
}

type Parsed = (usize, Vec<u8>, Option<Vec<u8>>);

/// Parses config file text. The error is the line number upstream reports.
fn parse(text: &[u8]) -> Result<Vec<Parsed>, usize> {
    let mut input = Input { rest: text.strip_prefix(b"\xef\xbb\xbf").unwrap_or(text), line: 1 };
    let mut entries = Vec::new();
    let mut section: Vec<u8> = Vec::new();
    while let Some(byte) = input.next() {
        match byte {
            b'#' | b';' => while input.next().is_some_and(|byte| byte != b'\n') {},
            b'[' => section = input.section()?,
            byte if byte.is_ascii_whitespace() => {}
            byte if byte.is_ascii_alphabetic() && !section.is_empty() => {
                let line = input.line;
                let mut key = section.clone();
                key.push(byte.to_ascii_lowercase());
                let value = input.variable(&mut key).ok_or(line)?;
                entries.push((line, key, value));
            }
            _ => return Err(input.line),
        }
    }
    Ok(entries)
}

struct Input<'a> {
    rest: &'a [u8],
    line: usize,
}

impl Input<'_> {
    /// The next byte, with CRLF read as LF.
    fn next(&mut self) -> Option<u8> {
        if self.rest.starts_with(b"\r\n") {
            self.rest = &self.rest[1..];
        }
        let (&byte, rest) = self.rest.split_first()?;
        self.rest = rest;
        self.line += usize::from(byte == b'\n');
        Some(byte)
    }

    fn section(&mut self) -> Result<Vec<u8>, usize> {
        let line = self.line;
        let mut name = Vec::new();
        loop {
            match self.next().ok_or(line)? {
                b']' if name.is_empty() => return Err(line),
                b']' => break,
                b' ' | b'\t' => {
                    self.subsection(&mut name).ok_or(line)?;
                    break;
                }
                byte if byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'.' => {
                    name.push(byte.to_ascii_lowercase());
                }
                _ => return Err(line),
            }
        }
        name.push(b'.');
        Ok(name)
    }

    fn subsection(&mut self, name: &mut Vec<u8>) -> Option<()> {
        while matches!(self.rest.first(), Some(b' ' | b'\t')) {
            self.next();
        }
        if self.next()? != b'"' {
            return None;
        }
        name.push(b'.');
        loop {
            match self.next()? {
                b'\n' => return None,
                b'"' => return (self.next()? == b']').then_some(()),
                b'\\' => name.push(self.next().filter(|&byte| byte != b'\n')?),
                byte => name.push(byte),
            }
        }
    }

    /// Finishes `key` and reads its value; the outer `None` is a syntax error.
    fn variable(&mut self, key: &mut Vec<u8>) -> Option<Option<Vec<u8>>> {
        let mut next = self.next();
        while let Some(byte) = next.filter(|byte| byte.is_ascii_alphanumeric() || *byte == b'-') {
            key.push(byte.to_ascii_lowercase());
            next = self.next();
        }
        while matches!(next, Some(b' ' | b'\t')) {
            next = self.next();
        }
        match next {
            None | Some(b'\n') => Some(None),
            Some(b'=') => self.value().map(Some),
            Some(_) => None,
        }
    }

    fn value(&mut self) -> Option<Vec<u8>> {
        let mut value = Vec::new();
        let mut kept = 0;
        let mut quoted = false;
        loop {
            let byte = match self.next() {
                None | Some(b'\n') if quoted => return None,
                None | Some(b'\n') => break,
                Some(byte) => byte,
            };
            if byte.is_ascii_whitespace() && !quoted {
                if !value.is_empty() {
                    value.push(byte);
                }
                continue;
            }
            match byte {
                b'#' | b';' if !quoted => {
                    while self.next().is_some_and(|byte| byte != b'\n') {}
                    break;
                }
                b'"' => quoted = !quoted,
                b'\\' => match self.next() {
                    None | Some(b'\n') => continue,
                    Some(b't') => value.push(b'\t'),
                    Some(b'b') => value.push(b'\x08'),
                    Some(b'n') => value.push(b'\n'),
                    Some(byte @ (b'\\' | b'"')) => value.push(byte),
                    Some(_) => return None,
                },
                byte => value.push(byte),
            }
            kept = value.len();
        }
        value.truncate(kept);
        Some(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(text: &str) -> Vec<(String, Option<String>)> {
        let text8 = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap();
        parse(text.as_bytes()).unwrap().into_iter().map(|(_, k, v)| (text8(k), v.map(text8))).collect()
    }

    fn pair(key: &str, value: &str) -> (String, Option<String>) {
        (key.to_owned(), Some(value.to_owned()))
    }

    #[test]
    fn values_unquote_unescape_and_trim() {
        assert_eq!(one("[a]\n b =  x y  # c\n"), [pair("a.b", "x y")]);
        assert_eq!(one("[a]b=\" x \" ; c"), [pair("a.b", " x ")]);
        assert_eq!(one("[a]\r\nb = one\\\ntwo\\t\\\"\r\n"), [pair("a.b", "onetwo\t\"")]);
        assert_eq!(one("[a]\nflag\n"), [("a.flag".to_owned(), None)]);
    }

    #[test]
    fn only_subsections_keep_their_case() {
        assert_eq!(one("[Remote \"Or\\\"I\"]\nURL=x"), [pair("remote.Or\"I.url", "x")]);
        assert_eq!(one("[Branch.Main]Merge=x"), [pair("branch.main.merge", "x")]);
        assert_eq!(canonical_key(b"Remote.Origin.URL").unwrap(), b"remote.Origin.url");
        for bad in ["nosection", "a.", ".b", "a.1b", "a b.c", "a.x\ny.c"] {
            assert!(canonical_key(bad.as_bytes()).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn syntax_errors_name_their_line() {
        assert_eq!(parse(b"[a]\nb = \"open\n"), Err(2));
        assert_eq!(parse(b"[a]\nb = 1\n[c\n"), Err(3));
        assert_eq!(parse(b"[a]\nb = \\x\n"), Err(2));
        assert_eq!(parse(b"b = 1\n"), Err(1));
    }

    #[test]
    fn numbers_and_booleans_follow_upstream() {
        assert_eq!(parse_integer(b"1k"), Some(1024));
        assert_eq!(parse_integer(b"-2G"), Some(-(2 << 30)));
        assert_eq!(parse_integer(b"0x10"), Some(16));
        assert_eq!(parse_integer(b"9223372036854775807k"), None);
        assert_eq!(parse_integer(b"1x"), None);
        assert_eq!(parse_bool(b"Yes"), Some(true));
        assert_eq!(parse_bool(b""), Some(false));
        assert_eq!(parse_bool(b"2"), Some(true));
        assert_eq!(parse_bool(b"maybe"), None);
    }

    #[test]
    fn config_paths_are_returned_as_given() {
        let mut environment = Environment::default();
        environment.set("GIT_CONFIG_SYSTEM", "/etc/../mygitconfig");
        assert_eq!(system_config_path(&environment), PathBuf::from("/etc/../mygitconfig"));
        environment.set("GIT_CONFIG_GLOBAL", "/home/user/../gitconfig");
        assert_eq!(
            global_config_paths(&environment),
            vec![PathBuf::from("/home/user/../gitconfig")]
        );
    }

    #[test]
    fn command_line_settings_come_last_and_survive_quoting() {
        let mut environment = Environment::default();
        environment.set("GIT_CONFIG_NOSYSTEM", "1");
        environment.push_config(b"Core.Editor", Some(b"it's = ok"));
        environment.push_config(b"core.bare", None);
        let config = Config::load(&environment, None).unwrap();
        assert_eq!(config.string("core.editor").unwrap(), Some(&b"it's = ok"[..]));
        assert_eq!(config.flag("core.bare").unwrap(), Some(true));
    }
}
