//! Pathspecs: magic tokens, prefix resolution and matching against tree entries and names.
//!
//! Ported from upstream Git `pathspec.c` and `dir.c`, with the matching helpers of
//! `tree-walk.c`. Paths and patterns are bytes, and global pathspec settings come from the
//! caller rather than the process environment.

use std::cmp::Ordering;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::attributes::{Attributes, Sources, Value as AttrValue};
use crate::environment::Environment;
use crate::index::Index;
use crate::number::leading_decimal;
use crate::path::prefix_path_gently;
use crate::sparse::PatternList;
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
    /// Refuse pathspecs whose leading directory components traverse a symlink.
    /// Upstream `PATHSPEC_SYMLINK_LEADING_PATH`.
    pub symlink_leading_path: bool,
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

/// How one `:(attr:...)` condition tests an attribute. Upstream `enum attr_match_mode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttrMatchMode {
    Set,
    Unset,
    Unspecified,
    Value,
}

/// One condition of a `:(attr:...)` pathspec item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttrMatch {
    pub name: Vec<u8>,
    pub mode: AttrMatchMode,
    pub value: Option<Vec<u8>>,
}

/// The attributes consulted while matching a pathspec with `:(attr:...)` magic.
#[derive(Clone, Copy)]
pub struct AttrLookup<'a> {
    pub attributes: &'a Attributes,
    pub sources: Sources<'a>,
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
    /// Conditions of `:(attr:...)`; empty without the magic.
    pub attr_match: Vec<AttrMatch>,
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

/// How matching treats `:(attr:...)` conditions.
#[derive(Clone, Copy)]
enum AttrScope<'a> {
    /// The non-Result API, which only pathspecs from [`Pathspec::parse`] reach; those refuse
    /// attr magic while parsing, so an attr condition here is an error.
    Ignored,
    /// The `*_with_attrs` API; `None` refuses pathspec magic that needs attributes.
    Checked(Option<AttrLookup<'a>>),
}

