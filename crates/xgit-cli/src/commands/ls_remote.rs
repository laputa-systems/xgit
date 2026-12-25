//! `git ls-remote`: list the references of a remote repository.

use std::ffi::OsString;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::config::Config;
use xgit_core::error::message;
use xgit_core::oid::{HashKind, Oid};
use xgit_core::refname::{RefNameOptions, check_refname_format};
use xgit_core::transport::{LsRefsOptions, Transport, remote_get};
use xgit_core::trace;
use xgit_core::wildmatch::{self, Flags as WildFlags};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Id {
    Quiet,
    UploadPack,
    Exec,
    Tags,
    Branches,
    Heads,
    Refs,
    GetUrl,
    Sort,
    ExitCode,
    Symref,
    ShowObjectFormat,
    ServerOption,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git ls-remote [--branches] [--tags] [--refs] [--upload-pack=<exec>]\n              [-q | --quiet] [--exit-code] [--get-url] [--sort=<key>]\n              [--symref] [--show-object-format]\n              [<repository> [<patterns>...]]",
    ],
    options: &[
        Opt::new(Id::Quiet, "q", "quiet", "do not print remote URL"),
        Opt::new(Id::UploadPack, "", "upload-pack", "path of git-upload-pack on the remote host").takes("exec"),
        Opt::new(Id::Exec, "", "exec", "path of git-upload-pack on the remote host").takes("exec").hidden(),
        Opt::new(Id::Tags, "t", "tags", "limit to tags"),
        Opt::new(Id::Branches, "b", "branches", "limit to branches"),
        Opt::new(Id::Heads, "h", "heads", "deprecated synonym for --branches").hidden(),
        Opt::new(Id::Refs, "", "refs", "do not show peeled tags"),
        Opt::new(Id::GetUrl, "", "get-url", "take url.<base>.insteadOf into account"),
        Opt::new(Id::Sort, "", "sort", "field name to sort on").takes("key"),
        Opt::new(Id::ExitCode, "", "exit-code", "exit with exit code 2 if no matching refs are found"),
        Opt::new(Id::Symref, "", "symref", "show underlying ref in addition to the object pointed by it"),
        Opt::new(Id::ShowObjectFormat, "", "show-object-format", "show the object format used by the remote repository"),
        Opt::new(Id::ServerOption, "o", "server-option", "option to transmit").takes("server-specific"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: true, keep_unknown: false },
};

#[derive(Default)]
struct Flags {
    quiet: bool,
    uploadpack: Option<Vec<u8>>,
    tags: bool,
    branches: bool,
    refs_only: bool,
    get_url: bool,
    exit_code: bool,
    symref: bool,
    show_object_format: bool,
    sorts: Vec<Vec<u8>>,
    server_options: Vec<Vec<u8>>,
}

impl Flags {
    fn any_type(&self) -> bool {
        self.tags || self.branches
    }

    fn check_ref_type(&self, name: &[u8]) -> bool {
        if !self.any_type() && !self.refs_only {
            return true;
        }
        let Some(rest) = name.strip_prefix(b"refs/") else { return false };
        if self.refs_only && !check_refname_format(rest, RefNameOptions { allow_onelevel: true, refspec_pattern: false }) {
            return false;
        }
        if self.branches && rest.starts_with(b"heads/") {
            return true;
        }
        if self.tags && rest.starts_with(b"tags/") {
            return true;
        }
        !self.any_type()
    }
}

fn fold(flags: &mut Flags, events: &[crate::options::Event<Id>]) {
    for event in events {
        let set = !event.negated;
        let value = || event.value.clone().map(|value| value.as_bytes().to_vec());
        match event.id {
            Id::Quiet => flags.quiet = set,
            Id::UploadPack | Id::Exec => flags.uploadpack = if set { value() } else { None },
            Id::Tags => flags.tags = set,
            Id::Branches | Id::Heads => flags.branches = set,
            Id::Refs => flags.refs_only = set,
            Id::GetUrl => flags.get_url = set,
            Id::ExitCode => flags.exit_code = set,
            Id::Symref => flags.symref = set,
            Id::ShowObjectFormat => flags.show_object_format = set,
            Id::Sort => match value() {
                Some(value) if set => flags.sorts.push(value),
                _ => flags.sorts.clear(),
            },
            Id::ServerOption => match value() {
                Some(value) if set => flags.server_options.push(value),
                _ => flags.server_options.clear(),
            },
        }
    }
}

