//! `.gitattributes`: which attributes a path has. Files nearer the path win over farther ones,
//! `info/attributes` over both, and the global and system files come last.

use std::cell::{OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::Read as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use crate::config::{Config, xdg_config_home};
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::index::{Index, Stage, checked_out_commit};
use crate::object::ObjectKind;
use crate::object_name::{Answer, Hint, ObjectNames, Options};
use crate::odb::{Notice, Odb, ReadError};
use crate::oid::Oid;
use crate::quote::unquote_c_style;
use crate::refs::Refs;
use crate::repository::Repository;
use crate::tree::{self, Mode};
use crate::wildmatch::{self, Flags};
use crate::{Error, Result};

const MAX_FILE_SIZE: u64 = 100 * 1024 * 1024;
const MAX_LINE_LENGTH: usize = 2048;
const MACRO_PREFIX: &[u8] = b"[attr]";
const BUILTIN: &[u8] = b"[attr]binary -diff -merge -text";
const INFO_ATTRIBUTES: &str = "info/attributes";
const GITATTRIBUTES: &str = ".gitattributes";

pub type Values = HashMap<Vec<u8>, Value>;
/// An attribute and its value.
pub type Row = (Vec<u8>, Value);
pub type QueryItem = (Vec<u8>, Option<Value>);

/// Which side of the index and work tree attributes are read from. Upstream
/// `enum git_attr_direction`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Checkin,
    Checkout,
    Index,
}

/// Where attributes that are not in the worktree are read from.
#[derive(Clone, Copy, Debug, Default)]
pub struct Sources<'a> {
    pub repository: Option<&'a Repository>,
    pub odb: Option<&'a Odb>,
    /// Without one the index counts as empty.
    pub index: Option<&'a Index>,
}

/// Where attributes come from in one repository.
#[derive(Clone, Debug)]
pub struct Attributes {
    ignore_case: bool,
    system: bool,
    global: Option<PathBuf>,
    work_tree: Option<PathBuf>,
    common_dir: Option<PathBuf>,
    environment: Environment,
    direction: Direction,
    /// `attr.tree`.
    configured_source: Option<Vec<u8>>,
    /// The tree that is read in place of the worktree, once something asked for attributes.
    source: OnceCell<Option<Oid>>,
    cache: RefCell<HashMap<CacheKey, Cached>>,
    interned: RefCell<Interned>,
}

#[derive(Clone, Copy)]
struct Place<'a> {
    sources: Sources<'a>,
    /// Read in place of the worktree and the index.
    tree: Option<Oid>,
}

#[derive(Clone, Debug)]
struct Cached {
    file: Option<AttrFile>,
}

#[derive(Clone, Debug, Default)]
struct Interned {
    order: Vec<Vec<u8>>,
    seen: HashSet<Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum CacheKey {
    File {
        path: PathBuf,
        display: Vec<u8>,
        base: Vec<u8>,
        allow_macro: bool,
        nofollow: bool,
    },
    Blob {
        oid: Oid,
        display: Vec<u8>,
        base: Vec<u8>,
        allow_macro: bool,
    },
}

impl Attributes {
    pub fn load(
        environment: &Environment,
        config: &Config,
        work_tree: Option<&Path>,
        common_dir: Option<&Path>,
    ) -> Result<Self> {
        Ok(Self {
            ignore_case: config.flag("core.ignorecase")?.unwrap_or(false),
            system: !environment.flag("GIT_ATTR_NOSYSTEM", false)?,
            global: match config.get("core.attributesfile") {
                Some(entry) => entry.path(environment)?,
                None => xdg_config_home(environment, b"attributes"),
            },
            work_tree: work_tree.map(Path::to_owned),
            common_dir: common_dir.map(Path::to_owned),
            environment: environment.clone(),
            direction: Direction::Checkin,
            configured_source: config.string("attr.tree")?.map(<[u8]>::to_vec),
            source: OnceCell::new(),
            cache: RefCell::default(),
            interned: RefCell::default(),
        })
    }

    /// Upstream `git_attr_set_direction`.
    pub fn set_direction(&mut self, direction: Direction) {
        if self.direction != direction {
            self.cache.borrow_mut().clear();
        }
        self.direction = direction;
    }

