//! The option tables of `git config` and what they set.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::config::ValueType;
use xgit_core::environment::Environment;
use xgit_core::error::message;
use xgit_core::{Error, Result};

use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Id {
    Heading,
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
    TypeFlag(ValueType),
    Action(Action),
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

/// What `git config` does without a subcommand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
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
    List,
    Edit,
    GetColor,
    GetColorBool,
    /// `git config <name> <value>`.
    Set,
    /// `git config <name> <value> <value-pattern>`.
    SetMatching,
}

type Rows = &'static [Opt<Id>];

const LOCATION: Rows = &[
    Opt::group(Id::Heading, "Config file location"),
    Opt::new(Id::Global, "", "global", "use global config file"),
    Opt::new(Id::System, "", "system", "use system config file"),
    Opt::new(Id::Local, "", "local", "use repository config file"),
    Opt::new(Id::Worktree, "", "worktree", "use per-worktree config file"),
    Opt::new(Id::File, "f", "file", "use given config file").takes("file"),
    Opt::new(Id::Blob, "", "blob", "read config from given blob object").takes("blob-id"),
];

const ACTIONS: Rows = &[
    Opt::group(Id::Heading, "Action"),
    Opt::new(Id::Action(Action::Get), "", "get", "get value: name [<value-pattern>]").mode(),
    Opt::new(Id::Action(Action::GetAll), "", "get-all", "get all values: key [<value-pattern>]").mode(),
    Opt::new(Id::Action(Action::GetRegexp), "", "get-regexp", "get values for regexp: name-regex [<value-pattern>]").mode(),
    Opt::new(Id::Action(Action::GetUrlMatch), "", "get-urlmatch", "get value specific for the URL: section[.var] URL").mode(),
    Opt::new(Id::Action(Action::ReplaceAll), "", "replace-all", "replace all matching variables: name value [<value-pattern>]").mode(),
    Opt::new(Id::Action(Action::Add), "", "add", "add a new variable: name value").mode(),
    Opt::new(Id::Action(Action::Unset), "", "unset", "remove a variable: name [<value-pattern>]").mode(),
    Opt::new(Id::Action(Action::UnsetAll), "", "unset-all", "remove all matches: name [<value-pattern>]").mode(),
    Opt::new(Id::Action(Action::RenameSection), "", "rename-section", "rename section: old-name new-name").mode(),
    Opt::new(Id::Action(Action::RemoveSection), "", "remove-section", "remove a section: name").mode(),
    Opt::new(Id::Action(Action::List), "l", "list", "list all").mode(),
    Opt::new(Id::Action(Action::Edit), "e", "edit", "open an editor").mode(),
    Opt::new(Id::Action(Action::GetColor), "", "get-color", "find the color configured: slot [<default>]").mode(),
    Opt::new(Id::Action(Action::GetColorBool), "", "get-colorbool", "find the color setting: slot [<stdout-is-tty>]").mode(),
];

const DISPLAY: Rows = &[
    Opt::group(Id::Heading, "Display options"),
    Opt::new(Id::Null, "z", "null", "terminate values with NUL byte"),
    Opt::new(Id::NameOnly, "", "name-only", "show variable names only"),
    Opt::new(Id::ShowOrigin, "", "show-origin", "show origin of config (file, standard input, blob, command line)"),
    Opt::new(Id::ShowScope, "", "show-scope", "show scope of config (worktree, local, global, system, command)"),
    Opt::new(Id::ShowNames, "", "show-names", "show config keys in addition to their values"),
];

const TYPES: Rows = &[
    Opt::group(Id::Heading, "Type"),
    Opt::new(Id::Type, "t", "type", "value is given this type").takes("type"),
    Opt::new(Id::TypeFlag(ValueType::Bool), "", "bool", "value is \"true\" or \"false\"").no_negation(),
    Opt::new(Id::TypeFlag(ValueType::Int), "", "int", "value is decimal number").no_negation(),
    Opt::new(Id::TypeFlag(ValueType::BoolOrInt), "", "bool-or-int", "value is --bool or --int").no_negation(),
    Opt::new(Id::TypeFlag(ValueType::BoolOrStr), "", "bool-or-str", "value is --bool or string").no_negation(),
    Opt::new(Id::TypeFlag(ValueType::Path), "", "path", "value is a path (file or directory name)").no_negation(),
    Opt::new(Id::TypeFlag(ValueType::ExpiryDate), "", "expiry-date", "value is an expiry date").no_negation(),
];

const FILTER: Rows = &[Opt::group(Id::Heading, "Filter")];
const OTHER: Rows = &[Opt::group(Id::Heading, "Other")];
const FIXED_VALUE: Rows =
    &[Opt::new(Id::FixedValue, "", "fixed-value", "use string equality when comparing values to value pattern")];
