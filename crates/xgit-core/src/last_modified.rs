//! `git last-modified`: which commit last modified each path. Ported from upstream
//! `builtin/last-modified.c`, `hashmap.c` and `prio-queue.c`.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::commit_graph::{self, CommitGraph};
use crate::diff::{self, FilePair, Options as DiffOptions};
use crate::environment::Environment;
use crate::error::message;
use crate::object::ObjectKind;
use crate::object_name::{Answer, Hint, ObjectNames, Options as NameOptions};
use crate::odb::{Odb, ReadError};
use crate::oid::Oid;
use crate::pathspec::{self, Magic, ParseOptions, Pathspec};
use crate::quote;
use crate::refs::{Refs, Target};
use crate::repository::Repository;
use crate::revwalk::{Revision, Walk, BOTTOM};
use crate::{Error, Result};

pub const USAGE: &str = "\
git last-modified [--recursive] [--show-trees] [--max-depth=<depth>] [-z]
                  [<revision-range>] [[--] <pathspec>...]";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    pub max_depth: i64,
    pub show_trees: bool,
    pub nul_termination: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self { max_depth: 0, show_trees: false, nul_termination: false }
    }
}

fn usage_error(message: Option<&[u8]>) -> Error {
    let mut text = Vec::new();
    if let Some(message) = message {
        text.extend_from_slice(b"error: ");
        text.extend_from_slice(message);
        text.push(b'\n');
    }
    text.extend_from_slice(
        b"usage: git last-modified [--recursive] [--show-trees] [--max-depth=<depth>] [-z]\n\
         \x20                        [<revision-range>] [[--] <pathspec>...]\n\n\
         \x20   -r, --[no-]recursive  recurse into subtrees\n\
         \x20   -t, --[no-]show-trees show tree entries when recursing into subtrees\n\
         \x20   --max-depth <n>       maximum tree depth to recurse\n\
         \x20   -z                    lines are separated with NUL character\n\n",
    );
    Error::Usage { text, requested: false }
}

fn strhash(text: &[u8]) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for &byte in text {
        hash = hash.wrapping_mul(0x0100_0193) ^ u32::from(byte);
    }
    hash
}

struct PathEntry {
    hash: u32,
    path: Vec<u8>,
    oid: Oid,
}

struct PathMap {
    table: Vec<Vec<usize>>,
    entries: Vec<PathEntry>,
    size: usize,
}

impl PathMap {
    fn new() -> Self {
        let table = vec![Vec::new(); 64];
        Self { table, entries: Vec::new(), size: 0 }
    }

    fn add(&mut self, path: Vec<u8>, oid: Oid) {
        let hash = strhash(&path);
        let index = self.entries.len();
        self.entries.push(PathEntry { hash, path, oid });
        let bucket = hash as usize & (self.table.len() - 1);
        self.table[bucket].insert(0, index);
        self.size += 1;
        let grow_at = self.table.len() * 80 / 100;
        if self.size > grow_at {
            self.rehash(self.table.len() * 4);
        }
    }

    fn rehash(&mut self, size: usize) {
        let old = std::mem::replace(&mut self.table, vec![Vec::new(); size]);
        for chain in old {
            for index in chain {
                let bucket = self.entries[index].hash as usize & (size - 1);
                self.table[bucket].insert(0, index);
            }
        }
    }

    fn ordered(&self) -> Vec<usize> {
        let mut order = Vec::with_capacity(self.entries.len());
        for chain in &self.table {
            order.extend_from_slice(chain);
        }
        order
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct QueueEntry {
    oid: Oid,
    generation: u64,
    date: i64,
    sequence: u64,
}

impl Ord for QueueEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.generation
            .cmp(&other.generation)
            .then(self.date.cmp(&other.date))
            .then_with(|| other.sequence.cmp(&self.sequence))
    }
}

impl PartialOrd for QueueEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

struct Queue {
    heap: BinaryHeap<QueueEntry>,
    next_sequence: u64,
}

impl Queue {
    fn new() -> Self {
        Self { heap: BinaryHeap::new(), next_sequence: 0 }
    }

    fn push(&mut self, oid: Oid, generation: u64, date: i64) {
        let sequence = self.next_sequence;
        self.next_sequence += 1;
        self.heap.push(QueueEntry { oid, generation, date, sequence });
    }

