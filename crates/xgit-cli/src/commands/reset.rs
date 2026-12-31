//! `git reset`: move HEAD, and reset the index and worktree.
//!
//! Ported from upstream `builtin/reset.c` and `reset.c`.

use std::ffi::{OsStr, OsString};
use std::io::{self, Read as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::Path;

use xgit_core::config;
use xgit_core::convert::Precompose;
use xgit_core::error::message;
use xgit_core::index::{FullIndex, Index, Stage, Worktree, WritePolicy};
use xgit_core::lockfile::Lock;
use xgit_core::object::ObjectKind;
use xgit_core::object_name::{Answer, Hint, ObjectNames, Options as NameOptions};
use xgit_core::odb::Odb;
use xgit_core::oid::Oid;
use xgit_core::pathspec::{Global, Magic, ParseFlags, ParseOptions, Pathspec};
use xgit_core::quote;
use xgit_core::refs::{Refs, Resolution};
use xgit_core::repository::Repository;
use xgit_core::reset::{self, Mode};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{self, Event, Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Quiet,
    NoRefresh,
    Mixed,
    Soft,
    Hard,
    Merge,
    Keep,
    RecurseSubmodules,
    Patch,
    AutoAdvance,
    Unified,
    InterHunkContext,
    IntentToAdd,
    PathspecFromFile,
    PathspecFileNul,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git reset [--mixed | --soft | --hard | --merge | --keep] [-q] [<commit>]",
        "git reset [-q] [<tree-ish>] [--] <pathspec>...",
        "git reset [-q] [--pathspec-from-file [--pathspec-file-nul]] [<tree-ish>]",
        "git reset --patch [<tree-ish>] [--] [<pathspec>...]",
    ],
    options: &[
        Opt::new(Id::Quiet, "q", "quiet", "be quiet, only report errors"),
        Opt::new(
            Id::NoRefresh,
            "",
            "no-refresh",
            "skip refreshing the index after reset",
        ),
        Opt::new(Id::Mixed, "", "mixed", "reset HEAD and index").mode(),
        Opt::new(Id::Soft, "", "soft", "reset only HEAD").mode(),
        Opt::new(Id::Hard, "", "hard", "reset HEAD, index and working tree").mode(),
        Opt::new(Id::Merge, "", "merge", "reset HEAD, index and working tree").mode(),
        Opt::new(Id::Keep, "", "keep", "reset HEAD but keep local changes").mode(),
        Opt::new(
            Id::RecurseSubmodules,
            "",
            "recurse-submodules",
            "control recursive updating of submodules",
        )
        .may_take("reset"),
        Opt::new(Id::Patch, "p", "patch", "select hunks interactively"),
        Opt::new(
            Id::AutoAdvance,
            "",
            "auto-advance",
            "auto advance to the next file when selecting hunks interactively",
        ),
        Opt::new(
            Id::Unified,
            "U",
            "unified",
            "generate diffs with <n> lines context",
        )
        .takes("n")
        .no_negation(),
        Opt::new(
            Id::InterHunkContext,
            "",
            "inter-hunk-context",
            "show context between diff hunks up to the specified number of lines",
        )
        .takes("n")
        .no_negation(),
        Opt::new(
            Id::IntentToAdd,
            "N",
            "intent-to-add",
            "record only the fact that removed paths will be added later",
        ),
        Opt::new(
            Id::PathspecFromFile,
            "",
            "pathspec-from-file",
            "read pathspec from file",
        )
        .takes("file"),
        Opt::new(
            Id::PathspecFileNul,
            "",
            "pathspec-file-nul",
            "with --pathspec-from-file, pathspec elements are separated with NUL character",
        ),
    ],
    rules: Rules { keep_dashdash: true, stop_at_non_option: false, keep_unknown: false },
};

struct Options {
    mode: Option<Mode>,
    quiet: bool,
    no_refresh: bool,
    recurse_submodules: Option<bool>,
    patch: bool,
    auto_advance: bool,
    context: i32,
    interhunkcontext: i32,
    intent_to_add: bool,
    pathspec_from_file: Option<Vec<u8>>,
    pathspec_file_nul: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            mode: None,
            quiet: false,
            no_refresh: false,
            recurse_submodules: None,
            patch: false,
            auto_advance: true,
            context: -1,
            interhunkcontext: -1,
            intent_to_add: false,
            pathspec_from_file: None,
            pathspec_file_nul: false,
        }
    }
}

