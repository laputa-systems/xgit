//! `git stash`: save, inspect and restore dirty working states.
//!
//! Behavior follows upstream `builtin/stash.c`.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read as _, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use xgit_core::apply::{self, Options as ApplyOptions};
use xgit_core::entry::Checkout as EntryCheckout;
use xgit_core::environment::Environment;
use xgit_core::error::message;
use xgit_core::index::{
    AddOptions, Entry, FullIndex, Index, RefreshOptions, Settings as IndexSettings, Stage,
    WritePolicy,
};
use xgit_core::lockfile::Lock;
use xgit_core::odb::Odb;
use xgit_core::oid::Oid;
use xgit_core::attributes::{Attributes, Sources};
use xgit_core::pathspec::{AttrLookup, Global, Magic, Match, ParseFlags, ParseOptions, Pathspec};
use xgit_core::quote;
use xgit_core::refs::Refs;
use xgit_core::repository::Repository;
use xgit_core::stash::{self, apply::Options as StashApplyOptions, create, show};
use xgit_core::tree::Mode;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{self, Event, Opt, Rules, Syntax};

const STASH_USAGE: &[&str] = &[
    "git stash list [<log-options>]",
    "git stash show [-u | --include-untracked | --only-untracked] [<diff-options>] [<stash>]",
    "git stash drop [-q | --quiet] [<stash>]",
    "git stash pop [--index] [-q | --quiet] [<stash>]",
    "git stash apply [--index] [-q | --quiet] [--label-ours=<label>] [--label-theirs=<label>] [--label-base=<label>] [<stash>]",
    "git stash branch <branchname> [<stash>]",
    "git stash [push [-p | --patch] [-S | --staged] [-k | --[no-]keep-index] [-q | --quiet]\n          [-u | --include-untracked] [-a | --all] [(-m | --message) <message>]\n          [--pathspec-from-file=<file> [--pathspec-file-nul]]\n          [--] [<pathspec>...]]",
    "git stash clear",
    "git stash create [<message>]",
    "git stash store [(-m | --message) <message>] [-q | --quiet] <commit>",
    "git stash export (--print | --to-ref <ref>) [<stash>...]",
    "git stash import <commit>",
];

fn usage_text(lines: &[&str]) -> String {
    let mut out = String::new();
    for (index, line) in lines.iter().enumerate() {
        let lead = if index == 0 { "usage: " } else { "   or: " };
        for (number, part) in line.split('\n').enumerate() {
            if number == 0 {
                out.push_str(lead);
            } else {
                out.push_str("       ");
            }
            out.push_str(part);
            out.push('\n');
        }
    }
    out
}

fn main_usage_requested() -> Error {
    Error::Usage { text: usage_text(STASH_USAGE).into_bytes(), requested: true }
}

const SHOW_USAGE: &str = "git stash show [-u | --include-untracked | --only-untracked] [<diff-options>] [<stash>]";