    fn pop(&mut self) -> Option<QueueEntry> {
        self.heap.pop()
    }
}

fn read_error(error: ReadError) -> Error {
    match error {
        ReadError::Corrupt(text) => Error::Fatal(text),
        ReadError::Failed(error) => error,
    }
}

fn read_kind(odb: &Odb, oid: &Oid) -> Result<Option<ObjectKind>> {
    match odb.info(oid) {
        Ok(info) => Ok(info.map(|info| info.kind)),
        Err(error) => Err(read_error(error)),
    }
}

fn parse_count(text: &[u8]) -> Result<i64> {
    let displayed = String::from_utf8_lossy(text);
    displayed
        .parse::<i64>()
        .map_err(|_| Error::Fatal(format!("'{displayed}': not an integer").into_bytes()))
}

const KNOWN_REVISION_OPTIONS: &[&str] = &[
    "--all",
    "--all-match",
    "--alternate-refs",
    "--ancestry-path",
    "--author",
    "--author-date-order",
    "--basic-regexp",
    "--before",
    "--binary",
    "--bisect",
    "--bisect-all",
    "--bisect-vars",
    "--boundary",
    "--branches",
    "--break-rewrites",
    "--check",
    "--cherry-mark",
    "--cherry-pick",
    "--children",
    "--color",
    "--color-moved",
    "--color-words",
    "--combined-all-paths",
    "--count",
    "--date",
    "--date-order",
    "--decorate",
    "--decorate-refs",
    "--decorate-refs-exclude",
    "--default",
    "--dense",
    "--diff-filter",
    "--dirstat",
    "--do-walk",
    "--exclude",
    "--exclude-hidden",
    "--exclude-promisor-objects",
    "--extended-regexp",
    "--filter",
    "--find-copies",
    "--find-copies-harder",
    "--find-object",
    "--find-renames",
    "--first-parent",
    "--fixed-strings",
    "--format",
    "--full-diff",
    "--full-history",
    "--full-index",
    "--function-context",
    "--glob",
    "--graph",
    "--grep",
    "--grep-reflog",
    "--header",
    "--ignore-all-space",
    "--ignore-blank-lines",
    "--ignore-cr-at-eol",
    "--ignore-matching-lines",
    "--ignore-missing",
    "--ignore-space-at-eol",
    "--ignore-space-change",
    "--ignore-submodules",
    "--indexed-objects",
    "--inter-hunk-context",
    "--invert-grep",
    "--left-only",
    "--left-right",
    "--log-size",
    "--max-age",
    "--max-count-oldest",
    "--max-parents",
    "--merges",
    "--min-age",
    "--min-parents",
    "--name-only",
    "--name-status",
    "--no-abbrev",
    "--no-abbrev-commit",
    "--no-color",
    "--no-decorate",
    "--no-filter",
    "--no-first-parent",
    "--no-max-parents",
    "--no-merges",
    "--no-min-parents",
    "--no-notes",
    "--no-patch",
    "--no-prefix",
    "--no-renames",
    "--no-standard-notes",
    "--no-track",
    "--no-walk",
    "--notes",
    "--numstat",
    "--object-names",
    "--objects",
    "--objects-edge",
    "--objects-edge-aggressive",
    "--oneline",
    "--output",
    "--parents",
    "--patch",
    "--pickaxe-all",
    "--pickaxe-regex",
    "--pretty",
    "--quiet",
    "--raw",
    "--reflog",
    "--regexp-ignore-case",
    "--relative",
    "--relative-date",
    "--remotes",
    "--remove-empty",
    "--reverse",
    "--right-only",
    "--shortstat",
    "--show-linear-break",
    "--show-notes",
    "--show-pulls",
    "--show-signature",
    "--simplify-by-decoration",
    "--simplify-merges",
    "--since",
    "--since-as-filter",
    "--skip",
    "--source",
    "--sparse",
    "--src-prefix",
    "--dst-prefix",
    "--standard-notes",
    "--stat",
    "--stat-count",
    "--stat-graph-width",
    "--stat-name-width",
    "--stat-width",
    "--submodule",
    "--summary",
    "--tags",
    "--text",
    "--timestamp",
    "--topo-order",
    "--track",
    "--unified",
    "--unpacked",
    "--walk-reflogs",
    "--word-diff",
    "--word-diff-regex",
];

