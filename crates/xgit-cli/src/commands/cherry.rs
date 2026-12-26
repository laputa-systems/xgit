//! `git cherry`: find commits not yet applied upstream.
//!
//! Behavior follows upstream `builtin/log.c` (`cmd_cherry`, `get_patch_ids`, `print_commit`),
//! `diff.c` (`diff_get_patch_id`) and `patch-ids.c`.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use xgit_core::commit_object::Commit;
use xgit_core::ctype;
use xgit_core::diff::{self, Options as DiffOptions};
use xgit_core::environment::Environment;
use xgit_core::error::message;
use xgit_core::fetch_pack::{self, Args as FetchArgs};
use xgit_core::number::leading_decimal;
use xgit_core::object::ObjectKind;
use xgit_core::object_name::{Answer, Hint, ObjectNames, Options as NameOptions};
use xgit_core::odb::Odb;
use xgit_core::oid::{HashKind, Hasher, Oid};
use xgit_core::refs::{Refs, Target};
use xgit_core::repository::Repository;
use xgit_core::revwalk::{Revision, UNINTERESTING};
use xgit_core::xdiff::{self, EmitOptions, LineKind};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Abbrev,
    Verbose,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git cherry [-v] [<upstream> [<head> [<limit>]]]"],
    options: &[
        Opt::new(Id::Abbrev, "", "abbrev", "use <n> digits to display object names").may_take("n"),
        Opt::new(Id::Verbose, "v", "verbose", "be verbose"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

const DEFAULT_ABBREV: i64 = 7;
const MINIMUM_ABBREV: i64 = 4;

fn parse_abbrev(value: &[u8]) -> Result<i64> {
    let bad = || Error::Usage {
        text: b"error: option `abbrev' expects a numerical value\n".to_vec(),
        requested: false,
    };
    if value.is_empty() {
        return Err(bad());
    }
    let (number, consumed) = leading_decimal(value).ok_or_else(bad)?;
    if consumed != value.len() {
        return Err(bad());
    }
    let mut digits = number as i32;
    if digits != 0 && i64::from(digits) < MINIMUM_ABBREV {
        digits = MINIMUM_ABBREV as i32;
    }
    Ok(i64::from(digits))
}

struct Settings {
    verbose: bool,
    abbrev: i64,
}

impl Settings {
    fn apply(&mut self, event: &crate::options::Event<Id>) -> Result<()> {
        match event.id {
            Id::Abbrev => {
                if event.negated {
                    self.abbrev = 0;
                } else if let Some(value) = &event.value {
                    self.abbrev = parse_abbrev(value.as_bytes())?;
                } else {
                    self.abbrev = DEFAULT_ABBREV;
                }
            }
            Id::Verbose => self.verbose = !event.negated,
        }
        Ok(())
    }
}

fn no_upstream_usage() -> Error {
    let usage = match SYNTAX.misuse(None) {
        Error::Usage { text, .. } => text,
        _ => b"usage: git cherry [-v] [<upstream> [<head> [<limit>]]]\n".to_vec(),
    };
    let mut text =
        b"Could not find a tracked remote branch, please specify <upstream> manually.\n".to_vec();
    text.extend_from_slice(&usage);
    Error::Usage { text, requested: false }
}

fn unknown_commit(name: &[u8]) -> Error {
    Error::fatal(message([&"unknown commit " as _, &name as _]))
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut settings = Settings { verbose: false, abbrev: 0 };
    for event in &parsed.events {
        settings.apply(event)?;
    }
    let repository = context.repository()?;
    let directory = context.directory()?.to_owned();
    let directory = directory.as_path();
    let Context { environment, out, .. } = context;
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, environment, directory, &refs)?;
    let names = ObjectNames::new(&repository, environment, directory, &refs, &odb);

    let words: Vec<Vec<u8>> = parsed.arguments.iter().map(|word| word.as_bytes().to_vec()).collect();
    let (upstream_name, head_name, limit_name): (Vec<u8>, Vec<u8>, Option<Vec<u8>>) = match words.len() {
        1 => (words[0].clone(), b"HEAD".to_vec(), None),
        2 => (words[0].clone(), words[1].clone(), None),
        3 => (words[0].clone(), words[1].clone(), Some(words[2].clone())),
        _ => match default_upstream(&repository, &refs)? {
            Some(name) => (name, b"HEAD".to_vec(), None),
            None => return Err(no_upstream_usage()),
        },
    };

    let head_oid =
        resolve_commit(&names, &odb, &head_name)?.ok_or_else(|| unknown_commit(&head_name))?;
    let upstream_oid = resolve_commit(&names, &odb, &upstream_name)?
        .ok_or_else(|| unknown_commit(&upstream_name))?;
    if head_oid == upstream_oid {
        return Ok(0);
    }

    let check = walk_commits(
        &odb,
        &repository,
        environment,
        directory,
        &refs,
        upstream_oid,
        head_oid,
        None,
    )?;
    let mut ids = PatchIds::default();
    for info in &check {
        ids.insert(&odb, info)?;
    }

    let limit_oid = match &limit_name {
        Some(name) => Some(
            resolve_commit(&names, &odb, name)?
                .ok_or_else(|| unknown_commit(name))?,
        ),
        None => None,
    };
    let commits = walk_commits(
        &odb,
        &repository,
        environment,
        directory,
        &refs,
        head_oid,
        upstream_oid,
        limit_oid,
    )?;
    prefetch_cherry_blobs(&odb, &repository, environment, directory, &commits, &ids)?;

    let mut output = Vec::new();
    for info in commits.iter().rev() {
        let sign = if ids.has_match(&odb, info)? { b'-' } else { b'+' };
        output.push(sign);
        output.push(b' ');
        let abbreviated = abbreviate(&names, &info.oid, settings.abbrev)?;
        output.extend_from_slice(&abbreviated);
        if settings.verbose {
            output.push(b' ');
            let subject = subject_of(&odb, &info.oid)?;
            output.extend_from_slice(&subject);
        }
        output.push(b'\n');
    }
    let _ = refs.notices().write_to(&mut io::stderr().lock());
    out.write_all(&output)
        .map_err(|error| crate::context::write_error(&error))?;
    Ok(0)
}

fn abbreviate(names: &ObjectNames<'_>, oid: &Oid, abbrev: i64) -> Result<Vec<u8>> {
    let full = oid.kind().hex_len();
    let digits = if abbrev == 0 || abbrev >= full as i64 {
        full
    } else {
        abbrev.max(MINIMUM_ABBREV) as usize
    };
    names.abbreviate(oid, Some(digits))
}

fn resolve_commit(names: &ObjectNames<'_>, odb: &Odb, name: &[u8]) -> Result<Option<Oid>> {
    let answer = names.resolve(name, &NameOptions { hint: Hint::Any, ..NameOptions::default() })?;
    let Answer::Found(named) = answer else { return Ok(None) };
    match odb.peel_tags(&named.oid)? {
        Some((peeled, object)) if object.kind == ObjectKind::Commit => Ok(Some(peeled)),
        _ => Ok(None),
    }
}

fn current_branch(refs: &Refs) -> Result<Option<Vec<u8>>> {
    let mut current = b"HEAD".to_vec();
    let mut branch = None;
    for _ in 0..5 {
        match refs.read(&current)? {
            Some(Target::Symbolic(next)) => {
                branch = next.strip_prefix(b"refs/heads/").map(<[u8]>::to_vec);
                current = next;
            }
            _ => break,
        }
    }
    Ok(branch)
}

fn config_values(config: &xgit_core::config::Config, key: &[u8]) -> Vec<Vec<u8>> {
    let mut values = Vec::new();
    for entry in config.entries() {
        if entry.key == key
            && let Some(value) = &entry.value
        {
            values.push(value.clone());
        }
    }
    values
}

fn branch_setting(
    config: &xgit_core::config::Config,
    branch: &[u8],
    name: &[u8],
) -> Option<Vec<u8>> {
    let mut key = b"branch.".to_vec();
    key.extend_from_slice(branch);
    key.push(b'.');
    key.extend_from_slice(name);
    config_values(config, &key).into_iter().next()
}

fn map_refspec(refspecs: &[Vec<u8>], name: &[u8]) -> Option<Vec<u8>> {
    for spec in refspecs {
        let spec = spec.strip_prefix(b"+").unwrap_or(spec);
        if spec.starts_with(b"^") {
            continue;
        }
        let Some(colon) = spec.iter().position(|&byte| byte == b':') else { continue };
        let (src, dst) = (&spec[..colon], &spec[colon + 1..]);
        let Some(star) = src.iter().position(|&byte| byte == b'*') else {
            if src == name {
                return Some(dst.to_vec());
            }
            continue;
        };
        let prefix = &src[..star];
        let suffix = &src[star + 1..];
        if name.len() < prefix.len() + suffix.len()
            || !name.starts_with(prefix)
            || !name.ends_with(suffix)
        {
            continue;
        }
        let middle = &name[prefix.len()..name.len() - suffix.len()];
        let Some(dst_star) = dst.iter().position(|&byte| byte == b'*') else {
            continue;
        };
        let mut mapped = dst[..dst_star].to_vec();
        mapped.extend_from_slice(middle);
        mapped.extend_from_slice(&dst[dst_star + 1..]);
        return Some(mapped);
    }
    None
}

/// The branch's upstream tracking ref, as upstream `branch_get_upstream` names it.
fn default_upstream(repository: &Repository, refs: &Refs) -> Result<Option<Vec<u8>>> {
    let Some(branch) = current_branch(refs)? else { return Ok(None) };
    let config = &repository.config;
    let Some(remote) = branch_setting(config, &branch, b"remote") else { return Ok(None) };
    let Some(merge) = branch_setting(config, &branch, b"merge") else { return Ok(None) };
    if remote == b"." {
        return Ok(Some(merge));
    }
    let mut key = b"remote.".to_vec();
    key.extend_from_slice(&remote);
    key.extend_from_slice(b".fetch");
    let refspecs = config_values(config, &key);
    Ok(map_refspec(&refspecs, &merge))
}

struct CommitInfo {
    oid: Oid,
    tree: Oid,
    parent_tree: Option<Oid>,
    patch_defined: bool,
}

#[allow(clippy::too_many_arguments)]
fn walk_commits(
    odb: &Odb,
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    refs: &Refs,
    positive: Oid,
    negative: Oid,
    limit: Option<Oid>,
) -> Result<Vec<CommitInfo>> {
    let mut revision =
        Revision::new(odb, repository, environment, directory, refs, &repository.config);
    revision.options_mut().max_parents = 1;
    add_commit(&mut revision, positive, 0)?;
    add_commit(&mut revision, negative, UNINTERESTING)?;
    if let Some(limit) = limit {
        add_commit(&mut revision, limit, UNINTERESTING)?;
    }
    revision.prepare()?;
    let mut commits = Vec::new();
    while let Some(commit) = revision.next_commit()? {
        commits.push(commit_info(odb, &commit)?);
    }
    Ok(commits)
}

fn add_commit(revision: &mut Revision<'_>, oid: Oid, flags: u32) -> Result<()> {
    let name = oid.to_string().into_bytes();
    if !revision.add_revision_arg(&name, flags)? {
        return Err(unknown_commit(&name));
    }
    Ok(())
}

fn commit_info(odb: &Odb, commit: &xgit_core::revwalk::RevCommit) -> Result<CommitInfo> {
    let patch_defined = commit.parents.len() <= 1;
    let parent_tree = if let Some(parent) = commit.parents.first() {
        match odb.commit(parent)? {
            Some(headers) => Some(headers.tree),
            None => return Err(Error::fatal(format!("bad object {parent}").into_bytes())),
        }
    } else {
        None
    };
    Ok(CommitInfo {
        oid: commit.oid,
        tree: commit.tree,
        parent_tree: if patch_defined { parent_tree } else { None },
        patch_defined,
    })
}

fn subject_of(odb: &Odb, oid: &Oid) -> Result<Vec<u8>> {
    let Some(object) = odb.read(oid)? else {
        return Err(Error::fatal(format!("Could not read {oid}").into_bytes()));
    };
    let commit = Commit::parse(&object.data, odb.hash())?;
    Ok(oneline_subject(&commit.message))
}

fn oneline_subject(message: &[u8]) -> Vec<u8> {
    let mut subject = Vec::new();
    let mut started = false;
    let mut rest = message;
    while !rest.is_empty() {
        let end = rest.iter().position(|&byte| byte == b'\n').map_or(rest.len(), |at| at + 1);
        let (line, tail) = rest.split_at(end);
        rest = tail;
        let trimmed = ctype::trim_end(line);
        if trimmed.is_empty() {
            if started {
                break;
            }
            continue;
        }
        if started {
            subject.push(b' ');
        }
        subject.extend_from_slice(trimmed);
        started = true;
    }
    subject
}

struct PatchIdBuilder {
    kind: HashKind,
    hasher: Hasher,
    result: Vec<u8>,
}

impl PatchIdBuilder {
    fn new(kind: HashKind) -> Self {
        Self { kind, hasher: kind.hasher(), result: vec![0; kind.raw_len()] }
    }

    fn update(&mut self, bytes: &[u8]) {
        self.hasher.update(bytes);
    }

    fn update_text(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if !ctype::is_space(byte) {
                self.hasher.update(&[byte]);
            }
        }
    }

    fn flush(&mut self) -> Result<()> {
        let hasher = std::mem::replace(&mut self.hasher, self.kind.hasher());
        let digest = hasher
            .finish()
            .map_err(|_| Error::fatal("SHA-1 appears to be part of a collision attack"))?;
        let mut carry = 0_u16;
        for (slot, byte) in self.result.iter_mut().zip(digest.as_raw().iter()) {
            carry += u16::from(*slot) + u16::from(*byte);
            *slot = carry as u8;
            carry >>= 8;
        }
        Ok(())
    }

    fn finish(self) -> Result<Oid> {
        Oid::from_raw(self.kind, &self.result)
            .ok_or_else(|| Error::fatal("invalid patch id length"))
    }
}

