//! `git config`: read, filter, edit and write configuration with upstream scopes,
//! display formats, typed values and locking.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::IsTerminal as _;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use xgit_core::config::{
    self, Config, Entry, Formatted, Origin, Scope, Source, ValueType,
};
use xgit_core::editor;
use xgit_core::error::message;
use xgit_core::quote;
use xgit_core::regex::{Regex, Syntax as RegexSyntax};
use xgit_core::url::{self, UrlMatchItem};
use xgit_core::{Error, Result, color};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Global,
    System,
    Local,
    Worktree,
    File,
    Blob,
    Null,
    NameOnly,
    ShowOrigin,
    ShowScope,
    ShowNames,
    Type,
    TypeBool,
    TypeInt,
    TypeBoolOrInt,
    TypeBoolOrStr,
    TypePath,
    TypeExpiryDate,
    List,
    Get,
    GetAll,
    GetRegexp,
    GetUrlMatch,
    ReplaceAll,
    Add,
    Unset,
    UnsetAll,
    RenameSection,
    RemoveSection,
    Edit,
    GetColor,
    GetColorBool,
    All,
    Regexp,
    Value,
    Url,
    FixedValue,
    Comment,
    Append,
    Default,
    Includes,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git config list [<file-option>] [<display-option>] [--includes]",
        "git config get [<file-option>] [<display-option>] [--includes] [--all] [--regexp] [--value=<pattern>] [--fixed-value] [--default=<default>] [--url=<url>] <name>",
        "git config set [<file-option>] [--type=<type>] [--all] [--value=<pattern>] [--fixed-value] <name> <value>",
        "git config unset [<file-option>] [--all] [--value=<pattern>] [--fixed-value] <name>",
        "git config rename-section [<file-option>] <old-name> <new-name>",
        "git config remove-section [<file-option>] <name>",
        "git config edit [<file-option>]",
        "git config [<file-option>] --get-colorbool <name> [<stdout-is-tty>]",
    ],
    options: &[
        Opt::group(Id::Global, "Config file location"),
        Opt::new(Id::Global, "", "global", "use global config file"),
        Opt::new(Id::System, "", "system", "use system config file"),
        Opt::new(Id::Local, "", "local", "use repository config file"),
        Opt::new(Id::Worktree, "", "worktree", "use per-worktree config file"),
        Opt::new(Id::File, "f", "file", "use given config file").takes("file"),
        Opt::new(Id::Blob, "", "blob", "read config from given blob object").takes("blob-id"),
        Opt::group(Id::Null, "Display options"),
        Opt::new(Id::Null, "z", "null", "terminate values with NUL byte"),
        Opt::new(Id::NameOnly, "", "name-only", "show variable names only"),
        Opt::new(Id::ShowOrigin, "", "show-origin", "show origin of config (file, standard input, blob, command line)"),
        Opt::new(Id::ShowScope, "", "show-scope", "show scope of config (worktree, local, global, system, command)"),
        Opt::new(Id::ShowNames, "", "show-names", "show config keys in addition to their values"),
        Opt::group(Id::Type, "Type"),
        Opt::new(Id::Type, "t", "type", "value is given this type").takes("type"),
        Opt::new(Id::TypeBool, "", "bool", "value is \"true\" or \"false\"").no_negation(),
        Opt::new(Id::TypeInt, "", "int", "value is decimal number").no_negation(),
        Opt::new(Id::TypeBoolOrInt, "", "bool-or-int", "value is --bool or --int").no_negation(),
        Opt::new(Id::TypeBoolOrStr, "", "bool-or-str", "value is --bool or string").no_negation(),
        Opt::new(Id::TypePath, "", "path", "value is a path (file or directory name)").no_negation(),
        Opt::new(Id::TypeExpiryDate, "", "expiry-date", "value is an expiry date").no_negation(),
        Opt::group(Id::List, "Action"),
        Opt::new(Id::Get, "", "get", "get value: name [<value-pattern>]").mode(),
        Opt::new(Id::GetAll, "", "get-all", "get all values: key [<value-pattern>]").mode(),
        Opt::new(Id::GetRegexp, "", "get-regexp", "get values for regexp: name-regex [<value-pattern>]").mode(),
        Opt::new(Id::GetUrlMatch, "", "get-urlmatch", "get value specific for the URL: section[.var] URL").mode(),
        Opt::new(Id::ReplaceAll, "", "replace-all", "replace all matching variables: name value [<value-pattern>]").mode(),
        Opt::new(Id::Add, "", "add", "add a new variable: name value").mode(),
        Opt::new(Id::Unset, "", "unset", "remove a variable: name [<value-pattern>]").mode(),
        Opt::new(Id::UnsetAll, "", "unset-all", "remove all matches: name [<value-pattern>]").mode(),
        Opt::new(Id::RenameSection, "", "rename-section", "rename section: old-name new-name").mode(),
        Opt::new(Id::RemoveSection, "", "remove-section", "remove a section: name").mode(),
        Opt::new(Id::List, "l", "list", "list all").mode(),
        Opt::new(Id::Edit, "e", "edit", "open an editor").mode(),
        Opt::new(Id::GetColor, "", "get-color", "find the color configured: slot [<default>]").mode(),
        Opt::new(Id::GetColorBool, "", "get-colorbool", "find the color setting: slot [<stdout-is-tty>]").mode(),
        Opt::group(Id::All, "Other"),
        Opt::new(Id::All, "", "all", "return all values for multi-valued config options"),
        Opt::new(Id::Regexp, "", "regexp", "interpret the name as a regular expression"),
        Opt::new(Id::Value, "", "value", "show config with values matching the pattern").takes("pattern"),
        Opt::new(Id::Url, "", "url", "show config matching the given URL").takes("URL"),
        Opt::new(Id::FixedValue, "", "fixed-value", "use string equality when comparing values to value pattern"),
        Opt::new(Id::Comment, "", "comment", "human-readable comment string (# will be prepended as needed)").takes("value"),
        Opt::new(Id::Append, "", "append", "add a new line without altering any existing values"),
        Opt::new(Id::Default, "", "default", "use default value when missing entry").takes("value"),
        Opt::new(Id::Includes, "", "includes", "respect include directives on lookup"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: true, keep_unknown: false },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sub {
    List,
    Get,
    Set,
    Unset,
    RenameSection,
    RemoveSection,
    Edit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Get,
    GetAll,
    GetRegexp,
    GetUrlMatch,
    ReplaceAll,
    Set,
    SetAll,
    Add,
    Unset,
    UnsetAll,
    RenameSection,
    RemoveSection,
    List,
    Edit,
    GetColor,
    GetColorBool,
}

struct Settings {
    global: bool,
    system: bool,
    local: bool,
    worktree: bool,
    file: Option<OsString>,
    blob: Option<OsString>,
    includes: Option<bool>,
    display: Display,
    value_type: Option<ValueType>,
    action: Option<Action>,
    all: bool,
    regexp: bool,
    value: Option<OsString>,
    url: Option<OsString>,
    fixed: bool,
    comment: Option<OsString>,
    append: bool,
    default: Option<OsString>,
}

impl Settings {
    fn new() -> Self {
        Self {
            global: false,
            system: false,
            local: false,
            worktree: false,
            file: None,
            blob: None,
            includes: None,
            display: Display::new(),
            value_type: None,
            action: None,
            all: false,
            regexp: false,
            value: None,
            url: None,
            fixed: false,
            comment: None,
            append: false,
            default: None,
        }
    }
}

#[derive(Clone, Copy)]
struct Display {
    end_nul: bool,
    omit_values: bool,
    show_origin: bool,
    show_scope: bool,
    show_keys: bool,
    value_type: Option<ValueType>,
    term: u8,
    delim: u8,
    key_delim: u8,
}

impl Display {
    fn new() -> Self {
        Self {
            end_nul: false,
            omit_values: false,
            show_origin: false,
            show_scope: false,
            show_keys: false,
            value_type: None,
            term: b'\n',
            delim: b'=',
            key_delim: b' ',
        }
    }

    fn finish(&mut self) {
        if self.end_nul {
            self.term = 0;
            self.delim = b'\n';
            self.key_delim = b'\n';
        }
    }

    fn finish_list(&mut self) {
        self.show_keys = true;
        if self.end_nul {
            self.finish();
        } else {
            self.term = b'\n';
            self.delim = b' ';
            self.key_delim = b'=';
        }
    }

    fn origin_term(&self) -> u8 {
        if self.end_nul { 0 } else { b'\t' }
    }
}

fn failed(text: Vec<u8>, status: u8) -> Error {
    Error::Failed { message: text, status }
}

fn no_such_section(name: &[u8]) -> Error {
    Error::Fatal(message([&&b"no such section: "[..] as _, &name as _]))
}

fn error_status(what: &str, status: u8) -> Error {
    failed(what.as_bytes().to_vec(), status)
}

fn apply_type(settings: &mut Settings, new_type: ValueType) -> Result<()> {
    if let Some(current) = settings.value_type
        && current != new_type
    {
        return Err(error_status("only one type at a time", 129));
    }
    settings.value_type = Some(new_type);
    settings.display.value_type = Some(new_type);
    Ok(())
}

fn apply_event(settings: &mut Settings, event: &crate::options::Event<Id>) -> Result<()> {
    let on = !event.negated;
    match event.id {
        Id::Global => settings.global = on,
        Id::System => settings.system = on,
        Id::Local => settings.local = on,
        Id::Worktree => settings.worktree = on,
        Id::File => {
            if on {
                settings.file = event.value.clone();
            }
        }
        Id::Blob => {
            if on {
                settings.blob = event.value.clone();
            }
        }
        Id::Includes => settings.includes = Some(on),
        Id::Null => settings.display.end_nul = on,
        Id::NameOnly => settings.display.omit_values = on,
        Id::ShowOrigin => settings.display.show_origin = on,
        Id::ShowScope => settings.display.show_scope = on,
        Id::ShowNames => settings.display.show_keys = on,
        Id::Type => {
            if event.negated {
                settings.value_type = None;
                settings.display.value_type = None;
            } else {
                let value = event.value.as_ref().map(|value| value.as_bytes()).unwrap_or_default();
                let new_type = ValueType::from_name(value).ok_or_else(|| {
                    Error::Fatal(message([
                        &&b"unrecognized --type argument, "[..] as _,
                        &value as _,
                    ]))
                })?;
                apply_type(settings, new_type)?;
            }
        }
        Id::TypeBool => apply_type(settings, ValueType::Bool)?,
        Id::TypeInt => apply_type(settings, ValueType::Int)?,
        Id::TypeBoolOrInt => apply_type(settings, ValueType::BoolOrInt)?,
        Id::TypeBoolOrStr => apply_type(settings, ValueType::BoolOrStr)?,
        Id::TypePath => apply_type(settings, ValueType::Path)?,
        Id::TypeExpiryDate => apply_type(settings, ValueType::ExpiryDate)?,
        Id::List => settings.action = Some(Action::List),
        Id::Get => settings.action = Some(Action::Get),
        Id::GetAll => settings.action = Some(Action::GetAll),
        Id::GetRegexp => settings.action = Some(Action::GetRegexp),
        Id::GetUrlMatch => settings.action = Some(Action::GetUrlMatch),
        Id::ReplaceAll => settings.action = Some(Action::ReplaceAll),
        Id::Add => settings.action = Some(Action::Add),
        Id::Unset => settings.action = Some(Action::Unset),
        Id::UnsetAll => settings.action = Some(Action::UnsetAll),
        Id::RenameSection => settings.action = Some(Action::RenameSection),
        Id::RemoveSection => settings.action = Some(Action::RemoveSection),
        Id::Edit => settings.action = Some(Action::Edit),
        Id::GetColor => settings.action = Some(Action::GetColor),
        Id::GetColorBool => settings.action = Some(Action::GetColorBool),
        Id::All => settings.all = on,
        Id::Regexp => settings.regexp = on,
        Id::Value => settings.value = if on { event.value.clone() } else { None },
        Id::Url => settings.url = if on { event.value.clone() } else { None },
        Id::FixedValue => settings.fixed = on,
        Id::Comment => settings.comment = if on { event.value.clone() } else { None },
        Id::Append => settings.append = on,
        Id::Default => settings.default = if on { event.value.clone() } else { None },
    }
    settings.display.value_type = settings.value_type;
    Ok(())
}

struct Location {
    source: Source,
    write_path: Option<PathBuf>,
    write_display: Vec<u8>,
    is_stdin: bool,
    is_blob: bool,
    source_file_present: bool,
    repo: Option<xgit_core::repository::Repository>,
}

fn relative_present(path: &Path, directory: &Path) -> PathBuf {
    if path.is_absolute() { path.to_path_buf() } else { directory.join(path) }
}

fn build_location(context: &Context<'_>, settings: &mut Settings) -> Result<Location> {
    let environment = &context.environment;
    if settings.file.is_none()
        && let Some(path) = environment.get("GIT_CONFIG")
    {
        settings.file = Some(path.to_owned());
    }
    let selected = usize::from(settings.global)
        + usize::from(settings.system)
        + usize::from(settings.local)
        + usize::from(settings.worktree)
        + usize::from(settings.file.is_some())
        + usize::from(settings.blob.is_some());
    if selected > 1 {
        return Err(error_status("only one config file at a time", 129));
    }
    let repo = context.repository_if_any()?;
    let directory = context.directory()?.to_path_buf();
    if repo.is_none() {
        if settings.local {
            return Err(Error::fatal("--local can only be used inside a git repository"));
        }
        if settings.blob.is_some() {
            return Err(Error::fatal("--blob can only be used inside a git repository"));
        }
        if settings.worktree {
            return Err(Error::fatal("--worktree can only be used inside a git repository"));
        }
    }
    let mut location = Location {
        source: Source::Default,
        write_path: None,
        write_display: Vec::new(),
        is_stdin: false,
        is_blob: false,
        source_file_present: false,
        repo,
    };
    if let Some(file) = settings.file.clone() {
        if file.as_bytes() == b"-" {
            location.source = Source::Stdin;
            location.is_stdin = true;
        } else {
            let path = PathBuf::from(&file);
            let actual = relative_present(&path, &directory);
            location.source = Source::File(path);
            location.write_display = file.as_bytes().to_vec();
            location.write_path = Some(actual);
            location.source_file_present = true;
        }
    } else if settings.global {
        let path = config::global_config_file(environment)?;
        location.write_display = path.as_os_str().as_bytes().to_vec();
        location.write_path = Some(path);
        location.source = Source::Global;
        location.source_file_present = true;
    } else if settings.system {
        let path = config::system_config_path(environment);
        location.write_display = path.as_os_str().as_bytes().to_vec();
        location.write_path = Some(path);
        location.source = Source::System;
        location.source_file_present = true;
    } else if settings.local {
        let repo = location.repo.as_ref().ok_or_else(|| {
            Error::fatal("--local can only be used inside a git repository")
        })?;
        let path = repo.common_dir.join("config");
        location.write_display = path.as_os_str().as_bytes().to_vec();
        location.write_path = Some(path);
        location.source = Source::Local;
        location.source_file_present = true;
    } else if settings.worktree {
        let repo = location.repo.as_ref().ok_or_else(|| {
            Error::fatal("--worktree can only be used inside a git repository")
        })?;
        let path = if repo.format.worktree_config {
            repo.git_dir.join("config.worktree")
        } else if repo.git_dir != repo.common_dir {
            return Err(Error::fatal(
                "--worktree cannot be used with multiple working trees unless the config\n\
                 extension worktreeConfig is enabled. Please read \"CONFIGURATION FILE\"\n\
                 section in \"git help worktree\" for details",
            ));
        } else {
            repo.common_dir.join("config")
        };
        location.write_display = path.as_os_str().as_bytes().to_vec();
        location.write_path = Some(path);
        location.source = Source::Worktree;
        location.source_file_present = true;
    } else if let Some(blob) = &settings.blob {
        location.source = Source::Blob(blob.as_bytes().to_vec());
        location.is_blob = true;
    }
    if settings.includes.is_none() {
        settings.includes = Some(!location.source_file_present);
    }
    Ok(location)
}

fn load_config(context: &Context<'_>, settings: &Settings, location: &Location) -> Result<Config> {
    config::load_source(
        &context.environment,
        location.repo.as_ref(),
        context.directory()?,
        location.source.clone(),
        settings.includes.unwrap_or(true),
    )
}

/// Get operations ignore an explicitly named file that does not exist.
fn load_for_get(
    context: &Context<'_>,
    settings: &Settings,
    location: &Location,
) -> Result<Config> {
    match load_config(context, settings, location) {
        Ok(config) => Ok(config),
        Err(Error::Fatal(text))
            if text.starts_with(b"unable to read config file '")
                && (text.ends_with(b"No such file or directory")
                    || text.ends_with(b"Not a directory")) =>
        {
            Ok(Config::default())
        }
        Err(error) => Err(error),
    }
}

fn check_write(location: &Location) -> Result<()> {
    if !location.source_file_present && location.repo.is_none() {
        return Err(Error::fatal("not in a git directory"));
    }
    if location.is_stdin {
        return Err(Error::fatal("writing to stdin is not supported"));
    }
    if location.is_blob {
        return Err(Error::fatal("writing config blobs is not supported"));
    }
    Ok(())
}

fn write_target(location: &Location, directory: &Path) -> Result<(PathBuf, Vec<u8>)> {
    if let Some(path) = &location.write_path {
        return Ok((path.clone(), location.write_display.clone()));
    }
    let repo = location.repo.as_ref().ok_or_else(|| Error::fatal("not in a git directory"))?;
    let path = repo.common_dir.join("config");
    let _ = directory;
    let mut display = b".git/config".to_vec();
    if repo.git_dir != repo.common_dir {
        display = path.as_os_str().as_bytes().to_vec();
    }
    Ok((path, display))
}

fn origin_prefix(display: &Display, entry: &Entry, out: &mut Vec<u8>) {
    let term = display.origin_term();
    if display.show_scope {
        out.extend_from_slice(entry.scope.name().as_bytes());
        out.push(term);
    }
    if display.show_origin {
        let (kind, name): (&[u8], &[u8]) = match &entry.origin {
            Origin::File { path, .. } => (b"file", path.as_os_str().as_bytes()),
            Origin::Stdin { .. } => (b"standard input", b""),
            Origin::Blob { name, .. } => (b"blob", name),
            Origin::CommandLine => (b"command line", b""),
        };
        out.extend_from_slice(kind);
        out.push(b':');
        if display.end_nul {
            out.extend_from_slice(name);
        } else {
            quote::quote_c_style(name, false, out);
        }
        out.push(term);
    }
}

/// Formats one entry as upstream `format_config`; `None` means the entry is skipped.
fn format_entry(
    environment: &xgit_core::environment::Environment,
    display: &Display,
    entry: &Entry,
    gently: bool,
) -> Result<Option<Vec<u8>>> {
    let mut out = Vec::new();
    origin_prefix(display, entry, &mut out);
    if display.show_keys {
        out.extend_from_slice(&entry.key);
    }
    if display.omit_values {
        out.push(display.term);
        return Ok(Some(out));
    }
    if display.show_keys {
        out.push(display.key_delim);
    }
    if let Some(value_type) = display.value_type {
        match config::format_value(environment, entry, value_type, gently)? {
            Formatted::Value(value) => out.extend_from_slice(&value),
            Formatted::Skip => return Ok(None),
        }
    } else if let Some(value) = &entry.value {
        out.extend_from_slice(value);
    } else if display.show_keys {
        out.pop();
    }
    out.push(display.term);
    Ok(Some(out))
}

fn lock_timeout(context: &Context<'_>) -> Option<Duration> {
    let config = context.config().ok()?;
    let entry = config.entries().iter().rev().find(|entry| entry.key == b"core.configlocktimeout")?;
    let value = entry.value.as_deref()?;
    let millis = config::parse_integer(value)?;
    (millis >= 0).then(|| Duration::from_millis(millis as u64))
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let mut settings = Settings::new();
    let (sub, rest) = match arguments.first().and_then(|word| word.to_str()) {
        Some("list") => (Some(Sub::List), &arguments[1..]),
        Some("get") => (Some(Sub::Get), &arguments[1..]),
        Some("set") => (Some(Sub::Set), &arguments[1..]),
        Some("unset") => (Some(Sub::Unset), &arguments[1..]),
        Some("rename-section") => (Some(Sub::RenameSection), &arguments[1..]),
        Some("remove-section") => (Some(Sub::RemoveSection), &arguments[1..]),
        Some("edit") => (Some(Sub::Edit), &arguments[1..]),
        _ => (None, arguments),
    };
    let parsed = SYNTAX.parse(&context.environment, rest)?;
    for event in &parsed.events {
        apply_event(&mut settings, event)?;
    }
    settings.display.value_type = settings.value_type;
    settings.display.finish();
    let argv = parsed.arguments;
    if let Some(sub) = sub {
        return run_subcommand(context, &mut settings, sub, &argv);
    }
    run_legacy(context, &mut settings, &argv)
}

fn check_argc(argc: usize, min: usize, max: usize) -> Result<()> {
    if argc >= min && argc <= max {
        return Ok(());
    }
    let text = if min == max {
        format!("wrong number of arguments, should be {}", min)
    } else {
        format!("wrong number of arguments, should be from {} to {}", min, max)
    };
    Err(error_status(&text, 129))
}

fn pretty_quote(bytes: &[u8], out: &mut Vec<u8>) {
    if bytes.is_empty() {
        out.extend_from_slice(b"''");
        return;
    }
    let safe = bytes
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || b"+,-./:=@_^".contains(byte));
    if safe {
        out.extend_from_slice(bytes);
    } else {
        quote::shell(bytes, out);
    }
}

