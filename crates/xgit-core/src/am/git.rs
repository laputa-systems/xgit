//! Git operations behind `git am`: applying patches, index and tree state, commits and refs.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::apply;
use crate::cache_tree::{self, Answer, WriteFlags};
use crate::commit_object::{self, Commit, Headers};
use crate::environment::Environment;
use crate::ident::{self, IdentSettings};
use crate::index::{
    self, AddOptions, Entry, FullIndex, Index, Settings as IndexSettings, Stage, Worktree, WritePolicy,
};
use crate::loose;
use crate::merge_ort::{self, DirectoryRenames, MergeOutput, Options as MergeOptions};
use crate::object::{ObjectKind};
use crate::odb::Odb;
use crate::oid::Oid;
use crate::refs::{
    LogPolicy, NewValue, OldValue, RefUpdate, Refs, Resolution, SymbolicPolicy, UpdateContext,
};
use crate::repository::Repository;
use crate::tree::{self, Mode};
use crate::unpack_trees::{Merge, Reset, UnpackOptions, unpack_trees};
use crate::{Error, Result};

pub const UTF8_COMMIT_WARNING: &[u8] = b"Warning: commit message did not conform to UTF-8.\n\
You may want to fix it with 'git commit --amend' or use 'git commit --no-edit'.\n";

pub struct Git<'a> {
    pub environment: &'a Environment,
    pub repository: &'a Repository,
    pub odb: &'a Odb,
    pub config: &'a crate::config::Config,
    pub directory: &'a Path,
    pub refs: Refs,
    pub writer: loose::Writer<'a>,
}

impl<'a> Git<'a> {
    pub fn open(
        environment: &'a Environment,
        repository: &'a Repository,
        odb: &'a Odb,
        directory: &'a Path,
    ) -> Result<Self> {
        let refs = Refs::open(repository)?;
        let writer = loose::Writer::open(odb, &repository.config, environment)?;
        Ok(Self {
            environment,
            repository,
            odb,
            config: &repository.config,
            directory,
            refs,
            writer,
        })
    }

