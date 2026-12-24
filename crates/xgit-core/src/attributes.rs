//! `.gitattributes`: which attributes a path has. Files nearer the path win over farther ones,
//! `info/attributes` over both, and the global and system files come last.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io::Read as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use crate::Result;
use crate::config::{Config, xdg_config_home};
use crate::environment::Environment;
use crate::error::errno_text;
use crate::quote::unquote_c_style;
use crate::wildmatch::{self, Flags};

const MAX_FILE_SIZE: u64 = 100 * 1024 * 1024;
const MAX_LINE_LENGTH: usize = 2048;
const MACRO_PREFIX: &[u8] = b"[attr]";

pub type Values = HashMap<Vec<u8>, Value>;

/// Where attributes come from in one repository.
#[derive(Clone, Debug)]
pub struct Attributes {
    ignore_case: bool,
    system: bool,
    global: Option<PathBuf>,
    work_tree: Option<PathBuf>,
    git_dir: Option<PathBuf>,
}

impl Attributes {
    pub fn load(
        environment: &Environment,
        config: &Config,
        work_tree: Option<&Path>,
        git_dir: Option<&Path>,
    ) -> Result<Self> {
        Ok(Self {
            ignore_case: config.flag("core.ignorecase")?.unwrap_or(false),
            system: !environment.flag("GIT_ATTR_NOSYSTEM", false)?,
            global: match config.get("core.attributesfile") {
                Some(entry) => Some(entry.path(environment)?),
                None => xdg_config_home(environment, b"attributes"),
            },
            work_tree: work_tree.map(Path::to_owned),
            git_dir: git_dir.map(Path::to_owned),
        })
    }

    /// Every attribute set for `path`, which is relative to the worktree root.
    pub fn get(&self, path: &[u8]) -> Values {
        self.get_with_warnings(path).0
    }

    /// Like [`Self::get`], also returning the warning payloads that upstream prints while
    /// reading attribute files (unreadable files, symlinks, and files that are too large).
    pub fn get_with_warnings(&self, path: &[u8]) -> (Values, Vec<Vec<u8>>) {
        let mut stack: Vec<AttrFile> = Vec::new();
        let mut macros: HashMap<Vec<u8>, Vec<Assignment>> = HashMap::new();
        let mut warnings = Vec::new();
        let builtin = parse(b"[attr]binary -diff -merge -text", b"", true);
        for (name, states) in &builtin.macros {
            macros.insert(name.clone(), states.clone());
        }
        stack.push(builtin);
        if self.system
            && let Some(file) = read_file(
                Path::new("/etc/gitattributes"),
                Path::new("/etc/gitattributes").as_os_str().as_bytes(),
                b"",
                true,
                false,
                &mut warnings,
            )
        {
            add_attr_file(&mut stack, &mut macros, file);
        }
        if let Some(path) = &self.global
            && let Some(file) = read_file(path, path.as_os_str().as_bytes(), b"", true, false, &mut warnings)
        {
            add_attr_file(&mut stack, &mut macros, file);
        }
        if let Some(work_tree) = &self.work_tree {
            let root = work_tree.join(".gitattributes");
            if let Some(file) = read_file(&root, b".gitattributes", b"", true, true, &mut warnings) {
                add_attr_file(&mut stack, &mut macros, file);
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
                let relative = OsStr::from_bytes(&directory);
                let file_path = work_tree.join(relative).join(".gitattributes");
                let mut display = directory.clone();
                display.extend_from_slice(b"/.gitattributes");
                let base = directory.clone();
                if let Some(file) =
                    read_file(&file_path, &display, &base, false, true, &mut warnings)
                {
                    add_attr_file(&mut stack, &mut macros, file);
                }
            }
        }
        if let Some(git_dir) = &self.git_dir {
            let info = git_dir.join("info/attributes");
            if let Some(file) =
                read_file(&info, info.as_os_str().as_bytes(), b"", true, false, &mut warnings)
            {
                add_attr_file(&mut stack, &mut macros, file);
            }
        }

        let mut values = HashMap::new();
        for file in stack.iter().rev() {
            for rule in file.rules.iter().rev() {
                if pattern_matches(&rule.pattern, &file.base, path, self.ignore_case) {
                    fill_rule(rule, &macros, &mut values);
                }
            }
        }
        (values, warnings)
    }
}

fn add_attr_file(
    stack: &mut Vec<AttrFile>,
    macros: &mut HashMap<Vec<u8>, Vec<Assignment>>,
    file: AttrFile,
) {
    for (name, states) in &file.macros {
        macros.insert(name.clone(), states.clone());
    }
    stack.push(file);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    True,
    False,
    Unset,
    Value(Vec<u8>),
}

#[derive(Clone, Debug)]
struct Assignment {
    name: Vec<u8>,
    value: Value,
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
    states: Vec<Assignment>,
}

#[derive(Clone, Debug)]
struct AttrFile {
    base: Vec<u8>,
    rules: Vec<Rule>,
    macros: Vec<(Vec<u8>, Vec<Assignment>)>,
}

fn path_message(prefix: &[u8], path: &[u8], suffix: &[u8]) -> Vec<u8> {
    let mut text = Vec::with_capacity(prefix.len() + path.len() + suffix.len());
    text.extend_from_slice(prefix);
    text.extend_from_slice(path);
    text.extend_from_slice(suffix);
    text
}