fn die_missing_set_value(arg: &[u8]) -> Error {
    let last_dot = arg.iter().rposition(|&byte| byte == b'.');
    let eq = last_dot.and_then(|dot| {
        arg[dot + 1..]
            .iter()
            .position(|&byte| byte == b'=')
            .map(|offset| dot + 1 + offset)
    });
    let mut message_bytes = Vec::new();
    if let Some(eq) = eq {
        let prefix = &arg[..eq];
        if config::canonical_key(prefix).is_ok() {
            message_bytes.extend_from_slice(b"missing value to set to the variable '");
            message_bytes.extend_from_slice(arg);
            message_bytes.extend_from_slice(b"'\nhint: did you mean:\nhint:\nhint: \tgit config set ");
            pretty_quote(prefix, &mut message_bytes);
            message_bytes.push(b' ');
            pretty_quote(&arg[eq + 1..], &mut message_bytes);
            return failed(message_bytes, 129);
        }
    }
    if config::canonical_key(arg).is_ok() {
        message_bytes.extend_from_slice(b"missing value to set to the variable '");
        message_bytes.extend_from_slice(arg);
        message_bytes.push(b'\'');
    } else {
        message_bytes.extend_from_slice(b"missing value to set to a variable with an invalid name '");
        message_bytes.extend_from_slice(arg);
        message_bytes.push(b'\'');
    }
    failed(message_bytes, 129)
}