impl Options {
    fn apply(&mut self, event: &Event<Id>) -> Result<()> {
        let on = !event.negated;
        match event.id {
            Id::Quiet => self.quiet = on,
            Id::NoRefresh => self.no_refresh = on,
            Id::Mixed => self.mode = Some(Mode::Mixed),
            Id::Soft => self.mode = Some(Mode::Soft),
            Id::Hard => self.mode = Some(Mode::Hard),
            Id::Merge => self.mode = Some(Mode::Merge),
            Id::Keep => self.mode = Some(Mode::Keep),
            Id::RecurseSubmodules => {
                if event.negated {
                    self.recurse_submodules = Some(false);
                } else if let Some(value) = &event.value {
                    match config::parse_bool(value.as_bytes()) {
                        Some(enabled) => self.recurse_submodules = Some(enabled),
                        None => {
                            return Err(Error::fatal(message([
                                &"bad recurse-submodules argument: " as _,
                                &value.as_bytes() as _,
                            ])));
                        }
                    }
                } else {
                    self.recurse_submodules = Some(true);
                }
            }
            Id::Patch => self.patch = on,
            Id::AutoAdvance => self.auto_advance = on,
            Id::Unified => {
                self.context = options::small_integer("option `unified'", event.value.as_deref())?;
            }
            Id::InterHunkContext => {
                self.interhunkcontext =
                    options::small_integer("option `inter-hunk-context'", event.value.as_deref())?;
            }
            Id::IntentToAdd => self.intent_to_add = on,
            Id::PathspecFromFile => {
                self.pathspec_from_file =
                    event.value.as_ref().map(|value| value.as_bytes().to_vec());
            }
            Id::PathspecFileNul => self.pathspec_file_nul = on,
        }
        Ok(())
    }
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut options = Options::default();
    for event in &parsed.events {
        options.apply(event)?;
    }
    let repository = context.repository()?;
    let precompose = Precompose::from_config(&repository.config)?;
    let mut options = options;
    options.pathspec_from_file = options.pathspec_from_file.map(|path| precompose.bytes(&path));
    let arguments = precompose.arguments(&parsed.arguments);
    let refs = Refs::open(&repository)?;
    let original_directory = context.directory()?.to_owned();
    let odb = Odb::open(&repository, &context.environment, &original_directory, &refs)?;
    let result = execute(
        context,
        &repository,
        &refs,
        &odb,
        &original_directory,
        &arguments,
        options,
    );
    let _ = odb.notices().write_to(&mut io::stderr().lock());
    result
}

