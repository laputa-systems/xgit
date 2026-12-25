//! From the attributes of a path to what is done with its content.

use crate::attributes::{Value, Values};
use crate::{Error, Result};

use super::encoding;
use super::filter::{Driver, Filters};
use super::line_endings::{Action, Eol, Settings};

/// The line-ending attributes of a path, as `--eol`'s `attr/` field prints them. Upstream
/// `ca.attr_action`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EolAttr {
    Undefined,
    Binary,
    Text,
    TextLf,
    TextCrlf,
    Auto,
    AutoLf,
    AutoCrlf,
}

impl EolAttr {
    /// Upstream `get_convert_attr_ascii`.
    pub fn ascii(self) -> &'static str {
        match self {
            Self::Undefined => "",
            Self::Binary => "-text",
            Self::Text => "text",
            Self::TextLf => "text eol=lf",
            Self::TextCrlf => "text eol=crlf",
            Self::Auto => "text=auto",
            Self::AutoLf => "text=auto eol=lf",
            Self::AutoCrlf => "text=auto eol=crlf",
        }
    }
}

/// Upstream `struct conv_attrs`.
pub struct Actions<'a> {
    pub driver: Option<&'a Driver>,
    /// `None` also for UTF-8.
    pub encoding: Option<Vec<u8>>,
    pub line_endings: Action,
    pub attr: EolAttr,
    pub ident: bool,
}

impl<'a> Actions<'a> {
    pub fn resolve(values: &Values, settings: &Settings, filters: &'a Filters) -> Result<Self> {
        let value = |name: &str| values.get(name.as_bytes());
        let text = text(value("text")).or_else(|| text(value("crlf")));
        let eol = eol(value("eol"));
        let drivers = filters.drivers()?;
        let driver = match value("filter") {
            Some(Value::Value(name)) => drivers.iter().find(|driver| driver.name == *name),
            _ => None,
        };
        Ok(Self {
            driver,
            encoding: encoding(value("working-tree-encoding"))?,
            line_endings: line_endings(text, eol, settings),
            attr: attr_action(text, eol),
            ident: value("ident") == Some(&Value::True),
        })
    }
}

/// Upstream `convert_attrs` up to `ca->attr_action`: the attributes alone, before `core.autocrlf`
/// and `core.eol` decide what conversion happens.
fn attr_action(text: Option<Text>, eol: Option<Eol>) -> EolAttr {
    let mut attr = match text {
        None => EolAttr::Undefined,
        Some(Text::Set) => EolAttr::Text,
        Some(Text::Unset) => EolAttr::Binary,
        Some(Text::Input) => EolAttr::TextLf,
        Some(Text::Auto) => EolAttr::Auto,
    };
    if attr != EolAttr::Binary {
        attr = match (attr, eol) {
            (EolAttr::Auto, Some(Eol::Lf)) => EolAttr::AutoLf,
            (EolAttr::Auto, Some(Eol::Crlf)) => EolAttr::AutoCrlf,
            (_, Some(Eol::Lf)) => EolAttr::TextLf,
            (_, Some(Eol::Crlf)) => EolAttr::TextCrlf,
            (attr, _) => attr,
        };
    }
    attr
}

/// What `text`, or `crlf` in its place, says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Text {
    Set,
    Unset,
    Input,
    Auto,
}

/// Upstream `git_path_check_crlf`.
fn text(value: Option<&Value>) -> Option<Text> {
    match value? {
        Value::True => Some(Text::Set),
        Value::False => Some(Text::Unset),
        Value::Value(value) if value == b"input" => Some(Text::Input),
        Value::Value(value) if value == b"auto" => Some(Text::Auto),
        Value::Value(_) | Value::Unset => None,
    }
}

/// Upstream `git_path_check_eol`.
fn eol(value: Option<&Value>) -> Option<Eol> {
    match value? {
        Value::Value(value) if value == b"lf" => Some(Eol::Lf),
        Value::Value(value) if value == b"crlf" => Some(Eol::Crlf),
        _ => None,
    }
}

fn line_endings(text: Option<Text>, eol: Option<Eol>, settings: &Settings) -> Action {
    match (text, eol) {
        (Some(Text::Unset), _) => Action::Binary,
        (Some(Text::Auto), eol) => Action::Auto(eol.unwrap_or(settings.text_eol())),
        (_, Some(eol)) => Action::Text(eol),
        (Some(Text::Set), None) => Action::Text(settings.text_eol()),
        (Some(Text::Input), None) => Action::Text(Eol::Lf),
        (None, None) => settings.default_action(),
    }
}

/// Upstream `git_path_check_encoding`, for which an unset attribute is an empty text.
fn encoding(value: Option<&Value>) -> Result<Option<Vec<u8>>> {
    match value {
        Some(Value::True) => Err(Error::fatal("true/false are no valid working-tree-encodings")),
        Some(Value::Value(name)) if !name.is_empty() && !encoding::is_utf8(name) => Ok(Some(name.clone())),
        _ => Ok(None),
    }
}