fn value_pattern<'a>(
    pattern: Option<&'a [u8]>,
    fixed: bool,
) -> Result<config::Pattern<'a>> {
    Ok(match pattern {
        None => config::Pattern::None,
        Some(pattern) if fixed => config::Pattern::Fixed(pattern),
        Some(pattern) => config::Pattern::Regex(pattern),
    })
}

fn print_entries(
    context: &mut Context<'_>,
    config: &Config,
    display: &Display,
    gently: bool,
) -> Result<()> {
    for entry in config.entries() {
        if let Some(formatted) = format_entry(&context.environment, display, entry, gently)? {
            context.write(&formatted)?;
        }
    }
    Ok(())
}

fn run_subcommand(
    context: &mut Context<'_>,
    settings: &mut Settings,
    sub: Sub,
    argv: &[OsString],
) -> Result<u8> {
    match sub {
        Sub::List => {
            check_argc(argv.len(), 0, 0)?;
            if settings.fixed {
                return Err(error_status("unknown option `fixed-value'", 129));
            }
            let location = build_location(context, settings)?;
            settings.display.finish_list();
            let config = load_config(context, settings, &location)?;
            print_entries(context, &config, &settings.display, true)?;
            Ok(0)
        }
        Sub::Get => {
            check_argc(argv.len(), 1, 1)?;
            if settings.fixed && settings.value.is_none() {
                return Err(Error::fatal("--fixed-value only applies with 'value-pattern'"));
            }
            if settings.default.is_some() && (settings.all || settings.url.is_some()) {
                return Err(Error::fatal("--default= cannot be used with --all or --url="));
            }
            if settings.url.is_some()
                && (settings.all || settings.regexp || settings.value.is_some())
            {
                return Err(Error::fatal(
                    "--url= cannot be used with --all, --regexp or --value",
                ));
            }
            let location = build_location(context, settings)?;
            settings.display.finish();
            let key = argv[0].as_bytes();
            if let Some(url) = settings.url.as_ref() {
                let config = load_for_get(context, settings, &location)?;
                return get_urlmatch(context, &config, &settings.display, key, url.as_bytes());
            }
            if settings.value_type == Some(ValueType::Color)
                && key.is_empty()
                && let Some(default) = settings.default.as_ref()
            {
                let parsed = color::parse(default.as_bytes()).ok_or_else(|| {
                    Error::Failed {
                        message: b"unable to parse default color value".to_vec(),
                        status: 1,
                    }
                })?;
                context.write(&parsed)?;
                return Ok(0);
            }
            let config = load_for_get(context, settings, &location)?;
            let value = settings.value.as_ref().map(|value| value.as_bytes());
            let default = settings.default.as_ref().map(|value| value.as_bytes());
            get_value(
                context,
                &config,
                &settings.display,
                key,
                value,
                settings.all,
                settings.regexp,
                settings.fixed,
                default,
            )
        }
        Sub::Set => {
            if argv.len() == 1 {
                return Err(die_missing_set_value(argv[0].as_bytes()));
            }
            check_argc(argv.len(), 2, 2)?;
            if settings.fixed && settings.value.is_none() {
                return Err(Error::fatal("--fixed-value only applies with --value=<pattern>"));
            }
            if settings.append && settings.value.is_some() {
                return Err(Error::fatal("--append cannot be used with --value=<pattern>"));
            }
            let comment = config::prepare_comment(
                settings.comment.as_ref().map(|value| value.as_bytes()),
            )?;
            let location = build_location(context, settings)?;
            check_write(&location)?;
            let key = argv[0].as_bytes();
            let value = config::normalize_value(
                &context.environment,
                key,
                argv[1].as_bytes(),
                settings.value_type,
            )?;
            let pattern = if settings.append {
                config::Pattern::Never
            } else {
                value_pattern(settings.value.as_ref().map(|v| v.as_bytes()), settings.fixed)?
            };
            let change = config::Change {
                key,
                value: Some(&value),
                pattern,
                comment: comment.as_deref(),
                multi_replace: settings.all,
            };
            let (path, display) = write_target(&location, context.directory()?)?;
            config::set_multivar(&path, &display, &change, lock_timeout(context))?;
            Ok(0)
        }
        Sub::Unset => {
            check_argc(argv.len(), 1, 1)?;
            if settings.fixed && settings.value.is_none() {
                return Err(Error::fatal("--fixed-value only applies with 'value-pattern'"));
            }
            let location = build_location(context, settings)?;
            check_write(&location)?;
            let key = argv[0].as_bytes();
            let pattern = value_pattern(settings.value.as_ref().map(|v| v.as_bytes()), settings.fixed)?;
            let change = config::Change {
                key,
                value: None,
                pattern,
                comment: None,
                multi_replace: settings.all,
            };
            let (path, display) = write_target(&location, context.directory()?)?;
            if settings.all || settings.value.is_some() {
                config::set_multivar(&path, &display, &change, lock_timeout(context))?;
            } else {
                let change = config::Change { pattern: config::Pattern::None, ..change };
                config::set_multivar(&path, &display, &change, lock_timeout(context))?;
            }
            Ok(0)
        }
        Sub::RenameSection => {
            check_argc(argv.len(), 2, 2)?;
            if settings.fixed {
                return Err(error_status("unknown option `fixed-value'", 129));
            }
            let location = build_location(context, settings)?;
            check_write(&location)?;
            let (path, display) = write_target(&location, context.directory()?)?;
            let count = config::rename_section(
                &path,
                &display,
                argv[0].as_bytes(),
                Some(argv[1].as_bytes()),
                lock_timeout(context),
            )?;
            if count == 0 {
                return Err(no_such_section(argv[0].as_bytes()));
            }
            Ok(0)
        }
        Sub::RemoveSection => {
            check_argc(argv.len(), 1, 1)?;
            if settings.fixed {
                return Err(error_status("unknown option `fixed-value'", 129));
            }
            let location = build_location(context, settings)?;
            check_write(&location)?;
            let (path, display) = write_target(&location, context.directory()?)?;
            let count = config::rename_section(
                &path,
                &display,
                argv[0].as_bytes(),
                None,
                lock_timeout(context),
            )?;
            if count == 0 {
                return Err(no_such_section(argv[0].as_bytes()));
            }
            Ok(0)
        }
        Sub::Edit => {
            check_argc(argv.len(), 0, 0)?;
            if settings.fixed {
                return Err(error_status("unknown option `fixed-value'", 129));
            }
            let location = build_location(context, settings)?;
            check_write(&location)?;
            show_editor(context, &location)?;
            Ok(0)
        }
    }
}