fn known_unsupported_option(word: &[u8]) -> bool {
    if !word.starts_with(b"-") {
        return false;
    }
    let name = word.split(|&byte| byte == b'=').next().unwrap_or(word);
    if KNOWN_REVISION_OPTIONS.iter().any(|option| option.as_bytes() == name) {
        return true;
    }
    if !word.starts_with(b"--") && word.len() > 1 {
        let letters = &word[1..];
        return letters
            .iter()
            .all(|&byte| b"puLRMBwWbCGSOIlmcs".contains(&byte))
            && !letters.is_empty();
    }
    false
}

fn unsupported_option(word: &[u8]) -> Error {
    Error::Unsupported(message([&"last-modified option '" as _, &word as _, &"'" as _]))
}

fn push_endpoints(word: &[u8], interesting: &mut Vec<Vec<u8>>) {
    if let Some(at) = word.windows(2).position(|pair| pair == b"..") {
        let mut right = &word[at + 2..];
        let symmetric = right.first() == Some(&b'.');
        if symmetric {
            right = &right[1..];
        }
        let left = if at == 0 { b"HEAD".as_slice() } else { &word[..at] };
        let right = if right.is_empty() { b"HEAD".as_slice() } else { right };
        if symmetric {
            interesting.push(left.to_vec());
            interesting.push(right.to_vec());
        } else {
            interesting.push(right.to_vec());
        }
        return;
    }
    if word.starts_with(b"^") {
        return;
    }
    interesting.push(word.to_vec());
}

fn has_special_suffix(word: &[u8]) -> bool {
    if word.ends_with(b"^@") || word.ends_with(b"^!") {
        return true;
    }
    if let Some(at) = word.windows(2).position(|pair| pair == b"^-") {
        let rest = &word[at + 2..];
        return rest.is_empty() || rest.iter().all(|byte| byte.is_ascii_digit());
    }
    false
}

fn parse_revision_option(
    revision: &mut Revision<'_>,
    word: &[u8],
    next: Option<&[u8]>,
) -> Result<Option<usize>> {
    if word == b"-n" {
        let Some(value) = next else {
            return Err(Error::Fatal(b"-n requires an argument".to_vec()));
        };
        revision.options_mut().max_count = parse_count(value)?;
        return Ok(Some(2));
    }
    if let Some(rest) = word.strip_prefix(b"-n")
        && !rest.is_empty()
    {
        revision.options_mut().max_count = parse_count(rest)?;
        return Ok(Some(1));
    }
    if word == b"--max-count" {
        let Some(value) = next else {
            return Err(Error::Fatal(b"option `max-count' requires a value".to_vec()));
        };
        revision.options_mut().max_count = parse_count(value)?;
        return Ok(Some(2));
    }
    if let Some(value) = word.strip_prefix(b"--max-count=") {
        revision.options_mut().max_count = parse_count(value)?;
        return Ok(Some(1));
    }
    if word.len() > 1 && word[0] == b'-' && word[1].is_ascii_digit() {
        revision.options_mut().max_count = parse_count(&word[1..])?;
        return Ok(Some(1));
    }
    Ok(None)
}

fn read_line(reader: &mut impl BufRead) -> Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    let read = reader
        .read_until(b'\n', &mut line)
        .map_err(|error| Error::io("cannot read", Path::new("<stdin>"), &error))?;
    if read == 0 {
        return Ok(None);
    }
    if line.last() == Some(&b'\n') {
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
    }
    Ok(Some(line))
}

