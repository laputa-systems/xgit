//! Pathspecs: magic tokens, prefix resolution and matching against tree entries and names.
//!
//! Ported from upstream Git `pathspec.c` and `dir.c`, with the matching helpers of
//! `tree-walk.c`. Paths and patterns are bytes, and global pathspec settings come from the
//! caller rather than the process environment.

use std::cmp::Ordering;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::environment::Environment;
use crate::tree::Mode;
use crate::wildmatch::{self, Flags as WildFlags};
use crate::{Error, Result};

/// One bit of pathspec magic. Upstream `PATHSPEC_*`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Magic(u32);

impl Magic {
    pub const NONE: Self = Self(0);
    pub const FROM_TOP: Self = Self(1 << 0);
    pub const MAX_DEPTH: Self = Self(1 << 1);
    pub const LITERAL: Self = Self(1 << 2);
    pub const GLOB: Self = Self(1 << 3);
    pub const ICASE: Self = Self(1 << 4);
    pub const EXCLUDE: Self = Self(1 << 5);
    pub const ATTR: Self = Self(1 << 6);
    pub const ALL: Self = Self(
        Self::FROM_TOP.0
            | Self::MAX_DEPTH.0
            | Self::LITERAL.0
            | Self::GLOB.0
            | Self::ICASE.0
            | Self::EXCLUDE.0
            | Self::ATTR.0,
    );

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl std::ops::BitOr for Magic {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        self.union(other)
    }
}

impl std::ops::BitOrAssign for Magic {
    fn bitor_assign(&mut self, other: Self) {
        self.0 |= other.0;
    }
}

/// Git's global pathspec mode flags (`GIT_*_PATHSPECS`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Global {
    pub literal: bool,
    pub glob: bool,
    pub noglob: bool,
    pub icase: bool,
}

impl Global {
    /// Reads the global flags from a captured environment. Validity of their combination is
    /// checked while a pathspec is parsed, as upstream does.
    pub fn from_environment(environment: &Environment) -> Result<Self> {
        Ok(Self {
            literal: environment.flag("GIT_LITERAL_PATHSPECS", false)?,
            glob: environment.flag("GIT_GLOB_PATHSPECS", false)?,
            noglob: environment.flag("GIT_NOGLOB_PATHSPECS", false)?,
            icase: environment.flag("GIT_ICASE_PATHSPECS", false)?,
        })
    }
}

/// What parsing a set of pathspec arguments may do. Upstream `PATHSPEC_*` parse flags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ParseFlags {
    /// With no arguments, the prefix itself is the pathspec.
    pub prefer_cwd: bool,
    /// With no arguments, there is no pathspec.
    pub prefer_full: bool,
    /// Treat every element literally and parse no magic (internal callers).
    pub literal_path: bool,
}

/// Everything parsing needs beyond the arguments themselves.
#[derive(Clone, Copy, Debug, Default)]
pub struct ParseOptions<'a> {
    pub flags: ParseFlags,
    pub globals: Global,
    /// Worktree-relative current directory prefix, ending in `/`.
    pub prefix: Option<&'a [u8]>,
    /// Worktree root, used to resolve absolute pathspecs.
    pub work_tree: Option<&'a Path>,
    /// Git directory, reported when a pathspec leaves the repository and there is no worktree.
    pub git_dir: Option<&'a Path>,
}

/// One pathspec element. Upstream `struct pathspec_item`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub magic: Magic,
    /// The pattern after prefix resolution.
    pub pattern: Vec<u8>,
    pub original: Vec<u8>,
    /// Bytes before the first wildcard.
    pub nowildcard_len: usize,
    /// Bytes of the pattern that came from the worktree prefix.
    pub prefix_len: usize,
    /// The wildcard part is one trailing `*`; upstream `PATHSPEC_ONESTAR`.
    pub onestar: bool,
}

/// A parsed set of pathspecs. Upstream `struct pathspec`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pathspec {
    pub items: Vec<Item>,
    pub magic: Magic,
    pub has_wildcard: bool,
    /// Whether matching treats directories below a match as interesting.
    pub recursive: bool,
}

/// How interesting a tree entry is to the pathspec. Values follow upstream's ordering.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(i8)]
pub enum Interesting {
    AllEntriesNotInteresting = -1,
    EntryNotInteresting = 0,
    EntryInteresting = 1,
    AllEntriesInteresting = 2,
}

/// One magic name as `pathspec_magic_names` prints it.
struct MagicName {
    bit: Magic,
    mnemonic: Option<u8>,
    name: &'static str,
}

const MAGIC_NAMES: &[MagicName] = &[
    MagicName { bit: Magic::FROM_TOP, mnemonic: Some(b'/'), name: "top" },
    MagicName { bit: Magic::LITERAL, mnemonic: None, name: "literal" },
    MagicName { bit: Magic::GLOB, mnemonic: None, name: "glob" },
    MagicName { bit: Magic::ICASE, mnemonic: None, name: "icase" },
    MagicName { bit: Magic::EXCLUDE, mnemonic: Some(b'!'), name: "exclude" },
    MagicName { bit: Magic::ATTR, mnemonic: None, name: "attr" },
];