    /// Reads from this tree, whatever the environment and the settings say.
    pub fn set_source(&mut self, tree: Oid) {
        self.source = OnceCell::from(Some(tree));
    }

    /// Upstream `default_attr_source`.
    fn source(&self, sources: Sources<'_>) -> Result<Option<Oid>> {
        if let Some(source) = self.source.get() {
            return Ok(*source);
        }
        let source = self.resolve_source(sources)?;
        Ok(*self.source.get_or_init(|| source))
    }

    /// Upstream `compute_default_attr_source`.
    fn resolve_source(&self, sources: Sources<'_>) -> Result<Option<Oid>> {
        let demanded = self.environment.get("GIT_ATTR_SOURCE").map(OsStr::as_bytes);
        let Some(name) = demanded.or(self.configured_source.as_deref()) else { return Ok(None) };
        let failure = |text: &str| if demanded.is_some() { Err(Error::fatal(text)) } else { Ok(None) };
        let (Some(repository), Some(odb)) = (sources.repository, sources.odb) else {
            return failure("cannot use --attr-source or GIT_ATTR_SOURCE without repo");
        };
        match resolve_treeish(repository, &self.environment, odb, name)? {
            Some(oid) => Ok(Some(oid)),
            None => failure("bad --attr-source or GIT_ATTR_SOURCE"),
        }
    }

    fn intern(&self, name: &[u8]) {
        let mut interned = self.interned.borrow_mut();
        if interned.seen.insert(name.to_vec()) {
            interned.order.push(name.to_vec());
        }
    }

    /// Every attribute set for `path`, which is relative to the worktree root.
    pub fn get(&self, sources: Sources<'_>, path: &[u8]) -> Result<Values> {
        Ok(self.collect(sources, path)?.0)
    }

    /// Every attribute set for `path` and the messages reading attribute files produced, in the
    /// order upstream prints them.
    pub(crate) fn get_with_notices(
        &self,
        sources: Sources<'_>,
        path: &[u8],
    ) -> Result<(Values, Vec<Notice>)> {
        self.collect(sources, path)
    }

    /// Like [`Self::get`], also returning the warning payloads that upstream prints while
    /// reading attribute files (unreadable files, symlinks, and files that are too large).
    pub fn get_with_warnings(&self, sources: Sources<'_>, path: &[u8]) -> Result<(Values, Vec<Vec<u8>>)> {
        let (values, notices) = self.get_with_notices(sources, path)?;
        let warnings = notices
            .into_iter()
            .filter_map(|notice| match notice {
                Notice::Warning(text) => Some(text),
                _ => None,
            })
            .collect();
        Ok((values, warnings))
    }

    /// The values of the named attributes, in the order asked. `None` is `unspecified`.
    /// Upstream `git_check_attr` plus `output_attr`'s value.
    pub fn query(
        &self,
        sources: Sources<'_>,
        path: &[u8],
        names: &[Vec<u8>],
    ) -> Result<(Vec<QueryItem>, Vec<Notice>)> {
        let (values, notices) = self.collect(sources, path)?;
        let mut items = Vec::with_capacity(names.len());
        for name in names {
            let value = match values.get(name) {
                Some(value) => Some(value.clone()),
                None if name == b"builtin_objectmode" => self.builtin_object_mode(sources, path)?,
                None => None,
            };
            items.push((name.clone(), value));
        }
        Ok((items, notices))
    }

    /// Every attribute set for `path`, in the order the names were first seen. Upstream
    /// `git_all_attrs`.
    pub fn query_all(&self, sources: Sources<'_>, path: &[u8]) -> Result<(Vec<Row>, Vec<Notice>)> {
        let (values, notices) = self.collect(sources, path)?;
        let interned = self.interned.borrow();
        let mut items = Vec::new();
        for name in &interned.order {
            if let Some(value) = values.get(name)
                && !matches!(value, Value::Unset)
            {
                items.push((name.clone(), value.clone()));
            }
        }
        Ok((items, notices))
    }