fn tail_match(patterns: &[Vec<u8>], path: &[u8]) -> bool {
    if patterns.is_empty() {
        return true;
    }
    let pathbuf = [b"/" as &[u8], path].concat();
    patterns.iter().any(|pattern| wildmatch::matches(pattern, &pathbuf, WildFlags::default()))
}

struct Item {
    name: Vec<u8>,
    oid: Oid,
    symref: Option<Vec<u8>>,
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    trace::packet_trace_identity("ls-remote");
    let mut flags = Flags::default();
    fold(&mut flags, &parsed.events);

    let dest = parsed.arguments.first();
    let patterns: Vec<Vec<u8>> = parsed.arguments
        .iter()
        .skip(1)
        .map(|pattern| [b"*/" as &[u8], pattern.as_bytes()].concat())
        .collect();

    let client_repository = context.repository_if_any()?;
    let config = match &client_repository {
        Some(repository) => repository.config.clone(),
        None => Config::load(&context.environment, None)?,
    };
    let hash = client_repository.as_ref().map_or(HashKind::Sha1, |repository| repository.format.hash);
    let remote = remote_get(
        &context.environment,
        &config,
        client_repository.as_ref(),
        hash,
        dest.map(|name| name.as_bytes()),
    )?;
    let Some(remote) = remote else {
        return Err(match dest {
            Some(name) => Error::fatal(message([&"bad repository '" as _, &name.as_bytes() as _, &"'" as _])),
            None => Error::fatal("No remote configured to list refs from."),
        });
    };
    if flags.get_url {
        context.write(&[&remote.url[0][..], b"\n"].concat())?;
        return Ok(0);
    }

    let mut prefixes = Vec::new();
    if flags.tags {
        prefixes.push(b"refs/tags/".to_vec());
    }
    if flags.branches {
        prefixes.push(b"refs/heads/".to_vec());
    }
    let server_options = if flags.server_options.is_empty() {
        None
    } else {
        Some(flags.server_options.clone())
    };
    let mut transport = Transport::get(
        &context.environment,
        &config,
        &remote,
        flags.uploadpack.as_deref(),
        server_options,
    )?;
    let advertisement = transport.get_remote_refs(&LsRefsOptions { ref_prefixes: prefixes })?;

    if dest.is_none() && !flags.quiet {
        let mut line = b"From ".to_vec();
        line.extend_from_slice(&remote.url[0]);
        line.push(b'\n');
        let _ = std::io::stderr().lock().write_all(&line);
    }
    if flags.show_object_format {
        context.write(format!("object-format: {}\n", advertisement.hash.name()).as_bytes())?;
    }

    let mut items: Vec<Item> = advertisement
        .refs
        .iter()
        .filter(|reference| flags.check_ref_type(&reference.name))
        .filter(|reference| tail_match(&patterns, &reference.name))
        .map(|reference| Item {
            name: reference.name.clone(),
            oid: reference.oid,
            symref: reference.symref.clone(),
        })
        .collect();

    if !flags.sorts.is_empty() {
        let sorting = sorting_keys(&flags.sorts, client_repository.is_none(), &config)?;
        items.sort_by(|left, right| compare_items(&sorting, left, right));
    }

    let mut status = if flags.exit_code { 2 } else { 0 };
    for item in &items {
        if flags.symref && let Some(target) = &item.symref {
            context.write(&[b"ref: " as &[u8], target, b"\t", &item.name, b"\n"].concat())?;
        }
        let oid = format!("{}", item.oid);
        context.write(&[oid.as_bytes(), b"\t", &item.name, b"\n"].concat())?;
        status = 0;
    }
    if transport.disconnect() {
        status = 1;
    }
    Ok(status)
}