impl Pathspec {
    /// Parses spec arguments the way upstream `parse_pathspec` does.
    pub fn parse(
        options: &ParseOptions<'_>,
        magic_mask: Magic,
        arguments: &[&[u8]],
    ) -> Result<Self> {
        if options.flags.prefer_cwd && options.flags.prefer_full {
            return Err(Error::fatal(
                "PATHSPEC_PREFER_CWD and PATHSPEC_PREFER_FULL are incompatible",
            ));
        }
        if arguments.is_empty() {
            let Some(prefix) = options.prefix else {
                return Ok(Self::default());
            };
            if options.flags.prefer_full {
                return Ok(Self::default());
            }
            if !options.flags.prefer_cwd {
                return Err(Error::fatal("PATHSPEC_PREFER_CWD requires arguments"));
            }
            let item = Item {
                magic: Magic::NONE,
                pattern: prefix.to_vec(),
                original: prefix.to_vec(),
                nowildcard_len: prefix.len(),
                prefix_len: prefix.len(),
                onestar: false,
            };
            return Ok(Self { items: vec![item], ..Self::default() });
        }
        for argument in arguments {
            if argument.is_empty() {
                return Err(Error::fatal(
                    "empty string is not a valid pathspec. please use . instead if you meant to match all paths",
                ));
            }
        }

        let prefix = options.prefix.unwrap_or_default();
        let initial_prefix = prefix.len();
        let mut items = Vec::with_capacity(arguments.len() + 1);
        let mut pathspec = Self::default();
        let mut excluded = 0usize;
        for argument in arguments {
            let (item, element_magic) = init_item(options, prefix, initial_prefix, argument)?;
            if item.magic.contains(Magic::EXCLUDE) {
                excluded += 1;
            }
            let unsupported = item.magic.intersection(magic_mask);
            if !unsupported.is_empty() {
                return Err(unsupported_magic(argument, unsupported));
            }
            if item.nowildcard_len < item.pattern.len() {
                pathspec.has_wildcard = true;
            }
            pathspec.magic |= item.magic;
            let _ = element_magic;
            items.push(item);
        }
        if excluded == arguments.len() {
            let prefix_len = if options.flags.prefer_cwd { initial_prefix } else { 0 };
            let (item, _) = init_item_with_flags(
                &ParseOptions { flags: ParseFlags::default(), ..*options },
                prefix,
                prefix_len,
                b".",
            )?;
            items.push(item);
        }
        pathspec.items = items;
        Ok(pathspec)
    }

    /// Treats every pattern literally during matching, as `ls-tree` does after parsing.
    pub fn ignore_wildcards(&mut self) {
        for item in &mut self.items {
            item.nowildcard_len = item.pattern.len();
        }
        self.has_wildcard = false;
    }

    /// Whether the pathspec matches `path` with the direct name matcher. `is_dir` allows a
    /// pattern ending in `/` to match the directory without it.
    pub fn matches(&self, path: &[u8], is_dir: bool) -> bool {
        let flags = if is_dir { DO_MATCH_DIRECTORY } else { 0 };
        self.match_with_flags(path, flags) != 0
    }

    /// Upstream `match_pathspec_with_flags`, with the match kind reduced to truth.
    fn match_with_flags(&self, name: &[u8], flags: u8) -> u8 {
        let positive = self.do_match_pathspec(name, 0, false, flags);
        if !self.magic.contains(Magic::EXCLUDE) || positive == 0 {
            return positive;
        }
        let negative = self.do_match_pathspec(name, 0, true, flags | DO_MATCH_EXCLUDE);
        if negative != 0 { 0 } else { positive }
    }

    fn do_match_pathspec(&self, name: &[u8], prefix: usize, exclude: bool, flags: u8) -> u8 {
        if self.items.is_empty() {
            return MATCHED_RECURSIVELY;
        }
        let mut best = 0u8;
        for item in self.items.iter().rev() {
            let is_exclude = item.magic.contains(Magic::EXCLUDE);
            if (!exclude && is_exclude) || (exclude && !is_exclude) {
                continue;
            }
            let how = self.match_item(item, prefix, name, flags);
            if how != 0 && best < how {
                best = how;
            }
        }
        best
    }

    /// Upstream `match_pathspec_item`.
    fn match_item(&self, item: &Item, prefix: usize, full_name: &[u8], flags: u8) -> u8 {
        let name = full_name.get(prefix..).unwrap_or_default();
        let pattern = item.pattern.get(prefix..).unwrap_or_default();
        let matchlen = pattern.len();

        if item.prefix_len != 0
            && item.magic.contains(Magic::ICASE)
            && compare_fixed(item, &item.pattern, full_name, item.prefix_len) != Ordering::Equal
        {
            return 0;
        }
        if matchlen == 0 {
            return MATCHED_RECURSIVELY;
        }
        if matchlen <= name.len()
            && compare_fixed(item, pattern, name, matchlen) == Ordering::Equal
        {
            if matchlen == name.len() {
                return MATCHED_EXACTLY;
            }
            if pattern.get(matchlen - 1) == Some(&b'/') || name.get(matchlen) == Some(&b'/') {
                return MATCHED_RECURSIVELY;
            }
        } else if flags & DO_MATCH_DIRECTORY != 0
            && pattern.get(matchlen - 1) == Some(&b'/')
            && name.len() == matchlen - 1
            && compare_fixed(item, pattern, name, name.len()) == Ordering::Equal
        {
            return MATCHED_EXACTLY;
        }
        if item.nowildcard_len < item.pattern.len()
            && git_fnmatch(
                item,
                pattern,
                name,
                item.nowildcard_len.saturating_sub(prefix),
            )
        {
            return MATCHED_FNMATCH;
        }
        if flags & DO_MATCH_LEADING_PATHSPEC != 0 && flags & DO_MATCH_EXCLUDE == 0 {
            let offset = usize::from(name.last() == Some(&b'/'));
            if name.len() < matchlen
                && name.len() >= offset
                && pattern.get(name.len() - offset) == Some(&b'/')
                && compare_fixed(item, pattern, name, name.len()) == Ordering::Equal
            {
                return MATCHED_RECURSIVELY_LEADING_PATHSPEC;
            }
            let literal = item.nowildcard_len.saturating_sub(prefix);
            if item.nowildcard_len < item.pattern.len()
                && compare_fixed(item, pattern, name, literal) != Ordering::Equal
            {
                return 0;
            }
            if item.nowildcard_len == item.pattern.len() {
                return 0;
            }
            return MATCHED_RECURSIVELY_LEADING_PATHSPEC;
        }
        0
    }

