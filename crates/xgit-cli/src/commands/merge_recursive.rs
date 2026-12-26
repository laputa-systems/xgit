//! `git merge-recursive`: the recursive merge strategy entry point.
//!
//! Ported from upstream Git `builtin/merge-recursive.c` and `merge-ort-wrappers.c`.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use xgit_core::advice::{Advice, Topic};
use xgit_core::diff::{DEFAULT_ABBREV, MAX_SCORE};
use xgit_core::environment::Environment;
use xgit_core::error::message;
use xgit_core::index::{
    AddOptions, Entry, FullIndex, Index, Settings as IndexSettings, Stage, WritePolicy, Worktree,
};
use xgit_core::lockfile::{Lock, LockOptions};
use xgit_core::merge_ort::{self, Favor, Options as MergeOptions};
use xgit_core::object::ObjectKind;
use xgit_core::object_name::{Answer, Hint, ObjectNames, Options as NameOptions, Named};
use xgit_core::odb::{Object, Odb};
use xgit_core::oid::Oid;
use xgit_core::refs::{
    LogPolicy, NewValue, RefUpdate, Refs, SymbolicPolicy, UpdateContext,
};
use xgit_core::repository::Repository;
use xgit_core::tree;
use xgit_core::unpack_trees::{self, Merge, Reset, UnpackOptions};
use xgit_core::xdiff::{
    XDF_DIFF_ALGORITHM_MASK, XDF_HISTOGRAM_DIFF, XDF_IGNORE_CR_AT_EOL, XDF_IGNORE_WHITESPACE,
    XDF_IGNORE_WHITESPACE_AT_EOL, XDF_IGNORE_WHITESPACE_CHANGE, XDF_NEED_MINIMAL, XDF_PATIENCE_DIFF,
};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::usage_if_asked;

const USAGE: &str = "git merge-recursive <base>... -- <head> <remote> ...";

struct Parsed {
    bases: Vec<Vec<u8>>,
    head: Vec<u8>,
    remote: Vec<u8>,
    options: MergeOptions,
}

fn parse_rename_score(text: &[u8]) -> Option<i32> {
    let mut num: u64 = 0;
    let mut scale: u64 = 1;
    let mut dot = false;
    let mut at = 0;
    while at < text.len() {
        let ch = text[at];
        if !dot && ch == b'.' {
            scale = 1;
            dot = true;
        } else if ch == b'%' {
            scale = if dot { scale * 100 } else { 100 };
            at += 1;
            break;
        } else if ch.is_ascii_digit() {
            if scale < 100_000 {
                scale *= 10;
                num = num * 10 + u64::from(ch - b'0');
            }
        } else {
            break;
        }
        at += 1;
    }
    if at != text.len() {
        return None;
    }
    Some(if num >= scale { MAX_SCORE } else { (i64::from(MAX_SCORE) * num as i64 / scale as i64) as i32 })
}

