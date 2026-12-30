//! Printing a commit with its diff: upstream `log-tree.c`.
//!
//! Decorations are loaded once per invocation and attached to objects the way
//! `add_name_decoration` prepends them.

pub mod remerge;
mod show;

// line_log is a crate-root module; lib.rs is outside this unit's owned paths, so declare it here.
#[path = "line_log.rs"]
pub mod line_log;

pub use show::{
    fmt_output_commit, fmt_output_subject, LogTree, LogTreeOptions, PatchMailOptions, PatchNaming,
};
pub(crate) use show::commit_matches;

use std::collections::HashMap;

use crate::color;
use crate::config::Config;
use crate::environment::Environment;
use crate::error::message;
use crate::object::ObjectKind;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::pretty::{DecorationEntry, DecorationType, Decorations};
use crate::refs::{Refs, Target};
use crate::replace;
use crate::wildmatch;
use crate::{Error, Result};

/// Options that `%(decorate:...)` and `%D` pass to [`format_decorations`].
#[derive(Clone, Debug, Default)]
pub struct DecorationOptions {
    pub prefix: Option<Vec<u8>>,
    pub suffix: Option<Vec<u8>>,
    pub separator: Option<Vec<u8>>,
    pub pointer: Option<Vec<u8>>,
    pub tag: Option<Vec<u8>>,
}

/// The refs that may decorate a commit, as `log-tree.c` filters them.
#[derive(Clone, Debug, Default)]
pub struct DecorationFilter {
    pub include: Vec<Vec<u8>>,
    pub exclude: Vec<Vec<u8>>,
    pub exclude_config: Vec<Vec<u8>>,
    pub use_default: bool,
}

fn glob_specials(pattern: &[u8]) -> bool {
    pattern.iter().any(|byte| matches!(byte, b'?' | b'*' | b'['))
}

fn normalize_glob_ref(pattern: &[u8]) -> (Vec<u8>, bool) {
    let mut normalized = Vec::new();
    if !pattern.starts_with(b"refs/") && pattern != b"HEAD" {
        normalized.extend_from_slice(b"refs/");
    }
    normalized.extend_from_slice(pattern);
    while normalized.last() == Some(&b'/') {
        normalized.pop();
    }
    let is_glob = glob_specials(pattern);
    (normalized, !is_glob)
}

struct Pattern {
    text: Vec<u8>,
    prefix: bool,
}

impl Pattern {
    fn from_raw(pattern: &[u8]) -> Self {
        let (text, prefix) = normalize_glob_ref(pattern);
        Self { text, prefix }
    }

    fn matches(&self, refname: &[u8]) -> bool {
        if self.prefix {
            refname.len() >= self.text.len()
                && refname.starts_with(&self.text)
                && (refname.len() == self.text.len() || refname[self.text.len()] == b'/')
        } else {
            wildmatch::matches(&self.text, refname, wildmatch::Flags::default())
        }
    }
}

impl DecorationFilter {
    pub fn add_include(&mut self, pattern: &[u8]) {
        self.include.push(pattern.to_vec());
    }

    pub fn add_exclude(&mut self, pattern: &[u8]) {
        self.exclude.push(pattern.to_vec());
    }

    pub fn matches(&self, refname: &[u8]) -> bool {
        for pattern in &self.exclude {
            if Pattern::from_raw(pattern).matches(refname) {
                return false;
            }
        }
        if !self.include.is_empty() {
            return self.include.iter().any(|pattern| Pattern::from_raw(pattern).matches(refname));
        }
        for pattern in &self.exclude_config {
            if Pattern::from_raw(pattern).matches(refname) {
                return false;
            }
        }
        true
    }

    /// Whether the default include list applies (`set_default_decoration_filter`).
    pub fn fill_defaults(&mut self, replace_base: &[u8]) {
        if !self.use_default
            || !self.exclude.is_empty()
            || !self.include.is_empty()
            || !self.exclude_config.is_empty()
        {
            return;
        }
        for pattern in [
            b"HEAD".as_slice(),
            b"refs/heads/",
            b"refs/tags/",
            b"refs/remotes/",
            b"refs/stash",
        ] {
            self.include.push(pattern.to_vec());
        }
        self.include.push(replace_base.to_vec());
    }
}

