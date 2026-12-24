//! The one reader of configuration: scopes, includes, conditions and origins.
//!
//! Ported from `config_with_options` and what it calls in upstream `config.c`. Settings go to
//! a visitor as they are read, so a visitor sees everything before an error, as upstream's
//! callbacks do.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use super::parse::{Item, Stop, is_space, parse};
use super::paths::{self, Denied, Home};
use super::{Entry, Origin, Scope, canonical_key, split_key};
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::object::ObjectKind;
use crate::object_name::{Answer, Hint, ObjectNames, Options};
use crate::odb::{Notices, Odb};
use crate::refs::{Refs, Target};
use crate::repository::{RepositoryView, SetupPaths};
use crate::{Error, Result, quote, system, wildmatch};

const MAX_INCLUDE_DEPTH: usize = 10;

/// The most of one file that is looked at. Upstream gives up one byte past `INT_MAX`.
const MAX_FILE: u64 = 1 << 31;

/// Where settings come from.
#[derive(Clone, Copy, Debug)]
pub enum Source<'a> {
    /// The system, global, repository and worktree files, then the command line.
    AllScopes,
    /// One file, relative to the reader's directory.
    File { name: &'a Path, scope: Scope },
    Stdin,
    Blob(&'a [u8]),
}

/// How a read that did not have to stop the command ended.
#[derive(Debug)]
pub enum Outcome {
    Complete,
    /// Something could not be read. The reason is among the notices, except that a missing file
    /// is reported only here.
    Failed(Option<io::Error>),
}

/// One way of reading configuration. Upstream `struct config_options` and
/// `struct git_config_source`.
#[derive(Clone, Copy, Debug)]
pub struct Reader<'a> {
    pub environment: &'a Environment,
    /// What relative file names start from.
    pub directory: &'a Path,
    /// Where the repository is, once that is known.
    pub paths: Option<&'a SetupPaths>,
    /// The repository, once it is set up: its branch, worktree and format.
    pub repository: Option<RepositoryView<'a>>,
    pub source: Source<'a>,
    /// Follow `include.path` and `includeIf.*.path`.
    pub includes: bool,
    unreadable_system: Denied,
    /// Also read what the command line and `GIT_CONFIG_COUNT` set.
    command_line: bool,
}

type Visit<'v> = &'v mut dyn FnMut(&Entry) -> Result<()>;

/// Why reading stopped: upstream dies, or its callback chain returns -1.
enum Halt {
    Die(Error),
    Fail(Option<io::Error>),
}

impl From<Error> for Halt {
    fn from(error: Error) -> Self {
        Self::Die(error)
    }
}

type Step<T = ()> = Result<T, Halt>;

impl<'a> Reader<'a> {
    pub fn new(environment: &'a Environment, repository: Option<RepositoryView<'a>>) -> Self {
        Self {
            repository,
            unreadable_system: Denied::Die,
            ..Self::early(environment, repository.map(|repository| repository.setup))
        }
    }

    pub(super) fn early(environment: &'a Environment, paths: Option<&'a SetupPaths>) -> Self {
        Self {
            environment,
            directory: paths.map_or(Path::new(""), |paths| &paths.directory),
            paths,
            repository: None,
            source: Source::AllScopes,
            includes: true,
            unreadable_system: Denied::Die,
            command_line: true,
        }
    }

    pub(super) fn protected(environment: &'a Environment) -> Self {
        Self { unreadable_system: Denied::Skip, ..Self::early(environment, None) }
    }

    pub(super) fn very_early(environment: &'a Environment) -> Self {
        Self { command_line: false, ..Self::protected(environment) }
    }

    /// Reads everything, calling `visit` for each setting. When `visit` returns
    /// [`Error::Failed`], its message becomes a notice and reading fails at that setting, as
    /// upstream does when a callback returns -1; any other error ends the read as it is.
    pub fn read(&self, notices: &Notices, visit: Visit<'_>) -> Result<Outcome> {
        self.read_with(notices, RemoteUrls::Unknown, visit)
    }