fn apply_option(options: &mut MergeOptions, text: &[u8]) -> Result<bool> {
    if text == b"ours" {
        options.favor = Favor::Ours;
    } else if text == b"theirs" {
        options.favor = Favor::Theirs;
    } else if text == b"subtree" || text.starts_with(b"subtree=") {
        return Err(Error::unsupported("merge-recursive --subtree"));
    } else if text == b"patience" {
        options.xdl_flags = (options.xdl_flags & !XDF_DIFF_ALGORITHM_MASK) | XDF_PATIENCE_DIFF;
    } else if text == b"histogram" {
        options.xdl_flags = (options.xdl_flags & !XDF_DIFF_ALGORITHM_MASK) | XDF_HISTOGRAM_DIFF;
    } else if let Some(value) = text.strip_prefix(b"diff-algorithm=") {
        let algorithm = if value.eq_ignore_ascii_case(b"myers") || value.eq_ignore_ascii_case(b"default")
        {
            Some(0)
        } else if value.eq_ignore_ascii_case(b"minimal") {
            Some(XDF_NEED_MINIMAL)
        } else if value.eq_ignore_ascii_case(b"patience") {
            Some(XDF_PATIENCE_DIFF)
        } else if value.eq_ignore_ascii_case(b"histogram") {
            Some(XDF_HISTOGRAM_DIFF)
        } else {
            None
        };
        let Some(algorithm) = algorithm else { return Ok(false) };
        options.xdl_flags = (options.xdl_flags & !XDF_DIFF_ALGORITHM_MASK) | algorithm;
    } else if text == b"ignore-space-change" {
        options.xdl_flags |= XDF_IGNORE_WHITESPACE_CHANGE;
    } else if text == b"ignore-all-space" {
        options.xdl_flags |= XDF_IGNORE_WHITESPACE;
    } else if text == b"ignore-space-at-eol" {
        options.xdl_flags |= XDF_IGNORE_WHITESPACE_AT_EOL;
    } else if text == b"ignore-cr-at-eol" {
        options.xdl_flags |= XDF_IGNORE_CR_AT_EOL;
    } else if text == b"renormalize" {
        options.renormalize = Some(true);
    } else if text == b"no-renormalize" {
        options.renormalize = Some(false);
    } else if text == b"no-renames" {
        options.detect_renames = Some(false);
    } else if text == b"find-renames" {
        options.detect_renames = Some(true);
        options.rename_score = 0;
    } else if let Some(value) = text
        .strip_prefix(b"find-renames=")
        .or_else(|| text.strip_prefix(b"rename-threshold="))
    {
        let Some(score) = parse_rename_score(value) else { return Ok(false) };
        options.rename_score = score;
        options.detect_renames = Some(true);
    } else {
        return Ok(false);
    }
    Ok(true)
}

fn parse(arguments: &[OsString]) -> Result<Parsed> {
    let mut options = MergeOptions::default();
    let mut bases = Vec::new();
    let mut warnings: Vec<Vec<u8>> = Vec::new();
    let mut at = 0;
    let mut dashdash = false;
    while at < arguments.len() {
        let word = arguments[at].as_bytes();
        if word.starts_with(b"--") {
            if word.len() == 2 {
                dashdash = true;
                break;
            }
            if !apply_option(&mut options, &word[2..])? {
                return Err(Error::fatal(message([&"unknown option " as _, &word as _])));
            }
            at += 1;
            continue;
        }
        if bases.len() < 20 {
            bases.push(word.to_vec());
        } else {
            let mut text = b"cannot handle more than 20 bases. Ignoring ".to_vec();
            text.extend_from_slice(word);
            text.push(b'.');
            warnings.push(text);
        }
        at += 1;
    }
    for warning in warnings {
        let mut line = b"warning: ".to_vec();
        line.extend_from_slice(&warning);
        line.push(b'\n');
        let _ = io::stderr().lock().write_all(&line);
    }
    if !dashdash || arguments.len() - at != 3 {
        return Err(Error::fatal("not handling anything other than two heads merge."));
    }
    Ok(Parsed {
        bases,
        head: arguments[at + 1].as_bytes().to_vec(),
        remote: arguments[at + 2].as_bytes().to_vec(),
        options,
    })
}

fn resolve(names: &ObjectNames<'_>, spec: &[u8], missing: &[u8]) -> Result<Oid> {
    match names.resolve(spec, &NameOptions { hint: Hint::Any, ..NameOptions::default() })? {
        Answer::Found(Named { oid, .. }) => Ok(oid),
        _ => {
            let mut text = missing.to_vec();
            text.extend_from_slice(b" '");
            text.extend_from_slice(spec);
            text.push(b'\'');
            Err(Error::fatal(text))
        }
    }
}