    fn collect(&self, sources: Sources<'_>, path: &[u8]) -> Result<(Values, Vec<Notice>)> {
        let mut notices = Vec::new();
        let place = Place { sources, tree: self.source(sources)? };

        let builtin = self.parse(BUILTIN, b"[builtin]", b"", true, false, &mut notices);

        let mut system = None;
        if self.system {
            let path = Path::new("/etc/gitattributes");
            let (file, more) =
                self.read_file(path, b"/etc/gitattributes", b"", true, false);
            notices.extend(more);
            system = file;
        }

        let mut global = None;
        if let Some(path) = &self.global {
            let (file, more) = self.read_file(path, path.as_os_str().as_bytes(), b"", true, false);
            notices.extend(more);
            global = file;
        }

        let (root, more) = self.read_attr(place, GITATTRIBUTES.as_bytes(), b"", true);
        notices.extend(more);

        let info = if let Some(common_dir) = &self.common_dir {
            let path = common_dir.join(INFO_ATTRIBUTES);
            let (file, more) = self.read_file(&path, path.as_os_str().as_bytes(), b"", true, false);
            notices.extend(more);
            file
        } else {
            None
        };

        let dirlen = path_dir_length(path);
        let mut dir_files = Vec::new();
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
            let mut attr_path = directory.clone();
            attr_path.push(b'/');
            attr_path.extend_from_slice(GITATTRIBUTES.as_bytes());
            let (file, more) = self.read_attr(place, &attr_path, &directory, false);
            notices.extend(more);
            dir_files.push(file);
            if directory.len() > end {
                directory.truncate(end);
            }
        }

        let mut stack: Vec<AttrFile> = Vec::new();
        stack.push(builtin);
        if let Some(file) = system {
            stack.push(file);
        }
        if let Some(file) = global {
            stack.push(file);
        }
        if let Some(file) = root {
            stack.push(file);
        }
        for file in dir_files.into_iter().flatten() {
            stack.push(file);
        }
        if let Some(file) = info {
            stack.push(file);
        }