const SHOWN_VALUE: Rows =
    &[Opt::new(Id::Value, "", "value", "show config with values matching the pattern").takes("pattern")];
const COMMENT: Rows =
    &[Opt::new(Id::Comment, "", "comment", "human-readable comment string (# will be prepended as needed)").takes("value")];
const INCLUDES: Rows = &[Opt::new(Id::Includes, "", "includes", "respect include directives on lookup")];

const LIST: &[Rows] = &[LOCATION, DISPLAY, TYPES, OTHER, INCLUDES];
const GET: &[Rows] = &[
    LOCATION,
    &[
        Opt::group(Id::Heading, "Filter options"),
        Opt::new(Id::All, "", "all", "return all values for multi-valued config options"),
        Opt::new(Id::Regexp, "", "regexp", "interpret the name as a regular expression"),
    ],
    SHOWN_VALUE,
    FIXED_VALUE,
    &[Opt::new(Id::Url, "", "url", "show config matching the given URL").takes("URL")],
    DISPLAY,
    TYPES,
    OTHER,
    INCLUDES,
    &[Opt::new(Id::Default, "", "default", "use default value when missing entry").takes("value")],
];
const SET: &[Rows] = &[
    LOCATION,
    TYPES,
    FILTER,
    &[Opt::new(Id::All, "", "all", "replace multi-valued config option with new value")],
    SHOWN_VALUE,
    FIXED_VALUE,
    OTHER,
    COMMENT,
    &[Opt::new(Id::Append, "", "append", "add a new line without altering any existing values")],
];
const UNSET: &[Rows] = &[
    LOCATION,
    FILTER,
    &[
        Opt::new(Id::All, "", "all", "unset all multi-valued config options"),
        Opt::new(Id::Value, "", "value", "unset multi-valued config options with matching values").takes("pattern"),
    ],
    FIXED_VALUE,
];
const LEGACY: &[Rows] = &[
    LOCATION,
    ACTIONS,
    DISPLAY,
    TYPES,
    OTHER,
    &[Opt::new(Id::Default, "", "default", "with --get, use default value when missing entry").takes("value")],
    COMMENT,
    FIXED_VALUE,
    INCLUDES,
];

const fn count(parts: &[Rows]) -> usize {
    let mut total = 0;
    let mut part = 0;
    while part < parts.len() {
        total += parts[part].len();
        part += 1;
    }
    total
}

const fn join<const N: usize>(parts: &[Rows]) -> [Opt<Id>; N] {
    let mut rows = [parts[0][0]; N];
    let (mut at, mut part) = (0, 0);
    while part < parts.len() {
        let mut row = 0;
        while row < parts[part].len() {
            rows[at] = parts[part][row];
            at += 1;
            row += 1;
        }
        part += 1;
    }
    rows
}

const STOP_AT_NAME: Rules = Rules { keep_dashdash: false, stop_at_non_option: true, keep_unknown: false };
const PERMUTE: Rules = Rules { stop_at_non_option: false, ..STOP_AT_NAME };

const OVERVIEW_USAGE: &[&str] = &[
    "git config list [<file-option>] [<display-option>] [--includes]",
    "git config get [<file-option>] [<display-option>] [--includes] [--all] [--regexp] [--value=<pattern>] [--fixed-value] [--default=<default>] [--url=<url>] <name>",
    "git config set [<file-option>] [--type=<type>] [--all] [--value=<pattern>] [--fixed-value] <name> <value>",
    "git config unset [<file-option>] [--all] [--value=<pattern>] [--fixed-value] <name>",
    "git config rename-section [<file-option>] <old-name> <new-name>",
    "git config remove-section [<file-option>] <name>",
    "git config edit [<file-option>]",
    "git config [<file-option>] --get-colorbool <name> [<stdout-is-tty>]",
];

/// Only answers a request for help: upstream looks for a subcommand first, and that parser
/// knows no options.
pub static OVERVIEW: Syntax<Id> = Syntax { usage: OVERVIEW_USAGE, options: &[], rules: STOP_AT_NAME };
pub static LEGACY_SYNTAX: Syntax<Id> =
    Syntax { usage: OVERVIEW_USAGE, options: &join::<{ count(LEGACY) }>(LEGACY), rules: STOP_AT_NAME };
