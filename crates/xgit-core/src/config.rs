//! Settings: where Git reads them, what they mean, and how config files change.
//!
//! [`Reader`] is the only code that reads configuration. Every command gets its settings
//! through it, from [`Config::load`] or `Repository::config`, and `git config` drives it
//! directly.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::environment::Environment;
use crate::error::message;
use crate::odb::Notices;
use crate::repository::{Repository, RepositoryView};
use crate::{Error, Result};

pub(crate) const DEFAULT_BIG_FILE_THRESHOLD: u64 = 512 * 1024 * 1024;

mod number;
mod parse;
mod paths;
mod read;
mod typed;
mod write;

pub use number::{parse_bool, parse_integer};
pub use parse::{TextEntry, parse_text};
pub(crate) use paths::{installation_path, real_path};
pub use paths::{
    global_config_file, global_config_paths, normalize_path, system_config_path, xdg_config_home,
};
pub use read::{Outcome, Reader, Source};
pub use typed::{OnInvalid, ValueType, format_value, normalize_value};
pub use write::{Change, NOTHING_SET, Pattern, WriteOptions, prepare_comment, rename_section, set_multivar};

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
    /// `path` is spelled as upstream names the file, which may be relative.
    File { path: Rc<Path>, line: usize },
    Stdin { line: usize },
    Blob { name: Rc<[u8]>, line: usize },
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

/// Every setting in effect, in the order Git applies them; later entries win.
#[derive(Clone, Debug, Default)]
pub struct Config {
    entries: Vec<Entry>,
}

impl Config {
    /// All scopes, with includes. Upstream `repo_read_config`.
    pub fn load(environment: &Environment, repository: Option<RepositoryView<'_>>) -> Result<Self> {
        let mut config = Self::default();
        match config.collect(&Reader::new(environment, repository))? {
            Outcome::Complete => Ok(config),
            Outcome::Failed(_) => {
                Err(Error::fatal("unknown error occurred while reading the configuration files"))
            }
        }
    }

    /// The scopes no repository can write: system, global and command line, with includes.
    /// `safe.directory`, `safe.bareRepository` and `uploadpack.packObjectsHook` count only
    /// here. Upstream `read_protected_config`.
    pub fn load_protected(environment: &Environment) -> Result<Self> {
        let mut config = Self::default();
        config.collect(&Reader::protected(environment))?;
        Ok(config)
    }

    /// Settings that are needed before the repository is set up, such as aliases: conditions
    /// can see where the repository is, but not its branch or worktree, and `config.worktree`
    /// is not read. Upstream `read_early_config`.
    pub fn load_early(environment: &Environment, directory: &Path) -> Result<Self> {
        let mut config = Self::default();
        let paths = Repository::locate(environment, directory)?;
        config.collect(&Reader::early(environment, paths.as_ref()))?;
        Ok(config)
    }

    /// The system and global settings, for what is needed before anything else is known. Reading
    /// ends silently at a mistake, which the command itself reports when it reads them again.
    /// Upstream `read_very_early_config`.
    pub(crate) fn load_very_early(environment: &Environment) -> Self {
        let mut config = Self::default();
        let _ = Reader::very_early(environment).read(&Notices::default(), &mut |entry| {
            config.entries.push(entry.clone());
            Ok(())
        });
        config
    }

    /// One file without its includes; a missing file has no settings. Upstream
    /// `git_config_from_file`.
    pub fn from_file(environment: &Environment, path: &Path, scope: Scope) -> Result<Self> {
        Self::from_named_file(environment, Path::new(""), path, scope)
    }

    /// Reads one file without includes and reports whether reading reached its end.
    /// A malformed line prints its notice and leaves the status false.
    pub fn from_file_checked(environment: &Environment, path: &Path, scope: Scope) -> Result<(Self, bool)> {
        let mut reader = Reader::new(environment, None);
        reader.directory = Path::new("");
        reader.source = Source::File { name: path, scope };
        reader.includes = false;
        let mut config = Self::default();
        let outcome = config.collect(&reader)?;
        Ok((config, matches!(outcome, Outcome::Complete)))
    }