        let mut macros: HashMap<Vec<u8>, Vec<Assignment>> = HashMap::new();
        for file in stack.iter().rev() {
            for (name, states) in file.macros.iter().rev() {
                if !macros.contains_key(name) {
                    macros.insert(name.clone(), states.clone());
                }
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
        Ok((values, notices))
    }

    fn read_attr(
        &self,
        place: Place<'_>,
        path: &[u8],
        base: &[u8],
        allow_macro: bool,
    ) -> (Option<AttrFile>, Vec<Notice>) {
        if self.direction == Direction::Index {
            return self.read_index(place.sources, path, base, allow_macro);
        }
        if let Some(tree) = place.tree {
            return self.read_tree(place.sources, &tree, path, path, base, allow_macro);
        }
        let Some(work_tree) = &self.work_tree else {
            return (None, Vec::new());
        };
        let file_path = work_tree.join(OsStr::from_bytes(path));
        match self.direction {
            Direction::Checkin => {
                let (file, notices) =
                    self.read_file(&file_path, path, base, allow_macro, true);
                if file.is_some() {
                    return (file, notices);
                }
                let (from_index, more) = self.read_index(place.sources, path, base, allow_macro);
                let mut notices = notices;
                notices.extend(more);
                (from_index, notices)
            }
            Direction::Checkout => {
                let (from_index, mut notices) = self.read_index(place.sources, path, base, allow_macro);
                if from_index.is_some() {
                    return (from_index, notices);
                }
                let (file, more) = self.read_file(&file_path, path, base, allow_macro, true);
                notices.extend(more);
                (file, notices)
            }
            Direction::Index => unreachable!(),
        }
    }

    fn read_index(
        &self,
        sources: Sources<'_>,
        path: &[u8],
        base: &[u8],
        allow_macro: bool,
    ) -> (Option<AttrFile>, Vec<Notice>) {
        let Some(index) = sources.index else {
            return (None, Vec::new());
        };
        let entries = index.entries();
        let at = entries.partition_point(|entry| entry.path.as_slice() < path);
        if at > 0 {
            let entry = &entries[at - 1];
            if entry.mode.is_directory() && entry.stage == Stage::Merged {
                let prefix: Vec<u8> = if entry.path.ends_with(b"/") {
                    entry.path.clone()
                } else {
                    [entry.path.as_slice(), b"/"].concat()
                };
                if let Some(relative) = path.strip_prefix(prefix.as_slice()) {
                    return self.read_tree(sources, &entry.oid, relative, path, base, allow_macro);
                }
            }
        }
        let start = entries.partition_point(|entry| entry.path.as_slice() < path);
        let mut found = None;
        for entry in &entries[start..] {
            if entry.path.as_slice() != path {
                break;
            }
            if entry.stage == Stage::Merged {
                found = Some(entry);
                break;
            }
            if entry.stage == Stage::Ours && found.is_none() {
                found = Some(entry);
            }
        }
        match found {
            Some(entry) => self.read_blob(sources, &entry.oid, path, base, allow_macro),
            None => (None, Vec::new()),
        }
    }

    fn read_tree(
        &self,
        sources: Sources<'_>,
        tree_oid: &Oid,
        relative: &[u8],
        display: &[u8],
        base: &[u8],
        allow_macro: bool,
    ) -> (Option<AttrFile>, Vec<Notice>) {
        let Some(odb) = sources.odb else { return (None, Vec::new()) };
        match tree::find(odb, tree_oid, relative) {
            Ok(Some(located)) => self.read_blob(sources, &located.oid, display, base, allow_macro),
            _ => (None, Vec::new()),
        }
    }

    fn read_blob(
        &self,
        sources: Sources<'_>,
        oid: &Oid,
        display: &[u8],
        base: &[u8],
        allow_macro: bool,
    ) -> (Option<AttrFile>, Vec<Notice>) {
        let key = CacheKey::Blob {
            oid: *oid,
            display: display.to_vec(),
            base: base.to_vec(),
            allow_macro,
        };
        if let Some(hit) = self.cache.borrow().get(&key) {
            return (hit.file.clone(), Vec::new());
        }
        let Some(odb) = sources.odb else { return (None, Vec::new()) };
        let mut notices = Vec::new();
        let file = match odb.read(oid) {
            Ok(Some(object)) if object.kind == ObjectKind::Blob => {
                if object.data.len() as u64 >= MAX_FILE_SIZE {
                    notices.push(Notice::Warning(path_message(
                        b"ignoring overly large gitattributes blob '",
                        display,
                        b"'",
                    )));
                    None
                } else {
                    let mut parse_notices = Vec::new();
                    let parsed =
                        self.parse(&object.data, display, base, allow_macro, false, &mut parse_notices);
                    notices.extend(parse_notices);
                    Some(parsed)
                }
            }
            Ok(_) => None,
            Err(ReadError::Corrupt(text)) => {
                notices.push(Notice::Error(text));
                None
            }
            Err(ReadError::Failed(_)) => None,
        };
        self.cache.borrow_mut().insert(key, Cached { file: file.clone() });
        (file, notices)
    }

    fn read_file(
        &self,
        path: &Path,
        display: &[u8],
        base: &[u8],
        allow_macro: bool,
        nofollow: bool,
    ) -> (Option<AttrFile>, Vec<Notice>) {
        let key = CacheKey::File {
            path: path.to_owned(),
            display: display.to_vec(),
            base: base.to_vec(),
            allow_macro,
            nofollow,
        };
        if let Some(hit) = self.cache.borrow().get(&key) {
            return (hit.file.clone(), Vec::new());
        }
        let mut notices = Vec::new();
        let mut options = fs::OpenOptions::new();
        options.read(true);
        if nofollow {
            options.custom_flags(libc::O_NOFOLLOW);
        }
        let file = match options.open(path) {
            Ok(file) => Some(file),
            Err(error) => {
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) {
                    None
                } else {
                    let reason = format!(": {}", errno_text(&error));
                    notices.push(Notice::Warning([
                        b"unable to access '".as_slice(),
                        display,
                        format!("'{}", reason).as_bytes(),
                    ]
                    .concat()));
                    None
                }
            }
        };
        let file = match file {
            Some(file) => {
                let metadata = match file.metadata() {
                    Ok(metadata) => Some(metadata),
                    Err(error) => {
                        let reason = format!(": {}", errno_text(&error));
                        notices.push(Notice::Warning([
                            b"cannot fstat gitattributes file '".as_slice(),
                            display,
                            format!("'{}", reason).as_bytes(),
                        ]
                        .concat()));
                        None
                    }
                };
                match metadata {
                    Some(metadata) if !metadata.is_file() => None,
                    Some(metadata) if metadata.len() >= MAX_FILE_SIZE => {
                        notices.push(Notice::Warning(path_message(
                            b"ignoring overly large gitattributes file '",
                            display,
                            b"'",
                        )));
                        None
                    }
                    Some(_) => {
                        let mut file = file;
                        let mut bytes = Vec::new();
                        match file.read_to_end(&mut bytes) {
                            Ok(_) => {
                                let mut parse_notices = Vec::new();
                                let parsed = self.parse(
                                    &bytes,
                                    display,
                                    base,
                                    allow_macro,
                                    true,
                                    &mut parse_notices,
                                );
                                notices.extend(parse_notices);
                                Some(parsed)
                            }
                            Err(error) => {
                                let reason = format!(": {}", errno_text(&error));
                                notices.push(Notice::Warning([
                                    b"unable to access '".as_slice(),
                                    display,
                                    format!("'{}", reason).as_bytes(),
                                ]
                                .concat()));
                                None
                            }
                        }
                    }
                    None => None,
                }
            }
            None => None,
        };
        self.cache.borrow_mut().insert(key, Cached { file: file.clone() });
        (file, notices)
    }