pub static LIST_SYNTAX: Syntax<Id> = Syntax {
    usage: &["git config list [<file-option>] [<display-option>] [--includes]"],
    options: &join::<{ count(LIST) }>(LIST),
    rules: PERMUTE,
};
pub static GET_SYNTAX: Syntax<Id> = Syntax {
    usage: &["git config get [<file-option>] [<display-option>] [--includes] [--all] [--regexp=<regexp>] [--value=<pattern>] [--fixed-value] [--default=<default>] <name>"],
    options: &join::<{ count(GET) }>(GET),
    rules: STOP_AT_NAME,
};
pub static SET_SYNTAX: Syntax<Id> = Syntax {
    usage: &["git config set [<file-option>] [--type=<type>] [--comment=<message>] [--all] [--value=<pattern>] [--fixed-value] <name> <value>"],
    options: &join::<{ count(SET) }>(SET),
    rules: STOP_AT_NAME,
};
pub static UNSET_SYNTAX: Syntax<Id> = Syntax {
    usage: &["git config unset [<file-option>] [--all] [--value=<pattern>] [--fixed-value] <name>"],
    options: &join::<{ count(UNSET) }>(UNSET),
    rules: STOP_AT_NAME,
};
pub static RENAME_SECTION_SYNTAX: Syntax<Id> = Syntax {
    usage: &["git config rename-section [<file-option>] <old-name> <new-name>"],
    options: LOCATION,
    rules: STOP_AT_NAME,
};
pub static REMOVE_SECTION_SYNTAX: Syntax<Id> = Syntax {
    usage: &["git config remove-section [<file-option>] <name>"],
    options: LOCATION,
    rules: STOP_AT_NAME,
};
pub static EDIT_SYNTAX: Syntax<Id> =
    Syntax { usage: &["git config edit [<file-option>]"], options: LOCATION, rules: PERMUTE };

/// The options that were given. Each table sets only some.
#[derive(Debug, Default)]
pub struct Settings {
    pub global: bool,
    pub system: bool,
    pub local: bool,
    pub worktree: bool,
    pub file: Option<OsString>,
    pub blob: Option<OsString>,
    /// `None` follows includes unless one file was chosen.
    pub includes: Option<bool>,
    pub null: bool,
    pub name_only: bool,
    pub show_origin: bool,
    pub show_scope: bool,
    pub show_names: bool,
    pub value_type: Option<ValueType>,
    pub default: Option<OsString>,
    pub action: Option<Action>,
    pub all: bool,
    pub regexp: bool,
    pub value: Option<OsString>,
    pub url: Option<OsString>,
    pub fixed_value: bool,
    pub comment: Option<OsString>,
    pub append: bool,
}

/// Status 129 with one `error:` line and no usage text.
pub fn misuse(text: impl Into<Vec<u8>>) -> Error {
    Error::Failed { message: text.into(), status: 129 }
}

impl Settings {
    /// Parses `words` into the options and the arguments that follow them.
    pub fn parse(syntax: &Syntax<Id>, environment: &Environment, words: &[OsString]) -> Result<(Self, Vec<OsString>)> {
        let parsed = syntax.parse(environment, words)?;
        let mut settings = Self::default();
        for event in parsed.events {
            let on = !event.negated;
            match event.id {
                Id::Heading => {}
                Id::Global => settings.global = on,
                Id::System => settings.system = on,
                Id::Local => settings.local = on,
                Id::Worktree => settings.worktree = on,
                Id::File => settings.file = event.value,
                Id::Blob => settings.blob = event.value,
                Id::Null => settings.null = on,
                Id::NameOnly => settings.name_only = on,
                Id::ShowOrigin => settings.show_origin = on,
                Id::ShowScope => settings.show_scope = on,
                Id::ShowNames => settings.show_names = on,
                Id::Type => match event.value {
                    None => settings.value_type = None,
                    Some(name) => {
                        let name = name.as_bytes();
                        let unknown =
                            || Error::Fatal(message([&"unrecognized --type argument, " as _, &name as _]));
                        settings.set_type(ValueType::from_name(name).ok_or_else(unknown)?)?;
                    }
                },
                Id::TypeFlag(value_type) => settings.set_type(value_type)?,
                Id::Action(action) => settings.action = Some(action),
                Id::All => settings.all = on,
                Id::Regexp => settings.regexp = on,
                Id::Value => settings.value = event.value,
                Id::Url => settings.url = event.value,
                Id::FixedValue => settings.fixed_value = on,
                Id::Comment => settings.comment = event.value,
                Id::Append => settings.append = on,
                Id::Default => settings.default = event.value,
                Id::Includes => settings.includes = Some(on),
            }
        }
        Ok((settings, parsed.arguments))
    }

    fn set_type(&mut self, value_type: ValueType) -> Result<()> {
        if self.value_type.is_some_and(|current| current != value_type) {
            return Err(misuse("only one type at a time"));
        }
        self.value_type = Some(value_type);
        Ok(())
    }
}

pub fn check_count(arguments: &[OsString], min: usize, max: usize) -> Result<()> {
    if (min..=max).contains(&arguments.len()) {
        return Ok(());
    }
    Err(misuse(if min == max {
        format!("wrong number of arguments, should be {min}")
    } else {
        format!("wrong number of arguments, should be from {min} to {max}")
    }))
}