fn peel_to_object(odb: &Odb, mut oid: Oid) -> Result<(Oid, Object)> {
    loop {
        let Some(object) = odb.read(&oid)? else {
            let text = message([&"Could not parse object '" as _, &oid.to_string() as _, &"'" as _]);
            return Err(Error::fatal(text));
        };
        if object.kind != ObjectKind::Tag {
            return Ok((oid, object));
        }
        let first = object.data.split(|&byte| byte == b'\n').next().unwrap_or(&[]);
        let next = first
            .strip_prefix(b"object ")
            .and_then(|hex| Oid::from_hex(oid.kind(), hex));
        let Some(next) = next else {
            let text = message([&"Could not parse object '" as _, &oid.to_string() as _, &"'" as _]);
            return Err(Error::fatal(text));
        };
        oid = next;
    }
}

fn commit_tree(odb: &Odb, oid: Oid, object: &Object) -> Result<Oid> {
    match object.kind {
        ObjectKind::Tree => Ok(oid),
        ObjectKind::Commit => odb
            .commit(&oid)?
            .map(|commit| commit.tree)
            .ok_or_else(|| Error::fatal(format!("Could not parse object '{oid}'"))),
        _ => Err(Error::fatal(format!("Could not parse object '{oid}'"))),
    }
}

fn flatten_tree(odb: &Odb, tree_oid: Oid, out: &mut BTreeMap<Vec<u8>, (u16, Oid)>) -> Result<()> {
    let mut stack = vec![(Vec::new(), tree_oid)];
    while let Some((prefix, oid)) = stack.pop() {
        let Some(object) = odb.read(&oid)? else {
            return Err(Error::fatal(format!("Could not read {oid}")));
        };
        if object.kind != ObjectKind::Tree {
            return Err(Error::fatal(format!("Could not read {oid}")));
        }
        let mut children = Vec::new();
        for entry in tree::entries(&object.data, oid.kind()) {
            let entry = entry?;
            let mut path = prefix.clone();
            path.extend_from_slice(entry.name);
            if entry.mode.is_directory() {
                let mut child = path;
                child.push(b'/');
                children.push((child, entry.oid));
            } else {
                out.insert(path, (entry.mode.bits(), entry.oid));
            }
        }
        for child in children.into_iter().rev() {
            stack.push(child);
        }
    }
    Ok(())
}

fn index_changes(index: &Index, head_tree: Oid, odb: &Odb) -> Result<Vec<Vec<u8>>> {
    let mut tree_entries = BTreeMap::new();
    flatten_tree(odb, head_tree, &mut tree_entries)?;
    let mut index_entries: BTreeMap<Vec<u8>, (u16, Oid)> = BTreeMap::new();
    for entry in index.entries() {
        if entry.stage == Stage::Merged && !entry.mode.is_directory() {
            index_entries.insert(entry.path.clone(), (entry.mode.bits(), entry.oid));
        }
    }
    let mut changed = Vec::new();
    for (path, version) in &tree_entries {
        if index_entries.get(path) != Some(version) {
            changed.push(path.clone());
        }
    }
    for path in index_entries.keys() {
        if !tree_entries.contains_key(path) {
            changed.push(path.clone());
        }
    }
    changed.sort();
    changed.dedup();
    Ok(changed)
}

fn merge_verbosity(repository: &Repository, environment: &Environment) -> Result<i32> {
    let mut verbosity = repository.config.integer("merge.verbosity")?.unwrap_or(2) as i32;
    if let Some(value) = environment.get("GIT_MERGE_VERBOSITY") {
        verbosity = xgit_core::number::leading_decimal(value.as_bytes())
            .map(|(number, _)| number as i32)
            .unwrap_or(0);
    }
    Ok(verbosity)
}

fn better_branch_name(environment: &Environment, branch: &[u8], hex_len: usize) -> Vec<u8> {
    if branch.len() != hex_len {
        return branch.to_vec();
    }
    let Ok(text) = std::str::from_utf8(branch) else { return branch.to_vec() };
    let key = format!("GITHEAD_{text}");
    match environment.get(&key) {
        Some(name) => name.as_bytes().to_vec(),
        None => branch.to_vec(),
    }
}