fn read_revisions_from_stdin(
    revision: &mut Revision<'_>,
    interesting: &mut Vec<Vec<u8>>,
    pathspecs: &mut Vec<Vec<u8>>,
) -> Result<()> {
    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut seen_end_of_options = false;
    let mut seen_dashdash = false;
    loop {
        let Some(line) = read_line(&mut reader)? else { break };
        if line.is_empty() {
            break;
        }
        if line == b"--" {
            seen_dashdash = true;
            break;
        }
        if !seen_end_of_options && line.first() == Some(&b'-') {
            if line == b"--end-of-options" {
                seen_end_of_options = true;
                continue;
            }
            return Err(Error::Fatal(
                message([&"invalid option '" as _, &line as _, &"' in --stdin mode" as _]),
            ));
        }
        if !revision.add_revision_arg(&line, 0)? {
            return Err(Error::Fatal(message([&"bad revision '" as _, &line as _, &"'" as _])));
        }
        push_endpoints(&line, interesting);
    }
    if seen_dashdash {
        while let Some(line) = read_line(&mut reader)? {
            pathspecs.push(line);
        }
    }
    Ok(())
}

struct ParsedArguments {
    interesting: Vec<Vec<u8>>,
    pathspecs: Vec<Vec<u8>>,
    unknown: Vec<Vec<u8>>,
}

fn missing_default(refs: &Refs) -> Result<Error> {
    match refs.read(b"HEAD")? {
        Some(Target::Symbolic(target)) => {
            let name = target.strip_prefix(b"refs/heads/").unwrap_or(&target);
            Ok(Error::Fatal(message([
                &"your current branch '" as _,
                &name as _,
                &"' does not have any commits yet" as _,
            ])))
        }
        _ => Ok(Error::Fatal(b"your current branch appears to be broken".to_vec())),
    }
}

fn check_filename(arg: &[u8]) -> bool {
    std::fs::symlink_metadata(Path::new(OsStr::from_bytes(arg))).is_ok()
}

fn looks_like_pathspec(arg: &[u8]) -> bool {
    let mut escaped = false;
    for &byte in arg {
        if escaped {
            escaped = false;
            continue;
        }
        match byte {
            b'\\' => escaped = true,
            b'*' | b'?' | b'[' => return true,
            _ => {}
        }
    }
    arg.starts_with(b":(")
}

fn verify_filename(arg: &[u8], diagnose: bool) -> Result<()> {
    if arg.starts_with(b"-") {
        return Err(Error::Fatal(
            message([&"option '" as _, &arg as _, &"' must come before non-option arguments" as _]),
        ));
    }
    if looks_like_pathspec(arg) || check_filename(arg) {
        return Ok(());
    }
    if !diagnose {
        return Err(Error::Fatal(
            message([
                &arg as _,
                &": no such path in the working tree.\nUse 'git <command> -- <path>...' to specify paths that do not exist locally." as _,
            ]),
        ));
    }
    Err(Error::Fatal(message([
        &"ambiguous argument '" as _,
        &arg as _,
        &"': unknown revision or path not in the working tree.\nUse '--' to separate paths from revisions, like this:\n'git <command> [<revision>...] -- [<file>...]'" as _,
    ])))
}

fn parse_arguments(
    revision: &mut Revision<'_>,
    refs: &Refs,
    raw: &[Vec<u8>],
) -> Result<ParsedArguments> {
    let dashdash = raw.iter().position(|word| word == b"--");
    let (pre, post) = match dashdash {
        Some(at) => (&raw[..at], &raw[at + 1..]),
        None => (raw, &[][..]),
    };
    let seen_dashdash = dashdash.is_some();
    let mut interesting = Vec::new();
    let mut pathspecs: Vec<Vec<u8>> = post.to_vec();
    let mut unknown = Vec::new();
    let mut seen_end_of_options = false;
    let mut index = 0usize;
    while index < pre.len() {
        let word = pre[index].as_slice();
        if !seen_end_of_options && word.starts_with(b"-") {
            if word == b"--stdin" {
                read_revisions_from_stdin(revision, &mut interesting, &mut pathspecs)?;
                index += 1;
                continue;
            }
            if word == b"--end-of-options" {
                seen_end_of_options = true;
                index += 1;
                continue;
            }
            if let Some(consumed) = parse_revision_option(
                revision,
                word,
                pre.get(index + 1).map(Vec::as_slice),
            )? {
                index += consumed;
                continue;
            }
            if known_unsupported_option(word) {
                return Err(unsupported_option(word));
            }
            unknown.push(word.to_vec());
            index += 1;
            continue;
        }
        if has_special_suffix(word) {
            return Err(Error::Unsupported(message([
                &"last-modified revision argument '" as _,
                &word as _,
                &"'" as _,
            ])));
        }
        if revision.add_revision_arg(word, 0)? {
            push_endpoints(word, &mut interesting);
            index += 1;
            continue;
        }
        if seen_dashdash || word.starts_with(b"^") {
            return Err(Error::Fatal(message([&"bad revision '" as _, &word as _, &"'" as _])));
        }
        for (offset, path) in pre[index..].iter().enumerate() {
            verify_filename(path, offset == 0)?;
        }
        pathspecs.extend(pre[index..].iter().cloned());
        break;
    }
    if !revision.rev_input_given() && !revision.has_pending() {
        if !revision.add_revision_arg(b"HEAD", 0)? {
            return Err(missing_default(refs)?);
        }
        interesting.push(b"HEAD".to_vec());
    }
    Ok(ParsedArguments { interesting, pathspecs, unknown })
}

