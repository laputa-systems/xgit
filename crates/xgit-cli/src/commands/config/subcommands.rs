//! `git config <subcommand>`.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::config::{Change, Pattern, ValueType};
use xgit_core::odb::Notices;
use xgit_core::{Error, Result};

use super::change::{self, Changer};
use super::location::Location;
use super::options::{
    EDIT_SYNTAX, GET_SYNTAX, LIST_SYNTAX, REMOVE_SECTION_SYNTAX, RENAME_SECTION_SYNTAX, SET_SYNTAX, Settings,
    UNSET_SYNTAX, check_count,
};
use super::show::{self, Display, Query};
use crate::context::Context;

pub fn list(context: &mut Context<'_>, notices: &Notices, words: &[OsString]) -> Result<u8> {
    let (settings, arguments) = Settings::parse(&LIST_SYNTAX, &context.environment, words)?;
    check_count(&arguments, 0, 0)?;
    let location = Location::new(context, notices, &settings)?;
    show::list(context, notices, &location, Display::new(&settings))
}

pub fn get(context: &mut Context<'_>, notices: &Notices, words: &[OsString]) -> Result<u8> {
    let (settings, arguments) = Settings::parse(&GET_SYNTAX, &context.environment, words)?;
    check_count(&arguments, 1, 1)?;
    let name = arguments[0].as_os_str();
    if settings.fixed_value && settings.value.is_none() {
        return Err(Error::fatal("--fixed-value only applies with 'value-pattern'"));
    }
    if settings.default.is_some() && (settings.all || settings.url.is_some()) {
        return Err(Error::fatal("--default= cannot be used with --all or --url="));
    }
    if settings.url.is_some() && (settings.all || settings.regexp || settings.value.is_some()) {
        return Err(Error::fatal("--url= cannot be used with --all, --regexp or --value"));
    }
    let location = Location::new(context, notices, &settings)?;
    let display = Display::new(&settings);
    if let Some(url) = &settings.url {
        return show::get_url_match(context, notices, &location, display, name, url);
    }
    if settings.value_type == Some(ValueType::Color) && name.is_empty() && settings.default.is_some() {
        return show::get_color(context, notices, &location, name, settings.default.as_deref());
    }
    let query = Query {
        name: name.as_bytes(),
        name_is_pattern: settings.regexp,
        value: settings.value.as_deref(),
        fixed_value: settings.fixed_value,
        all: settings.all,
        default: settings.default.as_deref(),
    };
    show::get(context, notices, &location, display, &query)
}

pub fn set(context: &mut Context<'_>, notices: &Notices, words: &[OsString]) -> Result<u8> {
    let (settings, arguments) = Settings::parse(&SET_SYNTAX, &context.environment, words)?;
    if let [argument] = &arguments[..] {
        return Err(change::missing_value(notices, argument));
    }
    check_count(&arguments, 2, 2)?;
    let name = arguments[0].as_os_str();
    if settings.fixed_value && settings.value.is_none() {
        return Err(Error::fatal("--fixed-value only applies with --value=<pattern>"));
    }
    if settings.append && settings.value.is_some() {
        return Err(Error::fatal("--append cannot be used with --value=<pattern>"));
    }
    let comment = change::comment(settings.comment.as_deref())?;
    let location = Location::new(context, notices, &settings)?;
    let changer = Changer::new(context, notices, &location)?;
    let value = change::normalized(name, &arguments[1], settings.value_type)?;
    let pattern = if settings.append {
        Pattern::Never
    } else {
        change::pattern(settings.value.as_deref(), settings.fixed_value)
    };
    let change = Change {
        key: name.as_bytes(),
        value: Some(&value),
        pattern,
        comment: comment.as_deref(),
        replace_all: settings.all,
    };
    if settings.all || settings.append || settings.value.is_some() {
        return changer.apply(&change);
    }
    changer.set_only(&change, "--value=<pattern>, --append or --all")
}

pub fn unset(context: &mut Context<'_>, notices: &Notices, words: &[OsString]) -> Result<u8> {
    let (settings, arguments) = Settings::parse(&UNSET_SYNTAX, &context.environment, words)?;
    check_count(&arguments, 1, 1)?;
    if settings.fixed_value && settings.value.is_none() {
        return Err(Error::fatal("--fixed-value only applies with 'value-pattern'"));
    }
    let location = Location::new(context, notices, &settings)?;
    Changer::new(context, notices, &location)?.apply(&Change {
        key: arguments[0].as_bytes(),
        value: None,
        pattern: change::pattern(settings.value.as_deref(), settings.fixed_value),
        comment: None,
        replace_all: settings.all,
    })
}

pub fn rename_section(context: &mut Context<'_>, notices: &Notices, words: &[OsString]) -> Result<u8> {
    let (settings, arguments) = Settings::parse(&RENAME_SECTION_SYNTAX, &context.environment, words)?;
    check_count(&arguments, 2, 2)?;
    let location = Location::new(context, notices, &settings)?;
    Changer::new(context, notices, &location)?.rename_section(&arguments[0], Some(&arguments[1]))
}

pub fn remove_section(context: &mut Context<'_>, notices: &Notices, words: &[OsString]) -> Result<u8> {
    let (settings, arguments) = Settings::parse(&REMOVE_SECTION_SYNTAX, &context.environment, words)?;
    check_count(&arguments, 1, 1)?;
    let location = Location::new(context, notices, &settings)?;
    Changer::new(context, notices, &location)?.rename_section(&arguments[0], None)
}

pub fn edit(context: &mut Context<'_>, notices: &Notices, words: &[OsString]) -> Result<u8> {
    let (settings, arguments) = Settings::parse(&EDIT_SYNTAX, &context.environment, words)?;
    check_count(&arguments, 0, 0)?;
    let location = Location::new(context, notices, &settings)?;
    location.file(super::location::Purpose::Write)?;
    super::edit::edit(context, &location)
}