fn record_conflicts(
    index: &mut Index,
    conflicted: &[merge_ort::ConflictFile],
    settings: &IndexSettings,
) -> Result<()> {
    let mut at = 0;
    while at < conflicted.len() {
        let path = conflicted[at].path.clone();
        let mut end = at;
        while end < conflicted.len() && conflicted[end].path == path {
            end += 1;
        }
        index.remove(&path)?;
        for conflict in &conflicted[at..end] {
            let stage = match conflict.stage {
                1 => Stage::Base,
                2 => Stage::Ours,
                3 => Stage::Theirs,
                _ => continue,
            };
            let entry = Entry::new(path.clone(), stage, conflict.mode, conflict.oid);
            index.add(entry, AddOptions { add: true, replace: true }, settings)?;
        }
        at = end;
    }
    Ok(())
}

fn write_merge_labels(repository: &Repository, labels: &[Vec<u8>; 3]) -> Result<()> {
    let path = repository.git_dir.join("MERGE_LABELS");
    let mut lock = Lock::acquire(&path, LockOptions::default())?;
    for label in labels {
        lock.write_all(label).map_err(|error| Error::io("could not write", &path, &error))?;
        lock.write_all(b"\n").map_err(|error| Error::io("could not write", &path, &error))?;
    }
    lock.commit().map_err(|error| Error::io("could not write", &path, &error))
}

#[allow(clippy::too_many_arguments)]
fn ancestor_label(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    odb: &Odb,
    names: &ObjectNames<'_>,
    bases: &[Oid],
    head: Oid,
    remote: Oid,
) -> Result<Vec<u8>> {
    if bases.len() > 1 {
        return Ok(b"merged common ancestors".to_vec());
    }
    if bases.len() == 1 {
        let (peeled, _) = peel_to_object(odb, bases[0])?;
        return names.abbreviate(&peeled, Some(DEFAULT_ABBREV));
    }
    let mut walk = xgit_core::revwalk::Walk::new(odb, repository, environment, directory);
    let found = walk.merge_bases(head, remote)?;
    if found.is_empty() {
        return Ok(b"empty tree".to_vec());
    }
    if found.len() > 1 {
        return Ok(b"merged common ancestors".to_vec());
    }
    names.abbreviate(&found[0], Some(DEFAULT_ABBREV))
}

struct Inner<'a> {
    repository: &'a Repository,
    environment: &'a Environment,
    directory: &'a Path,
    original_directory: &'a Path,
    odb: &'a Odb,
    refs: &'a Refs,
    names: &'a ObjectNames<'a>,
    index_path: PathBuf,
    parsed: Parsed,
    base_oids: Vec<Oid>,
    head: Oid,
    remote: Oid,
    head_tree: Oid,
    verbosity: i32,
    branch1: Vec<u8>,
    branch2: Vec<u8>,
}