    /// As [`Reader::read`], with the notices written to standard error.
    pub(super) fn read_reporting(&self, visit: Visit<'_>) -> Result<Outcome> {
        let notices = Notices::default();
        let result = self.read(&notices, visit);
        let _ = notices.write_to(&mut io::stderr().lock());
        result
    }

    fn read_with(&self, notices: &Notices, remote_urls: RemoteUrls, visit: Visit<'_>) -> Result<Outcome> {
        let mut pass = Pass { reader: self, notices, depth: 0, remote_urls };
        match pass.source(visit) {
            Ok(()) => Ok(Outcome::Complete),
            Err(Halt::Fail(error)) => Ok(Outcome::Failed(error)),
            Err(Halt::Die(error)) => Err(error),
        }
    }
}

/// The URLs of all remotes, for `hasconfig:remote.*.url`.
enum RemoteUrls {
    Unknown,
    /// This pass looks for them: conditions on them hold, and included files may not have any.
    Collecting,
    Known(Vec<Vec<u8>>),
}

struct Pass<'p, 'a> {
    reader: &'p Reader<'a>,
    notices: &'p Notices,
    depth: usize,
    remote_urls: RemoteUrls,
}

/// The text being read, as messages and origins name it.
#[derive(Clone)]
enum Text {
    File(Rc<Path>),
    Stdin,
    Blob(Rc<[u8]>),
}

impl Text {
    fn origin(&self, line: usize) -> Origin {
        match self {
            Self::File(path) => Origin::File { path: Rc::clone(path), line },
            Self::Stdin => Origin::Stdin { line },
            Self::Blob(name) => Origin::Blob { name: Rc::clone(name), line },
        }
    }

    fn bad_line(&self, line: usize) -> Vec<u8> {
        let start = format!("bad config line {line} in ");
        match self {
            Self::File(path) => message([&start as _, &"file " as _, &&**path as _]),
            Self::Stdin => message([&start as _, &"standard input" as _]),
            Self::Blob(name) => message([&start as _, &"blob " as _, &&**name as _]),
        }
    }
}

impl Pass<'_, '_> {
    /// Upstream `return error()`.
    fn fail<T>(&self, message: impl Into<Vec<u8>>) -> Step<T> {
        self.notices.error(message);
        Err(Halt::Fail(None))
    }

    fn source(&mut self, visit: Visit<'_>) -> Step {
        match self.reader.source {
            Source::AllScopes => self.all_scopes(visit),
            Source::File { name, scope } => self.file(name, scope, visit),
            Source::Stdin => {
                let mut data = Vec::new();
                let read = io::stdin().lock().take(MAX_FILE).read_to_end(&mut data);
                read.map_err(|e| Error::fatal(format!("unable to read standard input: {}", errno_text(&e))))?;
                self.text(&data, &Text::Stdin, Scope::Command, visit)
            }
            Source::Blob(name) => {
                let data = self.blob(name)?;
                self.text(&data, &Text::Blob(name.into()), Scope::Command, visit)
            }
        }
    }

    /// Upstream `do_git_config_sequence`.
    fn all_scopes(&mut self, visit: Visit<'_>) -> Step {
        let reader = self.reader;
        let environment = reader.environment;
        let mut files = Vec::new();
        if !environment.flag("GIT_CONFIG_NOSYSTEM", false)? {
            let path = paths::normalize_path(&paths::system_config_path(environment));
            files.push((path, Scope::System, reader.unreadable_system));
        }
        for path in paths::global_config_paths(environment) {
            files.push((path, Scope::Global, Denied::Skip));
        }
        if let Some(paths) = reader.paths {
            files.push((paths.config(), Scope::Local, Denied::Die));
            if reader.repository.is_some_and(|repository| repository.worktree_config) {
                files.push((paths.worktree_config(), Scope::Worktree, Denied::Die));
            }
        }
        let mut outcome = Ok(());
        for (name, scope, denied) in files {
            if !paths::is_readable(reader.directory, &name, denied)? {
                continue;
            }
            match self.file(&name, scope, visit) {
                Err(Halt::Fail(error)) => outcome = Err(Halt::Fail(error)),
                result => result?,
            }
        }
        if !reader.command_line {
            return outcome;
        }
        match self.command_line(visit) {
            Err(Halt::Fail(_)) => Err(Error::fatal("unable to parse command-line config").into()),
            Err(die) => Err(die),
            Ok(()) => outcome,
        }
    }

