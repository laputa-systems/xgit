//! `git merge-tree`: perform a merge without touching index or working tree,
//! ported from upstream `builtin/merge-tree.c`.

use std::cmp::Ordering;
use std::ffi::OsString;
use std::io::{self, BufRead as _, Write};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::environment::Environment;
use xgit_core::error::errno_text;
use xgit_core::object::ObjectKind;
use xgit_core::object_name::{Answer, Hint, ObjectNames, Options as NameOptions};
use xgit_core::odb::Odb;
use xgit_core::oid::Oid;
use xgit_core::refs::Refs;
use xgit_core::repository::Repository;
use xgit_core::tree::{self, Mode};
use xgit_core::xdiff::{self, EmitOptions, LineKind};
use xgit_core::xmerge;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    WriteTree,
    TrivialMerge,
    Messages,
    Quiet,
    Z,
    NameOnly,
    AllowUnrelatedHistories,
    Stdin,
    MergeBase,
    StrategyOption,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git merge-tree [--write-tree] [<options>] <branch1> <branch2>",
        "git merge-tree [--trivial-merge] <base-tree> <branch1> <branch2>",
    ],
    options: &[
        Opt::new(Id::WriteTree, "", "write-tree", "do a real merge instead of a trivial merge").mode(),
        Opt::new(Id::TrivialMerge, "", "trivial-merge", "do a trivial merge only").mode(),
        Opt::new(Id::Messages, "", "messages", "also show informational/conflict messages"),
        Opt::new(Id::Quiet, "", "quiet", "suppress all output; only exit status wanted").no_negation(),
        Opt::new(Id::Z, "z", "", "separate paths with the NUL character"),
        Opt::new(Id::NameOnly, "", "name-only", "list filenames without modes/oids/stages").no_negation(),
        Opt::new(Id::AllowUnrelatedHistories, "", "allow-unrelated-histories", "allow merging unrelated histories")
            .no_negation(),
        Opt::new(Id::Stdin, "", "stdin", "perform multiple merges, one per line of input").no_negation(),
        Opt::new(Id::MergeBase, "", "merge-base", "specify a merge-base for the merge").takes("tree-ish"),
        Opt::new(Id::StrategyOption, "X", "strategy-option", "option for selected merge strategy").takes("option=value"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: true, keep_unknown: false },
};