fn item_matches_attrs(item: &Item, path: &[u8], attrs: AttrScope<'_>) -> Result<bool> {
    if item.attr_match.is_empty() {
        return Ok(true);
    }
    let lookup = match attrs {
        AttrScope::Ignored => return Err(Error::unsupported("pathspec magic 'attr'")),
        AttrScope::Checked(Some(lookup)) => lookup,
        AttrScope::Checked(None) => return Err(Error::unsupported("pathspec magic 'attr'")),
    };
    let names: Vec<Vec<u8>> = item.attr_match.iter().map(|spec| spec.name.clone()).collect();
    let (values, _notices) = lookup.attributes.query(lookup.sources, path, &names)?;
    for (spec, (_, value)) in item.attr_match.iter().zip(values.iter()) {
        let matched = match value {
            Some(AttrValue::True) => spec.mode == AttrMatchMode::Set,
            Some(AttrValue::False) => spec.mode == AttrMatchMode::Unset,
            Some(AttrValue::Unset) | None => spec.mode == AttrMatchMode::Unspecified,
            Some(AttrValue::Value(found)) => {
                spec.mode == AttrMatchMode::Value
                    && spec.value.as_deref() == Some(found.as_slice())
            }
        };
        if !matched {
            return Ok(false);
        }
    }
    Ok(true)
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
        Self::parse_inner(options, magic_mask, arguments, false)
    }

    /// Like [`Self::parse`], accepting `:(attr:...)` magic. Callers must match the result
    /// with the `*_with_attrs` methods and supply the attributes to consult.
    pub fn parse_with_attrs(
        options: &ParseOptions<'_>,
        magic_mask: Magic,
        arguments: &[&[u8]],
    ) -> Result<Self> {
        Self::parse_inner(options, magic_mask, arguments, true)
    }

    fn parse_inner(
        options: &ParseOptions<'_>,
        magic_mask: Magic,
        arguments: &[&[u8]],
        support_attrs: bool,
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
                attr_match: Vec::new(),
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
            let (item, element_magic) =
                init_item(options, prefix, initial_prefix, argument, support_attrs)?;
            if !support_attrs && item.magic.contains(Magic::ATTR) {
                return Err(Error::unsupported("pathspec magic 'attr'"));
            }
            if item.magic.contains(Magic::EXCLUDE) {
                excluded += 1;
            }
            let unsupported = item.magic.intersection(magic_mask);
            if !unsupported.is_empty() {
                return Err(unsupported_magic(argument, unsupported));
            }
            if options.flags.symlink_leading_path
                && crate::index::is_beyond_symlink(options.work_tree, &item.pattern)
            {
                let mut text = b"pathspec '".to_vec();
                text.extend_from_slice(argument);
                text.extend_from_slice(b"' is beyond a symbolic link");
                return Err(Error::fatal(text));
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
                support_attrs,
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
        match self.match_with_flags(path, 0, None, flags, AttrScope::Ignored) {
            Ok(matched) => matched.is_matched(),
            Err(_) => false,
        }
    }

    /// Like [`Self::matches`], testing `:(attr:...)` conditions against `attrs`.
    pub fn matches_with_attrs(
        &self,
        path: &[u8],
        is_dir: bool,
        attrs: Option<AttrLookup<'_>>,
    ) -> Result<bool> {
        let flags = if is_dir { DO_MATCH_DIRECTORY } else { 0 };
        Ok(self
            .match_with_flags(path, 0, None, flags, AttrScope::Checked(attrs))?
            .is_matched())
    }

    /// Upstream `match_pathspec`: how strongly `name` matches. The first `prefix` bytes of
    /// `name` are the pathspecs' common prefix, already known to match. With `seen`, every
    /// item records its best match. `is_dir` lets a pattern ending in `/` match the directory.
    pub fn match_pathspec(
        &self,
        name: &[u8],
        prefix: usize,
        seen: Option<&mut [Match]>,
        is_dir: bool,
    ) -> Match {
        let flags = if is_dir { DO_MATCH_DIRECTORY } else { 0 };
        match self.match_with_flags(name, prefix, seen, flags, AttrScope::Ignored) {
            Ok(matched) => matched,
            Err(_) => Match::NONE,
        }
    }

    /// Like [`Self::match_pathspec`], testing `:(attr:...)` conditions against `attrs`.
    pub fn match_pathspec_with_attrs(
        &self,
        name: &[u8],
        prefix: usize,
        seen: Option<&mut [Match]>,
        is_dir: bool,
        attrs: Option<AttrLookup<'_>>,
    ) -> Result<Match> {
        let flags = if is_dir { DO_MATCH_DIRECTORY } else { 0 };
        self.match_with_flags(name, prefix, seen, flags, AttrScope::Checked(attrs))
    }

    /// Upstream `match_leading_pathspec`: like [`Self::match_pathspec`], and a name that is a
    /// literal prefix of a pathspec element matches so that callers descend into it.
    pub fn match_leading_pathspec(
        &self,
        name: &[u8],
        prefix: usize,
        seen: Option<&mut [Match]>,
        is_dir: bool,
    ) -> Match {
        let flags = DO_MATCH_LEADING_PATHSPEC | if is_dir { DO_MATCH_DIRECTORY } else { 0 };
        match self.match_with_flags(name, prefix, seen, flags, AttrScope::Ignored) {
            Ok(matched) => matched,
            Err(_) => Match::NONE,
        }
    }

    /// Like [`Self::match_leading_pathspec`], testing `:(attr:...)` conditions against `attrs`.
    pub fn match_leading_pathspec_with_attrs(
        &self,
        name: &[u8],
        prefix: usize,
        seen: Option<&mut [Match]>,
        is_dir: bool,
        attrs: Option<AttrLookup<'_>>,
    ) -> Result<Match> {
        let flags = DO_MATCH_LEADING_PATHSPEC | if is_dir { DO_MATCH_DIRECTORY } else { 0 };
        self.match_with_flags(name, prefix, seen, flags, AttrScope::Checked(attrs))
    }

    /// Upstream `pathspec_needs_expanded_index`: whether a pathspec needs expanded entries.
    pub fn needs_expanded_index(
        &self,
        index: &Index,
        patterns: Option<&PatternList>,
    ) -> bool {
        if !index.is_sparse() {
            return false;
        }
        let Some(patterns) = patterns else { return false };
        if self.magic != Magic::NONE {
            return true;
        }
        let mut skip_seen: Option<Vec<Match>> = None;
        for (i, item) in self.items.iter().enumerate() {
            let nowildcard = item.nowildcard_len.min(item.pattern.len());
            if nowildcard < item.pattern.len() {
                let only_wildcards = item.pattern[nowildcard..].iter().all(|&byte| byte == b'*');
                if only_wildcards && patterns.path_in_cone_mode_sparse_checkout(&item.pattern) {
                    continue;
                }
                for entry in index.entries() {
                    if !entry.mode.is_directory() {
                        continue;
                    }
                    let name = entry.path.as_slice();
                    if nowildcard > name.len() && item.pattern.starts_with(name) {
                        return true;
                    }
                    if nowildcard <= name.len()
                        && item.pattern[..nowildcard] == name[..nowildcard]
                        && !wildmatch::matches(&item.pattern, name, WildFlags::default())
                    {
                        return true;
                    }
                }
            } else if !patterns.path_in_cone_mode_sparse_checkout(&item.pattern) {
                let seen = skip_seen.get_or_insert_with(|| {
                    let mut seen = vec![Match::NONE; self.items.len()];
                    for entry in index.entries() {
                        if entry.skip_worktree || !patterns.path_in_sparse_checkout(&entry.path) {
                            let is_dir = entry.mode == Mode::DIRECTORY || entry.mode == Mode::GITLINK;
                            self.match_pathspec(&entry.path, 0, Some(&mut seen), is_dir);
                        }
                    }
                    seen
                });
                if i < seen.len() && !seen[i].is_matched() {
                    return true;
                }
            }
        }
        false
    }

    /// Upstream `common_prefix`: the longest leading path shared by all non-excluded items.
    pub fn common_prefix(&self) -> Option<&[u8]> {
        let mut first: Option<usize> = None;
        let mut max = 0usize;
        for (n, item) in self.items.iter().enumerate() {
            if item.magic.contains(Magic::EXCLUDE) {
                continue;
            }
            let first_index = match first {
                Some(index) => index,
                None => {
                    first = Some(n);
                    n
                }
            };
            let item_len = if item.magic.contains(Magic::ICASE) {
                item.prefix_len
            } else {
                item.nowildcard_len
            };
            let mut len = 0usize;
            let mut i = 0usize;
            while i < item_len && (n == first_index || i < max) {
                let c = item.pattern.get(i).copied().unwrap_or(0);
                let reference = self.items[first_index].pattern.get(i).copied().unwrap_or(0);
                if c != reference {
                    break;
                }
                if c == b'/' {
                    len = i + 1;
                }
                i += 1;
            }
            if n == first_index || len < max {
                max = len;
                if max == 0 {
                    break;
                }
            }
        }
        let first = first?;
        (max != 0).then(|| &self.items[first].pattern[..max])
    }

    /// Upstream `report_path_error`'s selection: the original text of each pathspec that
    /// matched nothing, skipping a repeat of another pathspec that matched.
    pub fn unmatched<'a>(&'a self, seen: &[Match]) -> Vec<&'a [u8]> {
        let mut unmatched = Vec::new();
        for (num, item) in self.items.iter().enumerate() {
            if seen.get(num).copied().unwrap_or_default().is_matched() {
                continue;
            }
            let duplicated = self.items.iter().enumerate().any(|(other, other_item)| {
                other != num
                    && seen.get(other).is_some_and(|matched| matched.is_matched())
                    && other_item.original == item.original
            });
            if !duplicated {
                unmatched.push(item.original.as_slice());
            }
        }
        unmatched
    }

    /// Upstream `match_pathspec_with_flags`.
    fn match_with_flags(
        &self,
        name: &[u8],
        prefix: usize,
        mut seen: Option<&mut [Match]>,
        flags: u8,
        attrs: AttrScope<'_>,
    ) -> Result<Match> {
        let positive =
            self.do_match_pathspec(name, prefix, false, flags, seen.as_deref_mut(), attrs)?;
        if !self.magic.contains(Magic::EXCLUDE) || !positive.is_matched() {
            return Ok(positive);
        }
        let negative =
            self.do_match_pathspec(name, 0, true, flags | DO_MATCH_EXCLUDE, seen, attrs)?;
        Ok(if negative.is_matched() { Match::NONE } else { positive })
    }

    /// Upstream `do_match_pathspec`.
    fn do_match_pathspec(
        &self,
        name: &[u8],
        prefix: usize,
        exclude: bool,
        flags: u8,
        mut seen: Option<&mut [Match]>,
        attrs: AttrScope<'_>,
    ) -> Result<Match> {
        if self.items.is_empty() {
            return Ok(Match::RECURSIVELY);
        }
        if prefix > name.len() {
            return Ok(Match::NONE);
        }
        let mut best = Match::NONE;
        for (index, item) in self.items.iter().enumerate().rev() {
            let is_exclude = item.magic.contains(Magic::EXCLUDE);
            if (!exclude && is_exclude) || (exclude && !is_exclude) {
                continue;
            }
            if let Some(seen) = seen.as_deref()
                && seen.get(index).copied().unwrap_or_default() == Match::EXACTLY
                && item.nowildcard_len == item.pattern.len()
            {
                continue;
            }
            if let Some(seen) = seen.as_deref_mut()
                && is_exclude
                && let Some(slot) = seen.get_mut(index)
            {
                *slot = Match::FNMATCH;
            }
            let how = self.match_item(item, prefix, name, flags, attrs)?;
            if how.is_matched() {
                if best < how {
                    best = how;
                }
                if let Some(seen) = seen.as_deref_mut()
                    && let Some(slot) = seen.get_mut(index)
                    && *slot < how
                {
                    *slot = how;
                }
            }
        }
        Ok(best)
    }

    /// Upstream `match_pathspec_item`.
    fn match_item(
        &self,
        item: &Item,
        prefix: usize,
        full_name: &[u8],
        flags: u8,
        attrs: AttrScope<'_>,
    ) -> Result<Match> {
        if prefix > item.pattern.len() || prefix > full_name.len() {
            return Ok(Match::NONE);
        }
        let name = &full_name[prefix..];
        let pattern = &item.pattern[prefix..];
        let matchlen = pattern.len();

        if item.prefix_len != 0
            && item.magic.contains(Magic::ICASE)
            && !exact_prefix(&item.pattern, full_name, item.prefix_len)
        {
            return Ok(Match::NONE);
        }
        if !item_matches_attrs(item, full_name, attrs)? {
            return Ok(Match::NONE);
        }
        if matchlen == 0 {
            return Ok(Match::RECURSIVELY);
        }
        if matchlen <= name.len()
            && compare_fixed(item, pattern, name, matchlen) == Ordering::Equal
        {
            if matchlen == name.len() {
                return Ok(Match::EXACTLY);
            }
            if pattern.get(matchlen - 1) == Some(&b'/') || name.get(matchlen) == Some(&b'/') {
                return Ok(Match::RECURSIVELY);
            }
        } else if flags & DO_MATCH_DIRECTORY != 0
            && pattern.get(matchlen - 1) == Some(&b'/')
            && name.len() == matchlen - 1
            && compare_fixed(item, pattern, name, name.len()) == Ordering::Equal
        {
            return Ok(Match::EXACTLY);
        }
        if item.nowildcard_len < item.pattern.len()
            && git_fnmatch(item, pattern, name, item.nowildcard_len.saturating_sub(prefix))
        {
            return Ok(Match::FNMATCH);
        }
        if flags & DO_MATCH_LEADING_PATHSPEC != 0 && flags & DO_MATCH_EXCLUDE == 0 {
            let offset = usize::from(name.last() == Some(&b'/'));
            if name.len() < matchlen
                && name.len() >= offset
                && pattern.get(name.len() - offset) == Some(&b'/')
                && compare_fixed(item, pattern, name, name.len()) == Ordering::Equal
            {
                return Ok(Match::RECURSIVELY_LEADING_PATHSPEC);
            }
            let literal = item.nowildcard_len.saturating_sub(prefix);
            if item.nowildcard_len < item.pattern.len()
                && compare_fixed(item, pattern, name, literal) != Ordering::Equal
            {
                return Ok(Match::NONE);
            }
            if item.nowildcard_len == item.pattern.len() {
                return Ok(Match::NONE);
            }
            return Ok(Match::RECURSIVELY_LEADING_PATHSPEC);
        }
        Ok(Match::NONE)
    }

    /// Upstream `tree_entry_interesting`: is this entry interesting while walking `base`?
    /// `base` is empty or ends in `/`.
    pub fn tree_entry_interesting(
        &self,
        name: &[u8],
        mode: Mode,
        base: &[u8],
    ) -> Interesting {
        match self.tree_entry_interesting_scope(name, mode, base, AttrScope::Ignored) {
            Ok(interesting) => interesting,
            Err(_) => Interesting::AllEntriesNotInteresting,
        }
    }

    /// Like [`Self::tree_entry_interesting`], testing `:(attr:...)` conditions against `attrs`.
    pub fn tree_entry_interesting_with_attrs(
        &self,
        name: &[u8],
        mode: Mode,
        base: &[u8],
        attrs: Option<AttrLookup<'_>>,
    ) -> Result<Interesting> {
        self.tree_entry_interesting_scope(name, mode, base, AttrScope::Checked(attrs))
    }

    fn tree_entry_interesting_scope(
        &self,
        name: &[u8],
        mode: Mode,
        base: &[u8],
        attrs: AttrScope<'_>,
    ) -> Result<Interesting> {
        let positive = self.do_match_tree(name, mode, base, false, attrs)?;
        if !self.magic.contains(Magic::EXCLUDE) || positive <= Interesting::EntryNotInteresting {
            return Ok(positive);
        }
        let negative = self.do_match_tree(name, mode, base, true, attrs)?;
        if positive == Interesting::AllEntriesInteresting
            && negative == Interesting::EntryNotInteresting
        {
            return Ok(Interesting::EntryInteresting);
        }
        if negative <= Interesting::EntryNotInteresting {
            return Ok(positive);
        }
        if mode.is_directory()
            && positive >= Interesting::EntryInteresting
            && negative == Interesting::EntryInteresting
        {
            return Ok(Interesting::EntryInteresting);
        }
        if (positive == Interesting::EntryInteresting
            && negative >= Interesting::EntryInteresting)
            || (positive == Interesting::AllEntriesInteresting
                && negative == Interesting::EntryInteresting)
        {
            return Ok(Interesting::EntryNotInteresting);
        }
        Ok(Interesting::AllEntriesNotInteresting)
    }

    /// Upstream `interesting` in `tree-walk.c`: a directory stays interesting so its
    /// children can be tested, and files must satisfy the item's attributes.
    fn entry_interesting_with_attrs(
        &self,
        item: &Item,
        name: &[u8],
        mode: Mode,
        base: &[u8],
        never: &mut Interesting,
        attrs: AttrScope<'_>,
    ) -> Result<bool> {
        if item.attr_match.is_empty() {
            return Ok(true);
        }
        *never = Interesting::EntryNotInteresting;
        if mode.is_directory() {
            return Ok(true);
        }
        let mut full = Vec::with_capacity(base.len() + name.len());
        full.extend_from_slice(base);
        full.extend_from_slice(name);
        item_matches_attrs(item, &full, attrs)
    }

    /// Upstream `do_match` from `tree-walk.c`.
    fn do_match_tree(
        &self,
        name: &[u8],
        mode: Mode,
        base: &[u8],
        exclude: bool,
        attrs: AttrScope<'_>,
    ) -> Result<Interesting> {
        let mut never = if self.has_wildcard {
            Interesting::EntryNotInteresting
        } else {
            Interesting::AllEntriesNotInteresting
        };
        if self.items.is_empty() {
            return Ok(Interesting::AllEntriesInteresting);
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
                        attrs,
                    )? {
                        return Ok(found);
                    }
                    continue;
                }
                if item.attr_match.is_empty() {
                    return Ok(Interesting::AllEntriesInteresting);
                }
                if self.entry_interesting_with_attrs(item, name, mode, base, &mut never, attrs)? {
                    return Ok(Interesting::EntryInteresting);
                }
                continue;
            }
            if base.is_empty()
                || basecmp(item, base, pattern, base.len()) == Ordering::Equal
            {
                if match_entry(
                    item,
                    name,
                    mode,
                    pathlen,
                    &pattern[base.len()..],
                    &mut never,
                ) {
                    if self.entry_interesting_with_attrs(item, name, mode, base, &mut never, attrs)?
                    {
                        return Ok(Interesting::EntryInteresting);
                    }
                    continue;
                }
                if item.nowildcard_len < pattern.len() {
                    let rest = &pattern[base.len()..];
                    let prefix = item.nowildcard_len.saturating_sub(base.len());
                    if git_fnmatch(item, rest, name, prefix) {
                        if self.entry_interesting_with_attrs(
                            item,
                            name,
                            mode,
                            base,
                            &mut never,
                            attrs,
                        )? {
                            return Ok(Interesting::EntryInteresting);
                        }
                        continue;
                    }
                    if self.recursive && mode.is_directory() {
                        return Ok(Interesting::EntryInteresting);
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
                attrs,
            )? {
                return Ok(found);
            }
        }
        Ok(never)
    }

    #[allow(clippy::too_many_arguments)]
    fn match_wildcard_entry(
        &self,
        item: &Item,
        name: &[u8],
        mode: Mode,
        base: &[u8],
        never: &mut Interesting,
        _pathlen: usize,
        attrs: AttrScope<'_>,
    ) -> Result<Option<Interesting>> {
        let pattern = &item.pattern;
        if item.nowildcard_len == pattern.len() {
            return Ok(None);
        }
        if item.nowildcard_len != 0 {
            let mut matched = 0usize;
            if !match_wildcard_base(item, base, &mut matched) {
                return Ok(None);
            }
        }
        let mut full = Vec::with_capacity(base.len() + name.len());
        full.extend_from_slice(base);
        full.extend_from_slice(name);
        if git_fnmatch(item, pattern, &full, item.nowildcard_len) {
            if self.entry_interesting_with_attrs(item, name, mode, base, never, attrs)? {
                return Ok(Some(Interesting::EntryInteresting));
            }
            return Ok(None);
        }
        if self.recursive && mode.is_directory() {
            return Ok(Some(Interesting::EntryInteresting));
        }
        Ok(None)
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

/// How strongly a name matches a pathspec item. Upstream `MATCHED_*`, ordered the same way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Match(u8);

impl Match {
    pub const NONE: Self = Self(0);
    pub const RECURSIVELY: Self = Self(1);
    pub const RECURSIVELY_LEADING_PATHSPEC: Self = Self(2);
    pub const FNMATCH: Self = Self(3);
    pub const EXACTLY: Self = Self(4);

    pub fn is_matched(self) -> bool {
        self != Self::NONE
    }
}

fn init_item(
    options: &ParseOptions<'_>,
    prefix: &[u8],
    initial_prefix: usize,
    element: &[u8],
    support_attrs: bool,
) -> Result<(Item, Magic)> {
    let flags = options.flags;
    let mut magic = Magic::NONE;
    let mut element_magic = Magic::NONE;
    let mut copyfrom = element;
    let mut pathspec_prefix: Option<i64> = None;
    let mut attr_match = Vec::new();
    if flags.literal_path {
        magic = Magic::LITERAL;
    } else {
        let parsed = parse_element_magic(element, &options.globals, support_attrs)?;
        copyfrom = parsed.rest;
        element_magic = parsed.magic;
        pathspec_prefix = parsed.prefix_len;
        attr_match = parsed.attr_match;
        magic |= element_magic;
        magic |= global_magic(&options.globals, element_magic)?;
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
        attr_match,
    };
    Ok((item, element_magic))
}

fn init_item_with_flags(
    options: &ParseOptions<'_>,
    prefix: &[u8],
    initial_prefix: usize,
    element: &[u8],
    support_attrs: bool,
) -> Result<(Item, Magic)> {
    init_item(options, prefix, initial_prefix, element, support_attrs)
}

struct ParsedMagic<'a> {
    rest: &'a [u8],
    magic: Magic,
    prefix_len: Option<i64>,
    attr_match: Vec<AttrMatch>,
}