fn add_mode(builder: &mut PatchIdBuilder, mode: u32) {
    let text = format!("{mode:06o}");
    builder.update(text.as_bytes());
}

fn diff_pairs(odb: &Odb, tree: Oid, parent_tree: Option<Oid>) -> Result<Vec<diff::FilePair>> {
    let mut options = DiffOptions { recursive: true, detect_rename: 0, ..DiffOptions::default() };
    let mut pairs = Vec::new();
    diff::diff_trees(
        odb,
        &mut pairs,
        parent_tree,
        Some(tree),
        b"",
        &mut options,
        diff::DEFAULT_MAX_TREE_DEPTH,
    )?;
    xgit_core::diffcore::standard(&mut options, &mut pairs, odb)?;
    Ok(pairs)
}

fn is_gitlink(mode: u16) -> bool {
    u32::from(mode) & 0o170_000 == 0o160_000
}

fn is_directory(mode: u16) -> bool {
    u32::from(mode) & 0o170_000 == 0o040_000
}

fn side_data(odb: &Odb, mode: u16, oid: &Oid, valid: bool) -> Result<Vec<u8>> {
    if !valid {
        return Ok(Vec::new());
    }
    if is_gitlink(mode) {
        return Ok(format!("Subproject commit {oid}\n").into_bytes());
    }
    let Some(object) = odb.read(oid)? else {
        return Err(Error::fatal("unable to read files to diff"));
    };
    if object.kind != ObjectKind::Blob {
        return Err(Error::fatal("unable to read files to diff"));
    }
    Ok(object.data)
}