fn show_usage_text(requested: bool, text: Option<&[u8]>) -> Error {
    let mut out = Vec::new();
    if requested {
        out.extend_from_slice(b"usage: ");
    } else {
        if let Some(text) = text {
            out.extend_from_slice(b"error: ");
            out.extend_from_slice(text);
            out.push(b'\n');
        }
        out.extend_from_slice(b"usage: ");
    }
    out.extend_from_slice(SHOW_USAGE.as_bytes());
    out.push(b'\n');
    out.extend_from_slice(
        b"\n    -u, --[no-]include-untracked\n                          include untracked files in the stash\n    --only-untracked      only show untracked files in the stash\n",
    );
    Error::Usage { text: out, requested }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PushId {
    KeepIndex,
    Staged,
    Patch,
    AutoAdvance,
    Unified,
    InterHunkContext,
    Quiet,
    IncludeUntracked,
    All,
    Message,
    PathspecFromFile,
    PathspecFileNul,
}

const PUSH_OPTIONS: &[Opt<PushId>] = &[
    Opt::new(PushId::KeepIndex, "k", "keep-index", "keep index"),
    Opt::new(PushId::Staged, "S", "staged", "stash staged changes only"),
    Opt::new(PushId::Patch, "p", "patch", "stash in patch mode"),
    Opt::new(
        PushId::AutoAdvance,
        "",
        "auto-advance",
        "auto advance to the next file when selecting hunks interactively",
    ),
    Opt::new(PushId::Unified, "U", "unified", "generate diffs with <n> lines context")
        .takes("n")
        .no_negation(),
    Opt::new(
        PushId::InterHunkContext,
        "",
        "inter-hunk-context",
        "show context between diff hunks up to the specified number of lines",
    )
    .takes("n")
    .no_negation(),
    Opt::new(PushId::Quiet, "q", "quiet", "quiet mode"),
    Opt::new(PushId::IncludeUntracked, "u", "include-untracked", "include untracked files in stash"),
    Opt::new(PushId::All, "a", "all", "include ignore files"),
    Opt::new(PushId::Message, "m", "message", "stash message").takes("message"),
    Opt::new(PushId::PathspecFromFile, "", "pathspec-from-file", "read pathspec from file").takes("file"),
    Opt::new(
        PushId::PathspecFileNul,
        "",
        "pathspec-file-nul",
        "with --pathspec-from-file, pathspec elements are separated with NUL character",
    ),
];

static PUSH_SYNTAX: Syntax<PushId> = Syntax {
    usage: &[STASH_USAGE[6]],
    options: PUSH_OPTIONS,
    rules: Rules { keep_dashdash: true, stop_at_non_option: false, keep_unknown: false },
};

static PUSH_ASSUMED_SYNTAX: Syntax<PushId> = Syntax {
    usage: STASH_USAGE,
    options: PUSH_OPTIONS,
    rules: Rules { keep_dashdash: true, stop_at_non_option: true, keep_unknown: false },
};

static SAVE_SYNTAX: Syntax<PushId> = Syntax {
    usage: &["git stash save [-p | --patch] [-S | --staged] [-k | --[no-]keep-index] [-q | --quiet]\n          [-u | --include-untracked] [-a | --all] [<message>]"],
    options: PUSH_OPTIONS,
    rules: Rules { keep_dashdash: true, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ApplyId {
    Quiet,
    Index,
    LabelOurs,
    LabelTheirs,
    LabelBase,
}

const APPLY_OPTIONS: &[Opt<ApplyId>] = &[
    Opt::new(ApplyId::Quiet, "q", "quiet", "be quiet, only report errors"),
    Opt::new(ApplyId::Index, "", "index", "attempt to recreate the index"),
    Opt::new(ApplyId::LabelOurs, "", "label-ours", "label for the upstream side in conflict markers").takes("label"),
    Opt::new(ApplyId::LabelTheirs, "", "label-theirs", "label for the stashed side in conflict markers").takes("label"),
    Opt::new(ApplyId::LabelBase, "", "label-base", "label for the base in diff3 conflict markers").takes("label"),
];

static APPLY_SYNTAX: Syntax<ApplyId> = Syntax {
    usage: &[STASH_USAGE[4]],
    options: APPLY_OPTIONS,
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

static POP_SYNTAX: Syntax<ApplyId> = Syntax {
    usage: &[STASH_USAGE[3]],
    options: APPLY_OPTIONS,
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StoreId {
    Quiet,
    Message,
}

static STORE_SYNTAX: Syntax<StoreId> = Syntax {
    usage: &[STASH_USAGE[9]],
    options: &[
        Opt::new(StoreId::Quiet, "q", "quiet", "be quiet"),
        Opt::new(StoreId::Message, "m", "message", "stash message").takes("message"),
    ],
    rules: Rules { keep_unknown: true, ..Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false } },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExportId {
    Print,
    ToRef,
}

static EXPORT_SYNTAX: Syntax<ExportId> = Syntax {
    usage: &[STASH_USAGE[10]],
    options: &[
        Opt::new(ExportId::Print, "", "print", "print the object ID instead of writing it to a ref").mode(),
        Opt::new(ExportId::ToRef, "", "to-ref", "save the data to the given ref").takes("ref"),
    ],
    rules: Rules { keep_dashdash: true, stop_at_non_option: false, keep_unknown: false },
};

static IMPORT_SYNTAX: Syntax<()> = Syntax {
    usage: &[STASH_USAGE[11]],
    options: &[],
    rules: Rules { keep_dashdash: true, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SimpleId {
    Quiet,
}

static DROP_SYNTAX: Syntax<SimpleId> = Syntax {
    usage: &[STASH_USAGE[2]],
    options: &[Opt::new(SimpleId::Quiet, "q", "quiet", "be quiet, only report errors")],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

static CLEAR_SYNTAX: Syntax<()> = Syntax {
    usage: &[STASH_USAGE[7]],
    options: &[],
    rules: Rules { stop_at_non_option: true, ..Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false } },
};

static BRANCH_SYNTAX: Syntax<()> = Syntax {
    usage: &[STASH_USAGE[5]],
    options: &[],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

static CREATE_SYNTAX: Syntax<()> = Syntax {
    usage: &[STASH_USAGE[8]],
    options: &[],
    rules: Rules { keep_dashdash: true, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    // Upstream demotes the setup requirement for a lone help word, so `git stash -h` works
    // outside a repository.
    if matches!(arguments, [word] if matches!(word.as_bytes(), b"-h" | b"--help-all")) {
        return Err(main_usage_requested());
    }
    let repository = context.repository()?;
    let original_directory = context.directory()?.to_owned();
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, &original_directory, &refs)?;
    let result = execute(context, &repository, &refs, &odb, &original_directory, arguments);
    let _ = odb.notices().write_to(&mut io::stderr().lock());
    let _ = refs.notices().write_to(&mut io::stderr().lock());
    match result {
        Err(Error::Failed { message, status }) if status == 1 => {
            Err(Error::Failed { message, status: 128 })
        }
        other => other,
    }
}

fn execute(
    context: &mut Context<'_>,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    original_directory: &Path,
    arguments: &[OsString],
) -> Result<u8> {
    let Some(first) = arguments.first() else {
        return push_stash(context, repository, refs, odb, original_directory, &[], true);
    };
    let rest = &arguments[1..];
    match first.as_bytes() {
        b"-h" | b"--help-all" => Err(main_usage_requested()),
        b"push" => push_stash(context, repository, refs, odb, original_directory, rest, false),
        b"save" => save_stash(context, repository, refs, odb, original_directory, rest),
        b"list" => list_stash(context, repository, refs, rest),
        b"show" => show_stash(context, repository, refs, odb, original_directory, rest),
        b"drop" => drop_stash(context, repository, refs, odb, original_directory, rest),
        b"pop" => pop_stash(context, repository, refs, odb, original_directory, rest, true),
        b"apply" => pop_stash(context, repository, refs, odb, original_directory, rest, false),
        b"branch" => branch_stash(context, repository, refs, odb, original_directory, rest),
        b"clear" => clear_stash(context, repository, refs, odb, rest),
        b"create" => create_stash(context, repository, refs, odb, original_directory, rest),
        b"store" => store_stash(context, repository, refs, odb, original_directory, rest),
        b"export" => export_stash(context, repository, refs, odb, original_directory, rest),
        b"import" => import_stash(context, repository, refs, odb, original_directory, rest),
        _ => push_stash(context, repository, refs, odb, original_directory, arguments, true),
    }
}

fn parse_pathspec(
    environment: &Environment,
    repository: &Repository,
    prefix: &[u8],
    arguments: &[Vec<u8>],
) -> Result<Pathspec> {
    let parse_options = ParseOptions {
        flags: ParseFlags { prefer_full: true, ..ParseFlags::default() },
        globals: Global::from_environment(environment)?,
        prefix: (!prefix.is_empty()).then_some(prefix),
        work_tree: repository.work_tree.as_deref(),
        git_dir: Some(&repository.git_dir),
    };
    let items: Vec<&[u8]> = arguments.iter().map(Vec::as_slice).collect();
    Pathspec::parse_with_attrs(&parse_options, Magic::NONE, &items)
}

fn parse_pathspec_file(
    context: &mut Context<'_>,
    environment: &Environment,
    repository: &Repository,
    file: &[u8],
    nul: bool,
    prefix: &[u8],
) -> Result<Pathspec> {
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
    } else {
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
    }
    let _ = context;
    parse_pathspec(environment, repository, prefix, &items)
}

#[derive(Clone, Debug)]
struct PushOptions {
    keep_index: i32,
    only_staged: bool,
    patch: bool,
    auto_advance: bool,
    context: i32,
    interhunkcontext: i32,
    quiet: bool,
    include_untracked: create::Include,
    message: Option<Vec<u8>>,
    pathspec_from_file: Option<Vec<u8>>,
    pathspec_file_nul: bool,
}

impl Default for PushOptions {
    fn default() -> Self {
        Self {
            keep_index: -1,
            only_staged: false,
            patch: false,
            auto_advance: true,
            context: -1,
            interhunkcontext: -1,
            quiet: false,
            include_untracked: create::Include::None,
            message: None,
            pathspec_from_file: None,
            pathspec_file_nul: false,
        }
    }
}

impl PushOptions {
    fn apply(&mut self, event: &Event<PushId>) -> Result<()> {
        let on = !event.negated;
        match event.id {
            PushId::KeepIndex => self.keep_index = i32::from(on),
            PushId::Staged => self.only_staged = on,
            PushId::Patch => self.patch = on,
            PushId::AutoAdvance => self.auto_advance = on,
            PushId::Unified => {
                self.context = options::small_integer("option `unified'", event.value.as_deref())?;
            }
            PushId::InterHunkContext => {
                self.interhunkcontext =
                    options::small_integer("option `inter-hunk-context'", event.value.as_deref())?;
            }
            PushId::Quiet => self.quiet = on,
            PushId::IncludeUntracked => {
                self.include_untracked = if on { create::Include::Untracked } else { create::Include::None };
            }
            PushId::All => {
                self.include_untracked = if on { create::Include::All } else { create::Include::None };
            }
            PushId::Message => self.message = event.value.as_ref().map(|value| value.as_bytes().to_vec()),
            PushId::PathspecFromFile => {
                self.pathspec_from_file = event.value.as_ref().map(|value| value.as_bytes().to_vec());
            }
            PushId::PathspecFileNul => self.pathspec_file_nul = on,
        }
        Ok(())
    }
}

fn push_stash(
    context: &mut Context<'_>,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    original_directory: &Path,
    arguments: &[OsString],
    assumed: bool,
) -> Result<u8> {
    let syntax = if assumed { &PUSH_ASSUMED_SYNTAX } else { &PUSH_SYNTAX };
    let parsed = syntax.parse(&context.environment, arguments)?;
    let mut options = PushOptions::default();
    for event in &parsed.events {
        options.apply(event)?;
    }
    let mut words: Vec<OsString> = parsed.arguments.clone();
    if let Some(first) = words.first() {
        if first.as_bytes() == b"--" {
            words.remove(0);
        } else if assumed && !options.patch {
            return Err(Error::fatal(message([
                &"subcommand wasn't specified; 'push' can't be assumed due to unexpected token '" as _,
                &first.as_bytes() as _,
                &"'" as _,
            ])));
        }
    }
    if options.patch && options.keep_index == -1 {
        options.keep_index = 1;
    }
    if options.patch && options.include_untracked.is_some() {
        return Err(Error::fatal("Can't use --patch and --include-untracked or --all at the same time"));
    }
    if options.patch {
        options.only_staged = false;
    }
    if options.only_staged && options.include_untracked.is_some() {
        return Err(Error::fatal("Can't use --staged and --include-untracked or --all at the same time"));
    }
    if options.context < -1 {
        return Err(Error::fatal("'--unified' cannot be negative"));
    }
    if options.interhunkcontext < -1 {
        return Err(Error::fatal("'--inter-hunk-context' cannot be negative"));
    }
    if !options.patch {
        if options.context != -1 {
            return Err(Error::fatal("the option '--unified' requires '--patch'"));
        }
        if options.interhunkcontext != -1 {
            return Err(Error::fatal("the option '--inter-hunk-context' requires '--patch'"));
        }
        if !options.auto_advance {
            return Err(Error::fatal("the option '--no-auto-advance' requires '--patch'"));
        }
    }
    let mut path_arguments: Vec<Vec<u8>> = words.iter().map(|word| word.as_bytes().to_vec()).collect();
    if let Some(file) = options.pathspec_from_file.clone() {
        if options.patch {
            return Err(Error::fatal("options '--pathspec-from-file' and '--patch' cannot be used together"));
        }
        if options.only_staged {
            return Err(Error::fatal("options '--pathspec-from-file' and '--staged' cannot be used together"));
        }
        if !path_arguments.is_empty() {
            return Err(Error::fatal("'--pathspec-from-file' and pathspec arguments cannot be used together"));
        }
        let prefix = context.follow_setup(repository)?;
        let prefix_bytes = prefix.as_bytes().to_vec();
        let environment = context.environment.clone();
        let pathspec = parse_pathspec_file(context, &environment, repository, &file, options.pathspec_file_nul, &prefix_bytes)?;
        return do_push_with_pathspec(
            context,
            repository,
            refs,
            odb,
            original_directory,
            &prefix,
            &pathspec,
            options,
        );
    } else if options.pathspec_file_nul {
        return Err(Error::fatal("the option '--pathspec-file-nul' requires '--pathspec-from-file'"));
    }
    let prefix = context.follow_setup(repository)?;
    let prefix_bytes = prefix.as_bytes().to_vec();
    let pathspec = parse_pathspec(&context.environment, repository, &prefix_bytes, &path_arguments)?;
    path_arguments.clear();
    do_push_with_pathspec(
        context,
        repository,
        refs,
        odb,
        original_directory,
        &prefix,
        &pathspec,
        options,
    )
}

fn save_stash(
    context: &mut Context<'_>,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    original_directory: &Path,
    arguments: &[OsString],
) -> Result<u8> {
    let parsed = SAVE_SYNTAX.parse(&context.environment, arguments)?;
    let mut options = PushOptions::default();
    for event in &parsed.events {
        options.apply(event)?;
    }
    if options.context < -1 {
        return Err(Error::fatal("'--unified' cannot be negative"));
    }
    if options.interhunkcontext < -1 {
        return Err(Error::fatal("'--inter-hunk-context' cannot be negative"));
    }
    if !options.patch {
        if options.context != -1 {
            return Err(Error::fatal("the option '--unified' requires '--patch'"));
        }
        if options.interhunkcontext != -1 {
            return Err(Error::fatal("the option '--inter-hunk-context' requires '--patch'"));
        }
        if !options.auto_advance {
            return Err(Error::fatal("the option '--no-auto-advance' requires '--patch'"));
        }
    }
    if !parsed.arguments.is_empty() {
        let mut joined = Vec::new();
        for (index, word) in parsed.arguments.iter().enumerate() {
            if index > 0 {
                joined.push(b' ');
            }
            joined.extend_from_slice(word.as_bytes());
        }
        options.message = Some(joined);
    }
    if options.patch && options.keep_index == -1 {
        options.keep_index = 1;
    }
    if options.patch && options.include_untracked.is_some() {
        return Err(Error::fatal("Can't use --patch and --include-untracked or --all at the same time"));
    }
    if options.patch {
        options.only_staged = false;
    }
    if options.only_staged && options.include_untracked.is_some() {
        return Err(Error::fatal("Can't use --staged and --include-untracked or --all at the same time"));
    }
    let prefix = context.follow_setup(repository)?;
    let pathspec = Pathspec::default();
    do_push_with_pathspec(context, repository, refs, odb, original_directory, &prefix, &pathspec, options)
}

struct PatchSelector<'a> {
    options: xgit_core::interactive::Options,
    out: &'a mut dyn Write,
    prefix_os: OsString,
}

impl create::PatchSelect for PatchSelector<'_> {
    fn select(&mut self, request: &create::PatchRequest<'_>) -> Result<Option<Oid>> {
        let mut temp = request.index_path.as_os_str().to_os_string();
        temp.push(format!(".stash.{}", std::process::id()));
        let temp_path = PathBuf::from(temp);
        let _ = std::fs::remove_file(&temp_path);
        let result = (|| -> Result<Option<Oid>> {
            create::write_index_from_tree_file(
                request.repository,
                request.environment,
                request.odb,
                &request.head_tree,
                &temp_path,
                &self.prefix_os,
            )?;
            let mut environment = request.environment.clone();
            environment.set("GIT_INDEX_FILE", temp_path.as_os_str().to_os_string());
            let mut input = io::stdin().lock();
            let mut err = io::stderr().lock();
            let status = xgit_core::interactive::run_add_p(
                &environment,
                request.repository,
                request.odb,
                request.directory,
                request.prefix,
                request.pathspec,
                self.options,
                &mut input,
                self.out,
                &mut err,
            )?;
            if status != 0 {
                return Err(Error::failed("patch selection failed"));
            }
            create::tree_of_index_file(request.repository, request.environment, request.odb, &temp_path)
                .map(Some)
        })();
        let _ = std::fs::remove_file(&temp_path);
        result
    }
}

fn report_unmatched_pathspec(
    repository: &Repository,
    odb: &Odb,
    attributes: &Attributes,
    index: &Index,
    pathspec: &Pathspec,
) -> Result<bool> {
    if pathspec.items.is_empty() {
        return Ok(false);
    }
    let attrs = Some(AttrLookup {
        attributes,
        sources: Sources { repository: Some(repository), odb: Some(odb), index: Some(index) },
    });
    let mut seen = vec![Match::NONE; pathspec.items.len()];
    for entry in index.entries() {
        let is_dir = entry.mode == Mode::DIRECTORY || entry.mode == Mode::GITLINK;
        pathspec.match_pathspec_with_attrs(&entry.path, 0, Some(&mut seen), is_dir, attrs)?;
    }
    let mut failed_any = false;
    for (at, item) in pathspec.items.iter().enumerate() {
        if seen[at].is_matched() {
            continue;
        }
        failed_any = true;
        let mut text = b"error: pathspec '".to_vec();
        text.extend_from_slice(&item.original);
        text.extend_from_slice(b"' did not match any file(s) known to git");
        odb.notices().push(xgit_core::odb::Notice::Plain(text));
    }
    if failed_any {
        odb.notices().push(xgit_core::odb::Notice::Plain(b"Did you forget to 'git add'?".to_vec()));
    }
    Ok(failed_any)
}

#[allow(clippy::too_many_arguments)]
fn do_push_with_pathspec(
    context: &mut Context<'_>,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    original_directory: &Path,
    prefix: &OsStr,
    pathspec: &Pathspec,
    options: PushOptions,
) -> Result<u8> {
    let environment = context.environment.clone();
    let index_path = Index::path(repository, &environment, original_directory);
    if !options.include_untracked.is_some() && !pathspec.items.is_empty() {
        let index = Index::read_with_sparsity(repository, &environment, odb, &index_path, FullIndex::NotRequired)?;
        let attributes = Attributes::load(
            &environment,
            &repository.config,
            repository.work_tree.as_deref(),
            Some(repository.common_dir.as_path()),
        )?;
        if report_unmatched_pathspec(repository, odb, &attributes, &index, pathspec)? {
            return Ok(1);
        }
    }
    if !stash::stash_reflog_exists(refs)? {
        let update = stash::update_context(repository, &environment, odb);
        if stash::clear_stash(refs, &update).is_err() {
            if !options.quiet {
                odb.notices().push(xgit_core::odb::Notice::Plain(b"Cannot initialize stash".to_vec()));
            }
            return Ok(1);
        }
    }
    let selection = if options.patch {
        create::Selection::Patch
    } else if options.only_staged {
        create::Selection::Staged
    } else {
        create::Selection::Normal
    };
    let outcome = if options.patch {
        let mut selector = PatchSelector {
            options: xgit_core::interactive::Options {
                context: options.context,
                interhunkcontext: options.interhunkcontext,
                auto_advance: options.auto_advance,
            },
            out: &mut *context.out,
            prefix_os: prefix.to_owned(),
        };
        let request = create::Request {
            pathspec,
            message: options.message.clone().unwrap_or_default(),
            include_untracked: options.include_untracked,
            selection,
            quiet: options.quiet,
            patch: Some(&mut selector),
        };
        create::create_stash(
            repository,
            &environment,
            refs,
            odb,
            original_directory,
            &index_path,
            prefix,
            request,
        )?
    } else {
        let request = create::Request {
            pathspec,
            message: options.message.clone().unwrap_or_default(),
            include_untracked: options.include_untracked,
            selection,
            quiet: options.quiet,
            patch: None,
        };
        create::create_stash(
            repository,
            &environment,
            refs,
            odb,
            original_directory,
            &index_path,
            prefix,
            request,
        )?
    };
    match outcome {
        create::Outcome::NoChanges => {
            if !options.quiet {
                context.write(b"No local changes to save\n")?;
            }
            return Ok(0);
        }
        create::Outcome::Empty => return Ok(1),
        create::Outcome::Success(created) => {
            let update = stash::update_context(repository, &environment, odb);
            if stash::store_stash(refs, &update, created.w_commit, &created.message, true).is_err() {
                if !options.quiet {
                    odb.notices()
                        .push(xgit_core::odb::Notice::Plain(b"Cannot save the current status".to_vec()));
                }
                return Err(Error::Status(128));
            }
            if !options.quiet {
                let mut line = b"Saved working directory and index state ".to_vec();
                line.extend_from_slice(&created.message);
                line.push(b'\n');
                context.write(&line)?;
            }
            if selection == create::Selection::Normal {
                if options.include_untracked.is_some() && pathspec.items.is_empty() {
                    let mut args = vec![
                        OsString::from("--force"),
                        OsString::from("--quiet"),
                        OsString::from("-d"),
                        OsString::from(":/"),
                    ];
                    if options.include_untracked.includes_ignored() {
                        args.push(OsString::from("-x"));
                    }
                    let status = super::clean::run(context, &args)?;
                    if status != 0 {
                        return Err(Error::Status(128));
                    }
                }
                if pathspec.items.is_empty() {
                    let args = vec![
                        OsString::from("--hard"),
                        OsString::from("-q"),
                        OsString::from("--no-recurse-submodules"),
                    ];
                    let status = super::reset::run(context, &args)?;
                    if status != 0 {
                        return Err(Error::Status(128));
                    }
                } else {
                    let extra = if options.include_untracked.is_some() {
                        created.u_tree.as_ref()
                    } else {
                        None
                    };
                    apply_tree_to_paths(
                        context,
                        repository,
                        odb,
                        original_directory,
                        prefix,
                        &created.b_tree,
                        pathspec,
                        true,
                        true,
                        extra,
                    )?;
                }
                if options.keep_index == 1 {
                    let empty = show::empty_tree(odb)?;
                    if created.i_tree != empty {
                        apply_tree_to_paths(
                            context,
                            repository,
                            odb,
                            original_directory,
                            prefix,
                            &created.i_tree,
                            pathspec,
                            true,
                            true,
                            None,
                        )?;
                    }
                }
            } else {
                apply_reverse_patch(context, repository, odb, prefix, &created.patch)?;
                if options.keep_index < 1 {
                    apply_tree_to_paths(
                        context,
                        repository,
                        odb,
                        original_directory,
                        prefix,
                        &created.b_tree,
                        pathspec,
                        false,
                        true,
                        None,
                    )?;
                }
            }
            return Ok(0);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_tree_to_paths(
    context: &mut Context<'_>,
    repository: &Repository,
    odb: &Odb,
    original_directory: &Path,
    prefix: &OsStr,
    tree_oid: &Oid,
    pathspec: &Pathspec,
    update_worktree: bool,
    remove_missing: bool,
    extra_remove: Option<&Oid>,
) -> Result<()> {
    let environment = context.environment.clone();
    let entries = stash::flatten_tree(odb, tree_oid)?;
    let extra = match extra_remove {
        Some(oid) => stash::flatten_tree(odb, oid)?,
        None => BTreeMap::new(),
    };
    let index_path = Index::path(repository, &environment, original_directory);
    let policy = WritePolicy::load(repository, &environment, prefix, odb.notices())?;
    let lock = match Lock::acquire(&index_path, policy.lock_options()) {
        Ok(lock) => lock,
        Err(error) => {
            odb.notices().error(stash::error_text(&error));
            return Err(stash::failed("could not write index"));
        }
    };
    let mut index = Index::read_with_sparsity(
        repository,
        &environment,
        odb,
        &index_path,
        FullIndex::NotRequired,
    )?;
    policy.prepare(&mut index)?;
    let settings = IndexSettings::from_config(&repository.config)?;
    let attributes = Attributes::load(
        &environment,
        &repository.config,
        repository.work_tree.as_deref(),
        Some(repository.common_dir.as_path()),
    )?;
    let candidates: std::collections::BTreeSet<Vec<u8>> = {
        let attrs = Some(AttrLookup {
            attributes: &attributes,
            sources: Sources {
                repository: Some(repository),
                odb: Some(odb),
                index: Some(&index),
            },
        });
        let selected = |path: &[u8]| -> Result<bool> {
            if pathspec.items.is_empty() {
                return Ok(true);
            }
            Ok(pathspec
                .match_pathspec_with_attrs(path, 0, None, false, attrs)?
                .is_matched())
        };
        let mut candidates: std::collections::BTreeSet<Vec<u8>> =
            std::collections::BTreeSet::new();
        for path in entries.keys() {
            if selected(path)? {
                candidates.insert(path.clone());
            }
        }
        for entry in index.entries() {
            if selected(&entry.path)? {
                candidates.insert(entry.path.clone());
            }
        }
        for path in extra.keys() {
            if selected(path)? {
                candidates.insert(path.clone());
            }
        }
        candidates
    };
    let root = repository
        .work_tree
        .as_deref()
        .ok_or_else(|| Error::fatal("this operation must be run in a work tree"))?;
    let mut checkout = if update_worktree {
        let mut checkout = EntryCheckout::new(repository, &environment, odb)?;
        checkout.force = true;
        checkout.quiet = true;
        checkout.refresh_cache = true;
        Some(checkout)
    } else {
        None
    };
    for path in candidates {
        if let Some((mode, oid)) = entries.get(&path) {
            let entry = Entry::new(path.clone(), Stage::Merged, *mode, *oid);
            index.add(entry.clone(), AddOptions { add: true, replace: true }, &settings)?;
            if let Some(checkout) = &mut checkout
                && !checkout.checkout_entry(&mut index, &entry, None)?
            {
                return Err(stash::failed("could not check out"));
            }
        } else if remove_missing {
            index.remove(&path)?;
            if let Some(checkout) = &mut checkout {
                let _ = checkout;
                let full = root.join(OsStr::from_bytes(&path));
                match std::fs::symlink_metadata(&full) {
                    Ok(meta) if meta.is_dir() => {
                        let _ = std::fs::remove_dir_all(&full);
                    }
                    Ok(_) => {
                        let _ = std::fs::remove_file(&full);
                    }
                    Err(_) => {}
                }
            }
        }
    }
    let worktree = xgit_core::index::Worktree::open(repository, &environment, odb)?;
    let _ = index.refresh(&worktree, RefreshOptions::default())?;
    if index.is_changed() {
        index.write(lock, &policy, &worktree, odb.notices(), || stash::failed("could not write index"))?;
    } else {
        drop(lock);
    }
    Ok(())
}

fn stash_info_or_error(
    repository: &Repository,
    environment: &Environment,
    refs: &Refs,
    odb: &Odb,
    original_directory: &Path,
    arguments: &[OsString],
) -> Result<stash::StashInfo> {
    if arguments.len() > 1 {
        let mut text = b"Too many revisions specified:".to_vec();
        for argument in arguments {
            text.extend_from_slice(b" '");
            text.extend_from_slice(argument.as_bytes());
            text.push(b'\'');
        }
        odb.notices().push(xgit_core::odb::Notice::Plain(text));
        return Err(Error::Status(128));
    }
    let commit = arguments.first().map(|argument| argument.as_bytes());
    match stash::get_stash_info(repository, environment, refs, odb, original_directory, commit)? {
        Some(info) => Ok(info),
        None => {
            odb.notices().push(xgit_core::odb::Notice::Plain(b"No stash entries found.".to_vec()));
            Err(Error::Status(128))
        }
    }
}

fn list_stash(
    context: &mut Context<'_>,
    repository: &Repository,
    refs: &Refs,
    arguments: &[OsString],
) -> Result<u8> {
    if !matches!(refs.resolve(stash::REF_STASH)?, xgit_core::refs::Resolution::Found { .. }) {
        return Ok(0);
    }
    let _ = repository;
    let mut args: Vec<OsString> = vec![
        OsString::from("--format=%gd: %gs"),
        OsString::from("-g"),
        OsString::from("--first-parent"),
    ];
    args.extend(arguments.iter().cloned());
    args.push(OsString::from("refs/stash"));
    args.push(OsString::from("--"));
    super::log::run(context, &args)
}

fn show_stash(
    context: &mut Context<'_>,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    original_directory: &Path,
    arguments: &[OsString],
) -> Result<u8> {
    enum Untracked {
        None,
        Include,
        Only,
    }
    let config = &repository.config;
    let mut untracked = if config.flag("stash.showincludeuntracked")?.unwrap_or(false) {
        Untracked::Include
    } else {
        Untracked::None
    };
    let mut stash_args: Vec<OsString> = Vec::new();
    let mut diff_args: Vec<OsString> = Vec::new();
    for word in arguments {
        let bytes = word.as_bytes();
        match bytes {
            b"-u" | b"--include-untracked" => untracked = Untracked::Include,
            b"--no-include-untracked" => untracked = Untracked::None,
            b"--only-untracked" => untracked = Untracked::Only,
            b"-h" | b"--help-all" => {
                return Err(show_usage_text(true, None));
            }
            _ if bytes.first() == Some(&b'-') => diff_args.push(word.clone()),
            _ => stash_args.push(word.clone()),
        }
    }
    let environment = context.environment.clone();
    let info = stash_info_or_error(repository, &environment, refs, odb, original_directory, &stash_args)?;
    let mut args: Vec<OsString> = Vec::new();
    let has_diff_options = !diff_args.is_empty();
    if !has_diff_options {
        let show_stat = config.flag("stash.showstat")?.unwrap_or(true);
        let show_patch = config.flag("stash.showpatch")?.unwrap_or(false);
        if !show_stat && !show_patch {
            return Ok(0);
        }
        if show_stat {
            args.push(OsString::from("--stat"));
        }
        if show_patch {
            args.push(OsString::from("-p"));
        }
    }
    let mut dashdash = false;
    for word in &diff_args {
        if word.as_bytes() == b"--" {
            dashdash = true;
        } else {
            args.push(word.clone());
        }
    }
    let writer = xgit_core::loose::Writer::open(odb, &repository.config, &environment)?;
    let (old, new) = match untracked {
        Untracked::None => (info.b_tree, info.w_tree),
        Untracked::Only => match &info.u_tree {
            Some(u_tree) => (show::empty_tree(odb)?, *u_tree),
            None => return Ok(0),
        },
        Untracked::Include => match &info.u_tree {
            Some(u_tree) => {
                let combined = show::combined_untracked_tree(repository, odb, &writer, &info.w_tree, u_tree)?;
                (info.b_tree, combined)
            }
            None => (info.b_tree, info.w_tree),
        },
    };
    if matches!(untracked, Untracked::Only) {
        let _ = writer.write(xgit_core::object::ObjectKind::Tree, b"", || {
            Error::Status(1)
        })?;
    }
    args.push(OsString::from(old.to_string()));
    args.push(OsString::from(new.to_string()));
    if dashdash {
        args.push(OsString::from("--"));
    }
    match super::diff::run(context, &args) {
        Ok(status) => Ok(status),
        Err(Error::Usage { text, .. }) => {
            let reason = text.strip_prefix(b"error: ").map(|rest| {
                rest.split(|&byte| byte == b'\n').next().unwrap_or(rest).to_vec()
            });
            Err(show_usage_text(false, reason.as_deref()))
        }
        Err(error) => Err(error),
    }
}

fn clear_stash(
    context: &mut Context<'_>,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    arguments: &[OsString],
) -> Result<u8> {
    let parsed = CLEAR_SYNTAX.parse(&context.environment, arguments)?;
    if !parsed.arguments.is_empty() {
        return Err(stash::failed("git stash clear with arguments is unimplemented"));
    }
    let environment = context.environment.clone();
    let update = stash::update_context(repository, &environment, odb);
    stash::clear_stash(refs, &update)?;
    Ok(0)
}

fn drop_stash(
    context: &mut Context<'_>,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    original_directory: &Path,
    arguments: &[OsString],
) -> Result<u8> {
    let parsed = DROP_SYNTAX.parse(&context.environment, arguments)?;
    let mut quiet = false;
    for event in &parsed.events {
        if event.id == SimpleId::Quiet {
            quiet = !event.negated;
        }
    }
    let environment = context.environment.clone();
    let info = stash_info_or_error(repository, &environment, refs, odb, original_directory, &parsed.arguments)?;
    if !info.is_stash_ref {
        return Err(stash::failed(message([&"'" as _, &info.revision as _, &"' is not a stash reference" as _])));
    }
    let update = stash::update_context(repository, &environment, odb);
    stash::drop_stash_entry(refs, &update, &info).map_err(|_| {
        stash::failed([info.revision.as_slice(), b": Could not drop stash entry"].concat())
    })?;
    if !quiet {
        let mut line = b"Dropped ".to_vec();
        line.extend_from_slice(&info.revision);
        line.extend_from_slice(b" (");
        line.extend_from_slice(info.w_commit.to_string().as_bytes());
        line.extend_from_slice(b")\n");
        context.write(&line)?;
    }
    Ok(0)
}

fn create_stash(
    context: &mut Context<'_>,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    original_directory: &Path,
    arguments: &[OsString],
) -> Result<u8> {
    let parsed = CREATE_SYNTAX.parse(&context.environment, arguments)?;
    let mut message = Vec::new();
    for (index, word) in parsed.arguments.iter().enumerate() {
        if index > 0 {
            message.push(b' ');
        }
        message.extend_from_slice(word.as_bytes());
    }
    let prefix = context.follow_setup(repository)?;
    let environment = context.environment.clone();
    let index_path = Index::path(repository, &environment, original_directory);
    let pathspec = Pathspec::default();
    let request = create::Request {
        pathspec: &pathspec,
        message,
        include_untracked: create::Include::None,
        selection: create::Selection::Normal,
        quiet: false,
        patch: None,
    };
    match create::create_stash(
        repository,
        &environment,
        refs,
        odb,
        original_directory,
        &index_path,
        &prefix,
        request,
    )? {
        create::Outcome::Success(created) => {
            let mut line = created.w_commit.to_string().into_bytes();
            line.push(b'\n');
            context.write(&line)?;
        }
        create::Outcome::Empty | create::Outcome::NoChanges => {}
    }
    Ok(0)
}

fn store_stash(
    context: &mut Context<'_>,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    original_directory: &Path,
    arguments: &[OsString],
) -> Result<u8> {
    let parsed = STORE_SYNTAX.parse(&context.environment, arguments)?;
    let mut quiet = false;
    let mut message: Option<Vec<u8>> = None;
    for event in &parsed.events {
        match event.id {
            StoreId::Quiet => quiet = !event.negated,
            StoreId::Message => message = event.value.as_ref().map(|value| value.as_bytes().to_vec()),
        }
    }
    if parsed.arguments.len() != 1 {
        if !quiet {
            odb.notices().push(xgit_core::odb::Notice::Plain(
                b"\"git stash store\" requires one <commit> argument".to_vec(),
            ));
        }
        return Err(Error::Status(128));
    }
    let argument = parsed.arguments[0].as_bytes().to_vec();
    let environment = context.environment.clone();
    let info = match stash::get_stash_info(
        repository,
        &environment,
        refs,
        odb,
        original_directory,
        Some(&argument),
    ) {
        Ok(Some(info)) => info,
        Ok(None) | Err(_) => {
            if !quiet {
                let mut text = b"Cannot update refs/stash with ".to_vec();
                text.extend_from_slice(&argument);
                odb.notices().push(xgit_core::odb::Notice::Plain(text));
            }
            return Err(Error::Status(128));
        }
    };
    let update = stash::update_context(repository, &environment, odb);
    let msg = message.unwrap_or_else(|| b"Created via \"git stash store\".".to_vec());
    if stash::store_stash(refs, &update, info.w_commit, &msg, quiet).is_err() {
        if !quiet {
            let mut text = b"Cannot update refs/stash with ".to_vec();
            text.extend_from_slice(info.w_commit.to_string().as_bytes());
            odb.notices().push(xgit_core::odb::Notice::Plain(text));
        }
        return Err(Error::Status(128));
    }
    Ok(0)
}

fn export_stash(
    context: &mut Context<'_>,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    original_directory: &Path,
    arguments: &[OsString],
) -> Result<u8> {
    let parsed = EXPORT_SYNTAX.parse(&context.environment, arguments)?;
    let mut action_print = false;
    let mut reference: Option<Vec<u8>> = None;
    for event in &parsed.events {
        match event.id {
            ExportId::Print => action_print = true,
            ExportId::ToRef => reference = event.value.as_ref().map(|value| value.as_bytes().to_vec()),
        }
    }
    let valid = (action_print && reference.is_none()) || (!action_print && reference.is_some());
    if !valid {
        return Err(stash::failed("exactly one of --print and --to-ref is required"));
    }
    let environment = context.environment.clone();
    let item_args: Vec<Vec<u8>> = parsed.arguments.iter().map(|word| word.as_bytes().to_vec()).collect();
    let oid = stash::export::export_stash(
        repository,
        &environment,
        refs,
        odb,
        original_directory,
        reference.as_deref(),
        &item_args,
    )?;
    if reference.is_none() {
        let mut line = oid.to_string().into_bytes();
        line.push(b'\n');
        context.write(&line)?;
    }
    Ok(0)
}

fn import_stash(
    context: &mut Context<'_>,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    original_directory: &Path,
    arguments: &[OsString],
) -> Result<u8> {
    let parsed = IMPORT_SYNTAX.parse(&context.environment, arguments)?;
    if parsed.arguments.len() != 1 {
        return Err(IMPORT_SYNTAX.misuse(Some(b"a revision is required")));
    }
    let environment = context.environment.clone();
    stash::export::import_stash(
        repository,
        &environment,
        refs,
        odb,
        original_directory,
        parsed.arguments[0].as_bytes(),
    )?;
    Ok(0)
}

fn show_status(context: &mut Context<'_>, original_directory: &Path) -> Result<()> {
    let saved = context.directory()?.to_owned();
    context.change_directory(original_directory)?;
    let result = super::status::run(context, &[]);
    context.change_directory(&saved)?;
    result.map(|_| ())
}

fn print_dropped(context: &mut Context<'_>, info: &stash::StashInfo, quiet: bool) -> Result<()> {
    if quiet {
        return Ok(());
    }
    let mut line = b"Dropped ".to_vec();
    line.extend_from_slice(&info.revision);
    line.extend_from_slice(b" (");
    line.extend_from_slice(info.w_commit.to_string().as_bytes());
    line.extend_from_slice(b")\n");
    context.write(&line)
}

#[allow(clippy::too_many_arguments)]
fn pop_stash(
    context: &mut Context<'_>,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    original_directory: &Path,
    arguments: &[OsString],
    pop: bool,
) -> Result<u8> {
    let syntax = if pop { &POP_SYNTAX } else { &APPLY_SYNTAX };
    let parsed = syntax.parse(&context.environment, arguments)?;
    let mut quiet = false;
    let mut index = repository.config.flag("stash.index")?.unwrap_or(false);
    let mut label_ours: Option<Vec<u8>> = None;
    let mut label_theirs: Option<Vec<u8>> = None;
    let mut label_base: Option<Vec<u8>> = None;
    for event in &parsed.events {
        match event.id {
            ApplyId::Quiet => quiet = !event.negated,
            ApplyId::Index => index = !event.negated,
            ApplyId::LabelOurs => label_ours = event.value.as_ref().map(|value| value.as_bytes().to_vec()),
            ApplyId::LabelTheirs => label_theirs = event.value.as_ref().map(|value| value.as_bytes().to_vec()),
            ApplyId::LabelBase => label_base = event.value.as_ref().map(|value| value.as_bytes().to_vec()),
        }
    }
    let environment = context.environment.clone();
    let info = stash_info_or_error(repository, &environment, refs, odb, original_directory, &parsed.arguments)?;
    if pop && !info.is_stash_ref {
        return Err(stash::failed(message([
            &"'" as _,
            &info.revision as _,
            &"' is not a stash reference" as _,
        ])));
    }
    let prefix = context.follow_setup(repository)?;
    let index_path = Index::path(repository, &environment, original_directory);
    let options = StashApplyOptions { index, quiet, label_ours, label_theirs, label_base };
    let outcome = stash::apply::apply_stash(
        repository,
        &environment,
        refs,
        odb,
        &index_path,
        &prefix,
        &info,
        &options,
    )?;
    if outcome.already_up_to_date {
        context.write(b"Already up to date.\n")?;
    }
    if !outcome.messages.is_empty() {
        context.write(&outcome.messages)?;
    }
    if outcome.index_not_unstashed {
        let _ = io::stderr().lock().write_all(b"Index was not unstashed.\n");
    }
    if !quiet {
        show_status(context, original_directory)?;
    }
    if pop {
        if outcome.status == 0 {
            let update = stash::update_context(repository, &environment, odb);
            stash::drop_stash_entry(refs, &update, &info).map_err(|_| {
                stash::failed([info.revision.as_slice(), b": Could not drop stash entry"].concat())
            })?;
            print_dropped(context, &info, quiet)?;
        } else {
            context.write(b"The stash entry is kept in case you need it again.\n")?;
        }
    }
    Ok(outcome.status)
}

fn branch_stash(
    context: &mut Context<'_>,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    original_directory: &Path,
    arguments: &[OsString],
) -> Result<u8> {
    let parsed = BRANCH_SYNTAX.parse(&context.environment, arguments)?;
    if parsed.arguments.is_empty() {
        odb.notices().push(xgit_core::odb::Notice::Plain(b"No branch name specified".to_vec()));
        return Err(Error::Status(128));
    }
    let environment = context.environment.clone();
    let branch = parsed.arguments[0].clone();
    let info = stash_info_or_error(repository, &environment, refs, odb, original_directory, &parsed.arguments[1..])?;
    let args = vec![
        OsString::from("-b"),
        branch,
        OsString::from(info.b_commit.to_string()),
    ];
    let status = super::checkout::run(context, &args)?;
    if status != 0 {
        return Ok(status);
    }
    let prefix = context.follow_setup(repository)?;
    let index_path = Index::path(repository, &environment, original_directory);
    let options = StashApplyOptions { index: true, quiet: false, ..StashApplyOptions::default() };
    let outcome = stash::apply::apply_stash(
        repository,
        &environment,
        refs,
        odb,
        &index_path,
        &prefix,
        &info,
        &options,
    )?;
    if outcome.already_up_to_date {
        context.write(b"Already up to date.\n")?;
    }
    if !outcome.messages.is_empty() {
        context.write(&outcome.messages)?;
    }
    if outcome.index_not_unstashed {
        let _ = io::stderr().lock().write_all(b"Index was not unstashed.\n");
    }
    show_status(context, original_directory)?;
    if outcome.status == 0 && info.is_stash_ref {
        let update = stash::update_context(repository, &environment, odb);
        stash::drop_stash_entry(refs, &update, &info).map_err(|_| {
            stash::failed([info.revision.as_slice(), b": Could not drop stash entry"].concat())
        })?;
        print_dropped(context, &info, false)?;
    }
    Ok(outcome.status)
}

fn apply_reverse_patch(
    context: &mut Context<'_>,
    repository: &Repository,
    odb: &Odb,
    prefix: &OsStr,
    patch: &[u8],
) -> Result<()> {
    if patch.is_empty() {
        return Ok(());
    }
    let environment = context.environment.clone();
    let directory = context.directory()?.to_owned();
    let mut input = io::Cursor::new(patch);
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut options = ApplyOptions::default();
    options.reverse = true;
    options.verbosity = 0;
    let run = apply::run(apply::Run {
        environment: &environment,
        repository: Some(repository),
        odb: Some(odb),
        config: &repository.config,
        prefix: prefix.as_bytes(),
        directory: &directory,
        options,
        arguments: Vec::new(),
        stdin: &mut input,
        stdout: &mut out,
        stderr: &mut err,
    })?;
    let _ = out;
    if !err.is_empty() {
        let _ = io::stderr().lock().write_all(&err);
    }
    if run != 0 {
        return Err(Error::fatal("Cannot remove worktree changes"));
    }
    Ok(())
}