fn parse_element_magic<'a>(
    element: &'a [u8],
    globals: &Global,
    support_attrs: bool,
) -> Result<ParsedMagic<'a>> {
    if element.first() != Some(&b':') || globals.literal {
        return Ok(ParsedMagic {
            rest: element,
            magic: Magic::NONE,
            prefix_len: None,
            attr_match: Vec::new(),
        });
    }
    if element.get(1) == Some(&b'(') {
        parse_long_magic(element, support_attrs)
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
    Ok(ParsedMagic { rest: &element[pos..], magic, prefix_len: None, attr_match: Vec::new() })
}

fn parse_long_magic(element: &[u8], support_attrs: bool) -> Result<ParsedMagic<'_>> {
    let mut magic = Magic::NONE;
    let mut prefix_len = None;
    let mut attr_match = Vec::new();
    let mut saw_attr = false;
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
                let (value, consumed) = leading_decimal(rest).unwrap_or_default();
                if consumed == 0 && !rest.is_empty() || consumed != rest.len() {
                    return Err(Error::fatal(
                        "invalid parameter for pathspec magic 'prefix'",
                    ));
                }
                prefix_len = Some(value);
            } else if let Some(rest) = token.strip_prefix(b"attr:") {
                if !support_attrs {
                    return Err(Error::unsupported("pathspec magic 'attr'"));
                }
                if saw_attr {
                    return Err(Error::fatal("Only one 'attr:' specification is allowed."));
                }
                attr_match = parse_attr_match(rest)?;
                saw_attr = true;
                magic |= Magic::ATTR;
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
    Ok(ParsedMagic { rest: &element[pos + 1..], magic, prefix_len, attr_match })
}