const DIFF_COLOR_SLOTS: [(&[u8], &[u8]); 23] = [
    (b"context", b"\x1b[m"),
    (b"meta", b"\x1b[1m"),
    (b"frag", b"\x1b[36m"),
    (b"old", b"\x1b[31m"),
    (b"new", b"\x1b[32m"),
    (b"commit", b"\x1b[33m"),
    (b"whitespace", b"\x1b[41m"),
    (b"func", b"\x1b[m"),
    (b"oldMoved", b"\x1b[1;35m"),
    (b"oldMovedAlternative", b"\x1b[1;34m"),
    (b"oldMovedDimmed", b"\x1b[2m"),
    (b"oldMovedAlternativeDimmed", b"\x1b[2;3m"),
    (b"newMoved", b"\x1b[1;36m"),
    (b"newMovedAlternative", b"\x1b[1;33m"),
    (b"newMovedDimmed", b"\x1b[2m"),
    (b"newMovedAlternativeDimmed", b"\x1b[2;3m"),
    (b"contextDimmed", b"\x1b[2m"),
    (b"oldDimmed", b"\x1b[2;31m"),
    (b"newDimmed", b"\x1b[2;32m"),
    (b"contextBold", b"\x1b[1m"),
    (b"oldBold", b"\x1b[1;31m"),
    (b"newBold", b"\x1b[1;32m"),
    (b"reset", b"\x1b[m"),
];

/// Upstream `diff_get_color(use_color, slot)`.
pub fn diff_color(config: &Config, use_color: bool, slot: &[u8]) -> Vec<u8> {
    if !use_color {
        return Vec::new();
    }
    let mut chosen: Option<Vec<u8>> = None;
    for entry in config.entries() {
        let key = entry.key.as_slice();
        let name = if let Some(rest) = key.strip_prefix(b"color.diff.") {
            rest
        } else if let Some(rest) = key.strip_prefix(b"diff.color.") {
            rest
        } else {
            continue;
        };
        if !name.eq_ignore_ascii_case(slot) {
            continue;
        }
        let value = entry.value.as_deref().unwrap_or(b"");
        if let Some(parsed) = color::parse(value) {
            chosen = Some(parsed);
        }
    }
    if let Some(chosen) = chosen {
        return chosen;
    }
    for (name, default) in DIFF_COLOR_SLOTS {
        if name.eq_ignore_ascii_case(slot) {
            return default.to_vec();
        }
    }
    Vec::new()
}

fn decoration_default(kind: DecorationType) -> &'static [u8] {
    match kind {
        DecorationType::None => b"reset",
        DecorationType::RefLocal => b"bold green",
        DecorationType::RefRemote => b"bold red",
        DecorationType::RefTag => b"bold yellow",
        DecorationType::RefStash => b"bold magenta",
        DecorationType::RefHead => b"bold cyan",
        DecorationType::Grafted => b"bold blue",
    }
}

fn decoration_slot(kind: DecorationType) -> &'static [u8] {
    match kind {
        DecorationType::None => b"",
        DecorationType::RefLocal => b"branch",
        DecorationType::RefRemote => b"remotebranch",
        DecorationType::RefTag => b"tag",
        DecorationType::RefStash => b"stash",
        DecorationType::RefHead => b"head",
        DecorationType::Grafted => b"grafted",
    }
}

/// Upstream `decorate_get_color`.
pub fn decorate_color(config: &Config, use_color: bool, kind: DecorationType) -> Vec<u8> {
    if !use_color {
        return Vec::new();
    }
    for entry in config.entries().iter().rev() {
        let key = entry.key.as_slice();
        let Some(slot) = key.strip_prefix(b"color.decorate.") else { continue };
        if !slot.eq_ignore_ascii_case(decoration_slot(kind)) {
            continue;
        }
        let value = entry.value.as_deref().unwrap_or(b"");
        if let Some(parsed) = color::parse(value) {
            return parsed;
        }
    }
    color::parse(decoration_default(kind)).unwrap_or_default()
}

fn prettify_refname(name: &[u8]) -> &[u8] {
    for prefix in [b"refs/heads/".as_slice(), b"refs/tags/", b"refs/remotes/"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            return rest;
        }
    }
    name
}

fn decoration_type(refname: &[u8]) -> DecorationType {
    if refname == b"HEAD" {
        DecorationType::RefHead
    } else if refname == b"refs/stash" {
        DecorationType::RefStash
    } else if refname.starts_with(b"refs/heads/") {
        DecorationType::RefLocal
    } else if refname.starts_with(b"refs/tags/") {
        DecorationType::RefTag
    } else if refname.starts_with(b"refs/remotes/") {
        DecorationType::RefRemote
    } else {
        DecorationType::None
    }
}

fn add_decoration(
    map: &mut Decorations,
    oid: Oid,
    name: &[u8],
    kind: DecorationType,
) {
    let entry = DecorationEntry { name: name.to_vec(), kind };
    match map.get_mut(&oid) {
        Some(entries) => entries.insert(0, entry),
        None => {
            map.insert(oid, vec![entry]);
        }
    }
}