    pub fn update_context(&self) -> UpdateContext<'_> {
        UpdateContext {
            repository: self.repository,
            environment: self.environment,
            odb: self.odb,
        }
    }

    pub fn resolve(&self, name: &[u8]) -> Result<Option<Oid>> {
        match self.refs.resolve(name)? {
            Resolution::Found { oid, .. } => Ok(Some(oid)),
            _ => Ok(None),
        }
    }

    pub fn head_commit(&self) -> Result<Option<Oid>> {
        let Some(oid) = self.resolve(b"HEAD")? else { return Ok(None) };
        match self.odb.read(&oid)? {
            Some(object) if object.kind == ObjectKind::Commit => Ok(Some(oid)),
            Some(_) => Err(Error::fatal(format!("HEAD is not a commit: {oid}"))),
            None => Err(Error::fatal(format!("could not read commit {oid}"))),
        }
    }

    pub fn tree_of_commit(&self, oid: &Oid) -> Result<Oid> {
        let Some(object) = self.odb.read(oid)? else {
            return Err(Error::fatal(format!("could not read commit {oid}")));
        };
        if object.kind != ObjectKind::Commit {
            return Err(Error::fatal(format!("object {oid} is not a commit")));
        }
        Ok(Headers::parse(oid, &object.data)?.tree)
    }

    pub fn empty_tree(&self) -> Result<Oid> {
        let oid = crate::object::hash_object(self.odb.hash(), ObjectKind::Tree, b"")?;
        if !self.odb.exists(&oid)? {
            self.writer.write(ObjectKind::Tree, b"", || Error::fatal("failed to write empty tree"))?;
        }
        Ok(oid)
    }

    pub fn tree_of_indirect(&self, oid: &Oid) -> Result<Oid> {
        if let Some(object) = self.odb.read(oid)? {
            return match object.kind {
                ObjectKind::Tree => Ok(*oid),
                ObjectKind::Commit => Ok(Headers::parse(oid, &object.data)?.tree),
                _ => Err(Error::fatal(format!("object {oid} is not a tree or commit"))),
            };
        }
        Err(Error::fatal(format!("could not parse object '{oid}'")))
    }

    pub fn head_tree(&self) -> Result<Oid> {
        match self.head_commit()? {
            Some(commit) => self.tree_of_commit(&commit),
            None => self.empty_tree(),
        }
    }

    pub fn index_path(&self) -> PathBuf {
        Index::path(self.repository, self.environment, self.directory)
    }

    pub fn load_index(&self, path: &Path) -> Result<Index> {
        Index::read_with_sparsity(
            self.repository,
            self.environment,
            self.odb,
            path,
            FullIndex::NotRequired,
        )
    }

    fn policy(&self) -> Result<WritePolicy<'a>> {
        let prefix = self.repository.prefix(self.directory).unwrap_or_default();
        WritePolicy::load(self.repository, self.environment, &prefix, self.odb.notices())
    }

    pub fn write_index(&self, path: &Path, index: &mut Index) -> Result<()> {
        let policy = self.policy()?;
        let lock = crate::lockfile::Lock::acquire(path, policy.lock_options())?;
        policy.prepare(index)?;
        let worktree = Worktree::open(self.repository, self.environment, self.odb)?;
        index.write(lock, &policy, &worktree, self.odb.notices(), || {
            Error::fatal("Unable to write new index file")
        })
    }

    /// Refreshes the stat data of the index and writes it back when it changed. Returns the
    /// index and the paths that differ from `head_tree`, joined in a single buffer like
    /// `repo_index_has_changes`.
    pub fn refresh_index(&self, path: &Path, index: &mut Index) -> Result<()> {
        let worktree = Worktree::open(self.repository, self.environment, self.odb)?;
        let options = index::RefreshOptions::default();
        index.refresh(&worktree, options)?;
        if index.is_changed() {
            self.write_index(path, index)?;
        }
        Ok(())
    }

    pub fn index_changes(&self, index: &Index, head_tree: &Oid) -> Result<Vec<Vec<u8>>> {
        let mut tree_entries: BTreeMap<Vec<u8>, (Mode, Oid)> = BTreeMap::new();
        let mut path = Vec::new();
        self.collect_tree(head_tree, &mut path, &mut tree_entries)?;
        let mut index_entries: BTreeMap<Vec<u8>, (Mode, Oid)> = BTreeMap::new();
        let mut unmerged: BTreeSet<Vec<u8>> = BTreeSet::new();
        for entry in index.entries() {
            if entry.stage != Stage::Merged {
                if unmerged.insert(entry.path.clone()) {
                    index_entries.remove(&entry.path);
                }
                continue;
            }
            if unmerged.contains(&entry.path) {
                continue;
            }
            index_entries.insert(entry.path.clone(), (Mode::from_bits(entry.mode.bits()), entry.oid));
        }
        let mut changed: Vec<Vec<u8>> = Vec::new();
        let keys: BTreeSet<&Vec<u8>> = tree_entries.keys().chain(index_entries.keys()).collect();
        for key in keys {
            if tree_entries.get(key) != index_entries.get(key) {
                changed.push(key.clone());
            }
        }
        for path in &unmerged {
            if !changed.contains(path) {
                changed.push(path.clone());
            }
        }
        changed.sort();
        Ok(changed)
    }

    fn collect_tree(
        &self,
        oid: &Oid,
        base: &mut Vec<u8>,
        out: &mut BTreeMap<Vec<u8>, (Mode, Oid)>,
    ) -> Result<()> {
        let Some(object) = self.odb.read(oid)? else {
            return Err(Error::fatal(format!("unable to read tree ({oid})")));
        };
        if object.kind != ObjectKind::Tree {
            return Err(Error::fatal(format!("object {oid} is not a tree")));
        }
        for entry in tree::entries(&object.data, oid.kind()) {
            let entry = entry?;
            let base_len = base.len();
            base.extend_from_slice(entry.name);
            if entry.mode == Mode::DIRECTORY {
                base.push(b'/');
                self.collect_tree(&entry.oid, base, out)?;
            } else {
                out.insert(base.clone(), (entry.mode, entry.oid));
            }
            base.truncate(base_len);
        }
        Ok(())
    }

    pub fn write_tree(&self, index: &mut Index) -> Result<Oid> {
        match cache_tree::write_tree(index, self.odb, &self.writer, WriteFlags::default(), None)? {
            Answer::Tree(oid) => Ok(oid),
            Answer::UnmergedIndex | Answer::PrefixNotFound => {
                Err(Error::fatal("git write-tree failed to write a tree"))
            }
        }
    }

    pub fn update_head(
        &self,
        new: Oid,
        old: Option<Oid>,
        message: &[u8],
    ) -> Result<()> {
        let update = RefUpdate {
            name: b"HEAD".to_vec(),
            new: Some(NewValue::Oid(new)),
            old: old.map(OldValue::Oid),
            symbolic: SymbolicPolicy::Follow,
            log: LogPolicy::Configured,
            message: message.to_vec(),
        };
        self.refs.update(vec![update], &self.update_context())
    }

    pub fn write_orig_head(&self, oid: Oid, message: &[u8]) -> Result<()> {
        let update = RefUpdate {
            name: b"ORIG_HEAD".to_vec(),
            new: Some(NewValue::Oid(oid)),
            old: None,
            symbolic: SymbolicPolicy::Replace,
            log: LogPolicy::Configured,
            message: message.to_vec(),
        };
        self.refs.update(vec![update], &self.update_context())
    }

    pub fn delete_ref(&self, name: &[u8], message: &[u8]) {
        let update = RefUpdate {
            name: name.to_vec(),
            new: Some(NewValue::Deleted),
            old: None,
            symbolic: SymbolicPolicy::Replace,
            log: LogPolicy::Never,
            message: message.to_vec(),
        };
        let _ = self.refs.update(vec![update], &self.update_context());
    }

    pub fn commit_encoding(&self) -> Result<(Option<Vec<u8>>, bool)> {
        let configured = self.config.string("i18n.commitencoding")?.map(<[u8]>::to_vec);
        let is_utf8 = commit_object::is_utf8_encoding(configured.as_deref());
        Ok((if is_utf8 { None } else { configured }, is_utf8))
    }

    pub fn write_commit_object(
        &self,
        tree: Oid,
        parent: Option<Oid>,
        author: &[u8],
        committer: &[u8],
        message: &[u8],
        stderr: &mut dyn Write,
    ) -> Result<Oid> {
        let (encoding, encoding_is_utf8) = self.commit_encoding()?;
        if let Err(error) = commit_object::check_message(message) {
            if let Error::Failed { message, .. } | Error::Fatal(message) = error {
                let mut line = b"error: ".to_vec();
                line.extend_from_slice(&message);
                line.push(b'\n');
                let _ = stderr.write_all(&line);
            }
            return Err(Error::Fatal(b"failed to write commit object".to_vec()));
        }
        let commit = Commit {
            tree,
            parents: parent.into_iter().collect(),
            author: author.to_vec(),
            committer: committer.to_vec(),
            encoding,
            extra_headers: Vec::new(),
            message: message.to_vec(),
        };
        let mut data = commit.to_bytes();
        if encoding_is_utf8 && !commit_object::ensure_utf8(&mut data) {
            let _ = stderr.write_all(UTF8_COMMIT_WARNING);
        }
        match self.writer.write(ObjectKind::Commit, &data, || Error::failed("failed to write commit object")) {
            Ok(oid) => Ok(oid),
            Err(Error::Unsupported(what)) => Err(Error::unsupported(what)),
            Err(_) => Err(Error::Fatal(b"failed to write commit object".to_vec())),
        }
    }

    pub fn apply(
        &self,
        tokens: &[Vec<u8>],
        patch: &[u8],
        index_file: Option<&Path>,
        options_override: ApplyOverride,
        stdout: &mut dyn Write,
        stderr: &mut dyn Write,
    ) -> Result<u8> {
        let mut options = apply_options(tokens)?;
        options.index = options_override.index;
        options.cached = options_override.cached;
        if let Some(verbosity) = options_override.verbosity {
            options.verbosity = verbosity;
        }
        if let Some(fake) = options_override.fake_ancestor {
            options.fake_ancestor = Some(fake);
        }
        let mut env;
        let environment = match index_file {
            Some(path) => {
                env = self.environment.clone();
                env.set("GIT_INDEX_FILE", OsStr::from_bytes(path.as_os_str().as_bytes()));
                &env
            }
            None => self.environment,
        };
        let mut empty = std::io::empty();
        apply::run(apply::Run {
            environment,
            repository: Some(self.repository),
            odb: Some(self.odb),
            config: self.config,
            prefix: b"",
            directory: self.directory,
            options,
            arguments: vec![patch.to_vec()],
            stdin: &mut empty,
            stdout,
            stderr,
        })
    }

    pub fn merged_into_worktree(
        &self,
        head_tree: Oid,
        result_tree: Oid,
        output: &MergeOutput,
        index_path: &Path,
    ) -> Result<()> {
        let mut index = self.load_index(index_path)?;
        let policy = self.policy()?;
        let lock = crate::lockfile::Lock::acquire(index_path, policy.lock_options())?;
        policy.prepare(&mut index)?;
        let settings = IndexSettings::from_config(self.config)?;
        let options = UnpackOptions {
            merge: true,
            update: true,
            head_idx: 1,
            kind: Merge::TwoWay,
            ..UnpackOptions::default()
        };
        unpack_trees(
            self.repository,
            self.environment,
            self.odb,
            &mut index,
            &[head_tree, result_tree],
            &options,
            &settings,
        )?;
        let mut at = 0usize;
        while at < output.conflicted_files.len() {
            let path = output.conflicted_files[at].path.clone();
            let mut end = at;
            while end < output.conflicted_files.len() && output.conflicted_files[end].path == path {
                end += 1;
            }
            index.remove(&path)?;
            for conflict in &output.conflicted_files[at..end] {
                let stage = match conflict.stage {
                    1 => Stage::Base,
                    2 => Stage::Ours,
                    3 => Stage::Theirs,
                    _ => continue,
                };
                let entry = Entry::new(path.clone(), stage, conflict.mode, conflict.oid);
                index.add(entry, AddOptions { add: true, replace: true }, &settings)?;
            }
            at = end;
        }
        if index.is_changed() {
            let worktree = Worktree::open(self.repository, self.environment, self.odb)?;
            index.write(lock, &policy, &worktree, self.odb.notices(), || {
                Error::fatal("Unable to write new index file")
            })?;
        } else {
            drop(lock);
        }
        Ok(())
    }

    pub fn merge_trees(
        &self,
        base: Oid,
        head: Oid,
        next: Oid,
        branch2: &[u8],
        quiet: bool,
    ) -> Result<MergeOutput> {
        let mut options = MergeOptions::default();
        options.directory_renames = Some(DirectoryRenames::None);
        if quiet {
            options.verbosity = Some(0);
        }
        merge_ort::merge_nonrecursive(
            self.repository,
            self.environment,
            self.odb,
            &mut options,
            base,
            head,
            next,
            b"constructed fake ancestor",
            b"HEAD",
            branch2,
        )
    }

    /// Upstream `fast_forward_to`: resets the index and worktree from `head` to `remote`.
    pub fn fast_forward_to(&self, head_tree: Oid, remote_tree: Oid, reset: bool) -> Result<()> {
        let path = self.index_path();
        let mut index = self.load_index(&path)?;
        let policy = self.policy()?;
        let lock = crate::lockfile::Lock::acquire(&path, policy.lock_options())?;
        policy.prepare(&mut index)?;
        let worktree = Worktree::open(self.repository, self.environment, self.odb)?;
        index.refresh(&worktree, index::RefreshOptions::default())?;
        let settings = IndexSettings::from_config(self.config)?;
        let options = UnpackOptions {
            merge: true,
            update: true,
            head_idx: 1,
            kind: Merge::TwoWay,
            reset: if reset { Reset::ProtectUntracked } else { Reset::None },
            ..UnpackOptions::default()
        };
        if unpack_trees(
            self.repository,
            self.environment,
            self.odb,
            &mut index,
            &[head_tree, remote_tree],
            &options,
            &settings,
        )
        .is_err()
        {
            return Err(Error::Fatal(b"failed to clean index".to_vec()));
        }
        index.write(lock, &policy, &worktree, self.odb.notices(), || {
            Error::Fatal(b"failed to clean index".to_vec())
        })
    }

    pub fn merge_tree_into_index(&self, tree_oid: Oid) -> Result<()> {
        let path = self.index_path();
        let mut index = self.load_index(&path)?;
        let policy = self.policy()?;
        let lock = crate::lockfile::Lock::acquire(&path, policy.lock_options())?;
        policy.prepare(&mut index)?;
        let settings = IndexSettings::from_config(self.config)?;
        let options = UnpackOptions {
            merge: true,
            head_idx: 1,
            kind: Merge::OneWay,
            ..UnpackOptions::default()
        };
        if unpack_trees(
            self.repository,
            self.environment,
            self.odb,
            &mut index,
            &[tree_oid],
            &options,
            &settings,
        )
        .is_err()
        {
            return Err(Error::Fatal(b"failed to clean index".to_vec()));
        }
        if index.is_changed() {
            let worktree = Worktree::open(self.repository, self.environment, self.odb)?;
            index.write(lock, &policy, &worktree, self.odb.notices(), || {
                Error::Fatal(b"failed to clean index".to_vec())
            })?;
        } else {
            drop(lock);
        }
        Ok(())
    }

    /// Reads the index, collapses unmerged entries to stage zero, and resets it and the worktree
    /// to `remote` starting from `head`. Upstream `clean_index`.
    pub fn clean_index(&self, head_tree: Oid, remote_tree: Oid) -> Result<()> {
        self.fast_forward_to(head_tree, head_tree, true)?;
        let mut index = self.load_index(&self.index_path())?;
        let index_tree = self.write_tree(&mut index).map_err(|_| Error::fatal("failed to clean index"))?;
        self.fast_forward_to(index_tree, remote_tree, false)?;
        self.merge_tree_into_index(remote_tree)
    }

    pub fn rerere(
        &self,
        index: &mut Index,
        autoupdate: Option<bool>,
        stderr: &mut dyn Write,
    ) -> Result<()> {
        crate::rerere::repo_rerere(
            self.repository,
            self.environment,
            self.odb,
            index,
            self.directory,
            crate::rerere::Flags { autoupdate, ..Default::default() },
            stderr,
        )
    }

    pub fn rerere_clear(&self, stderr: &mut dyn Write) {
        let _ = crate::rerere::rerere_clear(self.repository, stderr);
    }

    pub fn delete_orig_head(&self) {
        self.delete_ref(b"ORIG_HEAD", b"am");
    }
}