    /// Upstream `tree_entry_interesting`: is this entry interesting while walking `base`?
    /// `base` is empty or ends in `/`.
    pub fn tree_entry_interesting(
        &self,
        name: &[u8],
        mode: Mode,
        base: &[u8],
    ) -> Interesting {
        let positive = self.do_match_tree(name, mode, base, false);
        if !self.magic.contains(Magic::EXCLUDE) || positive <= Interesting::EntryNotInteresting {
            return positive;
        }
        let negative = self.do_match_tree(name, mode, base, true);
        if positive == Interesting::AllEntriesInteresting
            && negative == Interesting::EntryNotInteresting
        {
            return Interesting::EntryInteresting;
        }
        if negative <= Interesting::EntryNotInteresting {
            return positive;
        }
        if mode.is_directory()
            && positive >= Interesting::EntryInteresting
            && negative == Interesting::EntryInteresting
        {
            return Interesting::EntryInteresting;
        }
        if (positive == Interesting::EntryInteresting
            && negative >= Interesting::EntryInteresting)
            || (positive == Interesting::AllEntriesInteresting
                && negative == Interesting::EntryInteresting)
        {
            return Interesting::EntryNotInteresting;
        }
        Interesting::AllEntriesNotInteresting
    }

    /// Upstream `do_match` from `tree-walk.c`.
    fn do_match_tree(
        &self,
        name: &[u8],
        mode: Mode,
        base: &[u8],
        exclude: bool,
    ) -> Interesting {
        let mut never = if self.has_wildcard {
            Interesting::EntryNotInteresting
        } else {
            Interesting::AllEntriesNotInteresting
        };
        if self.items.is_empty() {
            return Interesting::AllEntriesInteresting;
        }
        let pathlen = name.len();
        for item in self.items.iter().rev() {
            let is_exclude = item.magic.contains(Magic::EXCLUDE);
            if (!exclude && is_exclude) || (exclude && !is_exclude) {
                continue;
            }
            let pattern = &item.pattern;
            let matchlen = pattern.len();
            if base.len() >= matchlen {
                if !match_dir_prefix(item, base, pattern, matchlen) {
                    if let Some(found) = self.match_wildcard_entry(
                        item,
                        name,
                        mode,
                        base,
                        &mut never,
                        pathlen,
                    ) {
                        return found;
                    }
                    continue;
                }
                return Interesting::AllEntriesInteresting;
            }
            if base.is_empty()
                || compare_fixed(item, base, pattern, base.len()) == Ordering::Equal
            {
                if match_entry(
                    item,
                    name,
                    mode,
                    pathlen,
                    &pattern[base.len()..],
                    &mut never,
                ) {
                    return Interesting::EntryInteresting;
                }
                if item.nowildcard_len < pattern.len() {
                    let rest = &pattern[base.len()..];
                    let prefix = item.nowildcard_len.saturating_sub(base.len());
                    if git_fnmatch(item, rest, name, prefix) {
                        return Interesting::EntryInteresting;
                    }
                    if self.recursive && mode.is_directory() {
                        return Interesting::EntryInteresting;
                    }
                }
                continue;
            }
            if let Some(found) = self.match_wildcard_entry(
                item,
                name,
                mode,
                base,
                &mut never,
                pathlen,
            ) {
                return found;
            }
        }
        never
    }

    fn match_wildcard_entry(
        &self,
        item: &Item,
        name: &[u8],
        mode: Mode,
        base: &[u8],
        never: &mut Interesting,
        _pathlen: usize,
    ) -> Option<Interesting> {
        let pattern = &item.pattern;
        if item.nowildcard_len == pattern.len() {
            return None;
        }
        if item.nowildcard_len != 0 {
            let mut matched = 0usize;
            if !match_wildcard_base(item, base, &mut matched) {
                return None;
            }
        }
        let mut full = Vec::with_capacity(base.len() + name.len());
        full.extend_from_slice(base);
        full.extend_from_slice(name);
        if git_fnmatch(item, pattern, &full, item.nowildcard_len) {
            return Some(Interesting::EntryInteresting);
        }
        if self.recursive && mode.is_directory() {
            return Some(Interesting::EntryInteresting);
        }
        let _ = never;
        None
    }
}

impl Magic {
    const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
}

const DO_MATCH_EXCLUDE: u8 = 1 << 0;
const DO_MATCH_DIRECTORY: u8 = 1 << 1;
const DO_MATCH_LEADING_PATHSPEC: u8 = 1 << 2;

