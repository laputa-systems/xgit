//! Expanding `$Format:...$` in archived files, ported from upstream `pretty.c` and `builtin/archive.c`.

use std::collections::{HashSet, VecDeque};

use crate::commit_object::Headers;
use crate::object::ObjectKind;
use crate::oid::Oid;
use crate::odb::Odb;
use crate::refs::Refs;
use crate::Result;

pub struct PrettyCommit<'a> {
    pub oid: Oid,
    pub tree: Oid,
    pub parents: &'a [Oid],
    pub message: &'a [u8],
}

impl<'a> PrettyCommit<'a> {
    pub fn from_headers(oid: Oid, headers: &'a Headers, message: &'a [u8]) -> Self {
        PrettyCommit {
            oid,
            tree: headers.tree,
            parents: &headers.parents,
            message,
        }
    }
}

#[derive(Debug, Default)]
pub struct DescribeOptions {
    pub tags: bool,
    pub always: bool,
    pub long: bool,
    pub first_parent: bool,
    pub abbrev: Option<usize>,
}

pub struct Subst<'a> {
    pub odb: &'a Odb,
    pub refs: &'a Refs,
    pub describe_remaining: usize,
}

/// Expands `$Format:...$` placeholders in `input`, as upstream `format_subst`.
pub fn format_subst(
    commit: &PrettyCommit<'_>,
    input: &[u8],
    out: &mut Vec<u8>,
    subst: &mut Subst<'_>,
) -> Result<()> {
    let mut src = input;
    loop {
        let Some(start) = find(src, b"$Format:") else {
            out.extend_from_slice(src);
            return Ok(());
        };
        let after = start + b"$Format:".len();
        let Some(end) = src[after..].iter().position(|&byte| byte == b'$').map(|at| after + at) else {
            out.extend_from_slice(src);
            return Ok(());
        };
        out.extend_from_slice(&src[..start]);
        format_commit_message(commit, &src[after..end], out, subst)?;
        src = &src[end + 1..];
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

/// Upstream `repo_format_commit_message` for the placeholders archive needs.
pub fn format_commit_message(
    commit: &PrettyCommit<'_>,
    format: &[u8],
    out: &mut Vec<u8>,
    subst: &mut Subst<'_>,
) -> Result<()> {
    let mut at = 0;
    while at < format.len() {
        if format[at] != b'%' {
            out.push(format[at]);
            at += 1;
            continue;
        }
        at += 1;
        let Some(&next) = format.get(at) else {
            out.push(b'%');
            break;
        };
        if next == b'%' {
            out.push(b'%');
            at += 1;
            continue;
        }
        if next == b'(' {
            if let Some((consumed, data)) = describe_placeholder(commit, &format[at..], subst)? {
                out.extend_from_slice(&data);
                at += consumed;
                continue;
            }
            out.push(b'%');
            continue;
        }
        let consumed = match next {
            b'H' => {
                out.extend_from_slice(commit.oid.to_string().as_bytes());
                1
            }
            b'h' => {
                out.extend_from_slice(&abbreviate(subst.odb, &commit.oid)?);
                1
            }
            b'T' => {
                out.extend_from_slice(commit.tree.to_string().as_bytes());
                1
            }
            b't' => {
                out.extend_from_slice(&abbreviate(subst.odb, &commit.tree)?);
                1
            }
            b'P' | b'p' => {
                for (index, parent) in commit.parents.iter().enumerate() {
                    if index > 0 {
                        out.push(b' ');
                    }
                    if next == b'P' {
                        out.extend_from_slice(parent.to_string().as_bytes());
                    } else {
                        out.extend_from_slice(&abbreviate(subst.odb, parent)?);
                    }
                }
                1
            }
            b'n' => {
                out.push(b'\n');
                1
            }
            b's' => {
                out.extend_from_slice(&subject(commit.message));
                1
            }
            _ => 0,
        };
        if consumed == 0 {
            out.push(b'%');
        } else {
            at += consumed;
        }
    }
    Ok(())
}

/// `(describe...)`, returning the length of the placeholder after `%` and its expansion.
fn describe_placeholder(
    commit: &PrettyCommit<'_>,
    rest: &[u8],
    subst: &mut Subst<'_>,
) -> Result<Option<(usize, Vec<u8>)>> {
    let Some(after) = rest.strip_prefix(b"(describe") else { return Ok(None) };
    let mut options = DescribeOptions::default();
    let close = if let Some(mut args) = after.strip_prefix(b":") {
        let Some(end) = args.iter().position(|&byte| byte == b')') else { return Ok(None) };
        let text = &args[..end];
        if !parse_describe_args(text, &mut options) {
            return Ok(None);
        }
        args = &args[end..];
        args.len()
    } else {
        after.len()
    };
    if after.get(after.len() - close) != Some(&b')') {
        return Ok(None);
    }
    let consumed = b"(describe".len() + after.len() - close + 1;
    if subst.describe_remaining == 0 {
        return Ok(None);
    }
    subst.describe_remaining -= 1;
    let described = describe(subst.odb, subst.refs, &commit.oid, &options)?;
    let mut data = described.unwrap_or_default();
    while data.last().is_some_and(|byte| byte.is_ascii_whitespace()) {
        data.pop();
    }
    Ok(Some((consumed, data)))
}

fn parse_describe_args(text: &[u8], options: &mut DescribeOptions) -> bool {
    let mut words = text.split(|&byte| byte == b' ' || byte == b'\t').filter(|word| !word.is_empty());
    for word in words.by_ref() {
        match word {
            b"--tags" => options.tags = true,
            b"--always" => options.always = true,
            b"--long" => options.long = true,
            b"--first-parent" => options.first_parent = true,
            b"--dirty" | b"--broken" => return false,
            _ => {
                if let Some(value) = word.strip_prefix(b"--abbrev=") {
                    let Some(length) = std::str::from_utf8(value).ok().and_then(|text| text.parse().ok()) else {
                        return false;
                    };
                    options.abbrev = Some(length);
                } else {
                    return false;
                }
            }
        }
    }
    true
}

fn abbreviate(odb: &Odb, oid: &Oid) -> Result<Vec<u8>> {
    let least = odb.default_digits()?;
    let length = odb.unique_digits(oid, least)?.min(oid.kind().hex_len());
    Ok(oid.to_string().as_bytes()[..length].to_vec())
}

fn subject(message: &[u8]) -> Vec<u8> {
    let mut lines = message.split(|&byte| byte == b'\n').skip_while(|line| line.is_empty());
    let mut out = Vec::new();
    for line in lines.by_ref() {
        if line.is_empty() {
            break;
        }
        if !out.is_empty() {
            out.push(b' ');
        }
        out.extend_from_slice(line);
    }
    while out.last().is_some_and(|&byte| byte == b' ' || byte == b'\t') {
        out.pop();
    }
    out
}

struct TagCandidate {
    name: Vec<u8>,
    commit: Oid,
    date: i64,
}

fn tags(odb: &Odb, refs: &Refs, include_lightweight: bool) -> Result<Vec<TagCandidate>> {
    let mut found = Vec::new();
    for reference in refs.list(b"refs/tags/")? {
        let Some(name) = reference.name.strip_prefix(b"refs/tags/") else { continue };
        let target = if let Some(peeled) = refs.peel(&reference, odb)? {
            peeled
        } else if include_lightweight {
            reference.oid
        } else {
            continue;
        };
        let Some(info) = odb.info(&target)? else { continue };
        if info.kind != ObjectKind::Commit {
            continue;
        }
        let date = match odb.read(&reference.oid)? {
            Some(object) if object.kind == ObjectKind::Tag => {
                crate::odb::Tag::parse(&reference.oid, &object.data)?.map_or(0, |tag| tag.date)
            }
            _ => 0,
        };
        found.push(TagCandidate { name: name.to_vec(), commit: target, date });
    }
    Ok(found)
}

/// Upstream `git describe`, for the archive `%(describe)` placeholder.
pub fn describe(
    odb: &Odb,
    refs: &Refs,
    target: &Oid,
    options: &DescribeOptions,
) -> Result<Option<Vec<u8>>> {
    let candidates = tags(odb, refs, options.tags)?;
    let exact: Vec<&TagCandidate> = candidates.iter().filter(|tag| tag.commit == *target).collect();
    if !exact.is_empty() && !options.long {
        let mut best: Vec<&TagCandidate> = exact;
        best.sort_by(|a, b| b.date.cmp(&a.date).then_with(|| a.name.cmp(&b.name)));
        return Ok(Some(best[0].name.clone()));
    }
    let mut distances: Vec<(usize, &TagCandidate)> = Vec::new();
    let mut visited: HashSet<Oid> = HashSet::new();
    let mut queue = VecDeque::new();
    visited.insert(*target);
    queue.push_back((*target, 0usize));
    let mut best_depth = usize::MAX;
    while let Some((commit, depth)) = queue.pop_front() {
        if depth >= best_depth {
            break;
        }
        for tag in candidates.iter().filter(|tag| tag.commit == commit) {
            if depth <= best_depth {
                best_depth = depth;
                distances.push((depth, tag));
            }
        }
        let Some(headers) = odb.commit(&commit)? else { continue };
        let parents: &[Oid] = if options.first_parent { headers.parents.get(..1).unwrap_or(&[]) } else { &headers.parents };
        for parent in parents {
            if visited.insert(*parent) {
                queue.push_back((*parent, depth + 1));
            }
        }
    }
    let Some(min_depth) = distances.iter().map(|(depth, _)| *depth).min() else {
        if options.always {
            return Ok(Some(abbreviate(odb, target)?));
        }
        return Ok(None);
    };
    let mut nearest: Vec<&TagCandidate> =
        distances.iter().filter(|(depth, _)| *depth == min_depth).map(|(_, tag)| *tag).collect();
    nearest.sort_by(|a, b| b.date.cmp(&a.date).then_with(|| a.name.cmp(&b.name)));
    let tag = nearest[0];
    let mut out = tag.name.clone();
    if min_depth > 0 || options.long {
        out.push(b'-');
        out.extend_from_slice(min_depth.to_string().as_bytes());
        out.extend_from_slice(b"-g");
        let length = match options.abbrev {
            Some(length) => {
                let least = length.max(4);
                odb.unique_digits(target, least)?.min(target.kind().hex_len())
            }
            None => {
                let least = odb.default_digits()?;
                odb.unique_digits(target, least)?.min(target.kind().hex_len())
            }
        };
        out.extend_from_slice(&target.to_string().as_bytes()[..length]);
    }
    Ok(Some(out))
}