fn read_file(
    path: &Path,
    display: &[u8],
    base: &[u8],
    allow_macro: bool,
    nofollow: bool,
    warnings: &mut Vec<Vec<u8>>,
) -> Option<AttrFile> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    if nofollow {
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(error) => {
            if !matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) {
                let reason = format!(": {}", errno_text(&error));
                warnings.push(path_message(b"unable to access '", display, format!("'{}", reason).as_bytes()));
            }
            return None;
        }
    };
    let metadata = match file.metadata() {
        Ok(metadata) => metadata,
        Err(error) => {
            let reason = format!(": {}", errno_text(&error));
            warnings.push(path_message(
                b"cannot fstat gitattributes file '",
                display,
                format!("'{}", reason).as_bytes(),
            ));
            return None;
        }
    };
    if !metadata.is_file() {
        return None;
    }
    if metadata.len() >= MAX_FILE_SIZE {
        warnings.push(path_message(b"ignoring overly large gitattributes file '", display, b"'"));
        return None;
    }
    let mut bytes = Vec::new();
    if let Err(error) = file.read_to_end(&mut bytes) {
        let reason = format!(": {}", errno_text(&error));
        warnings.push(path_message(b"unable to access '", display, format!("'{}", reason).as_bytes()));
        return None;
    }
    Some(parse(&bytes, base, allow_macro))
}

fn parse(bytes: &[u8], base: &[u8], allow_macro: bool) -> AttrFile {
    let mut rules = Vec::new();
    let mut macros = Vec::new();
    let text = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    for line in text.split(|&byte| byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.len() >= MAX_LINE_LENGTH {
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
        let starts_macro = token.len() > MACRO_PREFIX.len() && token.starts_with(MACRO_PREFIX);
        if starts_macro {
            if !allow_macro {
                continue;
            }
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

fn parse_states(rest: &[u8]) -> Option<Vec<Assignment>> {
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
            Some(b'-') => (&base[1..], Value::False),
            Some(b'!') => (&base[1..], Value::Unset),
            _ => match equals {
                Some(at) => (base, Value::Value(token[at + 1..].to_vec())),
                None => (base, Value::True),
            },
        };
        if !valid_attr_name(name) {
            return None;
        }
        states.push(Assignment { name: name.to_vec(), value });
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

fn fill_rule(
    rule: &Rule,
    macros: &HashMap<Vec<u8>, Vec<Assignment>>,
    values: &mut HashMap<Vec<u8>, Value>,
) {
    let mut todo: Vec<(&[u8], &Value)> =
        rule.states.iter().map(|state| (state.name.as_slice(), &state.value)).collect();
    while let Some((name, value)) = todo.pop() {
        if values.contains_key(name) {
            continue;
        }
        values.insert(name.to_vec(), value.clone());
        if matches!(value, Value::True)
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
        wildmatch::matches(&pattern.text, basename, Flags { ignore_case, pathname: false })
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
        wildmatch::matches(text, relative, Flags { ignore_case, pathname: true })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearer_files_and_later_macros_win() {
        let root = std::env::temp_dir().join(format!("xgit-attributes-{}", std::process::id()));
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::create_dir_all(root.join("git/info")).unwrap();
        fs::write(root.join("global"), "[attr]kind color=blue\n*.c kind\n").unwrap();
        fs::write(root.join("git/info/attributes"), "[attr]kind color=red\n").unwrap();
        fs::write(root.join(".gitattributes"), "*.c size=1 -text\n/top only\n").unwrap();
        fs::write(root.join("sub/.gitattributes"), "[a-c]*.c size=2\n").unwrap();
        let attributes = Attributes {
            ignore_case: false,
            system: false,
            global: Some(root.join("global")),
            work_tree: Some(root.clone()),
            git_dir: Some(root.join("git")),
        };
        let value = |path: &str, name: &str| attributes.get(path.as_bytes()).remove(name.as_bytes());
        let text = |value: &str| Some(Value::Value(value.as_bytes().to_vec()));
        assert_eq!(value("a.c", "color"), text("red"));
        assert_eq!(value("a.c", "size"), text("1"));
        assert_eq!(value("sub/a.c", "size"), text("2"));
        assert_eq!(value("sub/x.c", "size"), text("1"));
        assert_eq!(value("sub/a.c", "text"), Some(Value::False));
        assert_eq!(value("sub/top", "only"), None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn in_tree_attributes_do_not_follow_symlinks_and_warn() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("xgit-attributes-link-{}", std::process::id()));
        fs::create_dir_all(root.join("git/info")).unwrap();
        fs::write(root.join("real"), "*.c color=red\n").unwrap();
        symlink(root.join("real"), root.join(".gitattributes")).unwrap();
        let attributes = Attributes {
            ignore_case: false,
            system: false,
            global: None,
            work_tree: Some(root.clone()),
            git_dir: Some(root.join("git")),
        };
        let (values, warnings) = attributes.get_with_warnings(b"a.c");
        assert!(!values.contains_key(b"color".as_slice()));
        assert_eq!(warnings.len(), 1);
        let text = String::from_utf8(warnings[0].clone()).unwrap();
        assert!(text.starts_with("unable to access '.gitattributes': "), "{text}");
        assert!(text.contains("Too many levels of symbolic links"), "{text}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn overly_large_in_tree_attributes_are_ignored_with_a_warning() {
        let root = std::env::temp_dir().join(format!("xgit-attributes-big-{}", std::process::id()));
        fs::create_dir_all(root.join("git/info")).unwrap();
        let file = fs::File::create(root.join(".gitattributes")).unwrap();
        file.set_len(MAX_FILE_SIZE).unwrap();
        let attributes = Attributes {
            ignore_case: false,
            system: false,
            global: None,
            work_tree: Some(root.clone()),
            git_dir: Some(root.join("git")),
        };
        let (values, warnings) = attributes.get_with_warnings(b"a.c");
        assert!(values.is_empty());
        assert_eq!(warnings.len(), 1);
        let text = String::from_utf8(warnings[0].clone()).unwrap();
        assert_eq!(text, "ignoring overly large gitattributes file '.gitattributes'");
        fs::remove_dir_all(root).unwrap();
    }
}