fn parse_attr_match(spec: &[u8]) -> Result<Vec<AttrMatch>> {
    if spec.is_empty() {
        return Err(Error::fatal("attr spec must not be empty"));
    }
    let mut matches = Vec::new();
    for token in spec.split(|&byte| byte == b' ').filter(|token| !token.is_empty()) {
        let (mode, attr, value) = match token.first() {
            Some(b'!') => (AttrMatchMode::Unspecified, &token[1..], None),
            Some(b'-') => (AttrMatchMode::Unset, &token[1..], None),
            _ => match token.iter().position(|&byte| byte == b'=') {
                None => (AttrMatchMode::Set, token, None),
                Some(at) => {
                    let value = unescape_attr_value(&token[at + 1..])?;
                    (AttrMatchMode::Value, &token[..at], Some(value))
                }
            },
        };
        if !crate::attributes::valid_name(attr) {
            let mut text = b"invalid attribute name ".to_vec();
            text.extend_from_slice(attr);
            return Err(Error::Fatal(text));
        }
        matches.push(AttrMatch { name: attr.to_vec(), mode, value });
    }
    Ok(matches)
}

fn unescape_attr_value(value: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(value.len());
    let mut at = 0usize;
    while at < value.len() {
        if value[at] == b'\\' {
            if at + 1 >= value.len() {
                return Err(Error::fatal(
                    "Escape character '\\' not allowed as last character in attr value",
                ));
            }
            at += 1;
        }
        let ch = value[at];
        if !(ch.is_ascii_alphanumeric() || matches!(ch, b',' | b'-' | b'_')) {
            let mut text = b"cannot use '".to_vec();
            text.push(ch);
            text.extend_from_slice(b"' for value matching");
            return Err(Error::Fatal(text));
        }
        out.push(ch);
        at += 1;
    }
    Ok(out)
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

/// Plain byte comparison of up to `count` bytes, as C `strncmp` on NUL-terminated strings:
/// a shorter string is compared with NUL bytes after its end.
fn exact_prefix(left: &[u8], right: &[u8], count: usize) -> bool {
    (0..count).all(|index| {
        left.get(index).copied().unwrap_or(0) == right.get(index).copied().unwrap_or(0)
    })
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
        if !mode.is_directory() && !(mode == Mode::GITLINK && pattern.len() <= pathlen + 1) {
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
    fn icase_pathspec_prefix_is_matched_case_sensitively() {
        let pathspec = parse_cwd(Some(b"fOo/"), &[b":(icase)bar"]);
        let item = &pathspec.items[0];
        assert_eq!(item.pattern, b"fOo/bar");
        assert_eq!(item.prefix_len, 4);
        let root = base();
        assert_eq!(
            pathspec.tree_entry_interesting(b"fOo", Mode::DIRECTORY, &root),
            Interesting::EntryInteresting
        );
        assert_eq!(
            pathspec.tree_entry_interesting(b"bar", Mode::FILE, &b"fOo/"[..]),
            Interesting::EntryInteresting
        );
        assert_eq!(
            pathspec.tree_entry_interesting(b"BAR", Mode::FILE, &b"fOo/"[..]),
            Interesting::EntryInteresting
        );
        assert_eq!(
            pathspec.tree_entry_interesting(b"bar", Mode::FILE, &b"FOO/"[..]),
            Interesting::AllEntriesNotInteresting
        );
        assert_eq!(
            pathspec.tree_entry_interesting(b"bar", Mode::FILE, &b"foo/"[..]),
            Interesting::AllEntriesNotInteresting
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

    #[test]
    fn common_prefix_is_the_shared_leading_path() {
        assert_eq!(parse_cwd(None, &[]).common_prefix(), None);
        assert_eq!(parse_cwd(None, &[b"foo"]).common_prefix(), None);
        assert_eq!(parse_cwd(None, &[b"foo/bar", b"foo/baz"]).common_prefix(), Some(&b"foo/"[..]));
        assert_eq!(parse_cwd(None, &[b"foo/bar", b"foo*", b":!x/y"]).common_prefix(), None);
        assert_eq!(parse_cwd(None, &[b"foo/bar", b"foo/*", b":!x/y"]).common_prefix(), Some(&b"foo/"[..]));
        assert_eq!(parse_cwd(None, &[b"foo/bar", b"other/x"]).common_prefix(), None);
        let icase = parse_cwd(None, &[b":(icase)foo/bar", b"foo/baz"]);
        assert_eq!(icase.common_prefix(), None);
    }

    #[test]
    fn match_strength_and_seen_track_each_item() {
        let pathspec = parse_cwd(None, &[b"foo/bar", b"b*", b":!foo/bar/baz"]);
        assert_eq!(pathspec.match_pathspec(b"foo/bar", 0, None, false), Match::EXACTLY);
        assert_eq!(pathspec.match_pathspec(b"foo/bar/sub", 0, None, false), Match::RECURSIVELY);
        assert_eq!(pathspec.match_pathspec(b"foo/barbaz", 0, None, false), Match::NONE);
        assert_eq!(pathspec.match_pathspec(b"bar", 0, None, false), Match::FNMATCH);
        assert_eq!(pathspec.match_pathspec(b"foo/bar/baz", 0, None, false), Match::NONE);
        assert_eq!(pathspec.match_pathspec(b"none", 0, None, false), Match::NONE);

        let mut seen = [Match::NONE; 3];
        assert!(pathspec.match_pathspec(b"foo/bar", 0, Some(&mut seen), false).is_matched());
        assert_eq!(seen, [Match::EXACTLY, Match::NONE, Match::FNMATCH]);
        assert_eq!(pathspec.unmatched(&seen), vec![&b"b*"[..]]);
        assert_eq!(pathspec.unmatched(&[Match::EXACTLY, Match::FNMATCH, Match::FNMATCH]), Vec::<&[u8]>::new());

        let pathspec = parse_cwd(None, &[b"foo"]);
        assert_eq!(pathspec.match_pathspec(b"foo/bar", 3, None, false), Match::RECURSIVELY);
        assert_eq!(pathspec.match_pathspec(b"foo/bar", 4, None, false), Match::NONE);
        assert_eq!(parse_cwd(None, &[b"foo/bar"]).match_pathspec(b"foo/bar", 4, None, false), Match::EXACTLY);
    }

    #[test]
    fn leading_pathspec_matches_prefixes_for_recursion() {
        let pathspec = parse_cwd(None, &[b"dir/sub/file"]);
        assert_eq!(pathspec.match_pathspec(b"dir", 0, None, false), Match::NONE);
        assert_eq!(pathspec.match_pathspec(b"dir/", 0, None, false), Match::NONE);
        assert_eq!(
            pathspec.match_leading_pathspec(b"dir/", 0, None, false),
            Match::RECURSIVELY_LEADING_PATHSPEC
        );
        assert_eq!(pathspec.match_leading_pathspec(b"other/", 0, None, false), Match::NONE);
        assert_eq!(pathspec.match_leading_pathspec(b"dir", 0, None, true), Match::RECURSIVELY_LEADING_PATHSPEC);
        let exact = parse_cwd(None, &[b"dir"]);
        assert_eq!(exact.match_leading_pathspec(b"dir/", 0, None, false), Match::RECURSIVELY);
    }

    #[test]
    fn attr_magic_parses_conditions_and_refuses_bad_ones() {
        let options = ParseOptions::default();
        let parsed = Pathspec::parse_with_attrs(
            &options,
            Magic::NONE,
            &[b":(attr:label !other -unset value=foo\\,bar)".as_slice()],
        )
        .unwrap();
        let item = &parsed.items[0];
        assert!(item.magic.contains(Magic::ATTR));
        assert_eq!(item.attr_match.len(), 4);
        assert_eq!(item.attr_match[0].mode, AttrMatchMode::Set);
        assert_eq!(item.attr_match[1].mode, AttrMatchMode::Unspecified);
        assert_eq!(item.attr_match[2].mode, AttrMatchMode::Unset);
        assert_eq!(item.attr_match[3].mode, AttrMatchMode::Value);
        assert_eq!(item.attr_match[3].value.as_deref(), Some(&b"foo,bar"[..]));

        assert!(Pathspec::parse(&options, Magic::NONE, &[b":(attr:label)"]).is_err());
        for bad in [
            b":(attr:)".as_slice(),
            b":(attr:label,attr:other)",
            b":(attr:-label=foo)",
            b":(attr:!label=foo)",
            br":(attr:label=f\\oo)",
        ] {
            let error = Pathspec::parse_with_attrs(&options, Magic::NONE, &[bad]).unwrap_err();
            assert!(matches!(error, Error::Fatal(_)), "{bad:?}");
        }
    }

    #[test]
    fn attr_conditions_match_attribute_values() {
        use std::fs;
        let root = std::env::temp_dir().join(format!("xgit-pathspec-attr-{}", std::process::id()));
        fs::create_dir_all(root.join("git")).unwrap();
        fs::write(
            root.join(".gitattributes"),
            "fileSet label\nfileUnset -label\nfileValue label=foo\n",
        )
        .unwrap();
        let attributes = Attributes::load(
            &Environment::default(),
            &crate::config::Config::default(),
            Some(&root),
            Some(&root.join("git")),
        )
        .unwrap();
        let lookup = Some(AttrLookup {
            attributes: &attributes,
            sources: Sources { repository: None, odb: None, index: None },
        });
        let parse = |spec: &[u8]| {
            Pathspec::parse_with_attrs(&ParseOptions::default(), Magic::NONE, &[spec]).unwrap()
        };
        let matches = |spec: &[u8], path: &[u8]| {
            parse(spec).matches_with_attrs(path, false, lookup).unwrap()
        };
        assert!(matches(b":(attr:label)", b"fileSet"));
        assert!(!matches(b":(attr:label)", b"fileUnset"));
        assert!(matches(b":(attr:-label)", b"fileUnset"));
        assert!(matches(b":(attr:label=foo)", b"fileValue"));
        assert!(!matches(b":(attr:label=bar)", b"fileValue"));
        assert!(matches(b":(attr:!label)", b"other"));
        assert!(!matches(b":(attr:!label)", b"fileSet"));
        assert!(matches(b":(attr:label !other)", b"fileSet"));
        assert!(!matches(b":(attr:label !label)", b"fileSet"));
        fs::remove_dir_all(root).unwrap();
    }
}