fn resolve_target(
    odb: &Odb,
    names: &ObjectNames<'_>,
    interesting: &[Vec<u8>],
) -> Result<Option<Oid>> {
    let mut target = None;
    for (index, name) in interesting.iter().enumerate() {
        let name = name.as_slice();
        if index > 0 {
            return Err(Error::Failed {
                message: b"last-modified can only operate on one commit at a time".to_vec(),
                status: 255,
            });
        }
        let oid = match names.resolve(name, &NameOptions { hint: Hint::Any, ..NameOptions::default() })? {
            Answer::Found(named) => named.oid,
            _ => return Err(Error::Fatal(message([&"bad revision '" as _, &name as _, &"'" as _]))),
        };
        let Some(kind) = read_kind(odb, &oid)? else {
            return Err(Error::Fatal(message([&"bad object " as _, &name as _])));
        };
        let peeled = match kind {
            ObjectKind::Commit => Some(oid),
            ObjectKind::Tag => match odb.peel_tags(&oid).map_err(read_error)? {
                Some((peeled, object)) if object.kind == ObjectKind::Commit => Some(peeled),
                _ => None,
            },
            _ => None,
        };
        match peeled {
            Some(commit) => target = Some(commit),
            None => {
                let kind_name = kind.name();
                return Err(Error::Failed {
                    message: message([
                        &"revision argument '" as _,
                        &name as _,
                        &"' is a " as _,
                        &kind_name as _,
                        &", not a commit-ish" as _,
                    ]),
                    status: 255,
                });
            }
        }
    }
    Ok(target)
}

fn parse_pathspec(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    words: &[Vec<u8>],
) -> Result<Pathspec> {
    if words.is_empty() {
        return Ok(Pathspec::default());
    }
    let prefix = repository.prefix(directory);
    let prefix_bytes = prefix.as_ref().map(|value| value.as_bytes().to_vec());
    let options = ParseOptions {
        flags: Default::default(),
        globals: pathspec::Global::from_environment(environment)?,
        prefix: prefix_bytes.as_deref(),
        work_tree: repository.work_tree.as_deref(),
        git_dir: Some(repository.git_dir.as_path()),
    };
    let refs: Vec<&[u8]> = words.iter().map(Vec::as_slice).collect();
    Pathspec::parse(&options, Magic::NONE, &refs)
}

#[derive(Clone)]
struct CommitInfo {
    tree: Oid,
    parents: Vec<Oid>,
    date: i64,
    generation: u64,
}

struct CommitReader<'a> {
    walk: Walk<'a>,
    odb: &'a Odb,
    graph: Option<CommitGraph>,
    environment: &'a Environment,
    cache: HashMap<Oid, Option<CommitInfo>>,
}

impl<'a> CommitReader<'a> {
    fn new(
        odb: &'a Odb,
        repository: &'a Repository,
        environment: &'a Environment,
        directory: &'a Path,
        refs: &Refs,
    ) -> Self {
        let graph = {
            let (primary, _) = odb.directory();
            let mut directories = vec![primary.to_owned()];
            directories.extend(odb.alternates());
            commit_graph::prepare_commit_graph(
                repository,
                environment,
                refs,
                odb.notices(),
                &directories,
            )
            .ok()
            .flatten()
        };
        Self {
            walk: Walk::new(odb, repository, environment, directory),
            odb,
            graph,
            environment,
            cache: HashMap::new(),
        }
    }