    /// As [`Config::from_file`], for a `name` relative to `directory`.
    pub(crate) fn from_named_file(
        environment: &Environment,
        directory: &Path,
        name: &Path,
        scope: Scope,
    ) -> Result<Self> {
        let mut reader = Reader::new(environment, None);
        reader.directory = directory;
        reader.source = Source::File { name, scope };
        reader.includes = false;
        let mut config = Self::default();
        config.collect(&reader)?;
        Ok(config)
    }

    fn collect(&mut self, reader: &Reader<'_>) -> Result<Outcome> {
        reader.read_reporting(&mut |entry| {
            self.entries.push(entry.clone());
            Ok(())
        })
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

    pub fn size(&self, key: &str) -> Result<Option<u64>> {
        self.get(key).map(Entry::size).transpose()
    }

    /// The size from which a file is streamed instead of read whole.
    pub fn big_file_threshold(&self) -> Result<u64> {
        Ok(self.size("core.bigfilethreshold")?.unwrap_or(DEFAULT_BIG_FILE_THRESHOLD))
    }

    /// A setting whose value is a string; a bare name is an error.
    pub fn string(&self, key: &str) -> Result<Option<&[u8]>> {
        self.get(key).map(Entry::string).transpose()
    }
}

/// Expands `~`, `~user` and `%(prefix)/` in a path setting. Upstream `git_config_pathname`.
pub(crate) fn pathname(environment: &Environment, value: &[u8]) -> Result<Option<PathBuf>> {
    paths::setting_path(environment, value)
}

impl Entry {
    pub fn flag(&self) -> Result<bool> {
        typed::boolean(&self.key, self.value.as_deref())
    }

    /// Upstream `git_config_int64`.
    pub fn integer(&self) -> Result<i64> {
        typed::integer(&self.key, self.string()?, Some(&self.origin), i64::MAX)
    }

    /// Upstream `git_config_int`: a number that fits 32 bits.
    pub fn small_integer(&self) -> Result<i64> {
        typed::integer(&self.key, self.string()?, Some(&self.origin), i64::from(i32::MAX))
    }

    /// Upstream `git_config_ulong`: a number without a sign.
    pub fn size(&self) -> Result<u64> {
        typed::size(&self.key, self.string()?, &self.origin)
    }

    pub fn string(&self) -> Result<&[u8]> {
        self.value.as_deref().ok_or_else(|| Error::Failed {
            message: message([&typed::missing_value(&self.key) as _, &"\nfatal: " as _, &self.refusal() as _]),
            status: 128,
        })
    }

    /// What ends the command when the reader of a setting refuses its value. Upstream
    /// `git_die_config_linenr`.
    pub fn refusal(&self) -> Vec<u8> {
        match &self.origin {
            Origin::File { path, line } => message([
                &"bad config variable '" as _,
                &self.key as _,
                &"' in file '" as _,
                &&**path as _,
                &format!("' at line {line}") as _,
            ]),
            Origin::Stdin { line } => message([
                &"bad config variable '" as _,
                &self.key as _,
                &format!("' in standard input at line {line}") as _,
            ]),
            Origin::Blob { name, line } => message([
                &"bad config variable '" as _,
                &self.key as _,
                &"' in blob '" as _,
                &&**name as _,
                &format!("' at line {line}") as _,
            ]),
            Origin::CommandLine => {
                message([&"unable to parse '" as _, &self.key as _, &"' from command-line config" as _])
            }
        }
    }

