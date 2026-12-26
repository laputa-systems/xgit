//! Choosing refs, applying filters and printing formatted items.

use std::io::Write;

use crate::error::message;
use crate::object::ObjectKind;
use crate::oid::Oid;
use crate::refname::{RefNameOptions, check_refname_format};
use crate::refs::{Peeled, Resolution, Target, Unresolved};
use crate::wildmatch::{matches as wildmatch, Flags as WildFlags};
use crate::{Error, Result};

use super::atom::{AtomType, Format, Spec};
use super::format::format_ref_array_item;
use super::graph;
use super::track;
use super::{write_all, Peeled as WorkspacePeeled, RefItem, Workspace};
use super::{
    FILTER_REFS_BRANCHES, FILTER_REFS_DETACHED_HEAD, FILTER_REFS_KIND_MASK, FILTER_REFS_OTHERS,
    FILTER_REFS_PSEUDOREFS, FILTER_REFS_REGULAR, FILTER_REFS_REMOTES, FILTER_REFS_ROOT_REFS,
    FILTER_REFS_TAGS, REF_ISSYMREF,
};

/// What refs to list, and the filters applied to them.
#[derive(Clone, Debug, Default)]
pub struct Filter {
    /// Patterns the full ref name must match; empty means all refs.
    pub name_patterns: Vec<Vec<u8>>,
    /// The `--start-after` marker: refs at or before it are skipped.
    pub start_after: Option<Vec<u8>>,
    /// Patterns of refs to leave out.
    pub exclude: Vec<Vec<u8>>,
    /// Upstream patterns of refs whose upstream matches.
    pub forked: Vec<Vec<u8>>,
    /// Objects a ref, or a tag it leads to, must point at.
    pub points_at: Vec<Oid>,
    /// Commits each ref must contain.
    pub with_commit: Vec<Oid>,
    /// Commits no ref may contain.
    pub no_commit: Vec<Oid>,
    /// Commits each ref must be reachable from (`--merged`).
    pub reachable_from: Vec<Oid>,
    /// Commits no ref may be reachable from (`--no-merged`).
    pub unreachable_from: Vec<Oid>,
    /// Match patterns and sort case-insensitively.
    pub ignore_case: bool,
    /// Match patterns as path prefixes rather than plain wildcards.
    pub match_as_path: bool,
    /// The ref kinds to keep, one of `FILTER_REFS_*`.
    pub kind: u32,
}

impl Filter {
    /// A filter that keeps every ref under `refs/`.
    pub fn new() -> Self {
        Self::default()
    }
}

/// The kind bit of a ref, from its name. Upstream `ref_kind_from_refname`.
pub fn ref_kind_from_refname(refname: &[u8]) -> u32 {
    if refname == b"HEAD" {
        return FILTER_REFS_DETACHED_HEAD;
    }
    if refname.starts_with(b"refs/heads/") {
        return FILTER_REFS_BRANCHES;
    }
    if refname.starts_with(b"refs/remotes/") {
        return FILTER_REFS_REMOTES;
    }
    if refname.starts_with(b"refs/tags/") {
        return FILTER_REFS_TAGS;
    }
    if is_pseudo_ref(refname) {
        return FILTER_REFS_PSEUDOREFS;
    }
    if is_root_ref(refname) {
        return FILTER_REFS_ROOT_REFS;
    }
    FILTER_REFS_OTHERS
}

fn filter_ref_kind(filter: &Filter, refname: &[u8]) -> u32 {
    if filter.kind == FILTER_REFS_BRANCHES
        || filter.kind == FILTER_REFS_REMOTES
        || filter.kind == FILTER_REFS_TAGS
    {
        return filter.kind;
    }
    ref_kind_from_refname(refname)
}

fn is_pseudo_ref(name: &[u8]) -> bool {
    matches!(name, b"FETCH_HEAD" | b"MERGE_HEAD")
}

fn is_root_ref_syntax(name: &[u8]) -> bool {
    !name.is_empty()
        && name
            .iter()
            .all(|&byte| byte.is_ascii_uppercase() || byte == b'-' || byte == b'_')
}

/// Whether `name` is a root ref such as `HEAD` or `ORIG_HEAD`. Upstream `is_root_ref`.
pub fn is_root_ref(name: &[u8]) -> bool {
    if !is_root_ref_syntax(name) || is_pseudo_ref(name) {
        return false;
    }
    if name.ends_with(b"_HEAD") {
        return true;
    }
    matches!(
        name,
        b"HEAD"
            | b"AUTO_MERGE"
            | b"BISECT_EXPECTED_REV"
            | b"NOTES_MERGE_PARTIAL"
            | b"NOTES_MERGE_REF"
            | b"MERGE_AUTOSTASH"
    )
}

