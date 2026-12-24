//! Working-tree to object conversion for blobs: `.gitattributes`, EOL/CRLF normalization
//! and `ident`.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::environment::Environment;
use crate::error::message;
use crate::{Error, Result};

const ATTR_MAX_FILE_SIZE: u64 = 100 * 1024 * 1024;
const ATTR_MAX_LINE_LENGTH: usize = 2048;
const MACRO_PREFIX: &[u8] = b"[attr]";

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
    ignore_case: bool,
    work_tree: Option<PathBuf>,
    git_dir: Option<PathBuf>,
    attributes_file: Option<PathBuf>,
    system_attributes: bool,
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
        let ignore_case = config.flag("core.ignorecase")?.unwrap_or(false);
        let attributes_file = match config.get("core.attributesfile") {
            Some(entry) => Some(entry.path(environment)?),
            None => xdg_config_home(environment, b"attributes"),
        };
        let system_attributes = !environment.flag("GIT_ATTR_NOSYSTEM", false)?;
        Ok(Self {
            auto_crlf,
            core_eol,
            safecrlf,
            ignore_case,
            work_tree: work_tree.map(Path::to_owned),
            git_dir: git_dir.map(Path::to_owned),
            attributes_file,
            system_attributes,
            config: config.clone(),
        })
    }

    pub fn convert_to_git(
        &self,
        path: &[u8],
        data: &[u8],
        write_object: bool,
    ) -> Result<Converted> {
        let values = self.attributes_for(path);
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
        let data = if matches!(values.get(b"ident".as_slice()), Some(AttrValue::True)) {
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

    fn conversion_action(&self, values: &HashMap<Vec<u8>, AttrValue>) -> CrlfAction {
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

    fn apply_filter(&self, path: &[u8], values: &HashMap<Vec<u8>, AttrValue>) -> Result<()> {
        let Some(AttrValue::Value(name)) = values.get(b"filter".as_slice()) else {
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

    fn attributes_for(&self, path: &[u8]) -> HashMap<Vec<u8>, AttrValue> {
        let mut stack: Vec<AttrFile> = Vec::new();
        let mut macros: HashMap<Vec<u8>, Vec<AttrState>> = HashMap::new();
        let mut add = |file: AttrFile, macros: &mut HashMap<Vec<u8>, Vec<AttrState>>| {
            for (name, states) in &file.macros {
                macros.entry(name.clone()).or_insert_with(|| states.clone());
            }
            stack.push(file);
        };

        add(parse_attr_bytes(b"[attr]binary -diff -merge -text", b"", true), &mut macros);
        if self.system_attributes
            && let Some(file) = read_attr_path(Path::new("/etc/gitattributes"), b"", true)
        {
            add(file, &mut macros);
        }
        if let Some(path) = &self.attributes_file
            && let Some(file) = read_attr_path(path, b"", true)
        {
            add(file, &mut macros);
        }
        if let Some(work_tree) = &self.work_tree {
            if let Some(file) = read_attr_path(&work_tree.join(".gitattributes"), b"", false) {
                add(file, &mut macros);
            }
            let mut dirlen = 0;
            for (index, &byte) in path.iter().enumerate() {
                if byte == b'/' && index + 1 < path.len() {
                    dirlen = index;
                }
            }
            let mut directory: Vec<u8> = Vec::new();
            while directory.len() < dirlen {
                let mut end = directory.len();
                if end < dirlen && path.get(end) == Some(&b'/') {
                    end += 1;
                }
                while end < dirlen && path.get(end) != Some(&b'/') {
                    end += 1;
                }
                if !directory.is_empty() {
                    directory.push(b'/');
                }
                let start = directory.len();
                if end > start {
                    directory.extend_from_slice(&path[start..end]);
                }
                let relative = std::ffi::OsStr::from_bytes(&directory);
                let file_path = work_tree.join(relative).join(".gitattributes");
                let base = directory.clone();
                if let Some(file) = read_attr_path(&file_path, &base, false) {
                    add(file, &mut macros);
                }
            }
        }
        if let Some(git_dir) = &self.git_dir
            && let Some(file) = read_attr_path(&git_dir.join("info/attributes"), b"", true)
        {
            add(file, &mut macros);
        }

        let mut values = HashMap::new();
        for file in stack.iter().rev() {
            for rule in file.rules.iter().rev() {
                if pattern_matches(&rule.pattern, &file.base, path, self.ignore_case) {
                    fill_rule(rule, &macros, &mut values);
                }
            }
        }
        values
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

fn xdg_config_home(environment: &Environment, name: &[u8]) -> Option<PathBuf> {
    if let Some(config) = environment.get("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
        let mut path = config.as_bytes().to_vec();
        path.extend_from_slice(b"/git/");
        path.extend_from_slice(name);
        return Some(PathBuf::from(std::ffi::OsStr::from_bytes(&path)));
    }
    let home = environment.get("HOME")?;
    let mut path = home.as_bytes().to_vec();
    path.extend_from_slice(b"/.config/git/");
    path.extend_from_slice(name);
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(&path)))
}

use std::os::unix::ffi::OsStrExt as _;

#[derive(Clone, Debug)]
enum AttrValue {
    True,
    False,
    Unset,
    Value(Vec<u8>),
}

#[derive(Clone, Debug)]
struct AttrState {
    name: Vec<u8>,
    value: AttrValue,
}

#[derive(Clone, Debug)]
struct Pattern {
    text: Vec<u8>,
    nodir: bool,
    must_be_dir: bool,
    endswith: bool,
}

#[derive(Clone, Debug)]
struct Rule {
    pattern: Pattern,
    states: Vec<AttrState>,
}

#[derive(Clone, Debug)]
struct AttrFile {
    base: Vec<u8>,
    rules: Vec<Rule>,
    macros: Vec<(Vec<u8>, Vec<AttrState>)>,
}

fn read_attr_path(path: &Path, base: &[u8], allow_macro: bool) -> Option<AttrFile> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() >= ATTR_MAX_FILE_SIZE {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    Some(parse_attr_bytes(&bytes, base, allow_macro))
}

fn parse_attr_bytes(bytes: &[u8], base: &[u8], allow_macro: bool) -> AttrFile {
    let mut rules = Vec::new();
    let mut macros = Vec::new();
    let text = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    for line in text.split(|&byte| byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.len() >= ATTR_MAX_LINE_LENGTH {
            continue;
        }
        let start = line.iter().position(|byte| !is_blank(*byte)).unwrap_or(line.len());
        let line = &line[start..];
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        let (token, rest) = if line[0] == b'"' {
            match unquote_c_style(line) {
                Some((pattern, end)) => (pattern, &line[end..]),
                None => {
                    let end = line.iter().position(|byte| is_blank(*byte)).unwrap_or(line.len());
                    (line[..end].to_vec(), &line[end..])
                }
            }
        } else {
            let end = line.iter().position(|byte| is_blank(*byte)).unwrap_or(line.len());
            (line[..end].to_vec(), &line[end..])
        };
        let is_macro = allow_macro
            && token.len() > MACRO_PREFIX.len()
            && token.starts_with(MACRO_PREFIX);
        if is_macro {
            let remainder = &token[MACRO_PREFIX.len()..];
            let start = remainder.iter().position(|byte| !is_blank(*byte)).unwrap_or(remainder.len());
            let remainder = &remainder[start..];
            let end = remainder.iter().position(|byte| is_blank(*byte)).unwrap_or(remainder.len());
            let name = &remainder[..end];
            if !valid_attr_name(name) {
                continue;
            }
            let Some(states) = parse_states(rest) else { continue };
            macros.push((name.to_vec(), states));
            continue;
        }
        let Some(pattern) = parse_pattern(&token) else { continue };
        let Some(states) = parse_states(rest) else { continue };
        rules.push(Rule { pattern, states });
    }
    AttrFile { base: base.to_vec(), rules, macros }
}

fn parse_pattern(token: &[u8]) -> Option<Pattern> {
    if token.first() == Some(&b'!') {
        return None;
    }
    let mut text = token;
    let mut must_be_dir = false;
    if text.last() == Some(&b'/') {
        text = &text[..text.len() - 1];
        must_be_dir = true;
    }
    let nodir = !text.contains(&b'/');
    let endswith = text.first() == Some(&b'*') && no_wildcard(&text[1..]);
    Some(Pattern { text: text.to_vec(), nodir, must_be_dir, endswith })
}

fn no_wildcard(text: &[u8]) -> bool {
    simple_length(text) == text.len()
}

fn simple_length(text: &[u8]) -> usize {
    text.iter().position(|byte| matches!(byte, b'*' | b'?' | b'[' | b'\\')).unwrap_or(text.len())
}

fn valid_attr_name(name: &[u8]) -> bool {
    !name.is_empty()
        && name[0] != b'-'
        && !name.starts_with(b"builtin_")
        && name
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_'))
}

fn parse_states(rest: &[u8]) -> Option<Vec<AttrState>> {
    let mut rest = trim_start_blank(rest);
    let mut states = Vec::new();
    while !rest.is_empty() {
        let end = rest.iter().position(|byte| is_blank(*byte)).unwrap_or(rest.len());
        let token = &rest[..end];
        let equals = token.iter().position(|&byte| byte == b'=');
        let base = match equals {
            Some(at) => &token[..at],
            None => token,
        };
        let (name, value) = match base.first() {
            Some(b'-') => (&base[1..], AttrValue::False),
            Some(b'!') => (&base[1..], AttrValue::Unset),
            _ => match equals {
                Some(at) => (base, AttrValue::Value(token[at + 1..].to_vec())),
                None => (base, AttrValue::True),
            },
        };
        if !valid_attr_name(name) {
            return None;
        }
        states.push(AttrState { name: name.to_vec(), value });
        rest = trim_start_blank(&rest[end..]);
    }
    Some(states)
}

fn trim_start_blank(text: &[u8]) -> &[u8] {
    let start = text.iter().position(|byte| !is_blank(*byte)).unwrap_or(text.len());
    &text[start..]
}

fn is_blank(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

/// Reads a C-style quoted string at the start of `input`, returning the content and bytes
/// consumed. Upstream `unquote_c_style`.
pub fn unquote_c_style(input: &[u8]) -> Option<(Vec<u8>, usize)> {
    if input.first() != Some(&b'"') {
        return None;
    }
    let mut out = Vec::new();
    let mut at = 1;
    loop {
        let byte = *input.get(at)?;
        at += 1;
        match byte {
            b'"' => return Some((out, at)),
            b'\\' => {
                let escape = *input.get(at)?;
                at += 1;
                let decoded = match escape {
                    b'a' => 0x07,
                    b'b' => 0x08,
                    b'f' => 0x0c,
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'v' => 0x0b,
                    b'\\' | b'"' => escape,
                    b'0'..=b'3' => {
                        let d1 = *input.get(at)?;
                        let d2 = *input.get(at + 1)?;
                        if !(b'0'..=b'7').contains(&d1) || !(b'0'..=b'7').contains(&d2) {
                            return None;
                        }
                        at += 2;
                        ((escape - b'0') << 6) | ((d1 - b'0') << 3) | (d2 - b'0')
                    }
                    _ => return None,
                };
                out.push(decoded);
            }
            _ => out.push(byte),
        }
    }
}

fn fill_rule(
    rule: &Rule,
    macros: &HashMap<Vec<u8>, Vec<AttrState>>,
    values: &mut HashMap<Vec<u8>, AttrValue>,
) {
    let mut todo: Vec<(&[u8], &AttrValue)> =
        rule.states.iter().map(|state| (state.name.as_slice(), &state.value)).collect();
    while let Some((name, value)) = todo.pop() {
        if values.contains_key(name) {
            continue;
        }
        values.insert(name.to_vec(), value.clone());
        if matches!(value, AttrValue::True)
            && let Some(states) = macros.get(name)
        {
            for state in states {
                todo.push((state.name.as_slice(), &state.value));
            }
        }
    }
}

fn pattern_matches(pattern: &Pattern, base: &[u8], path: &[u8], ignore_case: bool) -> bool {
    let is_dir = path.last() == Some(&b'/');
    if pattern.must_be_dir && !is_dir {
        return false;
    }
    let path = if is_dir { &path[..path.len() - 1] } else { path };
    if pattern.nodir {
        let basename = match path.iter().rposition(|&byte| byte == b'/') {
            Some(at) => &path[at + 1..],
            None => path,
        };
        if !wildcard_pattern(&pattern.text) {
            return pattern.text.len() == basename.len()
                && eq_bytes(pattern.text.as_slice(), basename, ignore_case);
        }
        if pattern.endswith {
            let suffix = &pattern.text[1..];
            return basename.len() >= suffix.len()
                && eq_bytes(suffix, &basename[basename.len() - suffix.len()..], ignore_case);
        }
        wildmatch(&pattern.text, basename, ignore_case, false)
    } else {
        let mut text = pattern.text.as_slice();
        if text.first() == Some(&b'/') {
            text = &text[1..];
        }
        let relative = if base.is_empty() {
            path
        } else {
            let Some(rest) = path.strip_prefix(base) else { return false };
            let Some(rest) = rest.strip_prefix(b"/") else { return false };
            rest
        };
        wildmatch(text, relative, ignore_case, true)
    }
}

fn wildcard_pattern(text: &[u8]) -> bool {
    !no_wildcard(text)
}

fn eq_bytes(left: &[u8], right: &[u8], ignore_case: bool) -> bool {
    if ignore_case {
        left.eq_ignore_ascii_case(right)
    } else {
        left == right
    }
}

fn fold(byte: u8, ignore_case: bool) -> u8 {
    if ignore_case { byte.to_ascii_lowercase() } else { byte }
}

fn wildmatch(pattern: &[u8], text: &[u8], ignore_case: bool, pathname: bool) -> bool {
    match pattern {
        [] => text.is_empty(),
        [b'\\', escape, rest @ ..] => match text.split_first() {
            Some((&first, tail)) => {
                fold(first, ignore_case) == fold(*escape, ignore_case)
                    && wildmatch(rest, tail, ignore_case, pathname)
            }
            None => false,
        },
        [b'?', rest @ ..] => match text.split_first() {
            Some((&first, tail)) if !pathname || first != b'/' => {
                wildmatch(rest, tail, ignore_case, pathname)
            }
            _ => false,
        },
        [b'*', ..] => {
            let mut stars = 0;
            while pattern.get(stars) == Some(&b'*') {
                stars += 1;
            }
            let double = stars >= 2;
            let rest = &pattern[stars..];
            if double && rest.first() == Some(&b'/') {
                return wildmatch(&rest[1..], text, ignore_case, pathname)
                    || (!text.is_empty() && wildmatch(pattern, &text[1..], ignore_case, pathname));
            }
            if wildmatch(rest, text, ignore_case, pathname) {
                return true;
            }
            if double {
                return !text.is_empty()
                    && wildmatch(pattern, &text[1..], ignore_case, pathname);
            }
            match text.split_first() {
                Some((&first, tail)) if !pathname || first != b'/' => {
                    wildmatch(pattern, tail, ignore_case, pathname)
                }
                _ => false,
            }
        }
        [b'[', class @ ..] => match parse_class(class) {
            Some(CharClass { ranges, negate, rest: after }) => match text.split_first() {
                Some((&first, tail)) => {
                    let folded = fold(first, ignore_case);
                    let inside = ranges.iter().any(|&(low, high)| low <= folded && folded <= high);
                    if (!pathname || first != b'/') && (inside != negate) {
                        wildmatch(after, tail, ignore_case, pathname)
                    } else {
                        false
                    }
                }
                None => false,
            },
            None => match text.split_first() {
                Some((&first, tail)) => {
                    first == b'[' && wildmatch(&pattern[1..], tail, ignore_case, pathname)
                }
                None => false,
            },
        },
        [first, rest @ ..] => match text.split_first() {
            Some((&byte, tail)) => {
                fold(byte, ignore_case) == fold(*first, ignore_case)
                    && wildmatch(rest, tail, ignore_case, pathname)
            }
            None => false,
        },
    }
}

struct CharClass<'a> {
    ranges: Vec<(u8, u8)>,
    negate: bool,
    rest: &'a [u8],
}

fn parse_class(class: &[u8]) -> Option<CharClass<'_>> {
    let mut at = 0;
    let negate = matches!(class.first(), Some(b'!' | b'^'));
    if negate {
        at += 1;
    }
    let start = at;
    let mut ranges: Vec<(u8, u8)> = Vec::new();
    while at < class.len() && class[at] != b']' {
        let low = if class[at] == b'\\' && at + 1 < class.len() {
            at += 1;
            class[at]
        } else {
            class[at]
        };
        at += 1;
        if at + 1 < class.len() && class[at] == b'-' && class[at + 1] != b']' {
            at += 1;
            let high = if class[at] == b'\\' && at + 1 < class.len() {
                at += 1;
                class[at]
            } else {
                class[at]
            };
            at += 1;
            ranges.push((low, high));
        } else {
            ranges.push((low, low));
        }
    }
    if at >= class.len() || class[at] != b']' || at == start {
        return None;
    }
    Some(CharClass { ranges, negate, rest: &class[at + 1..] })
}

fn crlf_attr(value: Option<&AttrValue>) -> CrlfAction {
    match value {
        Some(AttrValue::True) => CrlfAction::Text,
        Some(AttrValue::False) => CrlfAction::Binary,
        Some(AttrValue::Value(value)) if value == b"input" => CrlfAction::TextInput,
        Some(AttrValue::Value(value)) if value == b"auto" => CrlfAction::Auto,
        _ => CrlfAction::Undefined,
    }
}

fn eol_attr(value: Option<&AttrValue>) -> EolValue {
    match value {
        Some(AttrValue::Value(value)) if value == b"lf" => EolValue::Lf,
        Some(AttrValue::Value(value)) if value == b"crlf" => EolValue::Crlf,
        _ => EolValue::Unset,
    }
}

fn encoding_attr(value: Option<&AttrValue>) -> Result<Option<Vec<u8>>> {
    match value {
        None | Some(AttrValue::Unset) => Ok(None),
        Some(AttrValue::True | AttrValue::False) => {
            Err(Error::fatal("true/false are no valid working-tree-encodings"))
        }
        Some(AttrValue::Value(value)) if value.is_empty() => Ok(None),
        Some(AttrValue::Value(value))
            if value.eq_ignore_ascii_case(b"utf-8") || value.eq_ignore_ascii_case(b"utf8") =>
        {
            Ok(None)
        }
        Some(AttrValue::Value(value)) => Ok(Some(value.clone())),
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
    use crate::config::Config;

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

    #[test]
    fn quoted_paths_unquote_like_c_style() {
        assert_eq!(unquote_c_style(b"\"a\\tb\\001\" rest"), Some((b"a\tb\x01".to_vec(), 10)));
        assert_eq!(unquote_c_style(b"\"open"), None);
    }
}