    /// The path a value names after `~` expansion. `None` when it is marked `:(optional)` and
    /// does not exist.
    pub fn path(&self, environment: &Environment) -> Result<Option<PathBuf>> {
        paths::setting_path(environment, self.string()?)
    }
}

pub const AUTO_COMMENT_CHAR_WARNING_ENV: &str = "GIT_AUTO_COMMENT_CHAR_CONFIG_WARNING_GIVEN";

struct AutoCommentChar {
    last_key_string: bool,
    auto_set: bool,
    auto_set_in_file: bool,
    file_items: Vec<(bool, Scope, Vec<u8>)>,
}

fn auto_comment_char_state(config: &Config) -> AutoCommentChar {
    use std::os::unix::ffi::OsStrExt as _;
    let mut state = AutoCommentChar {
        last_key_string: false,
        auto_set: false,
        auto_set_in_file: false,
        file_items: Vec::new(),
    };
    for entry in config.entries() {
        let key_string = if entry.key == b"core.commentchar" {
            false
        } else if entry.key == b"core.commentstring" {
            true
        } else {
            continue;
        };
        state.last_key_string = key_string;
        state.auto_set = entry.value.as_deref() == Some(b"auto");
        if let Origin::File { path, .. } = &entry.origin {
            state.file_items.push((key_string, entry.scope, path.as_os_str().as_bytes().to_vec()));
            state.auto_set_in_file = state.auto_set;
        }
    }
    state
}

fn auto_comment_char_key_name(state: &AutoCommentChar) -> &'static str {
    if state.last_key_string { "core.commentString" } else { "core.commentChar" }
}

/// Upstream `add_unset_auto_comment_char_advice` and `add_comment_char_advice`, as the
/// `hint:` lines upstream's `advise()` prints.
fn auto_comment_char_advice(state: &AutoCommentChar) -> Vec<u8> {
    let scope_arg = |scope: Scope| -> &'static [u8] {
        match scope {
            Scope::System => b"--system ",
            Scope::Global => b"--global ",
            Scope::Local | Scope::Command => b"",
            Scope::Worktree => b"--worktree ",
        }
    };
    let key_of = |string: bool| -> &'static [u8] {
        if string { b"core.commentString" } else { b"core.commentChar" }
    };
    let mut advice = b"\nTo use the default comment string (#) please run\n\n".to_vec();
    for (index, (string, scope, path)) in state.file_items.iter().enumerate() {
        let repeated = state.file_items[..index]
            .iter()
            .any(|(other_string, other_scope, other_path)| {
                other_string == string && other_scope == scope && other_path == path
            });
        advice.extend_from_slice(b"    git config unset ");
        advice.extend_from_slice(scope_arg(*scope));
        if repeated {
            advice.extend_from_slice(b"--all ");
        }
        advice.extend_from_slice(key_of(*string));
        advice.push(b'\n');
    }
    let (string, scope) = state
        .file_items
        .last()
        .map(|(string, scope, _)| (*string, *scope))
        .unwrap_or((state.last_key_string, Scope::Local));
    advice.extend_from_slice(b"\nTo set a custom comment string please run\n\n");
    advice.extend_from_slice(b"    git config set ");
    advice.extend_from_slice(scope_arg(scope));
    advice.extend_from_slice(key_of(string));
    advice.extend_from_slice(b" <comment string>\n\nwhere '<comment string>' is the string you wish to use.\n");
    let mut out = Vec::new();
    let mut at = 0usize;
    while at < advice.len() {
        let end = advice[at..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(advice.len(), |offset| at + offset);
        out.extend_from_slice(b"hint:");
        if end > at {
            out.push(b' ');
            out.extend_from_slice(&advice[at..end]);
        }
        out.push(b'\n');
        at = if end < advice.len() { end + 1 } else { end };
    }
    out
}

/// Upstream `check_auto_comment_char_config` warning and advice for commands that opt in.
pub fn auto_comment_char_warning(
    config: &Config,
    environment: &crate::environment::Environment,
) -> Option<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt as _;
    let state = auto_comment_char_state(config);
    if !state.auto_set {
        return None;
    }
    if let Some(value) = environment.get(AUTO_COMMENT_CHAR_WARNING_ENV)
        && parse_bool(value.as_bytes()) == Some(true)
    {
        return None;
    }
    let mut out = format!(
        "warning: Support for '{}=auto' is deprecated and will be removed in Git 3.0\n",
        auto_comment_char_key_name(&state)
    )
    .into_bytes();
    if state.auto_set_in_file {
        out.extend_from_slice(&auto_comment_char_advice(&state));
    }
    Some(out)
}

