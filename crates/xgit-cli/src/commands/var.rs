//! `git var`: print Git logical variables and optionally the configuration.
//!
//! Behavior follows upstream `builtin/var.c`.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use xgit_core::config::{
    Config, global_config_paths, normalize_path, system_config_path, xdg_config_home,
};
use xgit_core::environment::Environment;
use xgit_core::error::message;
use xgit_core::ident::{self, IdentSettings, Role};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Id {
    List,
    Nul,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git var [-z] -l", "git var [-z] <variable>..."],
    options: &[
        Opt::new(Id::List, "l", "", "list all variables"),
        Opt::new(Id::Nul, "z", "", "terminate entries with NUL"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: true, keep_unknown: false },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Variable {
    CommitterIdent,
    CommitterName,
    CommitterEmail,
    CommitterDate,
    AuthorIdent,
    AuthorName,
    AuthorEmail,
    AuthorDate,
    Editor,
    SequenceEditor,
    Pager,
    DefaultBranch,
    ShellPath,
    AttrSystem,
    AttrGlobal,
    ConfigSystem,
    ConfigGlobal,
    CommentString,
    Hostname,
}

const VARIABLES: [Variable; 19] = [
    Variable::CommitterIdent,
    Variable::CommitterName,
    Variable::CommitterEmail,
    Variable::CommitterDate,
    Variable::AuthorIdent,
    Variable::AuthorName,
    Variable::AuthorEmail,
    Variable::AuthorDate,
    Variable::Editor,
    Variable::SequenceEditor,
    Variable::Pager,
    Variable::DefaultBranch,
    Variable::ShellPath,
    Variable::AttrSystem,
    Variable::AttrGlobal,
    Variable::ConfigSystem,
    Variable::ConfigGlobal,
    Variable::CommentString,
    Variable::Hostname,
];

impl Variable {
    fn from_name(name: &[u8]) -> Option<Self> {
        let variable = match name {
            b"GIT_COMMITTER_IDENT" => Self::CommitterIdent,
            b"GIT_COMMITTER_NAME" => Self::CommitterName,
            b"GIT_COMMITTER_EMAIL" => Self::CommitterEmail,
            b"GIT_COMMITTER_DATE" => Self::CommitterDate,
            b"GIT_AUTHOR_IDENT" => Self::AuthorIdent,
            b"GIT_AUTHOR_NAME" => Self::AuthorName,
            b"GIT_AUTHOR_EMAIL" => Self::AuthorEmail,
            b"GIT_AUTHOR_DATE" => Self::AuthorDate,
            b"GIT_EDITOR" => Self::Editor,
            b"GIT_SEQUENCE_EDITOR" => Self::SequenceEditor,
            b"GIT_PAGER" => Self::Pager,
            b"GIT_DEFAULT_BRANCH" => Self::DefaultBranch,
            b"GIT_SHELL_PATH" => Self::ShellPath,
            b"GIT_ATTR_SYSTEM" => Self::AttrSystem,
            b"GIT_ATTR_GLOBAL" => Self::AttrGlobal,
            b"GIT_CONFIG_SYSTEM" => Self::ConfigSystem,
            b"GIT_CONFIG_GLOBAL" => Self::ConfigGlobal,
            b"GIT_COMMENT_STRING" => Self::CommentString,
            b"GIT_HOSTNAME" => Self::Hostname,
            _ => return None,
        };
        Some(variable)
    }

    fn name(self) -> &'static [u8] {
        match self {
            Self::CommitterIdent => b"GIT_COMMITTER_IDENT",
            Self::CommitterName => b"GIT_COMMITTER_NAME",
            Self::CommitterEmail => b"GIT_COMMITTER_EMAIL",
            Self::CommitterDate => b"GIT_COMMITTER_DATE",
            Self::AuthorIdent => b"GIT_AUTHOR_IDENT",
            Self::AuthorName => b"GIT_AUTHOR_NAME",
            Self::AuthorEmail => b"GIT_AUTHOR_EMAIL",
            Self::AuthorDate => b"GIT_AUTHOR_DATE",
            Self::Editor => b"GIT_EDITOR",
            Self::SequenceEditor => b"GIT_SEQUENCE_EDITOR",
            Self::Pager => b"GIT_PAGER",
            Self::DefaultBranch => b"GIT_DEFAULT_BRANCH",
            Self::ShellPath => b"GIT_SHELL_PATH",
            Self::AttrSystem => b"GIT_ATTR_SYSTEM",
            Self::AttrGlobal => b"GIT_ATTR_GLOBAL",
            Self::ConfigSystem => b"GIT_CONFIG_SYSTEM",
            Self::ConfigGlobal => b"GIT_CONFIG_GLOBAL",
            Self::CommentString => b"GIT_COMMENT_STRING",
            Self::Hostname => b"GIT_HOSTNAME",
        }
    }
}

enum Value {
    One(Vec<u8>),
    Multi(Vec<Vec<u8>>),
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut list = false;
    let mut nul = false;
    for event in &parsed.events {
        match event.id {
            Id::List => list = !event.negated,
            Id::Nul => nul = !event.negated,
        }
    }
    let names = &parsed.arguments;
    if list {
        if !names.is_empty() {
            return Err(SYNTAX.misuse(None));
        }
    } else if names.is_empty() {
        return Err(SYNTAX.misuse(None));
    }

    let config = context.config()?;
    let delimiter = if nul { b'\n' } else { b'=' };
    let terminator = if nul { 0 } else { b'\n' };

    if list {
        for entry in config.entries() {
            context.write(&entry.key)?;
            if let Some(value) = &entry.value {
                context.write(&[delimiter])?;
                context.write(value)?;
            }
            context.write(&[terminator])?;
        }
        let settings = prepare_config(&config)?;
        for variable in VARIABLES {
            match read_variable(&context.environment, &config, &settings, variable, false)? {
                None => {}
                Some(Value::One(value)) => {
                    write_entry(context, Some(variable.name()), &value, delimiter, terminator)?;
                }
                Some(Value::Multi(values)) => {
                    for value in values {
                        write_entry(context, Some(variable.name()), &value, delimiter, terminator)?;
                    }
                }
            }
        }
        return Ok(0);
    }

    let settings = prepare_config(&config)?;
    for name in names {
        let Some(variable) = Variable::from_name(name.as_bytes()) else {
            return Err(SYNTAX.misuse(None));
        };
        let value = read_variable(&context.environment, &config, &settings, variable, true)?;
        match value {
            None => {
                if names.len() == 1 {
                    return Ok(1);
                }
            }
            Some(Value::One(value)) => {
                let prefix = (names.len() > 1).then(|| variable.name());
                write_entry(context, prefix, &value, delimiter, terminator)?;
            }
            Some(Value::Multi(values)) => {
                if names.len() == 1 && values.is_empty() {
                    return Ok(1);
                }
                let prefix = (names.len() > 1).then(|| variable.name());
                for value in values {
                    write_entry(context, prefix, &value, delimiter, terminator)?;
                }
            }
        }
    }
    Ok(0)
}

fn write_entry(
    context: &mut Context<'_>,
    prefix: Option<&[u8]>,
    value: &[u8],
    delimiter: u8,
    terminator: u8,
) -> Result<()> {
    if let Some(prefix) = prefix {
        context.write(prefix)?;
        context.write(&[delimiter])?;
    }
    context.write(value)?;
    context.write(&[terminator])?;
    Ok(())
}

fn prepare_config(config: &Config) -> Result<IdentSettings> {
    let settings = IdentSettings::from_config(config)?;
    let _ = comment_marker(config)?;
    for entry in config.entries() {
        if entry.key.as_slice() == b"core.editor" {
            entry.string()?;
        }
    }
    Ok(settings)
}

fn read_variable(
    environment: &Environment,
    config: &Config,
    settings: &IdentSettings,
    variable: Variable,
    strict: bool,
) -> Result<Option<Value>> {
    let flags = if strict { ident::IDENT_STRICT } else { 0 };
    let value = match variable {
        Variable::CommitterIdent
        | Variable::CommitterName
        | Variable::CommitterEmail
        | Variable::CommitterDate => ident_value(
            environment,
            settings,
            Role::Committer,
            variable,
            flags,
        )?,
        Variable::AuthorIdent
        | Variable::AuthorName
        | Variable::AuthorEmail
        | Variable::AuthorDate => ident_value(environment, settings, Role::Author, variable, flags)?,
        Variable::Editor => git_editor(environment, config)?.map(Value::One),
        Variable::SequenceEditor => git_sequence_editor(environment, config)?.map(Value::One),
        Variable::Pager => {
            let pager = git_pager(environment, config)?;
            Some(Value::One(pager.unwrap_or_else(|| b"cat".to_vec())))
        }
        Variable::DefaultBranch => Some(Value::One(default_branch(environment, config)?)),
        Variable::ShellPath => Some(Value::One(b"/bin/sh".to_vec())),
        Variable::AttrSystem => {
            if environment.flag("GIT_ATTR_NOSYSTEM", false)? {
                None
            } else {
                Some(Value::One(path_bytes(&normalize_path(Path::new("/etc/gitattributes")))))
            }
        }
        Variable::AttrGlobal => xdg_config_home(environment, b"attributes")
            .map(|path| Value::One(path_bytes(&path))),
        Variable::ConfigSystem => {
            if environment.flag("GIT_CONFIG_NOSYSTEM", false)? {
                None
            } else {
                Some(Value::One(path_bytes(&system_config_path(environment))))
            }
        }
        Variable::ConfigGlobal => {
            let paths = global_config_paths(environment)
                .iter()
                .map(|path| path_bytes(path))
                .collect();
            Some(Value::Multi(paths))
        }
        Variable::CommentString => Some(Value::One(comment_marker(config)?)),
        Variable::Hostname => ident::hostname().map(Value::One),
    };
    Ok(value)
}

fn path_bytes(path: &Path) -> Vec<u8> {
    path.as_os_str().as_bytes().to_vec()
}

fn ident_value(
    environment: &Environment,
    settings: &IdentSettings,
    role: Role,
    variable: Variable,
    flags: u32,
) -> Result<Option<Value>> {
    let ident = match role {
        Role::Author => ident::author_info(environment, settings, flags)?,
        Role::Committer => ident::committer_info(environment, settings, flags)?,
    };
    let part = match variable {
        Variable::AuthorIdent | Variable::CommitterIdent => return Ok(Some(Value::One(ident))),
        Variable::AuthorName | Variable::CommitterName => 0,
        Variable::AuthorEmail | Variable::CommitterEmail => 1,
        _ => 2,
    };
    let Some(split) = ident::split_ident_line(&ident) else {
        return Ok(None);
    };
    let value = match part {
        0 => Some(split.name.to_vec()),
        1 => Some(split.mail.to_vec()),
        _ => split.date_time.map(|bytes| bytes.to_vec()),
    };
    Ok(value.map(Value::One))
}

fn is_terminal_dumb(environment: &Environment) -> bool {
    match environment.get("TERM") {
        None => true,
        Some(term) => term.as_bytes() == b"dumb",
    }
}

fn config_string(config: &Config, key: &str) -> Result<Option<Vec<u8>>> {
    match config.get(key) {
        None => Ok(None),
        Some(entry) => Ok(Some(entry.string()?.to_vec())),
    }
}

fn git_editor(environment: &Environment, config: &Config) -> Result<Option<Vec<u8>>> {
    if let Some(editor) = environment.get("GIT_EDITOR") {
        return Ok(Some(editor.as_bytes().to_vec()));
    }
    if let Some(editor) = config_string(config, "core.editor")? {
        return Ok(Some(editor));
    }
    let dumb = is_terminal_dumb(environment);
    if !dumb
        && let Some(visual) = environment.get("VISUAL")
    {
        return Ok(Some(visual.as_bytes().to_vec()));
    }
    if let Some(editor) = environment.get("EDITOR") {
        return Ok(Some(editor.as_bytes().to_vec()));
    }
    if dumb {
        return Ok(None);
    }
    Ok(Some(b"vi".to_vec()))
}

fn git_sequence_editor(environment: &Environment, config: &Config) -> Result<Option<Vec<u8>>> {
    if let Some(editor) = environment.get("GIT_SEQUENCE_EDITOR") {
        return Ok(Some(editor.as_bytes().to_vec()));
    }
    if let Some(editor) = config_string(config, "sequence.editor")? {
        return Ok(Some(editor));
    }
    git_editor(environment, config)
}

fn git_pager(environment: &Environment, config: &Config) -> Result<Option<Vec<u8>>> {
    let pager = if let Some(pager) = environment.get("GIT_PAGER") {
        pager.as_bytes().to_vec()
    } else if let Some(pager) = config_string(config, "core.pager")? {
        pager
    } else if let Some(pager) = environment.get("PAGER") {
        pager.as_bytes().to_vec()
    } else {
        b"less".to_vec()
    };
    if pager.is_empty() || pager == b"cat" {
        Ok(None)
    } else {
        Ok(Some(pager))
    }
}

fn default_branch(environment: &Environment, config: &Config) -> Result<Vec<u8>> {
    if let Some(name) = environment
        .get("GIT_TEST_DEFAULT_INITIAL_BRANCH_NAME")
        .filter(|value| !value.is_empty())
    {
        return Ok(name.as_bytes().to_vec());
    }
    let name = match config.get("init.defaultbranch") {
        Some(entry) => entry.string().map_err(|_| Error::fatal("could not retrieve `init.defaultBranch`"))?.to_vec(),
        None => b"master".to_vec(),
    };
    let mut full = b"refs/heads/".to_vec();
    full.extend_from_slice(&name);
    if !check_refname_format(&full) {
        return Err(Error::Fatal(message([
            &"invalid branch name: init.defaultBranch = " as _,
            &name as _,
        ])));
    }
    Ok(name)
}

fn comment_marker(config: &Config) -> Result<Vec<u8>> {
    let mut marker = b"#".to_vec();
    for entry in config.entries().iter().filter(|entry| {
        matches!(entry.key.as_slice(), b"core.commentchar" | b"core.commentstring")
    }) {
        let value = entry.string()?;
        let name = String::from_utf8_lossy(&entry.key);
        if value.eq_ignore_ascii_case(b"auto") {
            marker = b"#".to_vec();
        } else if value.is_empty() {
            return Err(Error::fatal(format!("{name} must have at least one character")));
        } else if value.contains(&b'\n') {
            return Err(Error::fatal(format!("{name} cannot contain newline")));
        } else {
            marker = value.to_vec();
        }
    }
    Ok(marker)
}

/// Upstream `check_refname_format(name, 0)`.
fn check_refname_format(name: &[u8]) -> bool {
    if name == b"@" {
        return false;
    }
    let mut position = 0;
    let mut components = 0;
    loop {
        let rest = &name[position..];
        let mut last = 0u8;
        let mut length = 0;
        loop {
            let byte = rest.get(length).copied().unwrap_or(0);
            match disposition(byte) {
                1 => break,
                2 => {
                    if last == b'.' {
                        return false;
                    }
                }
                3 => {
                    if last == b'@' {
                        return false;
                    }
                }
                4 | 5 => return false,
                _ => {}
            }
            last = byte;
            length += 1;
        }
        if length == 0 {
            return false;
        }
        if rest[0] == b'.' {
            return false;
        }
        if length >= 5 && &rest[length - 5..length] == b".lock" {
            return false;
        }
        components += 1;
        if rest.get(length) != Some(&b'/') {
            if rest[length - 1] == b'.' {
                return false;
            }
            break;
        }
        position += length + 1;
    }
    components >= 2
}

fn disposition(byte: u8) -> u8 {
    match byte {
        0 | b'/' => 1,
        b'.' => 2,
        b'{' => 3,
        0x01..=0x20 | 0x7f => 4,
        b':' | b'?' | b'[' | b'\\' | b'^' | b'~' => 4,
        b'*' => 5,
        _ => 0,
    }
}