impl Inner<'_> {
    fn run(&self, out: &mut dyn std::io::Write) -> Result<u8> {
        let repository = self.repository;
        let environment = self.environment;
        let odb = self.odb;
        let index = Index::read_with_sparsity(
            repository,
            environment,
            odb,
            &self.index_path,
            FullIndex::NotRequired,
        )?;
        if index.entries().iter().any(|entry| entry.stage != Stage::Merged) {
            let advice = Advice::load(environment, &repository.config)?;
            odb.notices().error("Merging is not possible because you have unmerged files.");
            if advice.is_enabled(Topic::ResolveConflict) {
                odb.notices().push(xgit_core::odb::Notice::Hint(
                    b"Fix them up in the work tree, and then use 'git add/rm <file>'\nas appropriate to mark resolution and make a commit."
                        .to_vec(),
                ));
            }
            return Err(Error::fatal("Exiting because of an unresolved conflict."));
        }
        let changed = index_changes(&index, self.head_tree, odb)?;
        if !changed.is_empty() {
            let mut text =
                b"Your local changes to the following files would be overwritten by merge:\n  ".to_vec();
            text.extend_from_slice(&changed.join(&b' '));
            odb.notices().error(text);
            return Ok(128);
        }

        if self.verbosity >= 3 {
            let mut line = b"Merging ".to_vec();
            line.extend_from_slice(&self.branch1);
            line.extend_from_slice(b" with ");
            line.extend_from_slice(&self.branch2);
            line.push(b'\n');
            out.write_all(&line).map_err(|error| crate::context::write_error(&error))?;
        }

        let prefix = repository.prefix(self.original_directory).unwrap_or_default();
        let policy = WritePolicy::load(repository, environment, &prefix, odb.notices())?;
        let lock = Lock::acquire(&self.index_path, policy.lock_options())?;
        let mut index = index;
        policy.prepare(&mut index)?;

        let mut options = self.parsed.options.clone();
        options.verbosity = Some(self.verbosity);
        let merge_base = if self.base_oids.is_empty() {
            None
        } else if self.base_oids.len() == 1 {
            let (peeled, _) = peel_to_object(odb, self.base_oids[0])?;
            Some(self.names.abbreviate(&peeled, Some(DEFAULT_ABBREV))?)
        } else {
            return Err(Error::unsupported("recursive merge with multiple merge bases"));
        };
        let output = merge_ort::merge_tree(
            repository,
            environment,
            self.directory,
            odb,
            self.names,
            &mut options,
            merge_base.as_deref(),
            &self.branch1,
            &self.branch2,
            true,
        )?;
        let Some(result_tree) = output.tree else {
            return Err(Error::fatal("failure to merge"));
        };

        let index_settings = IndexSettings::from_config(&repository.config)?;
        let unpack_options = UnpackOptions {
            merge: true,
            update: true,
            preserve_ignored: false,
            clone: false,
            index_only: false,
            trivial_merges_only: false,
            verbose_update: self.verbosity > 2,
            aggressive: false,
            skip_unmerged: false,
            initial_checkout: false,
            diff_index_cached: false,
            skip_sparse_checkout: false,
            quiet: false,
            exiting_early: false,
            dry_run: false,
            skip_cache_tree_update: false,
            reset: Reset::None,
            prefix: None,
            head_idx: 1,
            kind: Merge::TwoWay,
            super_prefix: None,
            recurse_submodules: false,
            worktree_cow_commit: None,
        };
        unpack_trees::unpack_trees(
            repository,
            environment,
            odb,
            &mut index,
            &[self.head_tree, result_tree],
            &unpack_options,
            &index_settings,
        )?;
        record_conflicts(&mut index, &output.conflicted_files, &index_settings)?;

        let update_context =
            UpdateContext { repository, environment, odb };
        refs_update_auto_merge(self.refs, &update_context, result_tree)?;

        if !output.clean {
            let ancestor = ancestor_label(
                repository,
                environment,
                self.directory,
                odb,
                self.names,
                &self.base_oids,
                self.head,
                self.remote,
            )?;
            let labels = [ancestor, self.branch1.clone(), self.branch2.clone()];
            if let Err(error) = write_merge_labels(repository, &labels) {
                odb.notices().warning(match error {
                    Error::Fatal(text) => text,
                    other => format!("{other:?}").into_bytes(),
                });
            }
        }

        if self.verbosity != 0 {
            let mut buf = Vec::new();
            merge_ort::display_messages(&output, false, &mut buf);
            out.write_all(&buf).map_err(|error| crate::context::write_error(&error))?;
        }

        if index.is_changed() {
            let worktree = Worktree::open(repository, environment, odb)?;
            let failure = || Error::Failed { message: b"Unable to write index.".to_vec(), status: 128 };
            index.write(lock, &policy, &worktree, odb.notices(), failure)?;
        } else {
            drop(lock);
        }
        Ok(if output.clean { 0 } else { 1 })
    }
}