#[allow(clippy::too_many_arguments)]
fn execute(
    context: &mut Context<'_>,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    original_directory: &Path,
    arguments: &[OsString],
    options: Options,
) -> Result<u8> {
    let precompose = Precompose::from_config(&repository.config)?;
    let prefix = precompose.bytes(context.follow_setup(repository)?.as_bytes());
    let work_tree = repository.work_tree.as_deref().map(|path| precompose.path(path));
    let working_directory = context.directory()?.to_owned();
    let names = ObjectNames::new(repository, &context.environment, original_directory, refs, odb);
    let (rev, path_arguments) = parse_args(repository, &names, &prefix, arguments)?;
    let parse_options = ParseOptions {
        flags: ParseFlags { prefer_full: true, ..ParseFlags::default() },
        globals: Global::from_environment(&context.environment)?,
        prefix: (!prefix.is_empty()).then_some(prefix.as_slice()),
        work_tree: work_tree.as_deref(),
        git_dir: Some(&repository.git_dir),
    };
    let byte_arguments: Vec<&[u8]> = path_arguments.iter().map(|word| word.as_bytes()).collect();
    let mut pathspec = Pathspec::parse(&parse_options, Magic::NONE, &byte_arguments)?;
    if let Some(file) = &options.pathspec_from_file {
        if options.patch {
            return Err(Error::fatal(
                "options '--pathspec-from-file' and '--patch' cannot be used together",
            ));
        }
        if !pathspec.items.is_empty() {
            return Err(Error::fatal(
                "'--pathspec-from-file' and pathspec arguments cannot be used together",
            ));
        }
        let from_file = parse_pathspec_file(file, options.pathspec_file_nul, &prefix)?;
        let args: Vec<&[u8]> = from_file.iter().map(Vec::as_slice).collect();
        pathspec = Pathspec::parse(&parse_options, Magic::NONE, &args)?;
    } else if options.pathspec_file_nul {
        return Err(Error::fatal(
            "the option '--pathspec-file-nul' requires '--pathspec-from-file'",
        ));
    }

    let mut reference: Option<Vec<u8>> = None;
    if let Some((name, _)) = names.dwim_ref(&rev)?.into_iter().next()
        && name.starts_with(b"refs/")
    {
        reference = Some(name);
    }
    let head = match refs.resolve(b"HEAD")? {
        Resolution::Found { oid, .. } => Some(oid),
        _ => None,
    };
    let unborn = rev == b"HEAD" && head.is_none();
    let oid = if unborn {
        xgit_core::object::hash_object(odb.hash(), ObjectKind::Tree, b"")?
    } else if pathspec.items.is_empty() && !options.patch {
        resolve_commit(odb, &names, &rev)?
    } else {
        resolve_tree(odb, &names, &rev)?
    };

    if options.context < -1 {
        return Err(Error::fatal("'--unified' cannot be negative"));
    }
    if options.interhunkcontext < -1 {
        return Err(Error::fatal("'--inter-hunk-context' cannot be negative"));
    }

    if options.patch {
        if options.mode.is_some() {
            return Err(Error::fatal(
                "options '--patch' and '--{hard,mixed,soft}' cannot be used together",
            ));
        }
        xgit_core::trace2::command_mode(b"patch-interactive");
        let mut input = io::stdin().lock();
        let mut err = io::stderr().lock();
        let result = xgit_core::interactive::run_reset_p(
            &context.environment,
            repository,
            odb,
            &working_directory,
            &prefix,
            &rev,
            &oid,
            &pathspec,
            xgit_core::interactive::Options {
                context: options.context,
                interhunkcontext: options.interhunkcontext,
                auto_advance: options.auto_advance,
            },
            &mut input,
            context.out,
            &mut err,
        );
        let _ = odb.notices().write_to(&mut err);
        let _ = context.out.flush();
        return result;
    }
    if options.context != -1 {
        return Err(Error::fatal("the option '--unified' requires '--patch'"));
    }
    if options.interhunkcontext != -1 {
        return Err(Error::fatal("the option '--inter-hunk-context' requires '--patch'"));
    }
    if !options.auto_advance {
        return Err(Error::fatal("the option '--no-auto-advance' requires '--patch'"));
    }

    let reset_type = options.mode.unwrap_or(Mode::Mixed);
    let has_paths = !pathspec.items.is_empty();
    if has_paths {
        if options.mode == Some(Mode::Mixed) {
            odb.notices()
                .warning("--mixed with paths is deprecated; use 'git reset -- <paths>' instead.");
        } else if options.mode.is_some() {
            return Err(Error::fatal(format!(
                "Cannot do {} reset with paths.",
                reset_type.name()
            )));
        }
    }
    xgit_core::trace2::command_mode(if has_paths { b"path" } else { reset_type.name().as_bytes() });

    if reset_type != Mode::Soft && (reset_type != Mode::Mixed || repository.work_tree.is_some()) {
        context.enter_work_tree(repository)?;
    }
    if reset_type == Mode::Mixed && is_bare_repository(repository)? {
        return Err(Error::fatal(format!(
            "{} reset is not allowed in a bare repository",
            reset_type.name()
        )));
    }
    if options.intent_to_add && reset_type != Mode::Mixed {
        return Err(Error::fatal("the option '-N' requires '--mixed'"));
    }

    let index_path = Index::path(repository, &context.environment, &working_directory);
    let mut index = Index::read_with_sparsity(
        repository,
        &context.environment,
        odb,
        &index_path,
        FullIndex::NotRequired,
    )?;
    if matches!(reset_type, Mode::Soft | Mode::Keep) {
        let unmerged = index.entries().iter().any(|entry| entry.stage != Stage::Merged);
        if reset::is_merge(repository) || unmerged {
            return Err(Error::fatal(format!(
                "Cannot do a {} reset in the middle of a merge.",
                reset_type.name()
            )));
        }
    }

    if !has_paths {
        let mut err = io::stderr().lock();
        xgit_core::autostash::save_merge_autostash(
            repository,
            &context.environment,
            refs,
            odb,
            &working_directory,
            context.out,
            &mut err,
        )?;
    }
    if reset_type != Mode::Soft {
        let prefix_os = OsString::from_vec(prefix.clone());
        let policy = WritePolicy::load(repository, &context.environment, &prefix_os, odb.notices())?;
        let lock = Lock::acquire(&index_path, policy.lock_options())?;
        policy.prepare(&mut index)?;
        if reset_type != Mode::Mixed {
            policy.mark_worktree_updated();
        }
        if reset_type == Mode::Mixed {
            reset::update_index_from_tree(
                repository,
                &context.environment,
                odb,
                &mut index,
                &oid,
                &pathspec,
                options.intent_to_add,
            )?;
            index.mark_skip_worktree_updated();
            if !options.no_refresh && repository.work_tree.is_some() {
                let started = std::time::Instant::now();
                let mut out = Vec::new();
                reset::refresh_after_mixed(
                    repository,
                    &context.environment,
                    odb,
                    &mut index,
                    options.quiet,
                    &mut out,
                    Some(started),
                )?;
                context.write(&out)?;
            }
        } else {
            let recurse = match options.recurse_submodules {
                Some(value) => value,
                None => repository.config.flag("submodule.recurse")?.unwrap_or(false),
            };
            let result = reset::reset_index(
                repository,
                &context.environment,
                odb,
                refs,
                &mut index,
                reference.as_deref(),
                &oid,
                reset_type,
                options.quiet,
                recurse,
            );
            let failed = match result {
                Ok(()) => None,
                Err(error @ Error::Unsupported(_)) => return Err(error),
                Err(error) => {
                    if let Error::Failed { message: text, .. } | Error::Fatal(text) = &error {
                        odb.notices().error(text.clone());
                    }
                    Some(())
                }
            };
            if reset_type == Mode::Keep && failed.is_none() {
                if let Err(error) = reset::reset_index(
                    repository,
                    &context.environment,
                    odb,
                    refs,
                    &mut index,
                    reference.as_deref(),
                    &oid,
                    Mode::Mixed,
                    options.quiet,
                    recurse,
                ) {
                    if matches!(error, Error::Unsupported(_)) {
                        return Err(error);
                    }
                    if let Error::Failed { message: text, .. } | Error::Fatal(text) = &error {
                        odb.notices().error(text.clone());
                    }
                    return Err(Error::fatal(message([
                        &"Could not reset index file to revision '" as _,
                        &rev as _,
                        &"'." as _,
                    ])));
                }
            } else if failed.is_some() {
                return Err(Error::fatal(message([
                    &"Could not reset index file to revision '" as _,
                    &rev as _,
                    &"'." as _,
                ])));
            }
        }
        let worktree = Worktree::open(repository, &context.environment, odb)?;
        index.write(lock, &policy, &worktree, odb.notices(), reset::index_write_failed)?;
    }

    let mut update_ref_status = Ok(());
    if !has_paths && !unborn {
        update_ref_status = reset::reset_refs(repository, &context.environment, odb, refs, &rev, &oid);
        if reset_type == Mode::Hard && update_ref_status.is_ok() && !options.quiet {
            let mut out = Vec::new();
            reset::print_new_head_line(repository, &context.environment, odb, refs, &oid, &mut out)?;
            context.write(&out)?;
        }
    }
    if !has_paths {
        reset::remove_branch_state(
            repository,
            &context.environment,
            odb,
            refs,
            reset::BranchStateOptions::default(),
        )?;
    }
    update_ref_status?;
    Ok(0)
}