/// `load_ref_decorations`: every ref that passes `filter`, HEAD, replace refs
/// and grafted commits.
pub fn load_ref_decorations(
    refs: &Refs,
    odb: &Odb,
    config: &Config,
    environment: &Environment,
    filter: &DecorationFilter,
) -> Result<Decorations> {
    let mut map: Decorations = HashMap::new();
    let replace_base = replace::ref_base(environment);
    let replace_enabled = config.flag("core.usereplacerefs")?.unwrap_or(true)
        && environment.get("GIT_NO_REPLACE_OBJECTS").is_none();
    let mut replace_warnings: Vec<Vec<u8>> = Vec::new();
    for reference in refs.list(b"")? {
        if !filter.matches(&reference.name) {
            continue;
        }
        if reference.name.starts_with(&replace_base) {
            if !replace_enabled {
                continue;
            }
            let hex = &reference.name[replace_base.len()..];
            match Oid::from_hex(odb.hash(), hex) {
                Some(original) => {
                    if odb.exists(&original)? {
                        add_decoration(&mut map, original, b"replaced", DecorationType::Grafted);
                    }
                }
                None => {
                    replace_warnings.push(message([
                        &"invalid replace ref " as _,
                        &reference.name as _,
                    ]));
                }
            }
            continue;
        }
        if odb.info(&reference.oid)?.is_none() {
            continue;
        }
        let kind = decoration_type(&reference.name);
        add_decoration(&mut map, reference.oid, &reference.name, kind);
        if reference.oid.kind() == odb.hash()
            && let Some((peeled, _)) = odb.peel_tags(&reference.oid)?
            && peeled != reference.oid
        {
            add_decoration(&mut map, peeled, &reference.name, DecorationType::RefTag);
        }
    }
    for warning in replace_warnings {
        refs.notices().warning(warning);
    }
    if filter.matches(b"HEAD")
        && let crate::refs::Resolution::Found { oid, .. } = refs.resolve(b"HEAD")?
        && odb.info(&oid)?.is_some()
    {
        add_decoration(&mut map, oid, b"HEAD", DecorationType::RefHead);
    }
    Ok(map)
}

/// Upstream `format_decorations`.
#[allow(clippy::too_many_arguments)]
pub fn format_decorations(
    out: &mut Vec<u8>,
    oid: Oid,
    decorations: Option<&Decorations>,
    full: bool,
    use_color: bool,
    config: &Config,
    options: &DecorationOptions,
    refs: &Refs,
) {
    let Some(entries) = decorations.and_then(|map| map.get(&oid)) else { return };
    if entries.is_empty() {
        return;
    }
    let mut prefix = options.prefix.as_deref().unwrap_or(b" (").to_vec();
    let suffix = options.suffix.as_deref().unwrap_or(b")").to_vec();
    let separator = options.separator.as_deref().unwrap_or(b", ").to_vec();
    let pointer = options.pointer.as_deref().unwrap_or(b" -> ").to_vec();
    let tag = options.tag.as_deref().unwrap_or(b"tag: ").to_vec();
    let color_commit = diff_color(config, use_color, b"commit");
    let color_reset = decorate_color(config, use_color, DecorationType::None);

    let mut current_and_head: Option<usize> = None;
    if let Some(head_index) = entries.iter().position(|entry| entry.kind == DecorationType::RefHead) {
        let head = &entries[head_index];
        if head.name == b"HEAD"
            && let Ok(Some(Target::Symbolic(target))) = refs.read(b"HEAD")
            && target.starts_with(b"refs/")
            && let Some(local_index) = entries.iter().position(|entry| {
                entry.kind == DecorationType::RefLocal && entry.name == target
            })
        {
            current_and_head = Some(local_index);
        }
    }

    for (index, entry) in entries.iter().enumerate() {
        if Some(index) == current_and_head {
            continue;
        }
        let color = decorate_color(config, use_color, entry.kind);
        if !prefix.is_empty() {
            out.extend_from_slice(&color_commit);
            out.extend_from_slice(&prefix);
            out.extend_from_slice(&color_reset);
        }
        if !tag.is_empty() && entry.kind == DecorationType::RefTag {
            out.extend_from_slice(&color);
            out.extend_from_slice(&tag);
            out.extend_from_slice(&color_reset);
        }
        out.extend_from_slice(&color);
        let name = if full { entry.name.as_slice() } else { prettify_refname(&entry.name) };
        out.extend_from_slice(name);
        out.extend_from_slice(&color_reset);
        if entries[index].kind == DecorationType::RefHead
            && let Some(current) = current_and_head.map(|at| &entries[at])
        {
            out.extend_from_slice(&color_commit);
            out.extend_from_slice(&pointer);
            out.extend_from_slice(&color_reset);
            out.extend_from_slice(&decorate_color(config, use_color, current.kind));
            let name = if full { current.name.as_slice() } else { prettify_refname(&current.name) };
            out.extend_from_slice(name);
            out.extend_from_slice(&color_reset);
        }
        prefix = separator.clone();
    }
    if !suffix.is_empty() {
        out.extend_from_slice(&color_commit);
        out.extend_from_slice(&suffix);
        out.extend_from_slice(&color_reset);
    }
}

#[allow(dead_code)]
fn _keep_object_kind(_: ObjectKind) -> Error {
    Error::fatal("unused")
}