pub struct ApplyOverride {
    pub index: bool,
    pub cached: bool,
    pub verbosity: Option<i8>,
    pub fake_ancestor: Option<Vec<u8>>,
}

impl Default for ApplyOverride {
    fn default() -> Self {
        Self { index: false, cached: false, verbosity: None, fake_ancestor: None }
    }
}

fn normalize_directory(value: &[u8]) -> Result<Vec<u8>> {
    let rejected = || {
        let mut text = b"unable to normalize directory: '".to_vec();
        text.extend_from_slice(value);
        text.push(b'\'');
        Error::Failed {
            message: text,
            status: 1,
        }
    };
    if value.is_empty() {
        return Ok(Vec::new());
    }
    let absolute = value[0] == b'/';
    let mut parts: Vec<&[u8]> = Vec::new();
    for part in value.split(|&byte| byte == b'/') {
        match part {
            b"" | b"." => {}
            b".." => {
                if parts.last().is_some_and(|last| *last != b"..") {
                    parts.pop();
                } else {
                    return Err(rejected());
                }
            }
            _ => parts.push(part),
        }
    }
    let mut out = Vec::new();
    if absolute {
        out.push(b'/');
    }
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            out.push(b'/');
        }
        out.extend_from_slice(part);
    }
    if !out.is_empty() && out.last() != Some(&b'/') {
        out.push(b'/');
    }
    Ok(out)
}