const COMPLETION_OPTIONS: &[&str] = &[
    "--write-tree",
    "--trivial-merge",
    "--messages",
    "--quiet",
    "--name-only",
    "--allow-unrelated-histories",
    "--stdin",
    "--merge-base=",
    "--strategy-option=",
    "--no-messages",
    "--",
    "--no-merge-base",
    "--no-strategy-option",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum ModeKind {
    Unknown,
    Trivial,
    Real,
}

struct Options {
    mode: ModeKind,
    allow_unrelated_histories: bool,
    show_messages: i32,
    name_only: bool,
    use_stdin: bool,
    line_termination: u8,
    quiet: bool,
    merge_base: Option<Vec<u8>>,
    strategy_options: Vec<Vec<u8>>,
    merge: xgit_core::merge_ort::Options,
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    if arguments.len() == 1 {
        let word = arguments[0].as_bytes();
        if word == b"--git-completion-helper" || word == b"--git-completion-helper-all" {
            let text: String = COMPLETION_OPTIONS.join(" ");
            context.write(text.as_bytes())?;
            context.write(b"\n")?;
            return Ok(0);
        }
    }
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut options = Options {
        mode: ModeKind::Unknown,
        allow_unrelated_histories: false,
        show_messages: -1,
        name_only: false,
        use_stdin: false,
        line_termination: b'\n',
        quiet: false,
        merge_base: None,
        strategy_options: Vec::new(),
        merge: xgit_core::merge_ort::Options::default(),
    };
    let mut other_options_seen = false;
    for event in &parsed.events {
        let value = event.value.as_deref().map(|text| text.as_bytes());
        match event.id {
            Id::WriteTree => {
                options.mode = ModeKind::Real;
                other_options_seen = true;
            }
            Id::TrivialMerge => {
                options.mode = ModeKind::Trivial;
            }
            Id::Messages => {
                options.show_messages = i32::from(!event.negated);
                other_options_seen = true;
            }
            Id::Quiet => {
                options.quiet = true;
                other_options_seen = true;
            }
            Id::Z => {
                options.line_termination = 0;
                other_options_seen = true;
            }
            Id::NameOnly => {
                options.name_only = true;
                other_options_seen = true;
            }
            Id::AllowUnrelatedHistories => {
                options.allow_unrelated_histories = true;
                other_options_seen = true;
            }
            Id::Stdin => {
                options.use_stdin = true;
                other_options_seen = true;
            }
            Id::MergeBase => {
                options.merge_base = if event.negated { None } else { value.map(<[u8]>::to_vec) };
                other_options_seen = true;
            }
            Id::StrategyOption => {
                if event.negated {
                    options.strategy_options.clear();
                } else if let Some(value) = value {
                    options.strategy_options.push(value.to_vec());
                }
                other_options_seen = true;
            }
        }
    }
    let dashdash_seen = arguments.iter().any(|word| {
        let bytes = word.as_bytes();
        bytes == b"--" || bytes == b"--end-of-options"
    });
    if dashdash_seen {
        other_options_seen = true;
    }
    if options.quiet && options.show_messages == -1 {
        options.show_messages = 0;
    }
    options.merge.mergeability_only = options.quiet;
    let incompatible = |first: &str, second: &str| {
        Err(Error::fatal(format!("options '{first}' and '{second}' cannot be used together")))
    };
    if options.quiet && options.show_messages > 0 {
        return incompatible("--quiet", "--messages");
    }
    if options.quiet && options.name_only {
        return incompatible("--quiet", "--name-only");
    }
    if options.quiet && options.use_stdin {
        return incompatible("--quiet", "--stdin");
    }
    if options.quiet && options.line_termination == 0 {
        return incompatible("--quiet", "-z");
    }
    if !options.strategy_options.is_empty() && options.mode == ModeKind::Trivial {
        return Err(Error::fatal("--trivial-merge is incompatible with all other options"));
    }
    for option in &options.strategy_options {
        if !options.merge.parse_strategy_option(option)? {
            let mut text = b"unknown strategy option: -X".to_vec();
            text.extend_from_slice(option);
            return Err(Error::Fatal(text));
        }
    }
    let repository = context.repository()?;
    let directory = context.directory()?.to_owned();
    let refs = Refs::open(&repository)?;
    let Context { environment, out, .. } = context;
    let environment: &Environment = environment;
    let odb = Odb::open(&repository, environment, &directory, &refs)?;
    let names = ObjectNames::new(&repository, environment, &directory, &refs, &odb);
    let prefix = repository.prefix(&directory).unwrap_or_default().as_bytes().to_vec();
    if repository.work_tree.is_none() {
        // merge-tree never touches the worktree, so bare repositories work.
    }
    let result = execute(
        &mut options,
        &mut other_options_seen,
        &parsed.arguments,
        &repository,
        environment,
        &directory,
        &odb,
        &names,
        &prefix,
        out,
    );
    let _ = refs.notices().write_to(&mut io::stderr().lock());
    result
}

#[allow(clippy::too_many_arguments)]
fn execute(
    options: &mut Options,
    other_options_seen: &mut bool,
    arguments: &[OsString],
    repository: &Repository,
    environment: &Environment,
    directory: &std::path::Path,
    odb: &Odb,
    names: &ObjectNames<'_>,
    prefix: &[u8],
    out: &mut dyn Write,
) -> Result<u8> {
    if options.use_stdin {
        if options.mode == ModeKind::Trivial {
            return Err(Error::fatal("--trivial-merge is incompatible with all other options"));
        }
        if options.merge_base.is_some() {
            return Err(Error::fatal("options '--merge-base' and '--stdin' cannot be used together"));
        }
        options.line_termination = 0;
        return run_stdin(options, repository, environment, directory, odb, names, prefix, out);
    }
    let argc = arguments.len();
    match options.mode {
        ModeKind::Unknown => {
            match argc {
                2 => options.mode = ModeKind::Real,
                3 => options.mode = ModeKind::Trivial,
                _ => return Err(SYNTAX.misuse(None)),
            }
        }
        ModeKind::Real => {
            if argc != 2 {
                return Err(SYNTAX.misuse(None));
            }
        }
        ModeKind::Trivial => {
            if argc != 3 {
                return Err(SYNTAX.misuse(None));
            }
            if *other_options_seen {
                return Err(Error::fatal("--trivial-merge is incompatible with all other options"));
            }
        }
    }
    if options.mode == ModeKind::Real {
        let merge_base = options.merge_base.clone();
        real_merge(
            options,
            merge_base.as_deref(),
            arguments[0].as_bytes(),
            arguments[1].as_bytes(),
            repository,
            environment,
            directory,
            odb,
            names,
            prefix,
            out,
        )
    } else {
        trivial_merge(
            arguments[0].as_bytes(),
            arguments[1].as_bytes(),
            arguments[2].as_bytes(),
            odb,
            names,
            out,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn run_stdin(
    options: &mut Options,
    repository: &Repository,
    environment: &Environment,
    directory: &std::path::Path,
    odb: &Odb,
    names: &ObjectNames<'_>,
    prefix: &[u8],
    out: &mut dyn Write,
) -> Result<u8> {
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = input.read_until(b'\n', &mut line).map_err(|error| {
            Error::fatal(format!("read error from stdin: {}", errno_text(&error)))
        })?;
        if read == 0 {
            break;
        }
        while line.last() == Some(&b'\n') {
            line.pop();
        }
        let mut parts: Vec<&[u8]> = line
            .split(|&byte| byte == b' ' || byte == b'\t' || byte == b'\r')
            .filter(|part| !part.is_empty())
            .collect();
        if parts.len() < 2 {
            let mut text = b"malformed input line: '".to_vec();
            text.extend_from_slice(&line);
            text.extend_from_slice(b"'.");
            return Err(Error::Fatal(text));
        }
        let (base, branch1, branch2) = if parts[1] == b"--" {
            if parts.len() != 4 {
                let mut text = b"malformed input line: '".to_vec();
                text.extend_from_slice(&line);
                text.extend_from_slice(b"'.");
                return Err(Error::Fatal(text));
            }
            (Some(parts[0]), parts[2], parts[3])
        } else if parts.len() == 2 {
            (None, parts[0], parts[1])
        } else {
            let mut text = b"malformed input line: '".to_vec();
            text.extend_from_slice(&line);
            text.extend_from_slice(b"'.");
            return Err(Error::Fatal(text));
        };
        parts.clear();
        real_merge(
            options,
            base,
            branch1,
            branch2,
            repository,
            environment,
            directory,
            odb,
            names,
            prefix,
            out,
        )?;
    }
    Ok(0)
}

#[allow(clippy::too_many_arguments)]
fn real_merge(
    options: &mut Options,
    merge_base: Option<&[u8]>,
    branch1: &[u8],
    branch2: &[u8],
    repository: &Repository,
    environment: &Environment,
    directory: &std::path::Path,
    odb: &Odb,
    names: &ObjectNames<'_>,
    prefix: &[u8],
    out: &mut dyn Write,
) -> Result<u8> {
    let output = xgit_core::merge_ort::merge_tree(
        repository,
        environment,
        directory,
        odb,
        names,
        &mut options.merge,
        merge_base,
        branch1,
        branch2,
        options.allow_unrelated_histories,
    )?;
    let show_messages = if options.show_messages == -1 { !output.clean } else { options.show_messages > 0 };
    let mut buf = Vec::new();
    if options.use_stdin {
        buf.extend_from_slice(format!("{}\0", u8::from(output.clean)).as_bytes());
    }
    if !options.quiet {
        if let Some(tree) = output.tree {
            buf.extend_from_slice(tree.to_string().as_bytes());
            buf.push(options.line_termination);
        }
        if !output.clean {
            let mut last: Option<&[u8]> = None;
            for conflict in &output.conflicted_files {
                if options.name_only && last == Some(conflict.path.as_slice()) {
                    continue;
                }
                if !options.name_only {
                    buf.extend_from_slice(format!("{:06o} ", conflict.mode.bits()).as_bytes());
                    buf.extend_from_slice(conflict.oid.to_string().as_bytes());
                    buf.extend_from_slice(format!(" {}\t", conflict.stage).as_bytes());
                }
                write_name_quoted_relative(
                    &conflict.path,
                    prefix,
                    repository.config.flag("core.quotepath")?.unwrap_or(true),
                    &mut buf,
                    options.line_termination,
                );
                last = Some(conflict.path.as_slice());
            }
        }
        if show_messages {
            buf.push(options.line_termination);
            xgit_core::merge_ort::display_messages(
                &output,
                options.line_termination == 0,
                &mut buf,
            );
        }
        if options.use_stdin {
            buf.push(options.line_termination);
        }
        out.write_all(&buf).map_err(|error| crate::context::write_error(&error))?;
    }
    if options.use_stdin || output.clean {
        Ok(0)
    } else {
        Ok(1)
    }
}

fn write_name_quoted_relative(
    path: &[u8],
    prefix: &[u8],
    quote_path: bool,
    out: &mut Vec<u8>,
    terminator: u8,
) {
    let relative = if !prefix.is_empty() && path.starts_with(prefix) { &path[prefix.len()..] } else { path };
    if terminator != 0 {
        xgit_core::quote::quote_c_style(relative, quote_path, out);
    } else {
        out.extend_from_slice(relative);
    }
    out.push(terminator);
}

#[derive(Clone)]
struct TrivEntry {
    name: Vec<u8>,
    mode: Mode,
    oid: Oid,
}

struct MergeListEntry {
    stage: u8,
    mode: Mode,
    oid: Oid,
    path: Vec<u8>,
    link: Option<Box<MergeListEntry>>,
}

fn read_level(odb: &Odb, tree_oid: Option<Oid>) -> Result<Vec<TrivEntry>> {
    let Some(oid) = tree_oid else { return Ok(Vec::new()) };
    let Some((root, object)) = odb.read_peeled(&oid, ObjectKind::Tree)? else {
        return Err(Error::fatal(format!("unable to read tree ({oid})")));
    };
    if object.kind != ObjectKind::Tree {
        return Err(Error::fatal(format!("unable to read tree ({oid})")));
    }
    let mut entries = Vec::new();
    for entry in tree::entries(&object.data, root.kind()) {
        let entry = entry?;
        entries.push(TrivEntry { name: entry.name.to_vec(), mode: entry.mode, oid: entry.oid });
    }
    Ok(entries)
}

fn raw_cmp(a: &[u8], b: &[u8]) -> Ordering {
    a.cmp(b)
}

enum MatchState {
    Equal,
    KeepLooking,
    Impossible,
}

fn check_entry_match(first: &[u8], candidate: &[u8]) -> MatchState {
    match raw_cmp(first, candidate) {
        Ordering::Equal => MatchState::Equal,
        Ordering::Less => {
            if first.len() < candidate.len()
                && candidate.starts_with(first)
                && candidate[first.len()] < b'/'
            {
                MatchState::KeepLooking
            } else {
                MatchState::Impossible
            }
        }
        Ordering::Greater => MatchState::KeepLooking,
    }
}

struct LevelCursor {
    entries: Vec<TrivEntry>,
    processed: Vec<bool>,
    cursor: usize,
}

impl LevelCursor {
    fn new(entries: Vec<TrivEntry>) -> Self {
        let processed = vec![false; entries.len()];
        Self { entries, processed, cursor: 0 }
    }

    fn advance_cursor(&mut self) {
        while self.cursor < self.entries.len() && self.processed[self.cursor] {
            self.cursor += 1;
        }
    }

    fn front_index(&mut self) -> Option<usize> {
        self.advance_cursor();
        (self.cursor < self.entries.len()).then_some(self.cursor)
    }

    fn front(&mut self) -> Option<&TrivEntry> {
        let index = self.front_index()?;
        Some(&self.entries[index])
    }

    fn extract_for(&mut self, first: &[u8]) -> Option<(usize, TrivEntry)> {
        self.advance_cursor();
        let mut index = self.cursor;
        while index < self.entries.len() {
            if self.processed[index] {
                index += 1;
                continue;
            }
            match check_entry_match(first, &self.entries[index].name) {
                MatchState::Equal => return Some((index, self.entries[index].clone())),
                MatchState::Impossible => return None,
                MatchState::KeepLooking => index += 1,
            }
        }
        None
    }

    fn consume(&mut self, index: usize) {
        self.processed[index] = true;
        self.advance_cursor();
    }
}

struct TrivialState<'a> {
    odb: &'a Odb,
    result: Vec<MergeListEntry>,
}

fn trivial_merge(
    base: &[u8],
    branch1: &[u8],
    branch2: &[u8],
    odb: &Odb,
    names: &ObjectNames<'_>,
    out: &mut dyn Write,
) -> Result<u8> {
    let mut oids = [Oid::null(odb.hash()); 3];
    for (index, rev) in [base, branch1, branch2].into_iter().enumerate() {
        let oid = match names.resolve(rev, &NameOptions { hint: Hint::Any, ..NameOptions::default() })? {
            Answer::Found(named) => named.oid,
            _ => {
                let mut text = b"unknown rev ".to_vec();
                text.extend_from_slice(rev);
                return Err(Error::Fatal(text));
            }
        };
        let Some((tree_oid, _)) = odb.read_peeled(&oid, ObjectKind::Tree)? else {
            return Err(Error::fatal(format!("unable to read tree ({oid})")));
        };
        oids[index] = tree_oid;
    }
    let mut state = TrivialState { odb, result: Vec::new() };
    let prefix = Vec::new();
    trivial_merge_trees(&mut state, [Some(oids[0]), Some(oids[1]), Some(oids[2])], &prefix)?;
    show_result(&state, out)?;
    Ok(0)
}

fn trivial_merge_trees(state: &mut TrivialState<'_>, trees: [Option<Oid>; 3], prefix: &[u8]) -> Result<()> {
    let mut cursors = [
        LevelCursor::new(read_level(state.odb, trees[0])?),
        LevelCursor::new(read_level(state.odb, trees[1])?),
        LevelCursor::new(read_level(state.odb, trees[2])?),
    ];
    loop {
        let mut first: Option<Vec<u8>> = None;
        for cursor in &mut cursors {
            if let Some(entry) = cursor.front() {
                match &first {
                    None => first = Some(entry.name.clone()),
                    Some(current) => {
                        if raw_cmp(&entry.name, current) == Ordering::Less {
                            first = Some(entry.name.clone());
                        }
                    }
                }
            }
        }
        let Some(first) = first else { break };
        let mut entries: [Option<TrivEntry>; 3] = [None, None, None];
        let mut indices: [Option<usize>; 3] = [None, None, None];
        for (side, cursor) in cursors.iter_mut().enumerate() {
            if let Some((index, entry)) = cursor.extract_for(&first) {
                entries[side] = Some(entry);
                indices[side] = Some(index);
            }
        }
        for (side, cursor) in cursors.iter_mut().enumerate() {
            if let Some(index) = indices[side] {
                cursor.consume(index);
            }
        }
        threeway_callback(state, &entries, prefix)?;
    }
    Ok(())
}

fn entries_same(a: &Option<TrivEntry>, b: &Option<TrivEntry>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.mode == b.mode && a.oid == b.oid,
        _ => false,
    }
}

fn both_empty(a: &Option<TrivEntry>, b: &Option<TrivEntry>) -> bool {
    a.is_none() && b.is_none()
}

fn full_path(prefix: &[u8], name: &[u8]) -> Vec<u8> {
    let mut path = prefix.to_vec();
    path.extend_from_slice(name);
    path
}

fn threeway_callback(
    state: &mut TrivialState<'_>,
    entries: &[Option<TrivEntry>; 3],
    prefix: &[u8],
) -> Result<()> {
    if entries_same(&entries[1], &entries[2]) || both_empty(&entries[1], &entries[2]) {
        return Ok(());
    }
    if entries_same(&entries[0], &entries[1])
        && let Some(their) = &entries[2]
        && !their.mode.is_directory()
    {
        resolve(state, &entries[1], &entries[2], prefix);
        return Ok(());
    }
    if entries_same(&entries[0], &entries[2]) || both_empty(&entries[0], &entries[2]) {
        resolve(state, &None, &entries[1], prefix);
        return Ok(());
    }
    unresolved(state, entries, prefix)
}

fn resolve(
    state: &mut TrivialState<'_>,
    ours: &Option<TrivEntry>,
    result: &Option<TrivEntry>,
    prefix: &[u8],
) {
    let (Some(ours), Some(result)) = (ours, result) else { return };
    let path = full_path(prefix, &result.name);
    let mut final_entry = MergeListEntry {
        stage: 0,
        mode: result.mode,
        oid: result.oid,
        path: path.clone(),
        link: None,
    };
    final_entry.link = Some(Box::new(MergeListEntry {
        stage: 2,
        mode: ours.mode,
        oid: ours.oid,
        path,
        link: None,
    }));
    state.result.push(final_entry);
}

fn unresolved(state: &mut TrivialState<'_>, entries: &[Option<TrivEntry>; 3], prefix: &[u8]) -> Result<()> {
    let mut dirmask = 0u8;
    for (side, entry) in entries.iter().enumerate() {
        match entry {
            Some(entry) if !entry.mode.is_directory() => {}
            _ => dirmask |= 1 << side,
        }
    }
    unresolved_directory(state, entries, prefix)?;
    if dirmask == 0b111 {
        return Ok(());
    }
    let mut chain: Vec<MergeListEntry> = Vec::new();
    for side in [0usize, 1, 2] {
        let Some(entry) = &entries[side] else { continue };
        if entry.mode.is_directory() {
            continue;
        }
        let path = full_path(prefix, &entry.name);
        let node = MergeListEntry { stage: (side + 1) as u8, mode: entry.mode, oid: entry.oid, path, link: None };
        chain.push(node);
    }
    let mut iter = chain.into_iter().rev();
    let mut head = match iter.next() {
        Some(node) => node,
        None => return Ok(()),
    };
    for mut node in iter {
        node.link = Some(Box::new(head));
        head = node;
    }
    state.result.push(head);
    Ok(())
}

fn unresolved_directory(
    state: &mut TrivialState<'_>,
    entries: &[Option<TrivEntry>; 3],
    prefix: &[u8],
) -> Result<()> {
    let Some(dir) = entries.iter().flatten().find(|entry| entry.mode.is_directory()) else {
        return Ok(());
    };
    let mut child_prefix = full_path(prefix, &dir.name);
    child_prefix.push(b'/');
    let mut trees: [Option<Oid>; 3] = [None, None, None];
    for (side, entry) in entries.iter().enumerate() {
        if let Some(entry) = entry
            && entry.mode.is_directory()
        {
            trees[side] = Some(entry.oid);
        }
    }
    trivial_merge_trees(state, trees, &child_prefix)
}

fn read_blob(odb: &Odb, oid: &Oid) -> Result<Option<Vec<u8>>> {
    let Some(object) = odb.read(oid)? else { return Ok(None) };
    if object.kind != ObjectKind::Blob {
        return Ok(None);
    }
    Ok(Some(object.data))
}

fn merge_blobs(
    odb: &Odb,
    path: &[u8],
    base: Option<Oid>,
    our: Option<Oid>,
    their: Option<Oid>,
) -> Result<Option<Vec<u8>>> {
    if our.is_none() || their.is_none() {
        if base.is_some() {
            return Ok(None);
        }
        let oid = our.or(their);
        return match oid {
            Some(oid) => read_blob(odb, &oid),
            None => Ok(None),
        };
    }
    let our_oid = our.unwrap_or_else(|| Oid::null(odb.hash()));
    let their_oid = their.unwrap_or_else(|| Oid::null(odb.hash()));
    let ours_data = read_blob(odb, &our_oid)?.unwrap_or_default();
    let theirs_data = read_blob(odb, &their_oid)?.unwrap_or_default();
    let base_data = match base {
        Some(oid) => read_blob(odb, &oid)?.unwrap_or_default(),
        None => Vec::new(),
    };
    let binary = |data: &[u8]| xdiff::is_binary(data) || data.len() > xmerge::MAX_XDIFF_SIZE;
    if binary(&ours_data) || binary(&theirs_data) || binary(&base_data) {
        let mut line = b"warning: Cannot merge binary files: ".to_vec();
        line.extend_from_slice(path);
        line.extend_from_slice(b" (.our vs. .their)\n");
        let _ = io::stderr().write_all(&line);
        return Ok(Some(ours_data));
    }
    let params = xmerge::MergeParams {
        flags: 0,
        level: xmerge::Level::Zealous,
        style: xmerge::ConflictStyle::Merge,
        favor: xmerge::Favor::None,
        marker_size: 0,
        ancestor: b"",
        file1: b".our",
        file2: b".their",
    };
    let merged = xmerge::merge(&base_data, &ours_data, &theirs_data, &params);
    Ok(Some(merged.data))
}

fn explanation(entry: &MergeListEntry) -> &'static str {
    match entry.stage {
        0 => "merged",
        3 => "added in remote",
        2 => {
            if entry.link.is_some() {
                "added in both"
            } else {
                "added in local"
            }
        }
        _ => match &entry.link {
            None => "removed in both",
            Some(next) if next.link.is_some() => "changed in both",
            Some(next) if next.stage == 3 => "removed in local",
            _ => "removed in remote",
        },
    }
}