fn is_bare_repository(repository: &Repository) -> Result<bool> {
    Ok(repository.config.flag("core.bare")?.unwrap_or(false) && repository.work_tree.is_none())
}

fn resolve_commit(odb: &Odb, names: &ObjectNames<'_>, rev: &[u8]) -> Result<Oid> {
    let answer = names.resolve(rev, &NameOptions { hint: Hint::Committish, ..NameOptions::default() })?;
    let Answer::Found(named) = answer else {
        return Err(Error::fatal(message([
            &"Failed to resolve '" as _,
            &rev as _,
            &"' as a valid revision." as _,
        ])));
    };
    let Some((peeled, object)) = odb.peel_tags(&named.oid)? else {
        return Err(could_not_parse(rev));
    };
    if object.kind != ObjectKind::Commit {
        odb.notices()
            .error(format!("object {} is a {}, not a commit", named.oid, object.kind.name()));
        return Err(could_not_parse(rev));
    }
    if odb.commit(&peeled)?.is_none() {
        return Err(could_not_parse(rev));
    }
    Ok(peeled)
}

fn resolve_tree(odb: &Odb, names: &ObjectNames<'_>, rev: &[u8]) -> Result<Oid> {
    let answer = names.resolve(rev, &NameOptions { hint: Hint::Treeish, ..NameOptions::default() })?;
    let Answer::Found(named) = answer else {
        return Err(Error::fatal(message([
            &"Failed to resolve '" as _,
            &rev as _,
            &"' as a valid tree." as _,
        ])));
    };
    match reset::tree_of(odb, &named.oid)? {
        Some(tree) => Ok(tree),
        None => Err(could_not_parse(rev)),
    }
}