const SOURCE_NONE_ATOMS: [&[u8]; 14] = [
    b"refname",
    b"upstream",
    b"push",
    b"symref",
    b"flag",
    b"HEAD",
    b"color",
    b"worktreepath",
    b"align",
    b"end",
    b"if",
    b"then",
    b"else",
    b"rest",
];

const OBJECT_ATOMS: [&[u8]; 31] = [
    b"objecttype",
    b"objectsize",
    b"objectname",
    b"deltabase",
    b"tree",
    b"parent",
    b"numparent",
    b"object",
    b"type",
    b"tag",
    b"author",
    b"authorname",
    b"authoremail",
    b"authordate",
    b"committer",
    b"committername",
    b"committeremail",
    b"committerdate",
    b"tagger",
    b"taggername",
    b"taggeremail",
    b"taggerdate",
    b"creator",
    b"creatordate",
    b"describe",
    b"subject",
    b"body",
    b"trailers",
    b"contents",
    b"signature",
    b"raw",
];

const OTHER_ATOMS: [&[u8]; 2] = [b"ahead-behind", b"is-base"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortAtom {
    Refname,
    Objectname,
}

struct SortKey {
    atom: SortAtom,
    version: bool,
    reverse: bool,
}

struct Sorting {
    keys: Vec<SortKey>,
    versions: Option<VersionSort>,
}

fn parse_sort_atom(atom: &[u8], full: &[u8], outside_repo: bool) -> Result<SortAtom> {
    let deref = atom.first() == Some(&b'*') && atom.len() > 1;
    let start = usize::from(deref);
    let name_part = &atom[start..];
    if name_part.is_empty() {
        return Err(Error::fatal(message([&"malformed field name: " as _, &full as _])));
    }
    let name_len = name_part.iter().position(|&byte| byte == b':').unwrap_or(name_part.len());
    let name = &name_part[..name_len];
    let has_arg = name_part.len() > name_len;
    let in_source_none = SOURCE_NONE_ATOMS.contains(&name);
    let in_objects = OBJECT_ATOMS.contains(&name) || OTHER_ATOMS.contains(&name);
    if !in_source_none && !in_objects {
        return Err(Error::fatal(message([&"unknown field name: " as _, &full as _])));
    }
    if !in_source_none && outside_repo {
        return Err(Error::fatal(message([
            &"not a git repository, but the field '" as _,
            &full as _,
            &"' requires access to object data" as _,
        ])));
    }
    if deref || has_arg {
        return Err(Error::unsupported(message([&"sort key '" as _, &full as _, &"'" as _])));
    }
    if name == b"refname" {
        Ok(SortAtom::Refname)
    } else if name == b"objectname" {
        Ok(SortAtom::Objectname)
    } else {
        Err(Error::unsupported(message([&"sort key '" as _, &full as _, &"'" as _])))
    }
}

fn sorting_keys(options: &[Vec<u8>], outside_repo: bool, config: &Config) -> Result<Sorting> {
    let mut keys = Vec::new();
    for option in options {
        let mut arg = option.as_slice();
        let reverse = arg.first() == Some(&b'-');
        if reverse {
            arg = &arg[1..];
        }
        let mut version = false;
        if let Some(rest) = arg.strip_prefix(b"version:") {
            version = true;
            arg = rest;
        } else if let Some(rest) = arg.strip_prefix(b"v:") {
            version = true;
            arg = rest;
        }
        let full = arg;
        let atom = parse_sort_atom(arg, full, outside_repo)?;
        keys.push(SortKey { atom, version, reverse });
    }
    let versions = if keys.iter().any(|key| key.version) {
        Some(VersionSort::from_config(config)?)
    } else {
        None
    };
    Ok(Sorting { keys, versions })
}

fn compare_bytes(left: &[u8], right: &[u8]) -> i32 {
    for (a, b) in left.iter().zip(right.iter()) {
        if a != b {
            return i32::from(*a) - i32::from(*b);
        }
    }
    match left.len().cmp(&right.len()) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }
}