fn has_glob_specials(pattern: &[u8]) -> bool {
    pattern.iter().any(|&byte| matches!(byte, b'*' | b'?' | b'['))
}

fn match_name_as_path(patterns: &[Vec<u8>], refname: &[u8], ignore_case: bool) -> bool {
    let flags = WildFlags { ignore_case, pathname: true };
    for pattern in patterns {
        let plen = pattern.len();
        if plen <= refname.len()
            && refname.starts_with(pattern)
            && (refname.len() == plen
                || refname[plen] == b'/'
                || (plen > 0 && pattern[plen - 1] == b'/'))
        {
            return true;
        }
        if wildmatch(pattern, refname, flags) {
            return true;
        }
    }
    false
}

fn match_pattern(patterns: &[Vec<u8>], refname: &[u8], ignore_case: bool) -> bool {
    let flags = WildFlags { ignore_case, pathname: false };
    let mut trimmed: &[u8] = refname;
    for prefix in [&b"refs/tags/"[..], b"refs/heads/", b"refs/remotes/", b"refs/"] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            trimmed = rest;
            break;
        }
    }
    patterns.iter().any(|pattern| wildmatch(pattern, trimmed, flags))
}

fn pattern_matches(filter: &Filter, refname: &[u8]) -> bool {
    if filter.name_patterns.is_empty() || filter.name_patterns[0].is_empty() {
        return true;
    }
    if filter.match_as_path {
        match_name_as_path(&filter.name_patterns, refname, filter.ignore_case)
    } else {
        match_pattern(&filter.name_patterns, refname, filter.ignore_case)
    }
}

fn exclude_matches(filter: &Filter, refname: &[u8]) -> bool {
    if filter.exclude.is_empty() {
        return false;
    }
    if filter.match_as_path {
        match_name_as_path(&filter.exclude, refname, filter.ignore_case)
    } else {
        match_pattern(&filter.exclude, refname, filter.ignore_case)
    }
}

fn short_upstream_name(full: &[u8]) -> &[u8] {
    full.strip_prefix(b"refs/heads/")
        .or_else(|| full.strip_prefix(b"refs/remotes/"))
        .unwrap_or(full)
}

fn forked_match(workspace: &Workspace, filter: &Filter, refname: &[u8]) -> bool {
    let Some(branch_name) = refname.strip_prefix(b"refs/heads/") else { return false };
    let model = track::model(workspace);
    let Some(upstream) = track::upstream_for(workspace, &model, branch_name) else { return false };
    for pattern in &filter.forked {
        if has_glob_specials(pattern) {
            if wildmatch(pattern, short_upstream_name(&upstream), WildFlags { pathname: true, ignore_case: false }) {
                return true;
            }
        } else if pattern == &upstream {
            return true;
        }
    }
    false
}

fn points_at_match(workspace: &Workspace, filter: &Filter, item_oid: &Oid, refname: &[u8]) -> Result<bool> {
    if filter.points_at.contains(item_oid) {
        return Ok(true);
    }
    let malformed = || {
        Error::Fatal(crate::error::message([
            &"malformed object at '" as _,
            &refname as _,
            &"'" as _,
        ]))
    };
    let mut current = *item_oid;
    loop {
        let info = match workspace.odb().info(&current) {
            Ok(Some(info)) => info,
            _ => return Err(malformed()),
        };
        if info.kind != ObjectKind::Tag {
            return Ok(false);
        }
        if filter.points_at.contains(&current) {
            return Ok(true);
        }
        let data = match workspace.odb().read(&current) {
            Ok(Some(object)) => object.data,
            _ => return Err(malformed()),
        };
        let tag = match crate::odb::Tag::parse(&current, &data) {
            Ok(Some(tag)) => tag,
            _ => return Err(malformed()),
        };
        if filter.points_at.contains(&tag.target) {
            return Ok(true);
        }
        current = tag.target;
    }
}

struct Candidate {
    name: Vec<u8>,
    oid: Oid,
    peeled: Option<Oid>,
    is_symbolic: bool,
    symref: Option<Vec<u8>>,
}