fn run_legacy(
    context: &mut Context<'_>,
    settings: &mut Settings,
    argv: &[OsString],
) -> Result<u8> {
    let implicit = settings.action.is_none();
    if implicit {
        settings.action = Some(match argv.len() {
            1 => Action::Get,
            2 => Action::Set,
            3 => Action::SetAll,
            _ => return Err(error_status("no action specified", 129)),
        });
        if argv.len() == 1 {
            let arg = argv[0].as_bytes();
            if let Some(dot) = arg.iter().rposition(|&byte| byte == b'.')
                && arg[dot + 1..].contains(&b'=')
            {
                return Err(die_missing_set_value(arg));
            }
        }
    }
    let action = settings.action.unwrap_or(Action::Get);
    if matches!(action, Action::GetColor | Action::GetColorBool) && settings.value_type.is_some() {
        return Err(error_status("--get-color and variable type are incoherent", 129));
    }
    if settings.fixed {
        let allowed = match action {
            Action::Get | Action::GetAll | Action::GetRegexp | Action::Unset | Action::UnsetAll => {
                argv.len() > 1 && !argv[1].is_empty()
            }
            Action::ReplaceAll | Action::SetAll => argv.len() > 2 && !argv[2].is_empty(),
            _ => false,
        };
        if !allowed {
            return Err(error_status("--fixed-value only applies with 'value-pattern'", 129));
        }
    }
    if settings.display.omit_values && !matches!(action, Action::List | Action::GetRegexp) {
        return Err(error_status(
            "--name-only is only applicable to --list or --get-regexp",
            129,
        ));
    }
    if settings.display.show_origin
        && !matches!(action, Action::Get | Action::GetAll | Action::GetRegexp | Action::List)
    {
        return Err(error_status(
            "--show-origin is only applicable to --get, --get-all, --get-regexp, and --list",
            129,
        ));
    }
    if settings.default.is_some() && action != Action::Get {
        return Err(error_status("--default is only applicable to --get", 129));
    }
    if settings.comment.is_some()
        && !matches!(action, Action::Add | Action::Set | Action::ReplaceAll | Action::SetAll)
    {
        return Err(error_status(
            "--comment is only applicable to add/set/replace operations",
            129,
        ));
    }
    let comment = config::prepare_comment(
        settings.comment.as_ref().map(|value| value.as_bytes()),
    )?;
    match action {
        Action::List => {
            check_argc(argv.len(), 0, 0)?;
            let location = build_location(context, settings)?;
            settings.display.finish_list();
            let config = load_config(context, settings, &location)?;
            print_entries(context, &config, &settings.display, true)?;
            Ok(0)
        }
        Action::Edit => {
            let location = build_location(context, settings)?;
            show_editor(context, &location)?;
            Ok(0)
        }
        Action::Set => {
            check_argc(argv.len(), 2, 2)?;
            let location = build_location(context, settings)?;
            check_write(&location)?;
            let key = argv[0].as_bytes();
            let value = config::normalize_value(
                &context.environment,
                key,
                argv[1].as_bytes(),
                settings.value_type,
            )?;
            let change = config::Change {
                key,
                value: Some(&value),
                pattern: config::Pattern::None,
                comment: comment.as_deref(),
                multi_replace: false,
            };
            let (path, display) = write_target(&location, context.directory()?)?;
            config::set_multivar(&path, &display, &change, lock_timeout(context))?;
            Ok(0)
        }
        Action::ReplaceAll | Action::SetAll => {
            check_argc(argv.len(), 2, 3)?;
            let location = build_location(context, settings)?;
            check_write(&location)?;
            let key = argv[0].as_bytes();
            let value = config::normalize_value(
                &context.environment,
                key,
                argv[1].as_bytes(),
                settings.value_type,
            )?;
            let pattern = value_pattern(
                argv.get(2).map(|arg| arg.as_bytes()),
                settings.fixed,
            )?;
            let change = config::Change {
                key,
                value: Some(&value),
                pattern,
                comment: comment.as_deref(),
                multi_replace: action == Action::ReplaceAll,
            };
            let (path, display) = write_target(&location, context.directory()?)?;
            config::set_multivar(&path, &display, &change, lock_timeout(context))?;
            Ok(0)
        }
        Action::Add => {
            check_argc(argv.len(), 2, 2)?;
            let location = build_location(context, settings)?;
            check_write(&location)?;
            let key = argv[0].as_bytes();
            let value = config::normalize_value(
                &context.environment,
                key,
                argv[1].as_bytes(),
                settings.value_type,
            )?;
            let change = config::Change {
                key,
                value: Some(&value),
                pattern: config::Pattern::Never,
                comment: comment.as_deref(),
                multi_replace: false,
            };
            let (path, display) = write_target(&location, context.directory()?)?;
            config::set_multivar(&path, &display, &change, lock_timeout(context))?;
            Ok(0)
        }
        Action::Get | Action::GetAll | Action::GetRegexp => {
            check_argc(argv.len(), 1, 2)?;
            if action == Action::GetRegexp {
                settings.display.show_keys = true;
            }
            let location = build_location(context, settings)?;
            let config = load_for_get(context, settings, &location)?;
            let pattern = argv.get(1).map(|arg| arg.as_bytes());
            let default = if action == Action::Get {
                settings.default.as_ref().map(|value| value.as_bytes())
            } else {
                None
            };
            get_value(
                context,
                &config,
                &settings.display,
                argv[0].as_bytes(),
                pattern,
                matches!(action, Action::GetAll | Action::GetRegexp),
                action == Action::GetRegexp,
                settings.fixed,
                default,
            )
        }
        Action::GetUrlMatch => {
            check_argc(argv.len(), 2, 2)?;
            let location = build_location(context, settings)?;
            let config = load_for_get(context, settings, &location)?;
            get_urlmatch(
                context,
                &config,
                &settings.display,
                argv[0].as_bytes(),
                argv[1].as_bytes(),
            )
        }
        Action::Unset => {
            check_argc(argv.len(), 1, 2)?;
            let location = build_location(context, settings)?;
            check_write(&location)?;
            let key = argv[0].as_bytes();
            let (path, display) = write_target(&location, context.directory()?)?;
            if let Some(pattern) = argv.get(1) {
                let change = config::Change {
                    key,
                    value: None,
                    pattern: value_pattern(Some(pattern.as_bytes()), settings.fixed)?,
                    comment: None,
                    multi_replace: false,
                };
                config::set_multivar(&path, &display, &change, lock_timeout(context))?;
            } else {
                let change = config::Change {
                    key,
                    value: None,
                    pattern: config::Pattern::None,
                    comment: None,
                    multi_replace: false,
                };
                config::set_multivar(&path, &display, &change, lock_timeout(context))?;
            }
            Ok(0)
        }
        Action::UnsetAll => {
            check_argc(argv.len(), 1, 2)?;
            let location = build_location(context, settings)?;
            check_write(&location)?;
            let change = config::Change {
                key: argv[0].as_bytes(),
                value: None,
                pattern: value_pattern(
                    argv.get(1).map(|arg| arg.as_bytes()),
                    settings.fixed,
                )?,
                comment: None,
                multi_replace: true,
            };
            let (path, display) = write_target(&location, context.directory()?)?;
            config::set_multivar(&path, &display, &change, lock_timeout(context))?;
            Ok(0)
        }
        Action::RenameSection => {
            check_argc(argv.len(), 2, 2)?;
            let location = build_location(context, settings)?;
            check_write(&location)?;
            let (path, display) = write_target(&location, context.directory()?)?;
            let count = config::rename_section(
                &path,
                &display,
                argv[0].as_bytes(),
                Some(argv[1].as_bytes()),
                lock_timeout(context),
            )?;
            if count == 0 {
                return Err(no_such_section(argv[0].as_bytes()));
            }
            Ok(0)
        }
        Action::RemoveSection => {
            check_argc(argv.len(), 1, 1)?;
            let location = build_location(context, settings)?;
            check_write(&location)?;
            let (path, display) = write_target(&location, context.directory()?)?;
            let count = config::rename_section(
                &path,
                &display,
                argv[0].as_bytes(),
                None,
                lock_timeout(context),
            )?;
            if count == 0 {
                return Err(no_such_section(argv[0].as_bytes()));
            }
            Ok(0)
        }
        Action::GetColor => {
            check_argc(argv.len(), 1, 2)?;
            let location = build_location(context, settings)?;
            let config = load_for_get(context, settings, &location)?;
            get_color(
                context,
                &config,
                argv[0].as_bytes(),
                argv.get(1).map(|arg| arg.as_bytes()),
            )
        }
        Action::GetColorBool => {
            check_argc(argv.len(), 1, 2)?;
            let location = build_location(context, settings)?;
            let config = load_for_get(context, settings, &location)?;
            get_color_bool(
                context,
                &config,
                argv[0].as_bytes(),
                argv.get(1).map(|arg| arg.as_bytes()),
            )
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn get_value(
    context: &mut Context<'_>,
    config: &Config,
    display: &Display,
    key_arg: &[u8],
    value_pattern: Option<&[u8]>,
    all: bool,
    regexp: bool,
    fixed: bool,
    default: Option<&[u8]>,
) -> Result<u8> {
    let key_regex = if regexp {
        let mut lowered = key_arg.to_vec();
        let first = key_arg.iter().position(|&byte| byte == b'.').unwrap_or(key_arg.len());
        for byte in &mut lowered[..first] {
            *byte = byte.to_ascii_lowercase();
        }
        if let Some(last) = key_arg.iter().rposition(|&byte| byte == b'.') {
            for byte in &mut lowered[last + 1..] {
                *byte = byte.to_ascii_lowercase();
            }
        }
        let regex = Regex::compile(&lowered, RegexSyntax::Extended, false, false).map_err(|_| {
            failed(
                message([&&b"invalid key pattern: "[..] as _, &key_arg as _]),
                6,
            )
        })?;
        Some(regex)
    } else {
        let canonical = match config::canonical_key(key_arg) {
            Ok(canonical) => canonical,
            Err(_) => return Ok(1),
        };
        return get_value_exact(
            context,
            config,
            display,
            &canonical,
            key_arg,
            value_pattern,
            all,
            regexp,
            false,
            fixed,
            default,
            None,
        );
    };
    get_value_exact(
        context,
        config,
        display,
        &[],
        key_arg,
        value_pattern,
        all,
        regexp,
        true,
        fixed,
        default,
        key_regex.as_ref(),
    )
}

#[allow(clippy::too_many_arguments)]
fn get_value_exact(
    context: &mut Context<'_>,
    config: &Config,
    display: &Display,
    canonical: &[u8],
    key_arg: &[u8],
    value_pattern: Option<&[u8]>,
    all: bool,
    _regexp: bool,
    use_key_regex: bool,
    fixed: bool,
    default: Option<&[u8]>,
    key_regex: Option<&Regex>,
) -> Result<u8> {
    let value_regex = match value_pattern {
        None => None,
        Some(_) if fixed => None,
        Some(pattern) => {
            let (negate, text) = match pattern.strip_prefix(b"!") {
                Some(rest) => (true, rest),
                None => (false, pattern),
            };
            let regex =
                Regex::compile(text, RegexSyntax::Extended, false, false).map_err(|_| {
                    failed(message([&&b"invalid pattern: "[..] as _, &text as _]), 6)
                })?;
            Some((negate, regex))
        }
    };
    let mut values = Vec::new();
    for entry in config.entries() {
        if use_key_regex {
            if !key_regex.is_some_and(|regex| regex.is_match(&entry.key)) {
                continue;
            }
        } else if entry.key != canonical {
            continue;
        }
        let value = entry.value.as_deref().unwrap_or(b"");
        if fixed
            && let Some(pattern) = value_pattern
            && value != pattern
        {
            continue;
        }
        if let Some((negate, regex)) = &value_regex {
            let matched = regex.is_match(value);
            if *negate {
                if matched {
                    continue;
                }
            } else if !matched {
                continue;
            }
        }
        if let Some(formatted) = format_entry(&context.environment, display, entry, false)? {
            values.push(formatted);
        }
    }
    if values.is_empty()
        && let Some(default) = default
    {
        let entry = Entry {
            key: key_arg.to_vec(),
            value: Some(default.to_vec()),
            scope: Scope::Command,
            origin: Origin::CommandLine,
        };
        let formatted = format_entry(&context.environment, display, &entry, false)
            .map_err(|error| match error {
                Error::Failed { .. } => Error::Fatal(message([
                    &&b"failed to format default config value: "[..] as _,
                    &default as _,
                ])),
                other => other,
            })?;
        if let Some(formatted) = formatted {
            values.push(formatted);
        }
    }
    if values.is_empty() {
        return Ok(1);
    }
    if all {
        for value in values {
            context.write(&value)?;
        }
    } else if let Some(value) = values.last() {
        context.write(value)?;
    }
    Ok(0)
}

fn get_urlmatch(
    context: &mut Context<'_>,
    config: &Config,
    display: &Display,
    section_arg: &[u8],
    url_arg: &[u8],
) -> Result<u8> {
    let target = url::url_normalize(url_arg)
        .map_err(|error| Error::Fatal(error.as_bytes().to_vec()))?;
    let mut section = section_arg.to_vec();
    section.make_ascii_lowercase();
    let (section, key_filter) = match section.iter().position(|&byte| byte == b'.') {
        Some(dot) => (&section[..dot], Some(&section[dot + 1..])),
        None => (&section[..], None),
    };
    struct Winner {
        score: UrlMatchItem,
        entry: Entry,
    }
    let mut winners: BTreeMap<Vec<u8>, Winner> = BTreeMap::new();
    for entry in config.entries() {
        if entry.key.len() <= section.len() + 1
            || !entry.key.starts_with(section)
            || entry.key[section.len()] != b'.'
        {
            continue;
        }
        let rest = &entry.key[section.len() + 1..];
        let (key, score) = match rest.iter().rposition(|&byte| byte == b'.') {
            Some(dot) => {
                let config_url = &rest[..dot];
                let Ok(pattern) = url::url_normalize_pattern(config_url) else {
                    continue;
                };
                let Some(score) = url::match_urls(&target, &pattern) else {
                    continue;
                };
                (&rest[dot + 1..], score)
            }
            None => (rest, UrlMatchItem::default()),
        };
        if let Some(filter) = key_filter
            && key != filter
        {
            continue;
        }
        let mut synth = section.to_vec();
        synth.push(b'.');
        synth.extend_from_slice(key);
        let replace = match winners.get(&synth) {
            Some(existing) => {
                url::compare_matches(&score, &existing.score) != std::cmp::Ordering::Less
            }
            None => true,
        };
        if replace {
            let mut entry = entry.clone();
            entry.key = synth.clone();
            winners.insert(synth, Winner { score, entry });
        }
    }
    if winners.is_empty() {
        return Ok(1);
    }
    let mut show = *display;
    show.show_keys = key_filter.is_none();
    for winner in winners.values() {
        if let Some(formatted) = format_entry(&context.environment, &show, &winner.entry, false)? {
            context.write(&formatted)?;
        }
    }
    Ok(0)
}

fn get_color(
    context: &mut Context<'_>,
    config: &Config,
    slot: &[u8],
    default: Option<&[u8]>,
) -> Result<u8> {
    let mut parsed: Vec<u8> = Vec::new();
    let mut found = false;
    for entry in config.entries() {
        if entry.key != slot {
            continue;
        }
        let Some(value) = entry.value.as_deref() else {
            return Err(Error::Failed {
                message: message([&&b"missing value for '"[..] as _, &slot as _, &&b"'"[..] as _]),
                status: 1,
            });
        };
        let Some(rendered) = color::parse(value) else {
            return Err(Error::Failed {
                message: message([&&b"invalid color value: "[..] as _, &value as _]),
                status: 1,
            });
        };
        parsed = rendered;
        found = true;
    }
    if !found
        && let Some(default) = default
    {
        let Some(rendered) = color::parse(default) else {
            return Err(Error::Failed {
                message: b"unable to parse default color value".to_vec(),
                status: 1,
            });
        };
        parsed = rendered;
    }
    context.write(&parsed)?;
    Ok(0)
}

fn get_color_bool(
    context: &mut Context<'_>,
    config: &Config,
    slot: &[u8],
    tty_arg: Option<&[u8]>,
) -> Result<u8> {
    let mut found = color::ColorBool::Unknown;
    let mut diff = color::ColorBool::Unknown;
    let mut ui = color::ColorBool::Unknown;
    for entry in config.entries() {
        let value = entry.value.as_deref();
        if entry.key == slot {
            found = color::color_bool(Some(&entry.key), value)?;
        } else if entry.key == b"diff.color" {
            diff = color::color_bool(Some(&entry.key), value)?;
        } else if entry.key == b"color.ui" {
            ui = color::color_bool(Some(&entry.key), value)?;
        }
    }
    if found == color::ColorBool::Unknown {
        if slot == b"color.diff" {
            found = diff;
        }
        if found == color::ColorBool::Unknown {
            found = ui;
        }
    }
    if found == color::ColorBool::Unknown {
        found = color::ColorBool::Auto;
    }
    let explicit = match tty_arg {
        Some(value) => Some(config::parse_bool(value).ok_or_else(|| {
            Error::Fatal(message([
                &&b"bad boolean config value '"[..] as _,
                &value as _,
                &&b"' for 'command line'"[..] as _,
            ]))
        })?),
        None => None,
    };
    let term_dumb = context
        .environment
        .get("TERM")
        .is_none_or(|term| term == OsStr::new("dumb"));
    let tty = match explicit {
        Some(value) => value,
        None => is_stdout_tty(),
    };
    let result = match found {
        color::ColorBool::Always => true,
        color::ColorBool::Never => false,
        color::ColorBool::Auto => tty && !term_dumb,
        color::ColorBool::Unknown => false,
    };
    if tty_arg.is_some() {
        context.write(if result { b"true\n" } else { b"false\n" })?;
        Ok(0)
    } else {
        Ok(if result { 0 } else { 1 })
    }
}

fn is_stdout_tty() -> bool {
    std::io::stdout().is_terminal()
}

fn show_editor(context: &mut Context<'_>, location: &Location) -> Result<()> {
    if !location.source_file_present && location.repo.is_none() {
        return Err(Error::fatal("not in a git directory"));
    }
    if location.is_stdin {
        return Err(Error::fatal("editing stdin is not supported"));
    }
    if location.is_blob {
        return Err(Error::fatal("editing blobs is not supported"));
    }
    let path = match &location.write_path {
        Some(path) => path.clone(),
        None => {
            let repo = location
                .repo
                .as_ref()
                .ok_or_else(|| Error::fatal("not in a git directory"))?;
            repo.common_dir.join("config")
        }
    };
    let config = context.config()?;
    let editor_command = editor::command(&context.environment, &config)?.ok_or_else(|| {
        Error::fatal("Terminal is dumb, but EDITOR unset")
    })?;
    let mut shell = editor_command;
    shell.push(b' ');
    quote::shell(path.as_os_str().as_bytes(), &mut shell);
    let status = Command::new("/bin/sh")
        .arg("-c")
        .arg(OsString::from_vec(shell))
        .status()
        .map_err(|error| Error::fatal(format!("unable to start editor: {error}")))?;
    if !status.success() {
        return Err(Error::Failed {
            message: b"editor failed".to_vec(),
            status: 1,
        });
    }
    Ok(())
}


