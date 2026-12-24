//! Working-tree to object conversion for blobs: `.gitattributes`, EOL/CRLF normalization
//! and `ident`.

use std::path::Path;

use crate::attributes::{Attributes, Value, Values};
use crate::config::Config;
use crate::environment::Environment;
use crate::error::message;
use crate::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoCrlf {
    False,
    True,
    Input,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoreEol {
    Unset,
    Lf,
    Crlf,
    Native,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SafeCrlf {
    Off,
    Warn,
    Die,
}

#[derive(Clone, Debug)]
pub struct Converted {
    pub data: Vec<u8>,
    /// Warning payloads, each to be printed by the caller as `warning: <payload>`.
    pub warnings: Vec<Vec<u8>>,
}

/// Settings and repository locations that select attributes and conversions.
#[derive(Clone, Debug)]
pub struct Converter {
    auto_crlf: AutoCrlf,
    core_eol: CoreEol,
    safecrlf: SafeCrlf,
    attributes: Attributes,
    config: Config,
}

impl Converter {
    pub fn load(
        environment: &Environment,
        config: &Config,
        work_tree: Option<&Path>,
        git_dir: Option<&Path>,
    ) -> Result<Self> {
        let auto_crlf = match config.get("core.autocrlf") {
            None => AutoCrlf::False,
            Some(entry) => {
                if entry.value.as_deref().is_some_and(|value| value.eq_ignore_ascii_case(b"input")) {
                    AutoCrlf::Input
                } else if entry.flag()? {
                    AutoCrlf::True
                } else {
                    AutoCrlf::False
                }
            }
        };
        let core_eol = match config.get("core.eol").and_then(|entry| entry.value.as_deref()) {
            Some(value) if value.eq_ignore_ascii_case(b"lf") => CoreEol::Lf,
            Some(value) if value.eq_ignore_ascii_case(b"crlf") => CoreEol::Crlf,
            Some(value) if value.eq_ignore_ascii_case(b"native") => CoreEol::Native,
            _ => CoreEol::Unset,
        };
        let safecrlf = match config.get("core.safecrlf") {
            None => SafeCrlf::Warn,
            Some(entry) => {
                if entry.value.as_deref().is_some_and(|value| value.eq_ignore_ascii_case(b"warn")) {
                    SafeCrlf::Warn
                } else if entry.flag()? {
                    SafeCrlf::Die
                } else {
                    SafeCrlf::Off
                }
            }
        };
        Ok(Self {
            auto_crlf,
            core_eol,
            safecrlf,
            attributes: Attributes::load(environment, config, work_tree, git_dir)?,
            config: config.clone(),
        })
    }

    pub fn convert_to_git(
        &self,
        path: &[u8],
        data: &[u8],
        write_object: bool,
    ) -> Result<Converted> {
        let values = self.attributes.get(path);
        let action = self.conversion_action(&values);
        self.apply_filter(path, &values)?;

        let encoding = encoding_attr(values.get(b"working-tree-encoding".as_slice()));
        if let Some(encoding) = encoding? {
            return Err(Error::Unsupported(message([
                &"working-tree-encoding " as _,
                &encoding as _,
            ])));
        }

        let flags = if write_object { self.safecrlf } else { SafeCrlf::Off };
        let mut warnings = Vec::new();
        let data = crlf_to_git(path, data, action, flags, self.text_eol_is_crlf(), &mut warnings)?;
        let data = if matches!(values.get(b"ident".as_slice()), Some(Value::True)) {
            ident_to_git(&data)
        } else {
            data
        };
        Ok(Converted { data, warnings })
    }

    fn text_eol_is_crlf(&self) -> bool {
        match self.auto_crlf {
            AutoCrlf::True => return true,
            AutoCrlf::Input => return false,
            AutoCrlf::False => {}
        }
        match self.core_eol {
            CoreEol::Crlf => true,
            CoreEol::Unset => cfg!(windows),
            CoreEol::Lf | CoreEol::Native => false,
        }
    }

    fn conversion_action(&self, values: &Values) -> CrlfAction {
        let text = crlf_attr(values.get(b"text".as_slice()));
        let mut action = text;
        if action == CrlfAction::Undefined {
            action = crlf_attr(values.get(b"crlf".as_slice()));
        }
        let eol = eol_attr(values.get(b"eol".as_slice()));
        if action != CrlfAction::Binary {
            match (action, eol) {
                (CrlfAction::Auto, EolValue::Lf) => action = CrlfAction::AutoInput,
                (CrlfAction::Auto, EolValue::Crlf) => action = CrlfAction::AutoCrlf,
                (_, EolValue::Lf) => action = CrlfAction::TextInput,
                (_, EolValue::Crlf) => action = CrlfAction::TextCrlf,
                _ => {}
            }
        }
        if action == CrlfAction::Text {
            action = if self.text_eol_is_crlf() {
                CrlfAction::TextCrlf
            } else {
                CrlfAction::TextInput
            };
        }
        if action == CrlfAction::Undefined {
            action = match self.auto_crlf {
                AutoCrlf::False => CrlfAction::Binary,
                AutoCrlf::True => CrlfAction::AutoCrlf,
                AutoCrlf::Input => CrlfAction::AutoInput,
            };
        }
        action
    }

    fn apply_filter(&self, path: &[u8], values: &Values) -> Result<()> {
        let Some(Value::Value(name)) = values.get(b"filter".as_slice()) else {
            return Ok(());
        };
        let driver = self.filter_driver(name)?;
        let Some(driver) = driver else { return Ok(()) };
        let active = driver.clean.as_ref().is_some_and(|command| !command.is_empty())
            || driver.process.as_ref().is_some_and(|command| !command.is_empty());
        if active {
            return Err(Error::Unsupported(message([
                &"clean filter '" as _,
                name as _,
                &"'" as _,
            ])));
        }
        if driver.required {
            let mut text = path.to_vec();
            text.extend_from_slice(b": clean filter '");
            text.extend_from_slice(name);
            text.extend_from_slice(b"' failed");
            return Err(Error::Fatal(text));
        }
        Ok(())
    }

    fn filter_driver(&self, name: &[u8]) -> Result<Option<FilterDriver>> {
        let mut prefix = b"filter.".to_vec();
        prefix.extend_from_slice(name);
        prefix.push(b'.');
        let mut driver: Option<FilterDriver> = None;
        for entry in self.config.entries() {
            let Some(variable) = entry.key.strip_prefix(prefix.as_slice()) else { continue };
            if !matches!(variable, b"clean" | b"smudge" | b"process" | b"required") {
                continue;
            }
            let driver = driver.get_or_insert_with(FilterDriver::default);
            match variable {
                b"clean" => driver.clean = Some(parse_string_entry(entry)?),
                b"process" => driver.process = Some(parse_string_entry(entry)?),
                b"required" => driver.required = entry.flag()?,
                _ => {}
            }
        }
        Ok(driver)
    }

}

fn parse_string_entry(entry: &crate::config::Entry) -> Result<Vec<u8>> {
    Ok(entry.string()?.to_vec())
}

#[derive(Default)]
struct FilterDriver {
    clean: Option<Vec<u8>>,
    process: Option<Vec<u8>>,
    required: bool,
}

fn crlf_attr(value: Option<&Value>) -> CrlfAction {
    match value {
        Some(Value::True) => CrlfAction::Text,
        Some(Value::False) => CrlfAction::Binary,
        Some(Value::Value(value)) if value == b"input" => CrlfAction::TextInput,
        Some(Value::Value(value)) if value == b"auto" => CrlfAction::Auto,
        _ => CrlfAction::Undefined,
    }
}

fn eol_attr(value: Option<&Value>) -> EolValue {
    match value {
        Some(Value::Value(value)) if value == b"lf" => EolValue::Lf,
        Some(Value::Value(value)) if value == b"crlf" => EolValue::Crlf,
        _ => EolValue::Unset,
    }
}

fn encoding_attr(value: Option<&Value>) -> Result<Option<Vec<u8>>> {
    match value {
        None | Some(Value::Unset) => Ok(None),
        Some(Value::True | Value::False) => {
            Err(Error::fatal("true/false are no valid working-tree-encodings"))
        }
        Some(Value::Value(value)) if value.is_empty() => Ok(None),
        Some(Value::Value(value))
            if value.eq_ignore_ascii_case(b"utf-8") || value.eq_ignore_ascii_case(b"utf8") =>
        {
            Ok(None)
        }
        Some(Value::Value(value)) => Ok(Some(value.clone())),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CrlfAction {
    Binary,
    Text,
    TextInput,
    TextCrlf,
    Auto,
    AutoInput,
    AutoCrlf,
    Undefined,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EolValue {
    Unset,
    Lf,
    Crlf,
}

#[derive(Clone, Copy, Default)]
struct TextStats {
    nul: u64,
    lonecr: u64,
    lonelf: u64,
    crlf: u64,
    printable: u64,
    nonprintable: u64,
}

fn gather_stats(data: &[u8]) -> TextStats {
    let mut stats = TextStats::default();
    let mut at = 0;
    while at < data.len() {
        let byte = data[at];
        if byte == b'\r' {
            if data.get(at + 1) == Some(&b'\n') {
                stats.crlf += 1;
                at += 1;
            } else {
                stats.lonecr += 1;
            }
        } else if byte == b'\n' {
            stats.lonelf += 1;
        } else if byte == 127 {
            stats.nonprintable += 1;
        } else if byte < 32 {
            match byte {
                b'\x08' | b'\t' | 0x1b | 0x0c => stats.printable += 1,
                0 => {
                    stats.nul += 1;
                    stats.nonprintable += 1;
                }
                _ => stats.nonprintable += 1,
            }
        } else {
            stats.printable += 1;
        }
        at += 1;
    }
    if data.last() == Some(&0x1a) {
        stats.nonprintable = stats.nonprintable.saturating_sub(1);
    }
    stats
}

fn convert_is_binary(stats: &TextStats) -> bool {
    stats.lonecr > 0 || stats.nul > 0 || (stats.printable >> 7) < stats.nonprintable
}

fn output_eol(action: CrlfAction, text_crlf: bool) -> EolValue {
    match action {
        CrlfAction::Binary => EolValue::Unset,
        CrlfAction::TextCrlf => EolValue::Crlf,
        CrlfAction::TextInput => EolValue::Lf,
        CrlfAction::Undefined | CrlfAction::AutoCrlf => EolValue::Crlf,
        CrlfAction::AutoInput => EolValue::Lf,
        CrlfAction::Text | CrlfAction::Auto => {
            if text_crlf { EolValue::Crlf } else { EolValue::Lf }
        }
    }
}

fn will_convert_lf_to_crlf(stats: &TextStats, action: CrlfAction, text_crlf: bool) -> bool {
    if output_eol(action, text_crlf) != EolValue::Crlf {
        return false;
    }
    if stats.lonelf == 0 {
        return false;
    }
    if matches!(action, CrlfAction::Auto | CrlfAction::AutoInput | CrlfAction::AutoCrlf) {
        if stats.lonecr > 0 || stats.crlf > 0 {
            return false;
        }
        if convert_is_binary(stats) {
            return false;
        }
    }
    true
}

fn crlf_to_git(
    path: &[u8],
    data: &[u8],
    action: CrlfAction,
    safecrlf: SafeCrlf,
    text_crlf: bool,
    warnings: &mut Vec<Vec<u8>>,
) -> Result<Vec<u8>> {
    if action == CrlfAction::Binary || data.is_empty() {
        return Ok(data.to_vec());
    }
    let stats = gather_stats(data);
    let convert = stats.crlf > 0;
    if matches!(action, CrlfAction::Auto | CrlfAction::AutoInput | CrlfAction::AutoCrlf)
        && convert_is_binary(&stats)
    {
        return Ok(data.to_vec());
    }
    let warn_enabled = matches!(safecrlf, SafeCrlf::Warn);
    let die_enabled = matches!(safecrlf, SafeCrlf::Die);
    if warn_enabled || die_enabled {
        let mut new_stats = stats;
        if convert {
            new_stats.lonelf += new_stats.crlf;
            new_stats.crlf = 0;
        }
        if will_convert_lf_to_crlf(&new_stats, action, text_crlf) {
            new_stats.crlf += new_stats.lonelf;
            new_stats.lonelf = 0;
        }
        if stats.crlf > 0 && new_stats.crlf == 0 {
            if die_enabled {
                let mut text = b"CRLF would be replaced by LF in ".to_vec();
                text.extend_from_slice(path);
                return Err(Error::Fatal(text));
            }
            let mut warning = b"in the working copy of '".to_vec();
            warning.extend_from_slice(path);
            warning.extend_from_slice(b"', CRLF will be replaced by LF the next time Git touches it");
            warnings.push(warning);
        } else if stats.lonelf > 0 && new_stats.lonelf == 0 {
            if die_enabled {
                let mut text = b"LF would be replaced by CRLF in ".to_vec();
                text.extend_from_slice(path);
                return Err(Error::Fatal(text));
            }
            let mut warning = b"in the working copy of '".to_vec();
            warning.extend_from_slice(path);
            warning.extend_from_slice(b"', LF will be replaced by CRLF the next time Git touches it");
            warnings.push(warning);
        }
    }
    if !convert {
        return Ok(data.to_vec());
    }
    let auto = matches!(action, CrlfAction::Auto | CrlfAction::AutoInput | CrlfAction::AutoCrlf);
    let mut out = Vec::with_capacity(data.len());
    if auto {
        out.extend(data.iter().copied().filter(|&byte| byte != b'\r'));
    } else {
        for (index, &byte) in data.iter().enumerate() {
            if byte == b'\r' && data.get(index + 1) == Some(&b'\n') {
                continue;
            }
            out.push(byte);
        }
    }
    Ok(out)
}

fn ident_to_git(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut src = 0;
    while let Some(offset) = data[src..].iter().position(|&byte| byte == b'$') {
        let dollar = src + offset;
        out.extend_from_slice(&data[src..=dollar]);
        src = dollar + 1;
        if data.len() - src > 3 && &data[src..src + 3] == b"Id:" {
            let Some(close_offset) = data[src + 3..].iter().position(|&byte| byte == b'$') else {
                break;
            };
            let close = src + 3 + close_offset;
            if data[src + 3..close].contains(&b'\n') {
                continue;
            }
            out.extend_from_slice(b"Id$");
            src = close + 1;
        }
    }
    out.extend_from_slice(&data[src..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn converter_with(name: &str, autocrlf: &str, attributes: &str) -> (PathBuf, Converter) {
        let root = std::env::temp_dir().join(format!("xgit-convert-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(".git/info")).unwrap();
        fs::write(root.join(".gitattributes"), attributes).unwrap();
        fs::write(
            root.join("config"),
            format!("[core]\n\tautocrlf = {autocrlf}\n"),
        )
        .unwrap();
        let mut environment = Environment::default();
        environment.set("GIT_CONFIG_NOSYSTEM", "1");
        environment.set("GIT_ATTR_NOSYSTEM", "1");
        environment.set("HOME", root.as_os_str());
        let config = Config::from_file(&environment, &root.join("config"), crate::config::Scope::Local)
            .unwrap();
        let converter = Converter::load(&environment, &config, Some(&root), Some(&root.join(".git")))
            .unwrap();
        (root, converter)
    }

    #[test]
    fn crlf_attributes_and_path_override_conversion() {
        let (root, converter) = converter_with("crlf", "true", "file0 -crlf\nfile1 crlf\n");
        let raw = b"foo\r\n";
        let unconverted = converter.convert_to_git(b"file0", raw, false).unwrap();
        assert_eq!(unconverted.data, raw);
        let converted = converter.convert_to_git(b"file1", raw, false).unwrap();
        assert_eq!(converted.data, b"foo\n");
        assert_eq!(
            converter.convert_to_git(b"subdir/../file1", raw, false).unwrap().data,
            b"foo\n"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn safecrlf_warns_only_when_writing_objects() {
        let (root, converter) = converter_with("safecrlf", "input", "");
        let raw = b"line\r\n";
        let quiet = converter.convert_to_git(b"plain", raw, false).unwrap();
        assert!(quiet.warnings.is_empty());
        let writing = converter.convert_to_git(b"plain", raw, true).unwrap();
        assert_eq!(writing.data, b"line\n");
        assert_eq!(writing.warnings.len(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ident_collapses_expanded_ids() {
        assert_eq!(ident_to_git(b"$Id: 1234 $"), b"$Id$");
        assert_eq!(ident_to_git(b"$Id$"), b"$Id$");
        assert_eq!(ident_to_git(b"$Id: a\nb $"), b"$Id: a\nb $");
    }
}