    fn file(&mut self, name: &Path, scope: Scope, visit: Visit<'_>) -> Step {
        let mut data = Vec::new();
        let read = if name.as_os_str().is_empty() {
            Err(io::Error::from(rustix::io::Errno::NOENT))
        } else {
            fs::File::open(self.reader.directory.join(name)).and_then(|file| file.take(MAX_FILE).read_to_end(&mut data))
        };
        if let Err(error) = read {
            if !matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) {
                self.notices.warning(paths::inaccessible(name, &error));
            }
            return Err(Halt::Fail(Some(error)));
        }
        self.text(&data, &Text::File(name.into()), scope, visit)
    }

    fn text(&mut self, data: &[u8], text: &Text, scope: Scope, visit: Visit<'_>) -> Step {
        let result = parse(data, &mut |item| {
            let Item::Entry { line, key, value } = item else { return Ok(()) };
            let value = value.map(<[u8]>::to_vec);
            self.entry(&Entry { key: key.to_vec(), value, scope, origin: text.origin(line) }, visit)
        });
        let line = match result {
            Ok(()) => return Ok(()),
            Err(Stop::Entry(_, Halt::Die(error)) | Stop::Span(Halt::Die(error))) => return Err(error.into()),
            Err(Stop::Span(fail)) => return Err(fail),
            Err(Stop::Syntax(line) | Stop::Entry(line, Halt::Fail(_))) => line,
        };
        if matches!(text, Text::Blob(_)) {
            return self.fail(text.bad_line(line));
        }
        Err(Error::Fatal(text.bad_line(line)).into())
    }

    /// Passes one setting on, include directives too, and follows it if it is one. Upstream
    /// `git_config_include`.
    fn entry(&mut self, entry: &Entry, visit: Visit<'_>) -> Step {
        match visit(entry) {
            Ok(()) => {}
            Err(Error::Failed { message, .. }) => return self.fail(message),
            Err(error) => return Err(error.into()),
        }
        if !self.reader.includes {
            return Ok(());
        }
        if entry.key == b"include.path" {
            return self.include(entry, visit);
        }
        if let Some((Some(condition), variable)) = split_key(&entry.key, "includeif")
            && self.condition(condition, &entry.origin)?
            && variable == b"path"
        {
            if matches!(self.remote_urls, RemoteUrls::Collecting) {
                return self.include(entry, &mut forbid_remote_url);
            }
            return self.include(entry, visit);
        }
        Ok(())
    }

    /// Upstream `handle_path_include`.
    fn include(&mut self, entry: &Entry, visit: Visit<'_>) -> Step {
        let Some(value) = &entry.value else { return self.fail("missing value for 'include.path'") };
        let Some(path) = paths::interpolate(self.reader.environment, value, Home::AsNamed)? else {
            return self.fail(message([&"could not expand include path '" as _, value as _, &"'" as _]));
        };
        let from = match &entry.origin {
            Origin::File { path, .. } => Some(path.as_os_str().as_bytes()),
            _ => None,
        };
        let name = if path.starts_with(b"/") {
            path
        } else {
            let Some(from) = from else { return self.fail("relative config includes must come from files") };
            let end = from.iter().rposition(|&byte| byte == b'/').map_or(0, |slash| slash + 1);
            [&from[..end], &path].concat()
        };
        let name = Path::new(OsStr::from_bytes(&name));
        if !paths::is_readable(self.reader.directory, name, Denied::Die)? {
            return Ok(());
        }
        if self.depth == MAX_INCLUDE_DEPTH {
            let from = match &entry.origin {
                Origin::File { path, .. } => path.as_os_str().as_bytes(),
                Origin::Stdin { .. } => b"",
                Origin::Blob { name, .. } => name,
                Origin::CommandLine => b"the command line",
            };
            return Err(Error::Fatal(message([
                &format!("exceeded maximum include depth ({MAX_INCLUDE_DEPTH}) while including\n\t") as _,
                &name as _,
                &"\nfrom\n\t" as _,
                &from as _,
                &"\nThis might be due to circular includes." as _,
            ]))
            .into());
        }
        self.depth += 1;
        let result = self.file(name, entry.scope, visit);
        self.depth -= 1;
        result
    }

    /// Upstream `include_condition_is_true`. An unknown condition is false.
    fn condition(&mut self, condition: &[u8], origin: &Origin) -> Step<bool> {
        let git_dir = self.reader.paths.map(|paths| paths.git_dir.as_path());
        let work_tree = self.reader.repository.and_then(|repository| repository.work_tree);
        let Some(colon) = condition.iter().position(|&byte| byte == b':') else { return Ok(false) };
        let (kind, pattern) = (&condition[..colon], &condition[colon + 1..]);
        match kind {
            b"gitdir" => self.path_matches(git_dir, pattern, false, origin),
            b"gitdir/i" => self.path_matches(git_dir, pattern, true, origin),
            b"worktree" => self.path_matches(work_tree, pattern, false, origin),
            b"worktree/i" => self.path_matches(work_tree, pattern, true, origin),
            b"onbranch" => self.branch_matches(pattern),
            b"hasconfig" => match pattern.strip_prefix(b"remote.*.url:") {
                Some(pattern) => self.remote_url_matches(pattern),
                None => Ok(false),
            },
            b"hostname" => {
                Ok(wildmatch::matches(pattern, &system::hostname(), wildmatch::Flags::default()))
            }
            _ => Ok(false),
        }
    }

    /// Upstream `include_by_path`.
    fn path_matches(&self, path: Option<&Path>, pattern: &[u8], ignore_case: bool, origin: &Origin) -> Step<bool> {
        let Some(path) = path else { return Ok(false) };
        let resolved = paths::real_path(&self.reader.directory.join(path))?;
        let expanded = paths::interpolate(self.reader.environment, pattern, Home::Resolved)?;
        let mut pattern = expanded.unwrap_or_else(|| pattern.to_vec());
        let mut literal = 0;
        if pattern.starts_with(b"./") {
            let Origin::File { path: file, .. } = origin else {
                // Upstream reports this and then takes its -1 for a match.
                self.notices.error("relative config include conditionals must come from files");
                return Ok(true);
            };
            let file = paths::real_path(&self.reader.directory.join(file))?.into_os_string().into_vec();
            let end = file.iter().rposition(|&byte| byte == b'/').unwrap_or(0);
            pattern = [&file[..end], &pattern[1..]].concat();
            literal = end + 1;
        } else if !pattern.starts_with(b"/") {
            pattern.splice(..0, *b"**/");
        }
        add_starstar(&mut pattern);
        let matches = |text: &Path| {
            let text = text.as_os_str().as_bytes();
            let Some(start) = text.get(..literal) else { return false };
            let prefix = &pattern[..literal];
            let same = if ignore_case { prefix.eq_ignore_ascii_case(start) } else { prefix == start };
            let flags = wildmatch::Flags { pathname: true, ignore_case };
            same && wildmatch::matches(&pattern[literal..], &text[literal..], flags)
        };
        Ok(matches(&resolved) || matches(&self.absolute(path)))
    }

    /// `path` made absolute with the symlinks the user came through still in it. Upstream
    /// `strbuf_add_absolute_path`.
    fn absolute(&self, path: &Path) -> PathBuf {
        if path.is_absolute() {
            return path.to_owned();
        }
        let current = self.reader.directory;
        let same = |pwd: &Path| match (rustix::fs::stat(pwd), rustix::fs::stat(current)) {
            (Ok(pwd), Ok(current)) => (pwd.st_dev, pwd.st_ino) == (current.st_dev, current.st_ino),
            _ => false,
        };
        let pwd = self.reader.environment.get("PWD").map(Path::new).filter(|pwd| same(pwd));
        pwd.unwrap_or(current).join(path)
    }

    /// Upstream `include_by_branch`.
    fn branch_matches(&self, pattern: &[u8]) -> Step<bool> {
        let Some(repository) = self.reader.repository else { return Ok(false) };
        let refs = Refs::open(repository.contents()?)?;
        let Some(branch) = current_branch(&refs)? else { return Ok(false) };
        let mut pattern = pattern.to_vec();
        add_starstar(&mut pattern);
        let flags = wildmatch::Flags { pathname: true, ignore_case: false };
        Ok(wildmatch::matches(&pattern, &branch, flags))
    }

    /// Upstream `include_by_remote_url`.
    fn remote_url_matches(&mut self, pattern: &[u8]) -> Step<bool> {
        if matches!(self.remote_urls, RemoteUrls::Unknown) {
            if matches!(self.reader.source, Source::Stdin) {
                return Err(Error::unsupported("hasconfig conditions in configuration from standard input").into());
            }
            let mut urls = Vec::new();
            self.reader.read_with(self.notices, RemoteUrls::Collecting, &mut |entry| {
                if is_remote_url(&entry.key) {
                    urls.extend(entry.value.clone());
                }
                Ok(())
            })?;
            self.remote_urls = RemoteUrls::Known(urls);
        }
        let flags = wildmatch::Flags { pathname: true, ignore_case: false };
        Ok(match &self.remote_urls {
            RemoteUrls::Known(urls) => urls.iter().any(|url| wildmatch::matches(pattern, url, flags)),
            RemoteUrls::Unknown | RemoteUrls::Collecting => true,
        })
    }

    /// `GIT_CONFIG_COUNT` and its pairs, then `-c` and `--config-env`. Upstream
    /// `git_config_from_parameters`.
    fn command_line(&mut self, visit: Visit<'_>) -> Step {
        let environment = self.reader.environment;
        if let Some(count) = environment.get("GIT_CONFIG_COUNT") {
            let Some(count) = unsigned_long(count.as_bytes()) else {
                return self.fail("bogus count in GIT_CONFIG_COUNT");
            };
            if count > i32::MAX as u64 {
                return self.fail("too many entries in GIT_CONFIG_COUNT");
            }
            for index in 0..count {
                let name = format!("GIT_CONFIG_KEY_{index}");
                let Some(key) = environment.get(&name) else {
                    return self.fail(format!("missing config key {name}"));
                };
                let name = format!("GIT_CONFIG_VALUE_{index}");
                let Some(value) = environment.get(&name) else {
                    return self.fail(format!("missing config value {name}"));
                };
                self.pair(key.as_bytes(), Some(value.as_bytes()), visit)?;
            }
        }
        let mut rest = environment.get("GIT_CONFIG_PARAMETERS").map_or(&b""[..], OsStr::as_bytes);
        while !rest.is_empty() {
            let Some((parameter, after)) = parameter(rest) else {
                return self.fail("bogus format in GIT_CONFIG_PARAMETERS");
            };
            match &parameter {
                Parameter::Pair(key, value) => self.pair(key, value.as_deref(), visit)?,
                Parameter::Text(text) => {
                    let split = text.iter().position(|&byte| byte == b'=');
                    let (key, value) = split.map_or((&text[..], None), |at| (&text[..at], Some(&text[at + 1..])));
                    if key.is_empty() {
                        return self.fail(message([&"bogus config parameter: " as _, text as _]));
                    }
                    self.pair(key, value, visit)?;
                }
            }
            rest = after;
        }
        Ok(())
    }

    fn pair(&mut self, key: &[u8], value: Option<&[u8]>, visit: Visit<'_>) -> Step {
        if key.is_empty() {
            return self.fail("empty config key");
        }
        let key = match canonical_key(key) {
            Ok(key) => key,
            Err(Error::Failed { message, .. }) => return self.fail(message),
            Err(error) => return Err(error.into()),
        };
        let value = value.map(<[u8]>::to_vec);
        self.entry(&Entry { key, value, scope: Scope::Command, origin: Origin::CommandLine }, visit)
    }

    /// Upstream `git_config_from_blob_ref`.
    fn blob(&self, name: &[u8]) -> Step<Vec<u8>> {
        let about = |before: &str, after: &str| message([&before as _, &name as _, &after as _]);
        let Some(repository) = self.reader.repository else {
            return Err(Error::fatal("--blob can only be used inside a git repository").into());
        };
        let repository = repository.contents()?;
        let Reader { environment, directory, .. } = *self.reader;
        let refs = Refs::open(repository)?;
        let odb = Odb::open(repository, environment, directory, &refs)?;
        let names = ObjectNames::new(repository, environment, directory, &refs, &odb);
        let options = Options { hint: Hint::Any, follow_symlinks: false, require_path: false, explain: false };
        let answer = names.resolve(name, &options);
        let object = match &answer {
            Ok(Answer::Found(named)) => Some(odb.read(&named.oid).map_err(Error::from)?),
            Ok(_) => None,
            Err(error) => return Err(error.clone().into()),
        };
        for notice in refs.notices().take() {
            self.notices.push(notice);
        }
        match object {
            None => self.fail(about("unable to resolve config blob '", "'")),
            Some(None) => self.fail(about("unable to load config blob object '", "'")),
            Some(Some(object)) if object.kind != ObjectKind::Blob => {
                self.fail(about("reference '", "' does not point to a blob"))
            }
            Some(Some(object)) => Ok(object.data),
        }
    }
}