/// The `fatal:` message, without its prefix, and advice lines that upstream's
/// `check_auto_comment_char_config` dies with in the Git 3.0 build.
pub fn auto_comment_char_removed(config: &Config) -> Option<Vec<u8>> {
    let state = auto_comment_char_state(config);
    if !state.auto_set {
        return None;
    }
    let mut out = format!(
        "Support for '{}=auto' has been removed in Git 3.0\n",
        auto_comment_char_key_name(&state)
    )
    .into_bytes();
    if state.auto_set_in_file {
        out.extend_from_slice(&auto_comment_char_advice(&state));
    }
    if out.last() == Some(&b'\n') {
        out.pop();
    }
    Some(out)
}

/// Checks a dotted name and lowercases everything but the subsection. The status of the error
/// is what `git config` exits with. Upstream `git_config_parse_key`.
pub fn canonical_key(name: &[u8]) -> Result<Vec<u8>> {
    let refuse = |what: &str, status| {
        Err(Error::Failed { message: message([&what as _, &": " as _, &name as _]), status })
    };
    let Some(last) = name.iter().rposition(|&byte| byte == b'.').filter(|&at| at > 0) else {
        return refuse("key does not contain a section", 2);
    };
    if last + 1 == name.len() {
        return refuse("key does not contain variable name", 2);
    }
    let first = name.iter().position(|&byte| byte == b'.').unwrap_or(last);
    let mut key = name.to_vec();
    for (at, byte) in key.iter_mut().enumerate() {
        if (first..=last).contains(&at) {
            if *byte == b'\n' {
                return refuse("invalid key (newline)", 1);
            }
            continue;
        }
        let is_start = at == last + 1;
        if !parse::is_key_char(*byte) || (is_start && !byte.is_ascii_alphabetic()) {
            return refuse("invalid key", 1);
        }
        byte.make_ascii_lowercase();
    }
    Ok(key)
}

/// The subsection and the variable of a key in `section`. The subsection is `None` in
/// `section.variable`. Upstream `parse_config_key`.
pub(crate) fn split_key<'a>(key: &'a [u8], section: &str) -> Option<(Option<&'a [u8]>, &'a [u8])> {
    let rest = key.strip_prefix(section.as_bytes())?.strip_prefix(b".")?;
    match rest.iter().rposition(|&byte| byte == b'.') {
        None => Some((None, rest)),
        Some(dot) => Some((Some(&rest[..dot]), &rest[dot + 1..])),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(text: &str) -> Vec<(String, Option<String>)> {
        let text8 = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap();
        let (entries, error) = parse_text(text.as_bytes());
        assert_eq!(error, None);
        entries.into_iter().map(|entry| (text8(entry.key), entry.value.map(text8))).collect()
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
        assert_eq!(canonical_key(b".a B.c").unwrap(), b".a B.c");
        for (bad, status) in [("nosection", 2), ("a.", 2), (".b", 2), ("a.1b", 1), ("a b.c", 1), ("a.x\ny.c", 1)] {
            assert_eq!(canonical_key(bad.as_bytes()).unwrap_err().status(), status, "{bad:?}");
        }
    }

    #[test]
    fn syntax_errors_name_their_line() {
        let error = |text: &[u8]| parse_text(text).1;
        assert_eq!(error(b"[a]\nb = \"open\n"), Some(2));
        assert_eq!(error(b"[a]\nb = 1\n[c\n"), Some(3));
        assert_eq!(error(b"[a]\nb = \\x\n"), Some(2));
        assert_eq!(one("b = 1\n"), [pair("b", "1")]);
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
