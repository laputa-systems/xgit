//! `git config` without a subcommand: what to do is an option, or follows from the number of
//! arguments.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::config::{Change, Pattern};
use xgit_core::error::message;
use xgit_core::odb::Notices;
use xgit_core::Result;

use super::change::{self, Changer};
use super::location::Location;
use super::options::{Action, LEGACY_SYNTAX, OVERVIEW, Settings, check_count, misuse};
use super::show::{self, Display, Query};
use crate::context::Context;

pub fn run(context: &mut Context<'_>, notices: &Notices, words: &[OsString]) -> Result<u8> {
    let asks_for_help = |word: &OsString| (word == "-h" && words.len() == 1) || word == "--help-all";
    if words.first().is_some_and(asks_for_help) {
        OVERVIEW.parse(&context.environment, words)?;
    }
    let (settings, arguments) = Settings::parse(&LEGACY_SYNTAX, &context.environment, words)?;
    let location = Location::new(context, notices, &settings)?;
    if matches!(settings.action, Some(Action::GetColor | Action::GetColorBool)) && settings.value_type.is_some() {
        return Err(misuse("--get-color and variable type are incoherent"));
    }
    let action = match settings.action {
        Some(action) => action,
        None => implied_action(notices, &arguments)?,
    };
    check_options(&settings, action, &arguments)?;
    let comment = change::comment(settings.comment.as_deref())?;
    let mut display = Display::new(&settings);
    let argument = |at: usize| arguments.get(at).map(OsString::as_os_str);
    let count = |min, max| check_count(&arguments, min, max);
    match action {
        Action::List => {
            count(0, 0)?;
            show::list(context, notices, &location, display)
        }
        Action::Edit => super::edit::edit(context, &location),
        Action::Get | Action::GetAll | Action::GetRegexp => {
            count(1, 2)?;
            let name_is_pattern = action == Action::GetRegexp;
            let query = Query {
                name: arguments[0].as_bytes(),
                name_is_pattern,
                value: argument(1),
                fixed_value: settings.fixed_value,
                all: action != Action::Get,
                default: settings.default.as_deref(),
            };
            display.show_names |= name_is_pattern;
            show::get(context, notices, &location, display, &query)
        }
        Action::GetUrlMatch => {
            count(2, 2)?;
            show::get_url_match(context, notices, &location, display, &arguments[0], &arguments[1])
        }
        Action::GetColor => {
            count(1, 2)?;
            show::get_color(context, notices, &location, &arguments[0], argument(1))
        }
        Action::GetColorBool => {
            count(1, 2)?;
            show::get_color_bool(context, notices, &location, &arguments[0], argument(1))
        }
        Action::Set | Action::SetMatching | Action::ReplaceAll | Action::Add => {
            let changer = Changer::new(context, notices, &location)?;
            count(2, if matches!(action, Action::Set | Action::Add) { 2 } else { 3 })?;
            let value = change::normalized(&arguments[0], &arguments[1], settings.value_type)?;
            let pattern = match action {
                Action::Add => Pattern::Never,
                _ => change::pattern(argument(2), settings.fixed_value),
            };
            let change = Change {
                key: arguments[0].as_bytes(),
                value: Some(&value),
                pattern,
                comment: comment.as_deref(),
                replace_all: action == Action::ReplaceAll,
            };
            if action == Action::Set {
                return changer.set_only(&change, "a regexp, --add or --replace-all");
            }
            changer.apply(&change)
        }
        Action::Unset | Action::UnsetAll => {
            let changer = Changer::new(context, notices, &location)?;
            count(1, 2)?;
            changer.apply(&Change {
                key: arguments[0].as_bytes(),
                value: None,
                pattern: change::pattern(argument(1), settings.fixed_value),
                comment: None,
                replace_all: action == Action::UnsetAll,
            })
        }
        Action::RenameSection => {
            let changer = Changer::new(context, notices, &location)?;
            count(2, 2)?;
            changer.rename_section(&arguments[0], argument(1))
        }
        Action::RemoveSection => {
            let changer = Changer::new(context, notices, &location)?;
            count(1, 1)?;
            changer.rename_section(&arguments[0], None)
        }
    }
}

fn implied_action(notices: &Notices, arguments: &[OsString]) -> Result<Action> {
    match arguments {
        [name] => {
            let last = name.as_bytes().rsplit(|&byte| byte == b'.').next().unwrap_or_default();
            if name.as_bytes().contains(&b'.') && last.contains(&b'=') {
                return Err(change::missing_value(notices, name));
            }
            Ok(Action::Get)
        }
        [_, _] => Ok(Action::Set),
        [_, _, _] => Ok(Action::SetMatching),
        _ => Err(misuse("no action specified")),
    }
}

/// Refuses options that do not go with the action.
fn check_options(settings: &Settings, action: Action, arguments: &[OsString]) -> Result<()> {
    let is_get = matches!(action, Action::Get | Action::GetAll | Action::GetRegexp);
    if settings.name_only && !matches!(action, Action::List | Action::GetRegexp) {
        return Err(misuse("--name-only is only applicable to --list or --get-regexp"));
    }
    if settings.show_origin && !is_get && action != Action::List {
        let actions = "--get, --get-all, --get-regexp, and --list";
        return Err(misuse(message([&"--show-origin is only applicable to " as _, &actions as _])));
    }
    if settings.default.is_some() && action != Action::Get {
        return Err(misuse("--default is only applicable to --get"));
    }
    let is_set = matches!(action, Action::Add | Action::Set | Action::SetMatching | Action::ReplaceAll);
    if settings.comment.is_some() && !is_set {
        return Err(misuse("--comment is only applicable to add/set/replace operations"));
    }
    let has_pattern = match action {
        Action::SetMatching | Action::ReplaceAll => arguments.len() > 2,
        Action::Unset | Action::UnsetAll => arguments.len() > 1,
        _ => is_get && arguments.len() > 1,
    };
    if settings.fixed_value && !has_pattern {
        return Err(misuse("--fixed-value only applies with 'value-pattern'"));
    }
    Ok(())
}