const MATCHED_RECURSIVELY: u8 = 1;
const MATCHED_RECURSIVELY_LEADING_PATHSPEC: u8 = 2;
const MATCHED_FNMATCH: u8 = 3;
const MATCHED_EXACTLY: u8 = 4;

fn init_item(
    options: &ParseOptions<'_>,
    prefix: &[u8],
    initial_prefix: usize,
    element: &[u8],
) -> Result<(Item, Magic)> {
    let flags = options.flags;
    let mut magic = Magic::NONE;
    let mut element_magic = Magic::NONE;
    let mut copyfrom = element;
    let mut pathspec_prefix: Option<i64> = None;
    if flags.literal_path {
        magic = Magic::LITERAL;
    } else {
        let parsed = parse_element_magic(element, &options.globals)?;
        copyfrom = parsed.rest;
        element_magic = parsed.magic;
        pathspec_prefix = parsed.prefix_len;
        magic |= element_magic;
        magic |= global_magic(&options.globals, element_magic)?;
    }
    if magic.contains(Magic::ATTR) {
        return Err(Error::unsupported("pathspec magic 'attr'"));
    }
    if let Some(prefix_at) = pathspec_prefix
        && prefix_at >= 0
        && (initial_prefix != 0 || !prefix.is_empty())
    {
        return Err(Error::fatal(
            "'prefix' magic is supposed to be used at worktree's root",
        ));
    }
    if magic.contains(Magic::LITERAL) && magic.contains(Magic::GLOB) {
        let mut text = element.to_vec();
        text.extend_from_slice(b": 'literal' and 'glob' are incompatible");
        return Err(Error::Fatal(text));
    }
    let (pattern, mut prefix_len) = if let Some(at) = pathspec_prefix.filter(|&at| at >= 0) {
        (copyfrom.to_vec(), usize::try_from(at).unwrap_or(0))
    } else if magic.contains(Magic::FROM_TOP) {
        (copyfrom.to_vec(), 0)
    } else {
        match prefix_path_gently(prefix, initial_prefix, copyfrom, options.work_tree) {
            Some(found) => found,
            None => return Err(outside_repository(element, copyfrom, options)),
        }
    };
    if prefix_len > pattern.len() {
        prefix_len = pattern.len();
    }
    let mut nowildcard_len = if magic.contains(Magic::LITERAL) {
        pattern.len()
    } else {
        simple_length(&pattern)
    };
    if nowildcard_len < prefix_len {
        nowildcard_len = prefix_len;
    }
    let onestar = !magic.contains(Magic::GLOB)
        && nowildcard_len < pattern.len()
        && pattern.get(nowildcard_len) == Some(&b'*')
        && no_wildcard(&pattern[nowildcard_len + 1..]);
    let item = Item {
        magic,
        pattern,
        original: element.to_vec(),
        nowildcard_len,
        prefix_len,
        onestar,
    };
    Ok((item, element_magic))
}

fn init_item_with_flags(
    options: &ParseOptions<'_>,
    prefix: &[u8],
    initial_prefix: usize,
    element: &[u8],
) -> Result<(Item, Magic)> {
    init_item(options, prefix, initial_prefix, element)
}

struct ParsedMagic<'a> {
    rest: &'a [u8],
    magic: Magic,
    prefix_len: Option<i64>,
}

fn parse_element_magic<'a>(
    element: &'a [u8],
    globals: &Global,
) -> Result<ParsedMagic<'a>> {
    if element.first() != Some(&b':') || globals.literal {
        return Ok(ParsedMagic { rest: element, magic: Magic::NONE, prefix_len: None });
    }
    if element.get(1) == Some(&b'(') {
        parse_long_magic(element)
    } else {
        parse_short_magic(element)
    }
}

fn parse_short_magic(element: &[u8]) -> Result<ParsedMagic<'_>> {
    let mut magic = Magic::NONE;
    let mut pos = 1usize;
    while pos < element.len() && element[pos] != b':' {
        let ch = element[pos];
        if ch == b'^' {
            magic |= Magic::EXCLUDE;
            pos += 1;
            continue;
        }
        if !is_pathspec_magic(ch) {
            break;
        }
        let bit = match ch {
            b'/' => Magic::FROM_TOP,
            b'!' => Magic::EXCLUDE,
            _ => return Err(unimplemented_magic(ch, element)),
        };
        magic |= bit;
        pos += 1;
    }
    if element.get(pos) == Some(&b':') {
        pos += 1;
    }
    Ok(ParsedMagic { rest: &element[pos..], magic, prefix_len: None })
}

fn parse_long_magic(element: &[u8]) -> Result<ParsedMagic<'_>> {
    let mut magic = Magic::NONE;
    let mut prefix_len = None;
    let mut pos = 2usize;
    while pos < element.len() && element[pos] != b')' {
        let len = strcspn_escaped(&element[pos..], b",)");
        let next_at = if element.get(pos + len) == Some(&b',') {
            pos + len + 1
        } else {
            pos + len
        };
        if len != 0 {
            let token = &element[pos..pos + len];
            if let Some(rest) = token.strip_prefix(b"prefix:") {
                let (value, consumed) = strtol_decimal(rest);
                if consumed == 0 && !rest.is_empty() || consumed != rest.len() {
                    return Err(Error::fatal(
                        "invalid parameter for pathspec magic 'prefix'",
                    ));
                }
                prefix_len = Some(value);
            } else if token.starts_with(b"attr:") {
                return Err(Error::unsupported("pathspec magic 'attr'"));
            } else {
                let Some(known) = MAGIC_NAMES.iter().find(|name| name.name.as_bytes() == token)
                else {
                    return Err(invalid_magic(token, element));
                };
                magic |= known.bit;
            }
        }
        pos = next_at;
    }
    if element.get(pos) != Some(&b')') {
        return Err(missing_paren(element));
    }
    Ok(ParsedMagic { rest: &element[pos + 1..], magic, prefix_len })
}