fn could_not_parse(rev: &[u8]) -> Error {
    Error::fatal(message([&"Could not parse object '" as _, &rev as _, &"'." as _]))
}

fn resolves(names: &ObjectNames<'_>, argument: &[u8], hint: Hint) -> Result<bool> {
    match names.resolve(argument, &NameOptions { hint, ..NameOptions::default() }) {
        Ok(Answer::Found(_)) => Ok(true),
        Ok(_) => Ok(false),
        Err(error @ Error::Unsupported(_)) => Err(error),
        Err(_) => Ok(false),
    }
}

fn parse_args<'a>(
    repository: &Repository,
    names: &ObjectNames<'_>,
    prefix: &[u8],
    arguments: &'a [OsString],
) -> Result<(Vec<u8>, &'a [OsString])> {
    let mut rev = b"HEAD".to_vec();
    let mut at = 0usize;
    if let Some(first) = arguments.first() {
        let bytes = first.as_bytes();
        if bytes == b"--" {
            at = 1;
        } else if arguments.get(1).is_some_and(|second| second.as_bytes() == b"--") {
            rev = bytes.to_vec();
            at = 2;
        } else {
            let single = arguments.len() == 1;
            let looks_like = if single {
                resolves(names, bytes, Hint::Committish)?
            } else {
                resolves(names, bytes, Hint::Treeish)?
            };
            if looks_like {
                verify_non_filename(repository, prefix, bytes)?;
                rev = bytes.to_vec();
                at = 1;
            } else {
                verify_filename(repository, names, prefix, bytes, true)?;
            }
        }
    }
    if rev == b"@" {
        rev = b"HEAD".to_vec();
    }
    Ok((rev, &arguments[at..]))
}

fn looks_like_pathspec(arg: &[u8]) -> bool {
    let mut escaped = false;
    for &byte in arg {
        if escaped {
            escaped = false;
        } else if matches!(byte, b'*' | b'?' | b'[' | b'\\') {
            if byte == b'\\' {
                escaped = true;
            } else {
                return true;
            }
        }
    }
    arg.starts_with(b":(")
}