    fn info(&mut self, oid: Oid) -> Result<Option<CommitInfo>> {
        if let Some(cached) = self.cache.get(&oid) {
            return Ok(cached.clone());
        }
        let Some(data) = self.walk.commit_info(oid)? else {
            self.cache.insert(oid, None);
            return Ok(None);
        };
        let generation = match &self.graph {
            Some(graph) => match commit_graph::parse_commit_in_graph(
                graph,
                self.odb,
                &oid,
                self.environment,
                self.odb.notices(),
            )? {
                Some(commit) if commit.generation != 0 => commit.generation,
                _ => commit_graph::GENERATION_NUMBER_INFINITY,
            },
            None => commit_graph::GENERATION_NUMBER_INFINITY,
        };
        let info = CommitInfo { tree: data.tree, parents: data.parents, date: data.date, generation };
        self.cache.insert(oid, Some(info.clone()));
        Ok(Some(info))
    }
}

const PARENT1: u32 = 1 << 0;
const PARENT2: u32 = 1 << 1;
const EMIT_BOUNDARY: u32 = 1 << 2;

struct Run<'a> {
    reader: CommitReader<'a>,
    odb: &'a Odb,
    all_paths: Vec<Vec<u8>>,
    path_index: HashMap<Vec<u8>, usize>,
    alive: Vec<bool>,
    target_oids: Vec<Oid>,
    active: HashMap<Oid, Vec<bool>>,
    flags: HashMap<Oid, u32>,
    queue: Queue,
    not_queue: Queue,
    scratch: Vec<bool>,
    diff_options: DiffOptions,
    max_tree_depth: i64,
    max_count: i64,
    nul_termination: bool,
    quote_path: bool,
    out: Vec<u8>,
}

impl<'a> Run<'a> {
    fn tree_diff(&self, old: Option<Oid>, new: Option<Oid>, pairs: &mut Vec<FilePair>) -> Result<()> {
        let mut options = self.diff_options.clone();
        diff::diff_trees(self.odb, pairs, old, new, b"", &mut options, self.max_tree_depth)
    }

    fn mark_path(&mut self, path: &[u8], oid: Option<Oid>, commit: Oid, boundary: bool) {
        let Some(&index) = self.path_index.get(path) else { return };
        if !self.alive[index] {
            return;
        }
        if let Some(oid) = oid
            && oid != self.target_oids[index]
        {
            return;
        }
        if boundary {
            self.out.push(b'^');
        }
        self.out.extend_from_slice(commit.to_string().as_bytes());
        self.out.push(b'\t');
        if self.nul_termination {
            self.out.extend_from_slice(path);
            self.out.push(0);
        } else {
            quote::quote_c_style(path, self.quote_path, &mut self.out);
            self.out.push(b'\n');
        }
        self.alive[index] = false;
    }

    fn emit_boundary(&mut self, commit: Oid, info: &CommitInfo) -> Result<()> {
        let mut pairs = Vec::new();
        self.tree_diff(None, Some(info.tree), &mut pairs)?;
        for pair in &pairs {
            if pair.status == diff::STATUS_DELETED {
                continue;
            }
            let oid = pair.two.is_valid().then_some(pair.two.oid);
            self.mark_path(&pair.two.path, oid, commit, true);
        }
        Ok(())
    }

    fn process_parent(
        &mut self,
        commit_info: &CommitInfo,
        active_c: &mut Vec<bool>,
        parent: Oid,
    ) -> Result<()> {
        let Some(parent_info) = self.reader.info(parent)? else { return Ok(()) };
        let parent_flags = self.flags.get(&parent).copied().unwrap_or(0);
        let mut active_p = self
            .active
            .remove(&parent)
            .unwrap_or_else(|| vec![false; self.all_paths.len()]);
        let mut pairs = Vec::new();
        self.tree_diff(Some(parent_info.tree), Some(commit_info.tree), &mut pairs)?;
        for pair in &pairs {
            if let Some(&index) = self.path_index.get(pair.two.path.as_slice())
                && self.alive[index]
                && active_c[index]
            {
                self.scratch[index] = true;
            }
        }
        for index in 0..self.all_paths.len() {
            if active_c[index] && !self.scratch[index] {
                active_c[index] = false;
                active_p[index] = true;
            }
        }
        self.scratch.fill(false);
        let any = active_p.iter().any(|&bit| bit);
        if any && parent_flags & PARENT1 == 0 {
            self.flags.insert(parent, parent_flags | PARENT1);
            self.queue.push(parent, parent_info.generation, parent_info.date);
            self.active.insert(parent, active_p);
        } else if parent_flags & PARENT1 != 0 {
            self.active.insert(parent, active_p);
        }
        Ok(())
    }