fn global_magic(globals: &Global, element_magic: Magic) -> Result<Magic> {
    let mut magic = Magic::NONE;
    if globals.literal {
        magic |= Magic::LITERAL;
    }
    if globals.glob && !element_magic.contains(Magic::LITERAL) {
        magic |= Magic::GLOB;
    }
    if globals.glob && globals.noglob {
        return Err(Error::fatal(
            "global 'glob' and 'noglob' pathspec settings are incompatible",
        ));
    }
    if globals.icase {
        magic |= Magic::ICASE;
    }
    if magic.contains(Magic::LITERAL) && !magic.without(Magic::LITERAL).is_empty() {
        return Err(Error::fatal(
            "global 'literal' pathspec setting is incompatible with all other global pathspec settings",
        ));
    }
    if globals.noglob && !element_magic.contains(Magic::GLOB) {
        magic |= Magic::LITERAL;
    }
    Ok(magic)
}

fn unsupported_magic(pattern: &[u8], magic: Magic) -> Error {
    let mut names = Vec::new();
    for entry in MAGIC_NAMES {
        if !magic.contains(entry.bit) {
            continue;
        }
        let mut name = format!("'{}'", entry.name).into_bytes();
        if let Some(mnemonic) = entry.mnemonic {
            name.extend_from_slice(b" (mnemonic: '");
            name.push(mnemonic);
            name.extend_from_slice(b"')");
        }
        names.push(name);
    }
    let mut text = pattern.to_vec();
    text.extend_from_slice(b": pathspec magic not supported by this command: ");
    for (index, name) in names.iter().enumerate() {
        if index != 0 {
            text.extend_from_slice(b", ");
        }
        text.extend_from_slice(name);
    }
    Error::Fatal(text)
}

fn invalid_magic(token: &[u8], element: &[u8]) -> Error {
    let mut text = b"Invalid pathspec magic '".to_vec();
    text.extend_from_slice(token);
    text.extend_from_slice(b"' in '");
    text.extend_from_slice(element);
    text.push(b'\'');
    Error::Fatal(text)
}

fn missing_paren(element: &[u8]) -> Error {
    let mut text = b"Missing ')' at the end of pathspec magic in '".to_vec();
    text.extend_from_slice(element);
    text.push(b'\'');
    Error::Fatal(text)
}

fn unimplemented_magic(ch: u8, element: &[u8]) -> Error {
    let mut text = b"Unimplemented pathspec magic '".to_vec();
    text.push(ch);
    text.extend_from_slice(b"' in '");
    text.extend_from_slice(element);
    text.push(b'\'');
    Error::Fatal(text)
}

fn is_pathspec_magic(byte: u8) -> bool {
    matches!(
        byte,
        b'!' | b'"'
            | b'#'
            | b'%'
            | b'&'
            | b'\''
            | b','
            | b'-'
            | b'/'
            | b':'
            | b';'
            | b'<'
            | b'='
            | b'>'
            | b'@'
            | b'_'
            | b'`'
            | b'~'
    )
}

fn strcspn_escaped(text: &[u8], stop: &[u8]) -> usize {
    let mut index = 0;
    while index < text.len() {
        if text[index] == b'\\' && index + 1 < text.len() {
            index += 2;
            continue;
        }
        if stop.contains(&text[index]) {
            break;
        }
        index += 1;
    }
    index
}

/// `strtol` in base ten: leading blanks, an optional sign, then digits.
fn strtol_decimal(text: &[u8]) -> (i64, usize) {
    let mut index = 0;
    while text.get(index).is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r')) {
        index += 1;
    }
    let negative = match text.get(index) {
        Some(b'-') => {
            index += 1;
            true
        }
        Some(b'+') => {
            index += 1;
            false
        }
        _ => false,
    };
    let digits = index;
    let mut magnitude: i128 = 0;
    while let Some(&byte) = text.get(index) {
        if !byte.is_ascii_digit() {
            break;
        }
        magnitude = magnitude.saturating_mul(10).saturating_add(i128::from(byte - b'0'));
        index += 1;
    }
    if index == digits {
        return (0, 0);
    }
    let value = if negative { -magnitude } else { magnitude };
    let value = i64::try_from(value).unwrap_or(if negative { i64::MIN } else { i64::MAX });
    (value, index)
}

fn outside_repository(
    element: &[u8],
    copyfrom: &[u8],
    options: &ParseOptions<'_>,
) -> Error {
    let Some(hint) = options.work_tree.or(options.git_dir) else {
        let mut text = b"'".to_vec();
        text.extend_from_slice(copyfrom);
        text.extend_from_slice(b"' is outside the directory tree");
        return Error::Fatal(text);
    };
    let mut text = element.to_vec();
    text.extend_from_slice(b": '");
    text.extend_from_slice(copyfrom);
    text.extend_from_slice(b"' is outside repository at '");
    let hint_bytes = hint.as_os_str().as_bytes();
    text.extend_from_slice(hint_bytes);
    text.push(b'\'');
    Error::Fatal(text)
}