/// The branch `HEAD` leads to through any number of symbolic refs, whether or not it exists.
fn current_branch(refs: &Refs) -> Result<Option<Vec<u8>>> {
    const MAX_SYMBOLIC_DEPTH: usize = 5;
    let mut name = b"HEAD".to_vec();
    for _ in 0..MAX_SYMBOLIC_DEPTH {
        match refs.read(&name)? {
            Some(Target::Symbolic(next)) => name = next,
            _ => return Ok(name.strip_prefix(b"refs/heads/").map(<[u8]>::to_vec)),
        }
    }
    Ok(None)
}

fn add_starstar(pattern: &mut Vec<u8>) {
    if pattern.ends_with(b"/") {
        pattern.extend_from_slice(b"**");
    }
}

fn is_remote_url(key: &[u8]) -> bool {
    matches!(split_key(key, "remote"), Some((Some(_), b"url")))
}

fn forbid_remote_url(entry: &Entry) -> Result<()> {
    if is_remote_url(&entry.key) {
        return Err(Error::fatal(
            "remote URLs cannot be configured in file directly or indirectly included by includeIf.hasconfig:remote.*.url",
        ));
    }
    Ok(())
}

/// C `strtoul` when it consumes the whole text. No text at all is zero.
fn unsigned_long(text: &[u8]) -> Option<u64> {
    if text.is_empty() {
        return Some(0);
    }
    let blanks = text.iter().take_while(|&&byte| is_space(byte)).count();
    let text = &text[blanks..];
    let (negative, digits) = match text.first()? {
        b'-' => (true, &text[1..]),
        b'+' => (false, &text[1..]),
        _ => (false, text),
    };
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let value = digits.iter().try_fold(0_u64, |value, digit| {
        value.checked_mul(10)?.checked_add(u64::from(digit - b'0'))
    });
    Some(match value {
        Some(value) if negative => value.wrapping_neg(),
        Some(value) => value,
        None => u64::MAX,
    })
}

enum Parameter {
    /// `'key'='value'`, or `'key'=` without a value.
    Pair(Vec<u8>, Option<Vec<u8>>),
    /// `'key=value'`, which older versions wrote.
    Text(Vec<u8>),
}

/// Reads one item of `GIT_CONFIG_PARAMETERS` and the blanks after it.
fn parameter(text: &[u8]) -> Option<(Parameter, &[u8])> {
    let (key, rest) = quote::shell_unquote(text)?;
    let (parameter, rest) = match rest {
        [b'=', rest @ ..] if rest.starts_with(b"'") => {
            let (value, rest) = quote::shell_unquote(rest)?;
            (Parameter::Pair(key, Some(value)), rest)
        }
        [b'=', rest @ ..] => (Parameter::Pair(key, None), rest),
        _ => (Parameter::Text(key), rest),
    };
    let blanks = rest.iter().take_while(|&&byte| is_space(byte)).count();
    (rest.is_empty() || blanks > 0).then_some((parameter, &rest[blanks..]))
}

#[cfg(test)]
mod tests;