    fn traverse(&mut self) -> Result<()> {
        let mut queue_popped: i64 = 0;
        while let Some(entry) = self.queue.pop() {
            let commit = entry.oid;
            let mut active_c = self
                .active
                .remove(&commit)
                .unwrap_or_else(|| vec![false; self.all_paths.len()]);
            queue_popped += 1;
            let commit_flags = self.flags.get(&commit).copied().unwrap_or(0);
            if (self.max_count >= 0 && self.max_count < queue_popped)
                || commit_flags & PARENT2 != 0
            {
                self.flags.insert(commit, commit_flags | PARENT2 | EMIT_BOUNDARY);
                if let Some(info) = self.reader.info(commit)? {
                    self.emit_boundary(commit, &info)?;
                }
                continue;
            }
            let Some(commit_info) = self.reader.info(commit)? else { continue };
            while let Some(entry) = self.not_queue.pop() {
                let excluded = entry.oid;
                let Some(excluded_info) = self.reader.info(excluded)? else { continue };
                for parent in excluded_info.parents.clone() {
                    let parent_flags = self.flags.get(&parent).copied().unwrap_or(0);
                    if parent_flags & PARENT2 == 0 {
                        if let Some(info) = self.reader.info(parent)? {
                            self.flags.insert(parent, parent_flags | PARENT2);
                            self.not_queue.push(parent, info.generation, info.date);
                        }
                    }
                }
                if excluded_info.generation < commit_info.generation {
                    break;
                }
            }
            for parent in commit_info.parents.clone() {
                self.process_parent(&commit_info, &mut active_c, parent)?;
                if !active_c.iter().any(|&bit| bit) {
                    break;
                }
            }
            if active_c.iter().any(|&bit| bit) {
                for index in 0..self.all_paths.len() {
                    if active_c[index] {
                        let path = self.all_paths[index].clone();
                        self.mark_path(&path, None, commit, false);
                    }
                }
            }
        }
        Ok(())
    }
}