fn root_ref_candidates(workspace: &Workspace) -> Result<Vec<Candidate>> {
    use std::os::unix::ffi::OsStrExt as _;
    let mut found = Vec::new();
    let git_dir = &workspace.repository.git_dir;
    let Ok(entries) = std::fs::read_dir(git_dir) else { return Ok(found) };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_bytes = name.as_os_str().as_bytes();
        if name_bytes.first() == Some(&b'.') || name_bytes.ends_with(b".lock") {
            continue;
        }
        if !is_root_ref(name_bytes) {
            continue;
        }
        let Ok(metadata) = std::fs::metadata(entry.path()) else { continue };
        if !metadata.is_file() {
            continue;
        }
        let raw_target = match workspace.refs().read(name_bytes)? {
            Some(crate::refs::Target::Symbolic(target)) => Some(target),
            _ => None,
        };
        if let Resolution::Found { oid, .. } = workspace.refs().resolve(name_bytes)?
            && !oid.is_null()
        {
            found.push(Candidate {
                name: name_bytes.to_vec(),
                oid,
                peeled: None,
                is_symbolic: raw_target.is_some(),
                symref: raw_target,
            });
        }
    }
    Ok(found)
}


/// Upstream `apply_ref_filter`: a ref whose name is ill-formed warns about its name, an
/// unresolvable symbolic ref is left out silently, and unresolvable content warns as broken.
fn warn_unresolved(workspace: &Workspace, unresolved: &Unresolved) -> Result<()> {
    let name = &unresolved.name;
    let allow_onelevel = RefNameOptions { allow_onelevel: true, refspec_pattern: false };
    if !check_refname_format(name, allow_onelevel) {
        workspace.refs().notices().warning(message([
            &"ignoring ref with broken name " as _,
            name as _,
        ]));
        return Ok(());
    }
    match workspace.refs().read(name)? {
        Some(Target::Symbolic(_)) => Ok(()),
        Some(Target::Oid(oid)) if oid.is_null() => {
            workspace.refs().notices().warning(message([
                &"ignoring broken ref " as _,
                name as _,
            ]));
            Ok(())
        }
        _ if unresolved.reason == Resolution::Broken => {
            workspace.refs().notices().warning(message([
                &"ignoring broken ref " as _,
                name as _,
            ]));
            Ok(())
        }
        _ => Ok(()),
    }
}

fn collect_candidates(workspace: &Workspace, filter: &Filter) -> Result<Vec<Candidate>> {
    let mut candidates: Vec<Candidate> = Vec::new();
    let single = match filter.kind {
        FILTER_REFS_BRANCHES => Some(&b"refs/heads/"[..]),
        FILTER_REFS_REMOTES => Some(&b"refs/remotes/"[..]),
        FILTER_REFS_TAGS => Some(&b"refs/tags/"[..]),
        _ => None,
    };
    if filter.kind & FILTER_REFS_ROOT_REFS != 0 && filter.kind & FILTER_REFS_REGULAR != 0 {
        candidates.extend(root_ref_candidates(workspace)?);
    }
    if filter.kind & FILTER_REFS_REGULAR != 0 {
        let prefix = single.unwrap_or(b"refs/");
        for entry in workspace.refs().list_all(prefix)? {
            match entry {
                Ok(reference) => {
                    let raw_target = if reference.is_symbolic {
                        match workspace.refs().read(&reference.name)? {
                            Some(crate::refs::Target::Symbolic(target)) => Some(target),
                            _ => None,
                        }
                    } else {
                        None
                    };
                    candidates.push(Candidate {
                        name: reference.name,
                        oid: reference.oid,
                        peeled: match reference.peeled {
                            Peeled::To(oid) => Some(oid),
                            _ => None,
                        },
                        is_symbolic: reference.is_symbolic,
                        symref: raw_target,
                    });
                }
                Err(unresolved) => warn_unresolved(workspace, &unresolved)?,
            }
        }
    }
    if filter.kind & FILTER_REFS_ROOT_REFS == 0 && filter.kind & FILTER_REFS_DETACHED_HEAD != 0 {
        let raw_target = match workspace.refs().read(b"HEAD")? {
            Some(crate::refs::Target::Symbolic(target)) => Some(target),
            _ => None,
        };
        if let Resolution::Found { oid, .. } = workspace.refs().resolve(b"HEAD")? {
            candidates.push(Candidate {
                name: b"HEAD".to_vec(),
                oid,
                peeled: None,
                is_symbolic: raw_target.is_some(),
                symref: raw_target,
            });
        }
    }
    candidates.sort_by(|a, b| a.name.cmp(&b.name));
    if let Some(marker) = &filter.start_after {
        let mut threshold = marker.clone();
        threshold.push(1);
        candidates.retain(|candidate| candidate.name >= threshold);
    }
    Ok(candidates)
}