fn compare_items(sorting: &Sorting, left: &Item, right: &Item) -> std::cmp::Ordering {
    for key in &sorting.keys {
        let mut cmp = match key.atom {
            SortAtom::Refname => {
                if key.version {
                    sorting
                        .versions
                        .as_ref()
                        .map_or_else(|| compare_bytes(&left.name, &right.name), |versions| {
                            versions.compare(&left.name, &right.name)
                        })
                } else {
                    compare_bytes(&left.name, &right.name)
                }
            }
            SortAtom::Objectname => {
                let a = format!("{}", left.oid);
                let b = format!("{}", right.oid);
                compare_bytes(a.as_bytes(), b.as_bytes())
            }
        };
        if key.reverse {
            cmp = -cmp;
        }
        if cmp != 0 {
            return if cmp < 0 { std::cmp::Ordering::Less } else { std::cmp::Ordering::Greater };
        }
    }
    compare_bytes(&left.name, &right.name).cmp(&0)
}

struct SuffixMatch {
    conf_pos: i32,
    start: i32,
    len: i32,
}

struct VersionSort {
    suffixes: Vec<Vec<u8>>,
}

fn find_better_matching_suffix(tagname: &[u8], suffix: &[u8], conf_pos: i32, start: i32, matched: &mut SuffixMatch) {
    let suffix_len = suffix.len() as i32;
    let end = if matched.len < suffix_len { matched.start } else { matched.start - 1 };
    let mut at = start;
    while at <= end {
        if at >= 0
            && (at as usize) + suffix.len() <= tagname.len()
            && &tagname[at as usize..(at as usize) + suffix.len()] == suffix
        {
            matched.conf_pos = conf_pos;
            matched.start = at;
            matched.len = suffix_len;
            break;
        }
        at += 1;
    }
}

impl VersionSort {
    fn from_config(config: &Config) -> Result<Self> {
        let collect = |key: &str| -> Result<Vec<Vec<u8>>> {
            let mut values = Vec::new();
            for entry in config.get_all(key) {
                values.push(entry.string()?.to_vec());
            }
            Ok(values)
        };
        let new = collect("versionsort.suffix")?;
        let old = collect("versionsort.prereleasesuffix")?;
        if !new.is_empty() && !old.is_empty() {
            let _ = std::io::stderr().lock().write_all(
                b"warning: ignoring versionsort.prereleasesuffix because versionsort.suffix is set\n",
            );
        }
        let suffixes = if !new.is_empty() {
            new
        } else if !old.is_empty() {
            old
        } else {
            Vec::new()
        };
        Ok(Self { suffixes })
    }

    fn swap_prereleases(&self, s1: &[u8], s2: &[u8], off: i32) -> Option<i32> {
        let mut first = SuffixMatch { conf_pos: -1, start: off, len: -1 };
        let mut second = SuffixMatch { conf_pos: -1, start: off, len: -1 };
        for (index, suffix) in self.suffixes.iter().enumerate() {
            let suffix_len = suffix.len() as i32;
            let start = if suffix_len < off { off - suffix_len } else { 0 };
            find_better_matching_suffix(s1, suffix, index as i32, start, &mut first);
            find_better_matching_suffix(s2, suffix, index as i32, start, &mut second);
        }
        if first.conf_pos == -1 && second.conf_pos == -1 {
            return None;
        }
        if first.conf_pos == second.conf_pos {
            return None;
        }
        Some(if first.conf_pos >= 0 && second.conf_pos >= 0 {
            first.conf_pos - second.conf_pos
        } else if first.conf_pos >= 0 {
            -1
        } else {
            1
        })
    }