/// Upstream `prefix_path_gently`: returns the normalized path and remaining prefix length.
fn prefix_path_gently(
    prefix: &[u8],
    prefix_len: usize,
    path: &[u8],
    work_tree: Option<&Path>,
) -> Option<(Vec<u8>, usize)> {
    if path.first() == Some(&b'/') {
        let mut remaining = 0usize;
        let sanitized = normalize_path_copy(path, &mut remaining)?;
        let inside = abspath_part_inside_repo(&sanitized, work_tree)?;
        Some((inside, 0))
    } else {
        let mut combined = Vec::with_capacity(prefix_len + path.len());
        combined.extend_from_slice(prefix.get(..prefix_len).unwrap_or(prefix));
        combined.extend_from_slice(path);
        let mut remaining = prefix_len;
        let sanitized = normalize_path_copy(&combined, &mut remaining)?;
        Some((sanitized, remaining))
    }
}

/// Upstream `normalize_path_copy_len`: collapses `.`, `..`, and repeated slashes. The
/// `remaining_prefix` tracks how much of the initial worktree prefix is still present.
fn normalize_path_copy(src: &[u8], remaining_prefix: &mut usize) -> Option<Vec<u8>> {
    let mut dst = Vec::with_capacity(src.len());
    let first = usize::from(src.first() == Some(&b'/'));
    dst.extend_from_slice(&src[..first]);
    let dst0 = dst.len();

    let mut index = first;
    while src.get(index) == Some(&b'/') {
        index += 1;
    }
    loop {
        let mut current = src.get(index).copied().unwrap_or(0);
        if current == b'.' {
            let next = src.get(index + 1).copied().unwrap_or(0);
            if next == 0 {
                index += 1;
            } else if next == b'/' {
                index += 2;
                while src.get(index) == Some(&b'/') {
                    index += 1;
                }
                continue;
            } else if next == b'.' {
                let third = src.get(index + 2).copied().unwrap_or(0);
                if third == 0 {
                    index += 2;
                    up_one(&mut dst, dst0, remaining_prefix)?;
                    continue;
                } else if third == b'/' {
                    index += 3;
                    while src.get(index) == Some(&b'/') {
                        index += 1;
                    }
                    up_one(&mut dst, dst0, remaining_prefix)?;
                    continue;
                }
            }
        }
        loop {
            current = src.get(index).copied().unwrap_or(0);
            index += 1;
            if current == 0 || current == b'/' {
                break;
            }
            dst.push(current);
        }
        if current == b'/' {
            dst.push(b'/');
            let mut next = src.get(index).copied().unwrap_or(0);
            index += 1;
            while next == b'/' {
                next = src.get(index).copied().unwrap_or(0);
                index += 1;
            }
            index = index.saturating_sub(1);
            continue;
        }
        if current == 0 {
            break;
        }
    }
    Some(dst)
}

fn up_one(dst: &mut Vec<u8>, dst0: usize, remaining_prefix: &mut usize) -> Option<()> {
    dst.pop()?;
    if dst.len() <= dst0 {
        return None;
    }
    while dst.len() > dst0 && dst.last() != Some(&b'/') {
        dst.pop();
    }
    let left = dst.len().saturating_sub(dst0);
    if *remaining_prefix > left {
        *remaining_prefix = left;
    }
    Some(())
}

/// Removes `work_tree` from an absolute normalized path when it lies inside it.
fn abspath_part_inside_repo(path: &[u8], work_tree: Option<&Path>) -> Option<Vec<u8>> {
    let work_tree = work_tree?;
    let root = work_tree.as_os_str().as_bytes();
    if root.len() <= path.len() && path.starts_with(root) {
        let tail = &path[root.len()..];
        if tail.first() == Some(&b'/') {
            return Some(tail[1..].to_vec());
        }
        if root.last() == Some(&b'/') || tail.is_empty() {
            return Some(tail.to_vec());
        }
    }
    let first = usize::from(path.first() == Some(&b'/'));
    let mut index = first;
    while index < path.len() {
        if path[index] == b'/' && index > first {
            let prefix = OsStr::from_bytes(&path[..index]);
            if let Ok(resolved) = std::fs::canonicalize(Path::new(prefix))
                && resolved.as_os_str().as_bytes() == root
            {
                return Some(path[index + 1..].to_vec());
            }
        }
        index += 1;
    }
    if let Ok(resolved) = std::fs::canonicalize(Path::new(OsStr::from_bytes(path)))
        && (resolved.as_os_str().as_bytes() == root
            || work_tree == resolved
            || canonical_bytes(work_tree).as_deref() == Some(resolved.as_os_str().as_bytes()))
    {
        return Some(Vec::new());
    }
    if canonical_bytes(work_tree).as_deref() == Some(root) && path == root {
        return Some(Vec::new());
    }
    None
}

fn canonical_bytes(path: &Path) -> Option<Vec<u8>> {
    std::fs::canonicalize(path)
        .ok()
        .map(|resolved| resolved.as_os_str().as_bytes().to_vec())
}

const GLOB_SPECIAL: &[u8] = b"*?[\\";

fn simple_length(text: &[u8]) -> usize {
    text.iter()
        .position(|byte| GLOB_SPECIAL.contains(byte))
        .unwrap_or(text.len())
}

fn no_wildcard(text: &[u8]) -> bool {
    simple_length(text) == text.len()
}