fn commit_patch_id(
    odb: &Odb,
    tree: Oid,
    parent_tree: Option<Oid>,
    header_only: bool,
) -> Result<Oid> {
    let pairs = diff_pairs(odb, tree, parent_tree)?;
    let kind = odb.hash();
    let mut builder = PatchIdBuilder::new(kind);
    for pair in &pairs {
        if pair.is_unmerged {
            continue;
        }
        let one_valid = pair.one.is_valid();
        let two_valid = pair.two.is_valid();
        if one_valid && is_directory(pair.one.mode) {
            continue;
        }
        if two_valid && is_directory(pair.two.mode) {
            continue;
        }
        if one_valid == two_valid
            && pair.one.mode == pair.two.mode
            && pair.one.path == pair.two.path
            && pair.one.oid == pair.two.oid
        {
            continue;
        }
        let old_path = strip_space(&pair.one.path);
        let new_path = strip_space(&pair.two.path);
        builder.update(b"diff--git");
        builder.update(b"a/");
        builder.update(&old_path);
        builder.update(b"b/");
        builder.update(&new_path);
        let one_mode = if one_valid { u32::from(pair.one.mode) } else { 0 };
        let two_mode = if two_valid { u32::from(pair.two.mode) } else { 0 };
        if one_mode == 0 {
            builder.update(b"newfilemode");
            add_mode(&mut builder, two_mode);
        } else if two_mode == 0 {
            builder.update(b"deletedfilemode");
            add_mode(&mut builder, one_mode);
        } else if one_mode != two_mode {
            builder.update(b"oldmode");
            add_mode(&mut builder, one_mode);
            builder.update(b"newmode");
            add_mode(&mut builder, two_mode);
        }
        if !header_only {
            let old_data = side_data(odb, pair.one.mode, &pair.one.oid, one_valid)?;
            let new_data = side_data(odb, pair.two.mode, &pair.two.oid, two_valid)?;
            let binary =
                (one_valid && xdiff::is_binary(&old_data)) || (two_valid && xdiff::is_binary(&new_data));
            if binary {
                let old_oid = if one_valid { pair.one.oid } else { Oid::null(kind) };
                let new_oid = if two_valid { pair.two.oid } else { Oid::null(kind) };
                builder.update(old_oid.to_string().as_bytes());
                builder.update(new_oid.to_string().as_bytes());
            } else {
                if one_mode == 0 {
                    builder.update(b"---/dev/null");
                    builder.update(b"+++b/");
                    builder.update(&new_path);
                } else if two_mode == 0 {
                    builder.update(b"---a/");
                    builder.update(&old_path);
                    builder.update(b"+++/dev/null");
                } else {
                    builder.update(b"---a/");
                    builder.update(&old_path);
                    builder.update(b"+++b/");
                    builder.update(&new_path);
                }
                let emit = EmitOptions {
                    ctxlen: 3,
                    interhunkctxlen: 0,
                    funcnames: false,
                    funccontext: false,
                    find_func: None,
                };
                for hunk in xdiff::diff(&old_data, &new_data, 0, &emit) {
                    for line in hunk.lines {
                        let prefix = match line.kind {
                            LineKind::Context => b' ',
                            LineKind::Delete => b'-',
                            LineKind::Insert => b'+',
                        };
                        builder.update(&[prefix]);
                        builder.update_text(&line.text);
                    }
                }
            }
        }
        builder.flush()?;
    }
    builder.finish()
}