    fn builtin_object_mode(&self, sources: Sources<'_>, path: &[u8]) -> Result<Option<Value>> {
        let mode = if self.direction == Direction::Checkin {
            let full = match &self.work_tree {
                Some(root) => root.join(OsStr::from_bytes(path)),
                None => PathBuf::from(OsStr::from_bytes(path)),
            };
            let metadata = fs::symlink_metadata(&full).map_err(|error| {
                Error::Fatal(path_message(
                    b"unable to stat '",
                    path,
                    format!("': {}", errno_text(&error)).as_bytes(),
                ))
            })?;
            let mut mode = Mode::from_bits(metadata.mode() as u16);
            if mode.is_directory() {
                let entry = sources.index.map(|index| index.find(path, Stage::Merged)).transpose()?.flatten();
                match entry {
                    Some(entry) => {
                        if entry.mode == Mode::GITLINK {
                            mode = entry.mode;
                        }
                    }
                    None if checked_out_commit(&full)?.is_some() => mode = Mode::GITLINK,
                    None => {}
                }
            }
            mode
        } else {
            let Some(index) = sources.index else { return Ok(None) };
            match index.find(path, Stage::Merged)? {
                Some(entry) => entry.mode,
                None => return Ok(None),
            }
        };
        Ok(Some(Value::Value(format!("{:06o}", mode.bits()).into_bytes())))
    }

}

/// The object that `name` leads to, for a caller that wants a tree.
pub fn resolve_treeish(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    name: &[u8],
) -> Result<Option<Oid>> {
    let refs = Refs::open(repository)?;
    let names = ObjectNames::new(repository, environment, &repository.setup.directory, &refs, odb);
    let options = Options { hint: Hint::Treeish, ..Options::default() };
    Ok(match names.resolve(name, &options)? {
        Answer::Found(named) => Some(named.oid),
        _ => None,
    })
}

/// The directory part of `path` that contains its last real slash, ignoring a trailing slash.
fn path_dir_length(path: &[u8]) -> usize {
    let mut last_slash = None;
    for (at, &byte) in path.iter().enumerate() {
        if byte == b'/' && at + 1 < path.len() {
            last_slash = Some(at);
        }
    }
    last_slash.unwrap_or(0)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    True,
    False,
    Unset,
    Value(Vec<u8>),
}

impl Value {
    /// As `check-attr` prints it.
    pub fn display(&self) -> &[u8] {
        match self {
            Self::True => b"set",
            Self::False => b"unset",
            Self::Unset => b"unspecified",
            Self::Value(value) => value,
        }
    }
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

/// Whether `name` may be queried or defined at all: `-A-Za-z0-9_.`, not empty, not leading `-`.
pub fn valid_name(name: &[u8]) -> bool {
    !name.is_empty()
        && name[0] != b'-'
        && name
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_'))
}

fn reserved_name(name: &[u8]) -> bool {
    name.starts_with(b"builtin_")
}

fn path_message(prefix: &[u8], path: &[u8], suffix: &[u8]) -> Vec<u8> {
    let mut text = Vec::with_capacity(prefix.len() + path.len() + suffix.len());
    text.extend_from_slice(prefix);
    text.extend_from_slice(path);
    text.extend_from_slice(suffix);
    text
}

fn is_blank(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

fn trim_start_blank(text: &[u8]) -> &[u8] {
    let start = text.iter().position(|byte| !is_blank(*byte)).unwrap_or(text.len());
    &text[start..]
}

fn first_blank(text: &[u8]) -> usize {
    text.iter().position(|byte| is_blank(*byte)).unwrap_or(text.len())
}

fn no_wildcard(text: &[u8]) -> bool {
    simple_length(text) == text.len()
}

fn simple_length(text: &[u8]) -> usize {
    text.iter().position(|byte| matches!(byte, b'*' | b'?' | b'[' | b'\\')).unwrap_or(text.len())
}

fn parse_pattern(token: &[u8]) -> Pattern {
    let mut text = token;
    let mut must_be_dir = false;
    if text.last() == Some(&b'/') {
        text = &text[..text.len() - 1];
        must_be_dir = true;
    }
    let nodir = !text.contains(&b'/');
    let endswith = text.first() == Some(&b'*') && no_wildcard(&text[1..]);
    Pattern { text: text.to_vec(), nodir, must_be_dir, endswith }
}

fn parse_states(
    rest: &[u8],
    src: &[u8],
    lineno: usize,
    notices: &mut Vec<Notice>,
) -> Option<Vec<Assignment>> {
    let mut states = Vec::new();
    let mut rest = trim_start_blank(rest);
    while !rest.is_empty() {
        let end = first_blank(rest);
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
        if !valid_name(name) || reserved_name(name) {
            let text = message([
                &name as _,
                &" is not a valid attribute name: " as _,
                &src as _,
                &format!(":{lineno}") as _,
            ]);
            notices.push(Notice::Plain(text));
            return None;
        }
        states.push(Assignment { name: name.to_vec(), value });
        rest = trim_start_blank(&rest[end..]);
    }
    Some(states)
}

impl Attributes {
    fn parse(
        &self,
        bytes: &[u8],
        src: &[u8],
        base: &[u8],
        allow_macro: bool,
        from_file: bool,
        notices: &mut Vec<Notice>,
    ) -> AttrFile {
        let mut rules = Vec::new();
        let mut macros = Vec::new();
        let mut lineno = 0usize;
        let mut parse_line = |line: &[u8], lineno: usize| {
            self.parse_line(line, lineno, src, allow_macro, &mut rules, &mut macros, notices);
        };
        if from_file {
            let mut pos = 0usize;
            while pos < bytes.len() {
                let end = bytes[pos..]
                    .iter()
                    .position(|&byte| byte == b'\n')
                    .map_or(bytes.len(), |at| pos + at);
                let has_newline = end < bytes.len();
                let mut line = &bytes[pos..end];
                if has_newline {
                    if line.last() == Some(&b'\r') {
                        line = &line[..line.len() - 1];
                    }
                    pos = end + 1;
                } else {
                    pos = end;
                }
                lineno += 1;
                if lineno == 1
                    && let Some(rest) = line.strip_prefix(b"\xef\xbb\xbf")
                {
                    line = rest;
                }
                parse_line(line, lineno);
            }
        } else {
            let mut pos = 0usize;
            while pos < bytes.len() {
                let end = bytes[pos..]
                    .iter()
                    .position(|&byte| byte == b'\n')
                    .map_or(bytes.len(), |at| pos + at);
                let line = &bytes[pos..end];
                lineno += 1;
                parse_line(line, lineno);
                if end >= bytes.len() {
                    break;
                }
                pos = end + 1;
            }
        }
        AttrFile { base: base.to_vec(), rules, macros }
    }

    fn parse_line(
        &self,
        line: &[u8],
        lineno: usize,
        src: &[u8],
        allow_macro: bool,
        rules: &mut Vec<Rule>,
        macros: &mut Vec<(Vec<u8>, Vec<Assignment>)>,
        notices: &mut Vec<Notice>,
    ) {
        let cp = trim_start_blank(line);
        if cp.is_empty() || cp[0] == b'#' {
            return;
        }
        if line.len() >= MAX_LINE_LENGTH {
            notices.push(Notice::Warning(
                format!("ignoring overly long attributes line {lineno}").into_bytes(),
            ));
            return;
        }
        let (name, states) = if cp[0] == b'"' {
            match unquote_c_style(cp) {
                Some((pattern, used)) => (pattern, &cp[used..]),
                None => {
                    let end = first_blank(cp);
                    (cp[..end].to_vec(), &cp[end..])
                }
            }
        } else {
            let end = first_blank(cp);
            (cp[..end].to_vec(), &cp[end..])
        };
        let is_macro = name.len() > MACRO_PREFIX.len() && name.starts_with(MACRO_PREFIX);
        if is_macro && !allow_macro {
            let shown = if cp[0] == b'"' { &name } else { cp };
            let text = message([
                &shown as _,
                &" not allowed: " as _,
                &src as _,
                &format!(":{lineno}") as _,
            ]);
            notices.push(Notice::Plain(text));
            return;
        }
        if is_macro {
            let remainder = &name[MACRO_PREFIX.len()..];
            let remainder = trim_start_blank(remainder);
            let end = first_blank(remainder);
            let macro_name = &remainder[..end];
            if !valid_name(macro_name) || reserved_name(macro_name) {
                let text = message([
                    &macro_name as _,
                    &" is not a valid attribute name: " as _,
                    &src as _,
                    &format!(":{lineno}") as _,
                ]);
                notices.push(Notice::Plain(text));
                return;
            }
            let Some(assignments) = parse_states(states, src, lineno, notices) else {
                return;
            };
            self.intern(macro_name);
            for state in &assignments {
                self.intern(&state.name);
            }
            macros.push((macro_name.to_vec(), assignments));
            return;
        }
        let Some(assignments) = parse_states(states, src, lineno, notices) else {
            return;
        };
        if name.first() == Some(&b'!') {
            notices.push(Notice::Warning(
                b"Negative patterns are ignored in git attributes\nUse '\\!' for literal leading exclamation."
                    .to_vec(),
            ));
            return;
        }
        for state in &assignments {
            self.intern(&state.name);
        }
        rules.push(Rule { pattern: parse_pattern(&name), states: assignments });
    }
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
        let mut attributes = Attributes::load(
            &Environment::default(),
            &Config::default(),
            Some(&root),
            Some(&root.join("git")),
        )
        .unwrap();
        attributes.global = Some(root.join("global"));
        let value = |path: &str, name: &str| attributes.get(Sources::default(), path.as_bytes()).unwrap().remove(name.as_bytes());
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
        let attributes = Attributes::load(
            &Environment::default(),
            &Config::default(),
            Some(&root),
            Some(&root.join("git")),
        )
        .unwrap();
        let (values, warnings) = attributes.get_with_warnings(Sources::default(), b"a.c").unwrap();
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
        let attributes = Attributes::load(
            &Environment::default(),
            &Config::default(),
            Some(&root),
            Some(&root.join("git")),
        )
        .unwrap();
        let (values, warnings) = attributes.get_with_warnings(Sources::default(), b"a.c").unwrap();
        assert!(values.is_empty());
        assert_eq!(warnings.len(), 1);
        let text = String::from_utf8(warnings[0].clone()).unwrap();
        assert_eq!(text, "ignoring overly large gitattributes file '.gitattributes'");
        fs::remove_dir_all(root).unwrap();
    }
}