pub fn run(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    odb: &Odb,
    refs: &Refs,
    arguments: &[OsString],
    options: &Options,
) -> Result<Vec<u8>> {
    let names = ObjectNames::new(repository, environment, directory, refs, odb);
    let raw: Vec<Vec<u8>> = arguments.iter().map(|word| word.as_bytes().to_vec()).collect();
    let mut revision = Revision::new(odb, repository, environment, directory, refs, &repository.config);
    revision.options_mut().boundary = 1;
    let parsed = parse_arguments(&mut revision, refs, &raw)?;
    let pathspec = parse_pathspec(repository, environment, directory, &parsed.pathspecs)?;
    let mut diff_options = DiffOptions::new();
    diff_options.recursive = true;
    diff_options.tree_in_recursive = options.show_trees;
    diff_options.max_depth = Some(options.max_depth);
    diff_options.max_depth_valid = options.max_depth >= 0;
    diff_options.pathspec = pathspec;
    diff_options.finalize(odb.hash(), &repository.config)?;
    if let Some(word) = parsed.unknown.first() {
        let word = word.as_slice();
        let detail = message([&"unknown last-modified argument: " as _, &word as _]);
        return Err(usage_error(Some(&detail)));
    }
    let target_commit = resolve_target(odb, &names, &parsed.interesting)?;
    let max_count = revision.options().max_count;
    let max_tree_depth = repository
        .config
        .integer("core.maxtreedepth")?
        .unwrap_or(diff::DEFAULT_MAX_TREE_DEPTH);
    let quote_path = repository.config.flag("core.quotepath")?.unwrap_or(true);
    let mut reader = CommitReader::new(odb, repository, environment, directory, refs);
    let mut path_map = PathMap::new();
    if let Some(commit) = target_commit {
        let info = reader.info(commit)?.ok_or_else(|| {
            Error::Fatal(message([&"could not parse commit " as _, &commit.to_string() as _]))
        })?;
        let mut pairs = Vec::new();
        let mut options = diff_options.clone();
        diff::diff_trees(odb, &mut pairs, None, Some(info.tree), b"", &mut options, max_tree_depth)?;
        for pair in pairs {
            path_map.add(pair.two.path, pair.two.oid);
        }
    }
    let order = path_map.ordered();
    let mut all_paths = Vec::with_capacity(order.len());
    let mut path_index = HashMap::with_capacity(order.len());
    let mut target_oids = Vec::with_capacity(order.len());
    for index in order {
        let entry = &path_map.entries[index];
        let bit = all_paths.len();
        all_paths.push(entry.path.clone());
        path_index.insert(entry.path.clone(), bit);
        target_oids.push(entry.oid);
    }
    let alive = vec![true; all_paths.len()];
    let scratch = vec![false; all_paths.len()];
    revision.options_mut().no_walk = true;
    revision.prepare()?;
    let pending: Vec<(Oid, u32)> = revision
        .prepared_commits()
        .iter()
        .map(|&oid| (oid, revision.node_flags(&oid)))
        .collect();
    drop(revision);
    let mut run = Run {
        reader,
        odb,
        all_paths,
        path_index,
        alive,
        target_oids,
        active: HashMap::new(),
        flags: HashMap::new(),
        queue: Queue::new(),
        not_queue: Queue::new(),
        scratch,
        diff_options,
        max_tree_depth,
        max_count,
        nul_termination: options.nul_termination,
        quote_path,
        out: Vec::new(),
    };
    let path_count = run.all_paths.len();
    for (oid, revision_flags) in pending {
        if revision_flags & BOTTOM != 0 {
            run.flags.insert(oid, PARENT2);
            if let Some(info) = run.reader.info(oid)? {
                run.not_queue.push(oid, info.generation, info.date);
            }
            continue;
        }
        let flags = run.flags.get(&oid).copied().unwrap_or(0);
        if flags & PARENT1 == 0 {
            run.flags.insert(oid, flags | PARENT1);
            if let Some(info) = run.reader.info(oid)? {
                run.queue.push(oid, info.generation, info.date);
            }
            run.active.insert(oid, vec![true; path_count]);
        }
    }
    run.traverse()?;
    if run.alive.iter().any(|&alive| alive) {
        return Err(Error::Fatal(b"paths remaining beyond boundary in last-modified".to_vec()));
    }
    Ok(run.out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashmap_iteration_order_matches_upstream_buckets() {
        let oid = Oid::null(crate::oid::HashKind::Sha1);
        let mut map = PathMap::new();
        for path in [b"a".as_slice(), b"a/b", b"a/b/file", b"a/file", b"file"] {
            map.add(path.to_vec(), oid);
        }
        let ordered: Vec<Vec<u8>> = map
            .ordered()
            .into_iter()
            .map(|index| map.entries[index].path.clone())
            .collect();
        assert_eq!(
            ordered,
            vec![b"a/b".to_vec(), b"a/file".to_vec(), b"a/b/file".to_vec(), b"file".to_vec(), b"a".to_vec()]
        );
    }

    #[test]
    fn queue_pops_newer_generation_then_date_then_first_inserted() {
        let hash = crate::oid::HashKind::Sha1;
        let oid = |byte: u8| {
            let mut raw = [0u8; 20];
            raw[19] = byte;
            Oid::from_raw(hash, &raw).unwrap()
        };
        let mut queue = Queue::new();
        queue.push(oid(1), 5, 10);
        queue.push(oid(2), 6, 1);
        queue.push(oid(3), 5, 20);
        queue.push(oid(4), 5, 10);
        let popped: Vec<Oid> = std::iter::from_fn(|| queue.pop().map(|entry| entry.oid)).collect();
        assert_eq!(popped, vec![oid(2), oid(3), oid(1), oid(4)]);
    }

    #[test]
    fn count_parsing_rejects_non_numbers() {
        assert_eq!(parse_count(b"-1").unwrap(), -1);
        assert!(parse_count(b"x").is_err());
    }
}