fn compare_fixed(item: &Item, left: &[u8], right: &[u8], count: usize) -> Ordering {
    let fold = item.magic.contains(Magic::ICASE);
    for index in 0..count {
        let a = left.get(index).copied().unwrap_or(0);
        let b = right.get(index).copied().unwrap_or(0);
        if a == b {
            continue;
        }
        if fold {
            let folded_a = a.to_ascii_lowercase();
            let folded_b = b.to_ascii_lowercase();
            if folded_a == folded_b {
                continue;
            }
            return folded_a.cmp(&folded_b);
        }
        return a.cmp(&b);
    }
    Ordering::Equal
}

fn compare_full(item: &Item, left: &[u8], right: &[u8]) -> Ordering {
    let fold = item.magic.contains(Magic::ICASE);
    let length = left.len().max(right.len());
    for index in 0..length {
        let a = left.get(index).copied().unwrap_or(0);
        let b = right.get(index).copied().unwrap_or(0);
        if a == b {
            continue;
        }
        if fold {
            let folded_a = a.to_ascii_lowercase();
            let folded_b = b.to_ascii_lowercase();
            if folded_a == folded_b {
                continue;
            }
            return folded_a.cmp(&folded_b);
        }
        return a.cmp(&b);
    }
    Ordering::Equal
}

fn basecmp(item: &Item, base: &[u8], pattern: &[u8], len: usize) -> Ordering {
    if item.magic.contains(Magic::ICASE) {
        let n = len.min(item.prefix_len);
        let first = compare_fixed(&Item { magic: Magic::NONE, ..item.clone() }, base, pattern, n);
        if first != Ordering::Equal {
            return first;
        }
        let left = base.get(n..).unwrap_or_default();
        let right = pattern.get(n..).unwrap_or_default();
        return compare_fixed(item, left, right, len - n);
    }
    compare_fixed(item, base, pattern, len)
}

fn match_dir_prefix(item: &Item, base: &[u8], pattern: &[u8], matchlen: usize) -> bool {
    if basecmp(item, base, pattern, matchlen) != Ordering::Equal {
        return false;
    }
    matchlen == 0
        || base.get(matchlen) == Some(&b'/')
        || pattern.get(matchlen - 1) == Some(&b'/')
}

fn match_entry(
    item: &Item,
    name: &[u8],
    mode: Mode,
    pathlen: usize,
    pattern: &[u8],
    never: &mut Interesting,
) -> bool {
    let mut compared = -1i8;
    if item.magic.contains(Magic::ICASE) {
        *never = Interesting::EntryNotInteresting;
    } else if *never != Interesting::EntryNotInteresting {
        let count = pattern.len().min(pathlen);
        let ordering = compare_fixed(item, pattern, name, count);
        if ordering == Ordering::Less {
            return false;
        }
        compared = match ordering {
            Ordering::Less => -1,
            Ordering::Equal => 0,
            Ordering::Greater => 1,
        };
        *never = Interesting::EntryNotInteresting;
    }
    if pathlen > pattern.len() {
        return false;
    }
    if pattern.len() > pathlen {
        if pattern.get(pathlen) != Some(&b'/') {
            return false;
        }
        if !mode.is_directory() && !(mode == Mode::GITLINK && pattern.len() > pathlen + 1) {
            return false;
        }
    }
    if compared == -1 {
        compared = match compare_fixed(item, pattern, name, pathlen) {
            Ordering::Less => -1,
            Ordering::Equal => 0,
            Ordering::Greater => 1,
        };
    }
    compared == 0
}

fn match_wildcard_base(item: &Item, base: &[u8], matched: &mut usize) -> bool {
    let pattern = &item.pattern;
    let matchlen = item.nowildcard_len;
    if !base.is_empty() {
        if base.len() >= matchlen {
            *matched = matchlen;
            return basecmp(item, base, pattern, matchlen) == Ordering::Equal;
        }
        if basecmp(item, base, pattern, base.len()) != Ordering::Equal {
            return false;
        }
        *matched = base.len();
    } else {
        *matched = 0;
    }
    true
}