fn origin(entry: &MergeListEntry) -> Option<Oid> {
    let mut current = Some(entry);
    while let Some(node) = current {
        if node.stage == 2 {
            return Some(node.oid);
        }
        current = node.link.as_deref();
    }
    None
}

fn result_content(state: &TrivialState<'_>, entry: &MergeListEntry) -> Result<Option<Vec<u8>>> {
    if entry.stage == 0 {
        return read_blob(state.odb, &entry.oid);
    }
    let mut current = Some(entry);
    let mut base = None;
    if entry.stage == 1 {
        base = Some(entry.oid);
        current = entry.link.as_deref();
    }
    let mut our = None;
    if let Some(node) = current
        && node.stage == 2
    {
        our = Some(node.oid);
        current = node.link.as_deref();
    }
    let their = current.map(|node| node.oid);
    merge_blobs(state.odb, &entry.path, base, our, their)
}

fn show_result(state: &TrivialState<'_>, out: &mut dyn Write) -> Result<()> {
    let mut buf = Vec::new();
    for entry in &state.result {
        buf.extend_from_slice(explanation(entry).as_bytes());
        buf.push(b'\n');
        let mut node = Some(entry);
        while let Some(current) = node {
            let desc = match current.stage {
                0 => "result",
                1 => "base",
                2 => "our",
                _ => "their",
            };
            buf.extend_from_slice(format!("  {desc:<6} {:o} {} ", current.mode.bits(), current.oid).as_bytes());
            buf.extend_from_slice(&current.path);
            buf.push(b'\n');
            node = current.link.as_deref();
        }
        let src = origin(entry);
        let src_data = match src {
            Some(oid) => read_blob(state.odb, &oid)?.unwrap_or_default(),
            None => Vec::new(),
        };
        let dst_data = result_content(state, entry)?.unwrap_or_default();
        let emit = EmitOptions {
            ctxlen: 3,
            interhunkctxlen: 0,
            funcnames: false,
            funccontext: false,
            find_func: None,
        };
        let hunks = xdiff::diff(&src_data, &dst_data, 0, &emit);
        for hunk in &hunks {
            buf.extend_from_slice(b"@@ -");
            buf.extend_from_slice(hunk.old_start.to_string().as_bytes());
            if hunk.old_count != 1 {
                buf.extend_from_slice(format!(",{}", hunk.old_count).as_bytes());
            }
            buf.extend_from_slice(b" +");
            buf.extend_from_slice(hunk.new_start.to_string().as_bytes());
            if hunk.new_count != 1 {
                buf.extend_from_slice(format!(",{}", hunk.new_count).as_bytes());
            }
            buf.extend_from_slice(b" @@\n");
            for line in &hunk.lines {
                let prefix = match line.kind {
                    LineKind::Context => b' ',
                    LineKind::Delete => b'-',
                    LineKind::Insert => b'+',
                };
                buf.push(prefix);
                buf.extend_from_slice(&line.text);
            }
        }
    }
    out.write_all(&buf).map_err(|error| crate::context::write_error(&error))?;
    Ok(())
}