fn parse_number(token: &[u8]) -> Option<usize> {
    if token.is_empty() || !token.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(token).ok()?.parse().ok()
}

pub fn apply_options(tokens: &[Vec<u8>]) -> Result<apply::Options> {
    let mut options = apply::Options::default();
    let mut at = 0usize;
    while at < tokens.len() {
        let token = tokens[at].as_slice();
        at += 1;
        let mut take_value = |inline: &[u8]| -> Option<Vec<u8>> {
            if !inline.is_empty() {
                return Some(inline.to_vec());
            }
            if at < tokens.len() {
                let value = tokens[at].clone();
                at += 1;
                return Some(value);
            }
            None
        };
        match token {
            b"--ignore-space-change" | b"--ignore-whitespace" => options.ignore_whitespace = Some(true),
            b"--no-ignore-space-change" | b"--no-ignore-whitespace" => options.ignore_whitespace = Some(false),
            b"--reject" => options.reject = true,
            b"--no-reject" => options.reject = false,
            b"--whitespace" => {
                let Some(value) = take_value(b"") else {
                    return Err(Error::fatal("unknown option passed through to git apply"));
                };
                options.whitespace = Some(value);
            }
            b"--directory" => {
                let Some(value) = take_value(b"") else {
                    return Err(Error::fatal("unknown option passed through to git apply"));
                };
                options.directory = normalize_directory(&value)?;
            }
            b"--exclude" => {
                let Some(value) = take_value(b"") else {
                    return Err(Error::fatal("unknown option passed through to git apply"));
                };
                options.limits.push((value, true));
            }
            b"--include" => {
                let Some(value) = take_value(b"") else {
                    return Err(Error::fatal("unknown option passed through to git apply"));
                };
                options.limits.push((value, false));
                options.has_include = true;
            }
            b"-p" => {
                let Some(value) = take_value(b"") else {
                    return Err(Error::fatal("unknown option passed through to git apply"));
                };
                let Some(number) = parse_number(&value) else {
                    return Err(Error::fatal("option `-p' expects a number"));
                };
                options.p_value = Some(number);
            }
            b"-C" => {
                let Some(value) = take_value(b"") else {
                    return Err(Error::fatal("unknown option passed through to git apply"));
                };
                let Some(number) = parse_number(&value) else {
                    return Err(Error::fatal("option `-C' expects a number"));
                };
                options.context = Some(u32::try_from(number).unwrap_or(u32::MAX));
            }
            _ if token.starts_with(b"--whitespace=") => {
                options.whitespace = Some(token[b"--whitespace=".len()..].to_vec());
            }
            _ if token.starts_with(b"--directory=") => {
                options.directory = normalize_directory(&token[b"--directory=".len()..])?;
            }
            _ if token.starts_with(b"--exclude=") => {
                options.limits.push((token[b"--exclude=".len()..].to_vec(), true));
            }
            _ if token.starts_with(b"--include=") => {
                options.limits.push((token[b"--include=".len()..].to_vec(), false));
                options.has_include = true;
            }
            _ if token.starts_with(b"-p") => {
                let Some(number) = parse_number(&token[2..]) else {
                    return Err(Error::fatal("option `-p' expects a number"));
                };
                options.p_value = Some(number);
            }
            _ if token.starts_with(b"-C") => {
                let Some(number) = parse_number(&token[2..]) else {
                    return Err(Error::fatal("option `-C' expects a number"));
                };
                options.context = Some(u32::try_from(number).unwrap_or(u32::MAX));
            }
            _ => return Err(Error::fatal("unknown option passed through to git apply")),
        }
    }
    Ok(options)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passthrough_apply_options_fold_in_order() {
        let tokens: Vec<Vec<u8>> = [
            b"--reject".as_slice(),
            b"--whitespace=fix",
            b"-p2",
            b"-C1",
            b"--directory=frotz nitfol",
            b"--include=*.c",
            b"--no-reject",
        ]
        .iter()
        .map(|token| token.to_vec())
        .collect();
        let options = apply_options(&tokens).unwrap();
        assert!(!options.reject);
        assert_eq!(options.whitespace, Some(b"fix".to_vec()));
        assert_eq!(options.p_value, Some(2));
        assert_eq!(options.context, Some(1));
        assert_eq!(options.directory, b"frotz nitfol/".to_vec());
        assert!(options.has_include);
        assert_eq!(options.limits, vec![(b"*.c".to_vec(), false)]);
    }
}

pub fn ident_now(settings: &IdentSettings, environment: &Environment) -> Result<Vec<u8>> {
    ident::committer_info(environment, settings, ident::IdentFlags::STRICT).map_err(ident::report_failure)
}

pub fn author_ident(
    settings: &IdentSettings,
    environment: &Environment,
    name: &[u8],
    email: &[u8],
    date: Option<&[u8]>,
) -> Result<Vec<u8>> {
    ident::fmt_ident(
        environment,
        settings,
        Some(name),
        Some(email),
        ident::Role::Author,
        date,
        ident::IdentFlags::STRICT,
    )
    .map_err(ident::report_failure)
}

pub fn committer_with_author_date(
    settings: &IdentSettings,
    environment: &Environment,
    date: Option<&[u8]>,
) -> Result<Vec<u8>> {
    let name = environment.get("GIT_COMMITTER_NAME").map(OsStr::as_bytes);
    let email = environment.get("GIT_COMMITTER_EMAIL").map(OsStr::as_bytes);
    ident::fmt_ident(
        environment,
        settings,
        name,
        email,
        ident::Role::Committer,
        date,
        ident::IdentFlags::STRICT,
    )
    .map_err(ident::report_failure)
}