fn refs_update_auto_merge(
    refs: &Refs,
    context: &UpdateContext<'_>,
    tree: Oid,
) -> Result<()> {
    let update = RefUpdate {
        name: b"AUTO_MERGE".to_vec(),
        new: Some(NewValue::Oid(tree)),
        old: None,
        symbolic: SymbolicPolicy::Replace,
        log: LogPolicy::Never,
        message: Vec::new(),
    };
    refs.update(vec![update], context)
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    usage_if_asked(arguments, USAGE)?;
    if arguments.len() < 3 {
        return Err(crate::options::usage(USAGE));
    }
    let parsed = parse(arguments)?;
    let repository = context.repository()?;
    let original_directory = context.directory()?.to_owned();
    let index_path = Index::path(&repository, &context.environment, &original_directory);
    context.enter_work_tree(&repository)?;
    let directory = context.directory()?.to_owned();
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
    let environment = context.environment.clone();
    let names = ObjectNames::new(&repository, &environment, &directory, &refs, &odb);
    let out = &mut *context.out;
    let result = execute(
        &environment,
        out,
        &repository,
        &original_directory,
        &directory,
        &refs,
        &odb,
        &names,
        index_path,
        parsed,
    );
    let _ = odb.notices().write_to(&mut io::stderr().lock());
    let _ = refs.notices().write_to(&mut io::stderr().lock());
    result
}

#[allow(clippy::too_many_arguments)]
fn execute(
    environment: &Environment,
    out: &mut dyn std::io::Write,
    repository: &Repository,
    original_directory: &Path,
    directory: &Path,
    refs: &Refs,
    odb: &Odb,
    names: &ObjectNames<'_>,
    index_path: PathBuf,
    parsed: Parsed,
) -> Result<u8> {
    let mut base_oids = Vec::with_capacity(parsed.bases.len());
    for base in &parsed.bases {
        base_oids.push(resolve(names, base, b"could not parse object")?);
    }
    let head = resolve(names, &parsed.head, b"could not resolve ref")?;
    let remote = resolve(names, &parsed.remote, b"could not resolve ref")?;
    let hex_len = odb.hash().hex_len();
    let branch1 = better_branch_name(environment, &parsed.head, hex_len);
    let branch2 = better_branch_name(environment, &parsed.remote, hex_len);
    let (peeled_head, object) = peel_to_object(odb, head)?;
    let head_tree = commit_tree(odb, peeled_head, &object)?;
    let verbosity = merge_verbosity(repository, environment)?;
    let inner = Inner {
        repository,
        environment,
        directory,
        original_directory,
        odb,
        refs,
        names,
        index_path,
        parsed,
        base_oids,
        head: peeled_head,
        remote,
        head_tree,
        verbosity,
        branch1,
        branch2,
    };
    inner.run(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_scores_follow_upstream() {
        assert_eq!(parse_rename_score(b"50%"), Some(30_000));
        assert_eq!(parse_rename_score(b"50"), Some(30_000));
        assert_eq!(parse_rename_score(b"0.5"), Some(30_000));
        assert_eq!(parse_rename_score(b"200%"), Some(MAX_SCORE));
        assert_eq!(parse_rename_score(b"100%"), Some(MAX_SCORE));
        assert_eq!(parse_rename_score(b"025%"), Some(15_000));
        assert_eq!(parse_rename_score(b"-25"), None);
        assert_eq!(parse_rename_score(b"0xf"), None);
    }

    #[test]
    fn options_match_parse_merge_opt() {
        let mut options = MergeOptions::default();
        assert!(apply_option(&mut options, b"find-renames=200%").unwrap());
        assert_eq!(options.rename_score, MAX_SCORE);
        assert_eq!(options.detect_renames, Some(true));
        assert!(apply_option(&mut options, b"subtree").is_err());
        assert!(!apply_option(&mut options, b"nonsense").unwrap());
    }
}