fn commit_for_ref(workspace: &Workspace, refname: &[u8], quiet: bool) -> Option<Oid> {
    let resolution = match workspace.refs().resolve(refname) {
        Ok(resolution) => resolution,
        Err(_) => return None,
    };
    let oid = match resolution {
        Resolution::Found { oid, .. } => oid,
        _ => return None,
    };
    match workspace.peel_tags(oid) {
        Ok(WorkspacePeeled::Object(oid, ObjectKind::Commit)) => Some(oid),
        Ok(WorkspacePeeled::Mismatch { tag, target, actual, declared }) => {
            if quiet {
                let line = format!(
                    "error: object {target} is a {}, not a {}",
                    actual.name(),
                    declared.name()
                );
                workspace.diagnostic(line.into_bytes());
                workspace.diagnostic(format!("error: bad tag pointer to {target} in {tag}").into_bytes());
            }
            None
        }
        _ => None,
    }
}

fn apply_ref_filter(
    workspace: &Workspace,
    filter: &Filter,
    candidate: &Candidate,
) -> Result<Option<RefItem>> {
    let mut kind = filter_ref_kind(filter, &candidate.name);
    if filter.kind & FILTER_REFS_ROOT_REFS != 0 && kind == FILTER_REFS_DETACHED_HEAD {
        kind = FILTER_REFS_ROOT_REFS;
    } else if kind & filter.kind == 0 {
        return Ok(None);
    }
    if !pattern_matches(filter, &candidate.name) {
        return Ok(None);
    }
    if exclude_matches(filter, &candidate.name) {
        return Ok(None);
    }
    if !filter.points_at.is_empty()
        && !points_at_match(workspace, filter, &candidate.oid, &candidate.name)?
    {
        return Ok(None);
    }
    if !filter.forked.is_empty() && !forked_match(workspace, filter, &candidate.name) {
        return Ok(None);
    }
    let mut commit = None;
    if !filter.reachable_from.is_empty()
        || !filter.unreachable_from.is_empty()
        || !filter.with_commit.is_empty()
        || !filter.no_commit.is_empty()
    {
        let Some(found) = commit_for_ref(workspace, &candidate.name, true) else {
            return Ok(None);
        };
        if !filter.with_commit.is_empty()
            && !graph::commit_contains(workspace, found, &filter.with_commit)?
        {
            return Ok(None);
        }
        if !filter.no_commit.is_empty()
            && graph::commit_contains(workspace, found, &filter.no_commit)?
        {
            return Ok(None);
        }
        commit = Some(found);
    }
    let mut item = RefItem::new(candidate.name.clone(), candidate.oid);
    item.peeled_oid = candidate.peeled.unwrap_or_else(|| Oid::null(workspace.hash()));
    if candidate.is_symbolic {
        item.flag |= REF_ISSYMREF;
    }
    item.kind = kind;
    item.symref = candidate.symref.clone();
    item.commit = commit;
    Ok(Some(item))
}

fn reach_filter(workspace: &Workspace, items: &mut Vec<RefItem>, bases: &[Oid], include_reached: bool) -> Result<()> {
    if bases.is_empty() {
        return Ok(());
    }
    let tips: Vec<Oid> = items
        .iter()
        .map(|item| item.commit.unwrap_or(item.objectname))
        .collect();
    let reached = graph::tips_reachable_from_bases(workspace, bases, &tips)?;
    let mut kept = Vec::with_capacity(items.len());
    for (item, is_reached) in items.drain(..).zip(reached) {
        if is_reached == include_reached {
            kept.push(item);
        }
    }
    *items = kept;
    Ok(())
}

fn compute_ahead_behind(workspace: &Workspace, format: &Format, items: &mut [RefItem]) -> Result<()> {
    let bases: Vec<Oid> = format
        .atoms
        .iter()
        .filter(|atom| atom.kind == AtomType::AheadBehind)
        .filter_map(|atom| match &atom.spec {
            Spec::Base(spec) => Some(spec.commit),
            _ => None,
        })
        .collect();
    if bases.is_empty() || items.is_empty() {
        return Ok(());
    }
    let bases_nr = bases.len();
    let mut commits = bases.clone();
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    let mut item_pairs: Vec<Option<(usize, usize)>> = Vec::with_capacity(items.len());
    for item in items.iter() {
        let Some(commit) = commit_for_ref(workspace, &item.refname, true) else {
            item_pairs.push(None);
            continue;
        };
        let tip_index = commits.len();
        commits.push(commit);
        let start = pairs.len();
        for base in 0..bases_nr {
            pairs.push((tip_index, base));
        }
        item_pairs.push(Some((start, bases_nr)));
    }
    if pairs.is_empty() {
        return Ok(());
    }
    let computed = graph::ahead_behind(workspace, &commits, &pairs)?;
    for (item, info) in items.iter_mut().zip(item_pairs) {
        if let Some((start, count)) = info {
            item.counts = Some(computed[start..start + count].to_vec());
        }
    }
    Ok(())
}