fn check_filename(prefix: &[u8], arg: &[u8]) -> Result<bool> {
    let mut path = arg.to_vec();
    let mut use_prefix = true;
    if let Some(rest) = path.strip_prefix(b":/") {
        if rest.is_empty() {
            return Ok(true);
        }
        path = rest.to_vec();
        use_prefix = false;
    } else if let Some(rest) = path.strip_prefix(b":!").or_else(|| path.strip_prefix(b":^")) {
        if rest.is_empty() {
            return Ok(true);
        }
        path = rest.to_vec();
    }
    let full = if use_prefix && !prefix.is_empty() && path.first() != Some(&b'/') {
        [prefix, &path].concat()
    } else {
        path
    };
    let shown = Path::new(OsStr::from_bytes(&full));
    match std::fs::symlink_metadata(shown) {
        Ok(_) => Ok(true),
        Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
            Ok(false)
        }
        Err(error) => Err(Error::fatal(message([
            &"failed to stat '" as _,
            &full as _,
            &format!("': {}", xgit_core::error::errno_text(&error)) as _,
        ]))),
    }
}

fn verify_filename(
    repository: &Repository,
    names: &ObjectNames<'_>,
    prefix: &[u8],
    arg: &[u8],
    diagnose: bool,
) -> Result<()> {
    if arg.first() == Some(&b'-') {
        return Err(Error::fatal(message([
            &"option '" as _,
            &arg as _,
            &"' must come before non-option arguments" as _,
        ])));
    }
    if looks_like_pathspec(arg) || check_filename(prefix, arg)? {
        return Ok(());
    }
    if !diagnose {
        return Err(Error::fatal(message([
            &arg as _,
            &": no such path in the working tree.\nUse 'git <command> -- <path>...' to specify paths that do not exist locally." as _,
        ])));
    }
    let magic = arg.first() == Some(&b':') && !arg.get(1).is_some_and(u8::is_ascii_alphanumeric);
    if !magic {
        names.explain_failure(arg)?;
    }
    let _ = repository;
    Err(Error::fatal(message([
        &"ambiguous argument '" as _,
        &arg as _,
        &"': unknown revision or path not in the working tree.\nUse '--' to separate paths from revisions, like this:\n'git <command> [<revision>...] -- [<file>...]'" as _,
    ])))
}

fn verify_non_filename(repository: &Repository, prefix: &[u8], arg: &[u8]) -> Result<()> {
    if repository.work_tree.is_none() {
        return Ok(());
    }
    if arg.first() == Some(&b'-') {
        return Ok(());
    }
    if !check_filename(prefix, arg)? {
        return Ok(());
    }
    Err(Error::fatal(message([
        &"ambiguous argument '" as _,
        &arg as _,
        &"': both revision and filename\nUse '--' to separate paths from revisions, like this:\n'git <command> [<revision>...] -- [<file>...]'" as _,
    ])))
}

fn parse_pathspec_file(file: &[u8], nul: bool, prefix: &[u8]) -> Result<Vec<Vec<u8>>> {
    let data = if file == b"-" {
        let mut data = Vec::new();
        io::stdin()
            .read_to_end(&mut data)
            .map_err(|error| Error::fatal(format!("cannot read standard input: {}", xgit_core::error::errno_text(&error))))?;
        data
    } else {
        let resolved = if prefix.is_empty() || file.first() == Some(&b'/') {
            file.to_vec()
        } else {
            [prefix, file].concat()
        };
        let path = Path::new(OsStr::from_bytes(&resolved));
        std::fs::read(path).map_err(|error| Error::io("cannot open", path, &error))?
    };
    let mut items = Vec::new();
    if nul {
        let mut rest = data.as_slice();
        while !rest.is_empty() {
            let (item, tail) = match rest.iter().position(|&byte| byte == 0) {
                Some(at) => (&rest[..at], &rest[at + 1..]),
                None => (rest, &rest[rest.len()..]),
            };
            items.push(item.to_vec());
            rest = tail;
        }
        return Ok(items);
    }
    let mut rest = data.as_slice();
    while !rest.is_empty() {
        let (line, tail) = match rest.iter().position(|&byte| byte == b'\n') {
            Some(at) => (&rest[..at], &rest[at + 1..]),
            None => (rest, &rest[rest.len()..]),
        };
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.first() == Some(&b'"') {
            let Some((unquoted, _)) = quote::unquote_c_style(line) else {
                return Err(Error::fatal(message([&"line is badly quoted: " as _, &line as _])));
            };
            items.push(unquoted);
        } else {
            items.push(line.to_vec());
        }
        rest = tail;
    }
    Ok(items)
}