/// Upstream `git_fnmatch`: true when the pattern matches.
fn git_fnmatch(item: &Item, pattern: &[u8], string: &[u8], prefix: usize) -> bool {
    let mut pattern = pattern;
    let mut string = string;
    if prefix > 0 {
        if compare_fixed(item, pattern, string, prefix) != Ordering::Equal {
            return false;
        }
        pattern = pattern.get(prefix..).unwrap_or_default();
        string = string.get(prefix..).unwrap_or_default();
    }
    if item.onestar {
        let suffix = pattern.get(1..).unwrap_or_default();
        if string.len() < suffix.len() {
            return false;
        }
        let tail = &string[string.len() - suffix.len()..];
        return compare_full(item, suffix, tail) == Ordering::Equal;
    }
    let flags = WildFlags {
        ignore_case: item.magic.contains(Magic::ICASE),
        pathname: item.magic.contains(Magic::GLOB),
    };
    wildmatch::matches(pattern, string, flags)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_cwd(prefix: Option<&[u8]>, specs: &[&[u8]]) -> Pathspec {
        let options = ParseOptions {
            flags: ParseFlags { prefer_cwd: true, ..ParseFlags::default() },
            prefix,
            ..ParseOptions::default()
        };
        Pathspec::parse(&options, Magic::NONE, specs).unwrap()
    }

    fn base() -> Vec<u8> {
        b"".to_vec()
    }

    #[test]
    fn magic_is_parsed_only_without_global_literal() {
        let options = ParseOptions::default();
        let parsed = Pathspec::parse(&options, Magic::NONE, &[b":(icase)foo"]).unwrap();
        assert!(parsed.items[0].magic.contains(Magic::ICASE));
        assert_eq!(parsed.items[0].pattern, b"foo");

        let options = ParseOptions {
            globals: Global { literal: true, ..Global::default() },
            ..ParseOptions::default()
        };
        let parsed = Pathspec::parse(&options, Magic::NONE, &[b":(icase)foo"]).unwrap();
        assert!(!parsed.items[0].magic.contains(Magic::ICASE));
        assert_eq!(parsed.items[0].pattern, b":(icase)foo");
    }

    #[test]
    fn shorthand_magic_and_prefix_are_resolved() {
        let item = parse_cwd(Some(b"sub/"), &[b":!../foo"]).items.remove(0);
        assert!(item.magic.contains(Magic::EXCLUDE));
        assert_eq!(item.pattern, b"foo");
        assert_eq!(item.prefix_len, 0);

        let item = parse_cwd(Some(b"sub/"), &[b"foo"]).items.remove(0);
        assert_eq!(item.pattern, b"sub/foo");
        assert_eq!(item.prefix_len, 4);

        let item = parse_cwd(Some(b"sub/"), &[b":/foo"]).items.remove(0);
        assert_eq!(item.pattern, b"foo");
    }

    #[test]
    fn escapes_and_dotdot_outside_the_worktree_are_rejected() {
        let options = ParseOptions {
            flags: ParseFlags { prefer_cwd: true, ..ParseFlags::default() },
            prefix: Some(b"sub/"),
            ..ParseOptions::default()
        };
        let error = Pathspec::parse(&options, Magic::NONE, &[b"../../x"]).unwrap_err();
        assert!(matches!(error, Error::Fatal(_)));
    }

    #[test]
    fn unsupported_magic_names_the_bit() {
        let options = ParseOptions::default();
        let error = Pathspec::parse(
            &options,
            Magic::ALL.without(Magic::FROM_TOP | Magic::LITERAL),
            &[b":!sub"],
        )
        .unwrap_err();
        assert_eq!(
            error,
            Error::fatal(":!sub: pathspec magic not supported by this command: 'exclude' (mnemonic: '!')")
        );
    }

    #[test]
    fn literal_matching_ignores_wildcards() {
        let mut pathspec = parse_cwd(None, &[b"a[a]"]);
        assert!(pathspec.has_wildcard);
        pathspec.ignore_wildcards();
        assert!(!pathspec.has_wildcard);
        assert!(pathspec.matches(b"a[a]", true));
        assert!(!pathspec.matches(b"aa", true));
    }

    #[test]
    fn tree_entries_match_like_upstream() {
        let mut pathspec = parse_cwd(None, &[b"path2/"]);
        pathspec.ignore_wildcards();
        let base = base();
        assert_eq!(
            pathspec.tree_entry_interesting(b"path0", Mode::FILE, &base),
            Interesting::EntryNotInteresting
        );
        assert_eq!(
            pathspec.tree_entry_interesting(b"path2", Mode::DIRECTORY, &base),
            Interesting::EntryInteresting
        );
        let sub = b"path2/".to_vec();
        assert_eq!(
            pathspec.tree_entry_interesting(b"baz", Mode::DIRECTORY, &sub),
            Interesting::AllEntriesInteresting
        );
    }

    #[test]
    fn direct_matches_follow_pathspec_semantics() {
        let mut pathspec = parse_cwd(None, &[b"a/b"]);
        pathspec.ignore_wildcards();
        assert!(pathspec.matches(b"a/b", false));
        assert!(pathspec.matches(b"a/b/c", false));
        assert!(pathspec.matches(b"a/b", true));
        assert!(!pathspec.matches(b"a/bc", false));
        assert!(!pathspec.matches(b"a/bb/c", false));

        let mut pathspec = parse_cwd(None, &[b"dir/"]);
        pathspec.ignore_wildcards();
        assert!(pathspec.matches(b"dir", true));
        assert!(!pathspec.matches(b"dir", false));
        assert!(pathspec.matches(b"dir/file", false));
    }

    #[test]
    fn wildcard_pathspecs_match_directly() {
        let pathspec = parse_cwd(None, &[b"foo*"]);
        assert!(pathspec.matches(b"foobar", false));
        assert!(pathspec.matches(b"foo", false));
        assert!(!pathspec.matches(b"barfoo", false));
        let pathspec = parse_cwd(None, &[b":(glob)*/bar"]);
        assert!(pathspec.matches(b"x/bar", false));
        assert!(!pathspec.matches(b"bar", false));
        let pathspec = parse_cwd(None, &[b":(glob)**/bar"]);
        assert!(pathspec.matches(b"bar", false));
        let pathspec = parse_cwd(None, &[b":(icase)BAR"]);
        assert!(pathspec.matches(b"bar", false));
    }

    #[test]
    fn exclude_pathspecs_subtract_matches() {
        let pathspec = parse_cwd(None, &[b"sub", b":!sub/sub/file"]);
        assert!(pathspec.matches(b"sub/file", false));
        assert!(!pathspec.matches(b"sub/sub/file", false));
        let pathspec = parse_cwd(None, &[b":!sub"]);
        assert!(pathspec.matches(b"file", false));
        assert!(!pathspec.matches(b"sub/file", false));
    }
}