fn compute_is_base(workspace: &Workspace, format: &Format, items: &mut [RefItem]) -> Result<()> {
    let count = format.atoms.iter().filter(|atom| atom.kind == AtomType::IsBase).count();
    if count == 0 || items.is_empty() {
        return Ok(());
    }
    let mut bases: Vec<Oid> = Vec::new();
    let mut base_items: Vec<usize> = Vec::new();
    for (index, item) in items.iter_mut().enumerate() {
        item.is_base = Some(vec![None; count]);
        if let Some(commit) = commit_for_ref(workspace, &item.refname, true) {
            bases.push(commit);
            base_items.push(index);
        }
    }
    let mut slot = 0usize;
    for atom in &format.atoms {
        if atom.kind != AtomType::IsBase {
            continue;
        }
        let Spec::Base(spec) = &atom.spec else { continue };
        let name = spec.name.clone().unwrap_or_default();
        let position = slot;
        slot += 1;
        let Some(base_index) = graph::get_branch_base_for_tip(workspace, spec.commit, &bases)? else {
            continue;
        };
        let item_index = base_items[base_index];
        if let Some(values) = items[item_index].is_base.as_mut()
            && position < values.len()
        {
            values[position] = Some(name);
        }
    }
    Ok(())
}

// FORMAT

/// Filter, sort and format refs for `for-each-ref` and its relatives.
pub fn filter_and_format_refs(
    workspace: &Workspace,
    filter: &Filter,
    flags: u32,
    sorting: Option<&super::Sorting>,
    format: &mut Format,
    out: &mut dyn Write,
) -> Result<()> {
    let mut filter = filter.clone();
    filter.kind = flags & FILTER_REFS_KIND_MASK;
    let iterative = can_iterative(format, &filter, sorting);
    let candidates = collect_candidates(workspace, &filter)?;
    let max = format.max_count;
    if iterative {
        let mut printed = 0i32;
        for candidate in &candidates {
            if max != 0 && printed >= max {
                break;
            }
            let Some(mut item) = apply_ref_filter(workspace, &filter, candidate)? else { continue };
            let mut buffer = Vec::new();
            format_ref_array_item(workspace, format, &mut item, &mut buffer)?;
            if !buffer.is_empty() || !format.omit_empty {
                write_all(out, &buffer)?;
                write_all(out, b"\n")?;
            }
            printed += 1;
        }
        return Ok(());
    }
    let mut items: Vec<RefItem> = Vec::new();
    for candidate in &candidates {
        if let Some(item) = apply_ref_filter(workspace, &filter, candidate)? {
            items.push(item);
        }
    }
    reach_filter(workspace, &mut items, &filter.reachable_from, true)?;
    reach_filter(workspace, &mut items, &filter.unreachable_from, false)?;
    compute_ahead_behind(workspace, format, &mut items)?;
    compute_is_base(workspace, format, &mut items)?;
    if let Some(sorting) = sorting {
        super::sort::sort_items(format, workspace, sorting, &mut items)?;
    }
    let limit = if max > 0 { max as usize } else { usize::MAX };
    for item in items.iter_mut().take(limit) {
        let mut buffer = Vec::new();
        format_ref_array_item(workspace, format, item, &mut buffer)?;
        if !buffer.is_empty() || !format.omit_empty {
            write_all(out, &buffer)?;
            write_all(out, b"\n")?;
        }
    }
    Ok(())
}

fn can_iterative(format: &Format, filter: &Filter, sorting: Option<&super::Sorting>) -> bool {
    if let Some(sorting) = sorting {
        if sorting.keys.len() != 1 {
            return false;
        }
        let key = &sorting.keys[0];
        if key.flags.reverse
            || key.flags.icase
            || key.flags.version
            || key.flags.detached_head_first
            || format.atoms[key.atom].kind != AtomType::Refname
        {
            return false;
        }
    }
    if !filter.reachable_from.is_empty() || !filter.unreachable_from.is_empty() {
        return false;
    }
    for atom in &format.atoms {
        if matches!(atom.kind, AtomType::AheadBehind | AtomType::IsBase) {
            return false;
        }
    }
    true
}