    fn compare(&self, s1: &[u8], s2: &[u8]) -> i32 {
        const NEXT_STATE: [i32; 12] = [0, 3, 9, 0, 3, 3, 0, 6, 6, 0, 6, 9];
        const RESULT_TYPE: [i32; 36] = [
            2, 2, 2, 2, 3, 2, 2, 2, 2,
            2, -1, -1, 1, 3, 3, 1, 3, 3,
            2, 2, 2, 2, 2, 2, 2, 2, 2,
            2, 1, 1, -1, 2, 2, -1, 2, 2,
        ];
        let class = |byte: u8| -> i32 {
            if byte == b'0' {
                2
            } else if byte.is_ascii_digit() {
                1
            } else {
                0
            }
        };
        let at = |bytes: &[u8], index: usize| bytes.get(index).copied().unwrap_or(0);
        if std::ptr::eq(s1.as_ptr(), s2.as_ptr()) && s1.len() == s2.len() {
            return 0;
        }
        let mut p1 = 0usize;
        let mut p2 = 0usize;
        let mut c1 = at(s1, p1);
        p1 += 1;
        let mut c2 = at(s2, p2);
        p2 += 1;
        let mut state = class(c1);
        let mut diff;
        loop {
            diff = i32::from(c1) - i32::from(c2);
            if diff != 0 {
                break;
            }
            if c1 == 0 {
                return 0;
            }
            state = NEXT_STATE[state as usize];
            c1 = at(s1, p1);
            p1 += 1;
            c2 = at(s2, p2);
            p2 += 1;
            state += class(c1);
        }
        if let Some(diff) = self.swap_prereleases(s1, s2, p1 as i32 - 1) {
            return diff;
        }
        let state = RESULT_TYPE[(state * 3 + class(c2)) as usize];
        match state {
            2 => diff,
            3 => {
                loop {
                    let a = at(s1, p1);
                    p1 += 1;
                    if !a.is_ascii_digit() {
                        break;
                    }
                    let b = at(s2, p2);
                    p2 += 1;
                    if !b.is_ascii_digit() {
                        return 1;
                    }
                }
                if at(s2, p2).is_ascii_digit() { -1 } else { diff }
            }
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_sort_orders_like_upstream() {
        let versions = VersionSort { suffixes: Vec::new() };
        let names: Vec<&[u8]> = vec![
            b"refs/tags/mark1.10",
            b"refs/tags/mark",
            b"refs/tags/mark1.2",
            b"refs/tags/mark1.1",
        ];
        let mut sorted = names.clone();
        sorted.sort_by(|left, right| {
            let cmp = versions.compare(left, right);
            if cmp < 0 { std::cmp::Ordering::Less } else { std::cmp::Ordering::Greater }
        });
        assert_eq!(sorted, vec![
            b"refs/tags/mark".as_slice(),
            b"refs/tags/mark1.1",
            b"refs/tags/mark1.2",
            b"refs/tags/mark1.10",
        ]);
        let prerelease = VersionSort { suffixes: vec![b"-rc".to_vec()] };
        assert!(prerelease.compare(b"v1.0-rc1", b"v1.0") < 0);
    }

    #[test]
    fn patterns_match_ref_tails() {
        assert!(tail_match(&[], b"refs/heads/main"));
        assert!(tail_match(&[b"*/tags/mark*".to_vec()], b"refs/tags/mark1.1"));
        assert!(!tail_match(&[b"*/tags/mark*".to_vec()], b"refs/heads/mark"));
    }

    #[test]
    fn ref_type_flags_filter_as_upstream() {
        let mut flags = Flags::default();
        assert!(flags.check_ref_type(b"HEAD"));
        flags.refs_only = true;
        assert!(!flags.check_ref_type(b"HEAD"));
        assert!(!flags.check_ref_type(b"refs/tags/mark^{}"));
        assert!(flags.check_ref_type(b"refs/tags/mark"));
        flags.tags = true;
        assert!(!flags.check_ref_type(b"refs/heads/main"));
        assert!(flags.check_ref_type(b"refs/tags/mark"));
        flags.branches = true;
        assert!(flags.check_ref_type(b"refs/heads/main"));
    }
}
