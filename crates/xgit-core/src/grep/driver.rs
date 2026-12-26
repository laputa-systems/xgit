//! The diff driver settings that grep reads: binary-ness and function-name patterns.

use std::collections::BTreeMap;

use crate::attributes::{Attributes, Sources, Value};
use crate::config::Config;
use crate::regex::{Flags, LineStart, Regex, Syntax};
use crate::{Error, Result};

#[derive(Clone, Debug)]
struct FuncnameSpec {
    text: Vec<u8>,
    extended: bool,
}

#[derive(Clone, Debug, Default)]
struct DriverConfig {
    binary: Option<i32>,
    funcname: Option<FuncnameSpec>,
}

/// The configured `diff.<name>.*` drivers that grep uses.
#[derive(Clone, Debug, Default)]
pub struct Drivers {
    configs: BTreeMap<Vec<u8>, DriverConfig>,
}

#[derive(Debug)]
pub struct FuncnameLine {
    negate: bool,
    regex: Option<Regex>,
}

/// How a source decides which lines contain a function name.
#[derive(Debug)]
pub enum Funcname {
    Heuristic,
    Pattern(Vec<FuncnameLine>),
}

impl Funcname {
    pub fn matches(&self, line: &[u8]) -> bool {
        match self {
            Self::Heuristic => {
                line.first().is_some_and(|&byte| byte.is_ascii_alphabetic() || byte == b'_' || byte == b'$')
            }
            Self::Pattern(lines) => {
                for entry in lines {
                    let matched = match &entry.regex {
                        Some(regex) => regex.find(line, LineStart::Yes).ok().flatten().is_some(),
                        None => line.is_empty(),
                    };
                    if matched {
                        if entry.negate {
                            return false;
                        }
                        return true;
                    }
                }
                false
            }
        }
    }
}

/// What one source's attributes and configuration say about its driver.
#[derive(Debug)]
pub struct DriverLookup {
    /// -1 means sniff the buffer, 0 text, 1 binary.
    pub binary: i32,
    funcname: Option<FuncnameSpec>,
}

impl Default for DriverLookup {
    fn default() -> Self {
        Self { binary: -1, funcname: None }
    }
}

impl DriverLookup {
    pub fn funcname(&self, utf8: bool) -> Result<Funcname> {
        let Some(spec) = &self.funcname else { return Ok(Funcname::Heuristic) };
        let mut lines = Vec::new();
        let pieces: Vec<&[u8]> = spec.text.split(|&byte| byte == b'\n').collect();
        let total = pieces.len();
        for (index, piece) in pieces.into_iter().enumerate() {
            let negate = piece.first() == Some(&b'!');
            if negate && index + 1 == total {
                let mut message = b"Last expression must not be negated: ".to_vec();
                message.extend_from_slice(&spec.text);
                return Err(Error::Fatal(message));
            }
            let expression = if negate { &piece[1..] } else { piece };
            let regex = if expression.is_empty() {
                None
            } else {
                let syntax = if spec.extended { Syntax::Extended } else { Syntax::Basic };
                let flags = Flags { ignore_case: false, newline: false, utf8 };
                match Regex::compile(expression, syntax, flags) {
                    Ok(regex) => Some(regex),
                    Err(_) => {
                        let mut message = b"Invalid regexp to look for hunk header: ".to_vec();
                        message.extend_from_slice(expression);
                        return Err(Error::Fatal(message));
                    }
                }
            };
            lines.push(FuncnameLine { negate, regex });
        }
        Ok(Funcname::Pattern(lines))
    }
}

impl Drivers {
    pub fn load(config: &Config) -> Result<Self> {
        let mut drivers = Self::default();
        for entry in config.entries() {
            let Some(rest) = entry.key.strip_prefix(b"diff.") else { continue };
            let Some(dot) = rest.iter().rposition(|&byte| byte == b'.') else { continue };
            let (name, kind) = (&rest[..dot], &rest[dot + 1..]);
            if name.is_empty() {
                continue;
            }
            match kind {
                b"binary" => {
                    let value = match entry.value.as_deref() {
                        Some(text) if text.eq_ignore_ascii_case(b"auto") => -1,
                        _ => i32::from(entry.flag()?),
                    };
                    drivers.configs.entry(name.to_vec()).or_default().binary = Some(value);
                }
                b"funcname" | b"xfuncname" => {
                    let text = entry.string()?.to_vec();
                    drivers.configs.entry(name.to_vec()).or_default().funcname =
                        Some(FuncnameSpec { text, extended: kind == b"xfuncname" });
                }
                _ => {}
            }
        }
        Ok(drivers)
    }

    pub fn lookup(
        &self,
        attributes: &Attributes,
        sources: Sources<'_>,
        path: &[u8],
    ) -> Result<DriverLookup> {
        let values = attributes.get(sources, path)?;
        let default = DriverLookup { binary: -1, funcname: None };
        match values.get(b"diff".as_slice()) {
            None | Some(Value::Unset) => Ok(default),
            Some(Value::True) => Ok(DriverLookup { binary: 0, funcname: None }),
            Some(Value::False) => Ok(DriverLookup { binary: 1, funcname: None }),
            Some(Value::Value(name)) => {
                let Some(config) = self.configs.get(name.as_slice()) else { return Ok(default) };
                Ok(DriverLookup {
                    binary: config.binary.unwrap_or(-1),
                    funcname: config.funcname.clone(),
                })
            }
        }
    }
}