fn strip_space(text: &[u8]) -> Vec<u8> {
    text.iter().copied().filter(|&byte| !ctype::is_space(byte)).collect()
}

#[derive(Default)]
struct PatchIds {
    buckets: HashMap<Oid, Vec<usize>>,
    entries: Vec<Entry>,
}

struct Entry {
    tree: Oid,
    parent_tree: Option<Oid>,
    full: Option<Oid>,
}

impl PatchIds {
    fn insert(&mut self, odb: &Odb, info: &CommitInfo) -> Result<()> {
        if !info.patch_defined {
            return Ok(());
        }
        let header = commit_patch_id(odb, info.tree, info.parent_tree, true)?;
        let index = self.entries.len();
        self.entries.push(Entry { tree: info.tree, parent_tree: info.parent_tree, full: None });
        self.buckets.entry(header).or_default().push(index);
        Ok(())
    }

    fn has_match(&mut self, odb: &Odb, info: &CommitInfo) -> Result<bool> {
        if !info.patch_defined {
            return Ok(false);
        }
        let header = commit_patch_id(odb, info.tree, info.parent_tree, true)?;
        let Some(indices) = self.buckets.get(&header).cloned() else { return Ok(false) };
        let head_full = commit_patch_id(odb, info.tree, info.parent_tree, false)?;
        for index in indices {
            if self.entries[index].full.is_none() {
                let entry = &self.entries[index];
                let full = commit_patch_id(odb, entry.tree, entry.parent_tree, false)?;
                self.entries[index].full = Some(full);
            }
            if self.entries[index].full == Some(head_full) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn prefetch_cherry_blobs(
    odb: &Odb,
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    commits: &[CommitInfo],
    ids: &PatchIds,
) -> Result<()> {
    if !odb.has_promisor_remote() {
        return Ok(());
    }
    let mut blobs: Vec<Oid> = Vec::new();
    let mut seen: HashSet<Oid> = HashSet::new();
    for info in commits {
        if !info.patch_defined {
            continue;
        }
        let header = commit_patch_id(odb, info.tree, info.parent_tree, true)?;
        let Some(indices) = ids.buckets.get(&header) else { continue };
        for &index in indices {
            let entry = &ids.entries[index];
            collect_missing_blobs(odb, entry.tree, entry.parent_tree, &mut blobs, &mut seen)?;
        }
        collect_missing_blobs(odb, info.tree, info.parent_tree, &mut blobs, &mut seen)?;
    }
    if blobs.is_empty() {
        return Ok(());
    }
    fetch_promisor_objects(odb, repository, environment, directory, &blobs)
}

fn collect_missing_blobs(
    odb: &Odb,
    tree: Oid,
    parent_tree: Option<Oid>,
    blobs: &mut Vec<Oid>,
    seen: &mut HashSet<Oid>,
) -> Result<()> {
    for pair in diff_pairs(odb, tree, parent_tree)? {
        for spec in [&pair.one, &pair.two] {
            if !spec.is_valid() {
                continue;
            }
            if !odb.exists(&spec.oid)? && seen.insert(spec.oid) {
                blobs.push(spec.oid);
            }
        }
    }
    Ok(())
}

fn promisor_remotes(repository: &Repository) -> Result<Vec<Vec<u8>>> {
    let mut names: Vec<Vec<u8>> = Vec::new();
    for entry in repository.config.entries() {
        let Some(rest) = entry.key.strip_prefix(b"remote.") else { continue };
        let Some(name) = rest.strip_suffix(b".promisor") else { continue };
        if name.is_empty() || !entry.flag()? {
            continue;
        }
        if !names.iter().any(|known| known.as_slice() == name) {
            names.push(name.to_vec());
        }
    }
    if let Some(name) = &repository.format.partial_clone {
        if let Some(at) = names.iter().position(|known| known == name) {
            let moved = names.remove(at);
            names.push(moved);
        } else {
            names.push(name.clone());
        }
    }
    Ok(names)
}

fn remote_url(repository: &Repository, remote: &[u8]) -> Result<Option<Vec<u8>>> {
    let mut key = b"remote.".to_vec();
    key.extend_from_slice(remote);
    key.extend_from_slice(b".url");
    Ok(config_values(&repository.config, &key).into_iter().next())
}

fn fetch_promisor_objects(
    odb: &Odb,
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    oids: &[Oid],
) -> Result<()> {
    let remotes = promisor_remotes(repository)?;
    let mut remaining = oids.to_vec();
    let repo_id = xgit_core::trace2::RepositoryId::of(repository);
    for remote in &remotes {
        let Some(url) = remote_url(repository, remote)? else { continue };
        let args = FetchArgs { quiet: true, no_progress: true, refetch: true, ..FetchArgs::default() };
        let mut sought = Vec::new();
        for oid in &remaining {
            fetch_pack::add_sought_entry(&mut sought, odb.hash(), oid.to_string().as_bytes());
        }
        xgit_core::trace2::data_integer(
            "promisor",
            Some(repo_id),
            "fetch_count",
            remaining.len() as i64,
        );
        let mut out = |_bytes: &[u8]| -> Result<()> { Ok(()) };
        let mut err = Vec::new();
        let status = fetch_pack::run(
            &args,
            environment,
            repository,
            directory,
            &url,
            sought,
            &mut out,
            &mut err,
        )?;
        if status == 0 {
            odb.look_for_new_packs().map_err(Error::from)?;
            return Ok(());
        }
        remaining.retain(|oid| !odb.exists(oid).unwrap_or(false));
        if remaining.is_empty() {
            return Ok(());
        }
    }
    if let Some(oid) = remaining.first() {
        return Err(Error::fatal(format!("could not fetch {oid} from promisor remote").into_bytes()));
    }
    Ok(())
}
