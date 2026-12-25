//! `git sparse-checkout`: initialize, view and apply sparse-checkout patterns.
//!
//! Ported from upstream Git `builtin/sparse-checkout.c`.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, BufRead, BufReader, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::PathBuf;

use xgit_core::error::message;
use xgit_core::index::Index;
use xgit_core::lockfile::{Lock, LockOptions};
use xgit_core::odb::{Notices, Odb};
use xgit_core::path;
use xgit_core::refs::{Refs, Resolution};
use xgit_core::repository::Repository;
use xgit_core::sparse::{
    self, CleanOptions, ConfigFile, PatternList, SparseSettings, UpdateOptions, UpdateOutcome,
};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{self, Opt, Rules, Syntax};

const TOP_USAGE: &str =
    "git sparse-checkout (init | list | set | add | reapply | disable | check-rules | clean) [<options>]";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sub {
    List,
    Init,
    Set,
    Add,
    Reapply,
    Clean,
    Disable,
    CheckRules,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InitId {
    Cone,
    SparseIndex,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SetId {
    Cone,
    SparseIndex,
    SkipChecks,
    Stdin,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AddId {
    SkipChecks,
    Stdin,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReapplyId {
    Cone,
    SparseIndex,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CleanId {
    DryRun,
    Force,
    Verbose,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckRulesId {
    Nul,
    Cone,
    RulesFile,
}

static INIT_SYNTAX: Syntax<InitId> = Syntax {
    usage: &["git sparse-checkout init [--cone] [--[no-]sparse-index]"],
    options: &[
        Opt::new(InitId::Cone, "", "cone", "initialize the sparse-checkout in cone mode"),
        Opt::new(InitId::SparseIndex, "", "sparse-index", "toggle the use of a sparse index"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

static SET_SYNTAX: Syntax<SetId> = Syntax {
    usage: &["git sparse-checkout set [--[no-]cone] [--[no-]sparse-index] [--skip-checks] (--stdin | <patterns>)"],
    options: &[
        Opt::new(SetId::Cone, "", "cone", "initialize the sparse-checkout in cone mode"),
        Opt::new(SetId::SparseIndex, "", "sparse-index", "toggle the use of a sparse index"),
        Opt::new(
            SetId::SkipChecks,
            "",
            "skip-checks",
            "skip some sanity checks on the given paths that might give false positives",
        )
        .no_negation(),
        Opt::new(SetId::Stdin, "", "stdin", "read patterns from standard in").no_negation(),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

static ADD_SYNTAX: Syntax<AddId> = Syntax {
    usage: &["git sparse-checkout add [--skip-checks] (--stdin | <patterns>)"],
    options: &[
        Opt::new(
            AddId::SkipChecks,
            "",
            "skip-checks",
            "skip some sanity checks on the given paths that might give false positives",
        )
        .no_negation(),
        Opt::new(AddId::Stdin, "", "stdin", "read patterns from standard in").no_negation(),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

static REAPPLY_SYNTAX: Syntax<ReapplyId> = Syntax {
    usage: &["git sparse-checkout reapply [--[no-]cone] [--[no-]sparse-index]"],
    options: &[
        Opt::new(ReapplyId::Cone, "", "cone", "initialize the sparse-checkout in cone mode"),
        Opt::new(ReapplyId::SparseIndex, "", "sparse-index", "toggle the use of a sparse index"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

static CLEAN_SYNTAX: Syntax<CleanId> = Syntax {
    usage: &["git sparse-checkout clean [-n|--dry-run]"],
    options: &[
        Opt::new(CleanId::DryRun, "n", "dry-run", "dry run"),
        Opt::new(CleanId::Force, "f", "force", "force"),
        Opt::new(CleanId::Verbose, "v", "verbose", "report each affected file, not just directories"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

static CHECK_RULES_SYNTAX: Syntax<CheckRulesId> = Syntax {
    usage: &["git sparse-checkout check-rules [-z] [--skip-checks][--[no-]cone] [--rules-file <file>]"],
    options: &[
        Opt::new(CheckRulesId::Nul, "z", "", "terminate input and output files by a NUL character"),
        Opt::new(
            CheckRulesId::Cone,
            "",
            "cone",
            "when used with --rules-file interpret patterns as cone mode patterns",
        ),
        Opt::new(CheckRulesId::RulesFile, "", "rules-file", "use patterns in <file> instead of the current ones.")
            .takes("file"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

static EMPTY_SYNTAX: Syntax<()> = Syntax {
    usage: &["git sparse-checkout list"],
    options: &[],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let Some((word, rest)) = arguments.split_first() else {
        return Err(options::usage(TOP_USAGE));
    };
    let bytes = word.as_bytes();
    let sub = match bytes {
        b"list" => Sub::List,
        b"init" => Sub::Init,
        b"set" => Sub::Set,
        b"add" => Sub::Add,
        b"reapply" => Sub::Reapply,
        b"clean" => Sub::Clean,
        b"disable" => Sub::Disable,
        b"check-rules" => Sub::CheckRules,
        b"-h" | b"--help" | b"--help-all" => {
            return Err(Error::Usage { text: format!("usage: {TOP_USAGE}\n").into_bytes(), requested: true });
        }
        _ if bytes.first() == Some(&b'-') => {
            let option = &bytes[1..];
            let usage = TOP_USAGE.as_bytes();
            let text = message([
                &"error: unknown option `" as _,
                &option as _,
                &"'\nusage: " as _,
                &usage as _,
                &"\n" as _,
            ]);
            return Err(Error::Usage { text, requested: false });
        }
        _ => {
            let text = message([
                &"error: unknown subcommand: `" as _,
                &bytes as _,
                &"'\nusage: " as _,
                &TOP_USAGE.as_bytes() as _,
                &"\n" as _,
            ]);
            return Err(Error::Usage { text, requested: false });
        }
    };
    let repository = context.repository()?;
    let notices = Notices::default();
    let result = match sub {
        Sub::List => list(context, &repository, rest),
        Sub::Init => init(context, &repository, rest),
        Sub::Set => set(context, &repository, rest),
        Sub::Add => add(context, &repository, rest),
        Sub::Reapply => reapply(context, &repository, rest),
        Sub::Clean => clean(context, &repository, rest),
        Sub::Disable => disable(context, &repository, rest),
        Sub::CheckRules => check_rules(context, &repository, &notices, rest),
    };
    let _ = notices.write_to(&mut io::stderr().lock());
    result
}

struct Env<'a> {
    repository: &'a Repository,
    odb: Odb,
    refs: Refs,
    index_path: PathBuf,
    prefix: Vec<u8>,
    environment: xgit_core::environment::Environment,
}

fn open_environment<'a>(context: &mut Context<'_>, repository: &'a Repository) -> Result<Env<'a>> {
    let prefix = context.enter_work_tree(repository)?;
    let prefix = prefix.as_bytes().to_vec();
    let directory = context.directory()?.to_owned();
    let refs = Refs::open(repository)?;
    let odb = Odb::open(repository, &context.environment, &directory, &refs)?;
    let index_path = Index::path(repository, &context.environment, &directory);
    Ok(Env {
        repository,
        odb,
        refs,
        index_path,
        prefix,
        environment: context.environment.clone(),
    })
}

fn with_environment<F>(context: &mut Context<'_>, repository: &Repository, f: F) -> Result<u8>
where
    F: FnOnce(&mut Context<'_>, &Env<'_>) -> Result<u8>,
{
    let environment = open_environment(context, repository)?;
    let notices = environment.odb.notices().clone();
    let result = f(context, &environment);
    let _ = notices.write_to(&mut io::stderr().lock());
    result
}

fn read_index(environment: &Env<'_>) -> Result<Index> {
    let mut index = Index::read(&environment.index_path, environment.odb.hash(), environment.odb.notices())?;
    sparse::clear_skip_worktree_from_present_files(
        environment.repository,
        &environment.environment,
        &environment.odb,
        &mut index,
    )?;
    Ok(index)
}

enum Mode {
    No,
    All,
    Cone,
}

fn set_config(
    context: &Context<'_>,
    repository: &Repository,
    notices: &Notices,
    mode: Mode,
) -> Result<ConfigFile> {
    let file =
        sparse::ensure_worktree_config(repository, &context.environment, notices).map_err(sparse::config_error)?;
    let apply: &[u8] = if matches!(mode, Mode::No) { b"false" } else { b"true" };
    sparse::set_worktree_config(repository, &context.environment, notices, file, b"core.sparseCheckout", apply)
        .map_err(sparse::config_error)?;
    let cone: &[u8] = if matches!(mode, Mode::Cone) { b"true" } else { b"false" };
    sparse::set_worktree_config(
        repository,
        &context.environment,
        notices,
        file,
        b"core.sparseCheckoutCone",
        cone,
    )
    .map_err(sparse::config_error)?;
    if matches!(mode, Mode::No) {
        sparse::disable_sparse_index_config(repository, &context.environment, notices, file)
            .map_err(sparse::config_error)?;
    }
    Ok(file)
}

fn update_modes(
    context: &Context<'_>,
    repository: &Repository,
    notices: &Notices,
    cone_mode: Option<bool>,
    sparse_index: Option<bool>,
    settings: &mut SparseSettings,
) -> Result<()> {
    let record_mode = cone_mode.is_some() || !settings.apply_sparse_checkout;
    let cone = match cone_mode {
        Some(cone) => cone,
        None => {
            if settings.apply_sparse_checkout {
                settings.core_sparse_checkout_cone
            } else {
                true
            }
        }
    };
    settings.apply_sparse_checkout = true;
    settings.core_sparse_checkout_cone = cone;
    let mode = if cone { Mode::Cone } else { Mode::All };
    let file = if record_mode {
        set_config(context, repository, notices, mode)?
    } else if repository.format.worktree_config {
        ConfigFile::Worktree
    } else {
        ConfigFile::Common
    };
    if let Some(enable) = sparse_index {
        if enable {
            sparse::enable_sparse_index_config(repository, &context.environment, notices, file)
                .map_err(sparse::config_error)?;
        } else {
            sparse::disable_sparse_index_config(repository, &context.environment, notices, file)
                .map_err(sparse::config_error)?;
        }
        settings.sparse_index = enable;
    }
    Ok(())
}

fn read_lines(reader: &mut dyn BufRead) -> Result<Vec<Vec<u8>>> {
    let mut lines = Vec::new();
    loop {
        let mut line = Vec::new();
        let count = reader
            .read_until(b'\n', &mut line)
            .map_err(|error| Error::fatal(format!("read error from stdin: {error}")))?;
        if count == 0 {
            break;
        }
        if line.last() == Some(&b'\n') {
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
        }
        lines.push(line);
    }
    Ok(lines)
}

fn add_input(
    patterns: &mut PatternList,
    arguments: &[OsString],
    use_stdin: bool,
    cone: bool,
    notices: &Notices,
) -> Result<()> {
    if use_stdin {
        let mut reader = BufReader::new(io::stdin().lock());
        let lines = read_lines(&mut reader)?;
        for line in &lines {
            if cone {
                patterns.add_cone_line(line)?;
            } else {
                patterns.add_plain_line(line, notices);
            }
        }
    } else {
        for argument in arguments {
            if cone {
                patterns.add_cone_line(argument.as_bytes())?;
            } else {
                patterns.add_plain_line(argument.as_bytes(), notices);
            }
        }
    }
    Ok(())
}

fn load_existing(
    repository: &Repository,
    settings: &SparseSettings,
    notices: &Notices,
) -> Result<PatternList> {
    let path = sparse::sparse_checkout_file(repository);
    match PatternList::from_file(
        &path,
        settings.core_sparse_checkout_cone,
        repository.config.flag("core.ignorecase")?.unwrap_or(false),
        notices,
    )? {
        Some(patterns) => Ok(patterns),
        None => Err(Error::fatal("unable to load existing sparse-checkout patterns")),
    }
}

fn write_patterns_and_update(
    context: &Context<'_>,
    environment: &Env<'_>,
    _notices: &Notices,
    patterns: &PatternList,
    settings: SparseSettings,
) -> Result<u8> {
    let sparse_file = sparse::sparse_checkout_file(environment.repository);
    if let Some(parent) = sparse_file.parent() {
        fs::create_dir_all(parent).map_err(|_| Error::fatal("failed to create directory for sparse-checkout file"))?;
    }
    let mut lock = Lock::acquire(&sparse_file, LockOptions::default())?;
    let mut index = read_index(environment)?;
    let outcome = sparse::update_working_directory(
        environment.repository,
        &context.environment,
        &environment.odb,
        &mut index,
        &environment.index_path,
        OsStr::from_bytes(&environment.prefix),
        &UpdateOptions { settings, patterns: Some(patterns), allow_sparse_index: true },
    )?;
    if outcome == UpdateOutcome::WorktreeFailed {
        drop(lock);
        let mut old = read_index(environment)?;
        sparse::update_working_directory(
            environment.repository,
            &context.environment,
            &environment.odb,
            &mut old,
            &environment.index_path,
            OsStr::from_bytes(&environment.prefix),
            &UpdateOptions { settings, patterns: None, allow_sparse_index: true },
        )?;
        return Ok(1);
    }
    let mut text = Vec::new();
    if settings.core_sparse_checkout_cone {
        patterns.write_cone(&mut text);
    } else {
        patterns.write_plain(&mut text);
    }
    lock.write_all(&text).map_err(|error| Error::fatal(format!("unable to write {}: {error}", sparse_file.display())))?;
    lock.commit().map_err(|error| Error::fatal(format!("unable to write {}: {error}", sparse_file.display())))?;
    Ok(0)
}

fn list(context: &mut Context<'_>, repository: &Repository, arguments: &[OsString]) -> Result<u8> {
    with_environment(context, repository, |context, environment| {
        let notices = environment.odb.notices();
    let settings = SparseSettings::from_config(repository, &context.environment)?;
    if !settings.apply_sparse_checkout {
        return Err(Error::fatal("this worktree is not sparse"));
    }
    EMPTY_SYNTAX.parse(&context.environment, arguments)?;
    let path = sparse::sparse_checkout_file(repository);
    let ignore_case = repository.config.flag("core.ignorecase")?.unwrap_or(false);
    let patterns =
        PatternList::from_file(&path, settings.core_sparse_checkout_cone, ignore_case, notices)?;
    match patterns {
        Some(patterns) => {
            let mut out = Vec::new();
            patterns.list(&mut out);
            context.write(&out)?;
        }
        None => notices.warning("this worktree is not sparse (sparse-checkout file may not exist)"),
    }
    Ok(0)

    })
}


fn init(context: &mut Context<'_>, repository: &Repository, arguments: &[OsString]) -> Result<u8> {
    with_environment(context, repository, |context, environment| {
        let notices = environment.odb.notices();
    let parsed = INIT_SYNTAX.parse(&context.environment, arguments)?;
    let mut cone_mode = None;
    let mut sparse_index = None;
    for event in parsed.events {
        match event.id {
            InitId::Cone => cone_mode = Some(!event.negated),
            InitId::SparseIndex => sparse_index = Some(!event.negated),
        }
    }
    let mut settings = SparseSettings::from_config(repository, &context.environment)?;
    update_modes(context, repository, notices, cone_mode, sparse_index, &mut settings)?;
    let sparse_file = sparse::sparse_checkout_file(repository);
    let ignore_case = repository.config.flag("core.ignorecase")?.unwrap_or(false);
    let exists = PatternList::from_file(&sparse_file, false, ignore_case, notices)?.is_some();
    if exists {
        let mut index = read_index(environment)?;
        let outcome = sparse::update_working_directory(
            repository,
            &context.environment,
            &environment.odb,
            &mut index,
            &environment.index_path,
            OsStr::from_bytes(&environment.prefix),
            &UpdateOptions { settings, patterns: None, allow_sparse_index: true },
        )?;
        return Ok(match outcome {
            UpdateOutcome::Updated => 0,
            UpdateOutcome::WorktreeFailed => 1,
        });
    }
    let head = matches!(
        environment.refs.resolve(b"HEAD")?,
        Resolution::Found { oid, .. } if !oid.is_null()
    );
    if !head {
        if let Some(parent) = sparse_file.parent() {
            fs::create_dir_all(parent)
                .map_err(|_| Error::fatal("unable to create leading directories of sparse-checkout file"))?;
        }
        let mut lock = Lock::acquire(&sparse_file, LockOptions::default())?;
        lock.write_all(b"/*\n!/*/\n")
            .map_err(|_| Error::fatal(format!("failed to open '{}'", sparse_file.display())))?;
        lock.commit()
            .map_err(|_| Error::fatal(format!("unable to write {}", sparse_file.display())))?;
        return Ok(0);
    }
    let mut patterns = PatternList::new(false);
    patterns.add_pattern(b"/*", notices);
    patterns.add_pattern(b"!/*/", notices);
    patterns.set_use_cone_patterns(true);
    write_patterns_and_update(context, environment, notices, &patterns, settings)

    })
}


fn set(context: &mut Context<'_>, repository: &Repository, arguments: &[OsString]) -> Result<u8> {
    with_environment(context, repository, |context, environment| {
        let notices = environment.odb.notices();
    let parsed = SET_SYNTAX.parse(&context.environment, arguments)?;
    let mut cone_mode = None;
    let mut sparse_index = None;
    let mut skip_checks = false;
    let mut use_stdin = false;
    for event in parsed.events {
        match event.id {
            SetId::Cone => cone_mode = Some(!event.negated),
            SetId::SparseIndex => sparse_index = Some(!event.negated),
            SetId::SkipChecks => skip_checks = !event.negated,
            SetId::Stdin => use_stdin = !event.negated,
        }
    }
    let mut settings = SparseSettings::from_config(repository, &context.environment)?;
    update_modes(context, repository, notices, cone_mode, sparse_index, &mut settings)?;
    let index = read_index(environment)?;
    let mut args = parsed.arguments;
    let mut patterns = PatternList::new(settings.core_sparse_checkout_cone);
    if !settings.core_sparse_checkout_cone && !use_stdin && args.is_empty() {
        patterns.add_plain_line(b"/*", notices);
        patterns.add_plain_line(b"!/*/", notices);
    } else {
        sanitize_paths(
            repository,
            &mut args,
            &environment.prefix,
            settings.core_sparse_checkout_cone,
            skip_checks,
            &index,
            notices,
        )?;
        add_input(
            &mut patterns,
            &args,
            use_stdin,
            settings.core_sparse_checkout_cone,
            notices,
        )?;
    }
    write_patterns_and_update(context, environment, notices, &patterns, settings)

    })
}


fn add(context: &mut Context<'_>, repository: &Repository, arguments: &[OsString]) -> Result<u8> {
    with_environment(context, repository, |context, environment| {
        let notices = environment.odb.notices();
    let settings = SparseSettings::from_config(repository, &context.environment)?;
    if !settings.apply_sparse_checkout {
        return Err(Error::fatal("no sparse-checkout to add to"));
    }
    let parsed = ADD_SYNTAX.parse(&context.environment, arguments)?;
    let mut skip_checks = false;
    let mut use_stdin = false;
    for event in parsed.events {
        match event.id {
            AddId::SkipChecks => skip_checks = !event.negated,
            AddId::Stdin => use_stdin = !event.negated,
        }
    }
    let index = read_index(environment)?;
    let mut args = parsed.arguments;
    sanitize_paths(
        repository,
        &mut args,
        &environment.prefix,
        settings.core_sparse_checkout_cone,
        skip_checks,
        &index,
        notices,
    )?;
    let patterns = if settings.core_sparse_checkout_cone {
        let mut patterns = PatternList::new(true);
        add_input(&mut patterns, &args, use_stdin, true, notices)?;
        let existing = load_existing(repository, &settings, notices)?;
        if !existing.use_cone_patterns() {
            return Err(Error::fatal("existing sparse-checkout patterns do not use cone mode"));
        }
        patterns.merge_existing(&existing);
        patterns
    } else {
        let mut patterns = load_existing(repository, &settings, notices)?;
        add_input(&mut patterns, &args, use_stdin, false, notices)?;
        patterns
    };
    write_patterns_and_update(context, environment, notices, &patterns, settings)

    })
}


fn reapply(context: &mut Context<'_>, repository: &Repository, arguments: &[OsString]) -> Result<u8> {
    with_environment(context, repository, |context, environment| {
        let notices = environment.odb.notices();
    let mut settings = SparseSettings::from_config(repository, &context.environment)?;
    if !settings.apply_sparse_checkout {
        return Err(Error::fatal("must be in a sparse-checkout to reapply sparsity patterns"));
    }
    let parsed = REAPPLY_SYNTAX.parse(&context.environment, arguments)?;
    let mut cone_mode = None;
    let mut sparse_index = None;
    for event in parsed.events {
        match event.id {
            ReapplyId::Cone => cone_mode = Some(!event.negated),
            ReapplyId::SparseIndex => sparse_index = Some(!event.negated),
        }
    }
    update_modes(context, repository, notices, cone_mode, sparse_index, &mut settings)?;
    let mut index = read_index(environment)?;
    let outcome = sparse::update_working_directory(
        repository,
        &context.environment,
        &environment.odb,
        &mut index,
        &environment.index_path,
        OsStr::from_bytes(&environment.prefix),
        &UpdateOptions { settings, patterns: None, allow_sparse_index: true },
    )?;
    Ok(match outcome {
        UpdateOutcome::Updated => 0,
        UpdateOutcome::WorktreeFailed => 1,
    })

    })
}


fn clean(context: &mut Context<'_>, repository: &Repository, arguments: &[OsString]) -> Result<u8> {
    with_environment(context, repository, |context, environment| {
    let settings = SparseSettings::from_config(repository, &context.environment)?;
    if !settings.apply_sparse_checkout {
        return Err(Error::fatal("must be in a sparse-checkout to clean directories"));
    }
    if !settings.core_sparse_checkout_cone {
        return Err(Error::fatal("must be in a cone-mode sparse-checkout to clean directories"));
    }
    let parsed = CLEAN_SYNTAX.parse(&context.environment, arguments)?;
    let mut dry_run = false;
    let mut force = false;
    let mut verbose = false;
    for event in parsed.events {
        match event.id {
            CleanId::DryRun => dry_run = !event.negated,
            CleanId::Force => force = !event.negated,
            CleanId::Verbose => verbose = !event.negated,
        }
    }
    let require_force = repository.config.flag("clean.requireforce")?.unwrap_or(true);
    if require_force && !force && !dry_run {
        return Err(Error::fatal("for safety, refusing to clean without one of --force or --dry-run"));
    }
    let mut index = read_index(environment)?;
    let Some(out) = sparse::clean_directories(
        repository,
        &environment.odb,
        &mut index,
        settings,
        CleanOptions { dry_run, verbose },
    )?
    else {
        return Err(Error::fatal(
            "failed to convert index to a sparse index; resolve merge conflicts and try again",
        ));
    };
    context.write(&out)?;
    Ok(0)

    })
}


fn disable(context: &mut Context<'_>, repository: &Repository, arguments: &[OsString]) -> Result<u8> {
    with_environment(context, repository, |context, environment| {
        let notices = environment.odb.notices();
    EMPTY_SYNTAX.parse(&context.environment, arguments)?;
    let mut settings = SparseSettings::from_config(repository, &context.environment)?;
    settings.apply_sparse_checkout = true;
    settings.sparse_index = false;
    let mut index = read_index(environment)?;
    let mut patterns = PatternList::new(false);
    patterns.add_pattern(b"/*", notices);
    let outcome = sparse::update_working_directory(
        repository,
        &context.environment,
        &environment.odb,
        &mut index,
        &environment.index_path,
        OsStr::from_bytes(&environment.prefix),
        &UpdateOptions { settings, patterns: Some(&patterns), allow_sparse_index: false },
    )?;
    if outcome == UpdateOutcome::WorktreeFailed {
        return Err(Error::fatal("error while refreshing working directory"));
    }
    set_config(context, repository, notices, Mode::No)?;
    Ok(0)

    })
}


fn check_rules(
    context: &mut Context<'_>,
    repository: &Repository,
    notices: &Notices,
    arguments: &[OsString],
) -> Result<u8> {
    let parsed = CHECK_RULES_SYNTAX.parse(&context.environment, arguments)?;
    let mut null_terminated = false;
    let mut cone_mode = None;
    let mut rules_file = None;
    for event in parsed.events {
        match event.id {
            CheckRulesId::Nul => null_terminated = !event.negated,
            CheckRulesId::Cone => cone_mode = Some(!event.negated),
            CheckRulesId::RulesFile => rules_file = event.value.clone(),
        }
    }
    let settings = SparseSettings::from_config(repository, &context.environment)?;
    if rules_file.is_some() && cone_mode.is_none() {
        cone_mode = Some(true);
    }
    let cone = match cone_mode {
        Some(cone) => cone,
        None => {
            if settings.apply_sparse_checkout {
                settings.core_sparse_checkout_cone
            } else {
                true
            }
        }
    };
    let patterns = match &rules_file {
        Some(file) => {
            let path = PathBuf::from(file);
            let content = fs::read(&path)
                .map_err(|_| Error::fatal(format!("could not open '{}'", path.display())))?;
            let mut patterns = PatternList::new(cone);
            let mut reader: &[u8] = &content;
            let lines = read_lines(&mut reader)?;
            for line in &lines {
                if cone {
                    patterns.add_cone_line(line)?;
                } else {
                    patterns.add_plain_line(line, notices);
                }
            }
            add_input(&mut patterns, &parsed.arguments, false, cone, notices)?;
            patterns
        }
        None => {
            let path = sparse::sparse_checkout_file(repository);
            let ignore_case = repository.config.flag("core.ignorecase")?.unwrap_or(false);
            match PatternList::from_file(&path, cone, ignore_case, notices)? {
                Some(patterns) => patterns,
                None => return Err(Error::fatal("unable to load existing sparse-checkout patterns")),
            }
        }
    };
    let delimiter = if null_terminated { 0 } else { b'\n' };
    let mut input = BufReader::new(io::stdin().lock());
    loop {
        let mut line = Vec::new();
        let count = input
            .read_until(delimiter, &mut line)
            .map_err(|error| Error::fatal(format!("read error from stdin: {error}")))?;
        if count == 0 {
            break;
        }
        if line.last() == Some(&delimiter) {
            line.pop();
            if !null_terminated && line.last() == Some(&b'\r') {
                line.pop();
            }
        }
        let path = if !null_terminated && line.first() == Some(&b'"') {
            match xgit_core::quote::unquote_c_style(&line) {
                Some((unquoted, _)) => unquoted,
                None => {
                    return Err(Error::Fatal(message([
                        &"unable to unquote C-style string '" as _,
                        &line as _,
                        &"'" as _,
                    ])));
                }
            }
        } else {
            line
        };
        if patterns.path_in_sparse_checkout(&path) {
            let mut out = Vec::new();
            if null_terminated {
                out.extend_from_slice(&path);
                out.push(0);
            } else {
                xgit_core::quote::quote_c_style(&path, false, &mut out);
                out.push(b'\n');
            }
            context.write(&out)?;
            context.out.flush().map_err(|error| crate::context::write_error(&error))?;
        }
    }
    Ok(0)
}

fn sanitize_paths(
    repository: &Repository,
    arguments: &mut [OsString],
    prefix: &[u8],
    cone: bool,
    skip_checks: bool,
    index: &Index,
    notices: &Notices,
) -> Result<()> {
    if arguments.is_empty() {
        return Ok(());
    }
    if !prefix.is_empty() && cone {
        for argument in arguments.iter_mut() {
            let converted = path::prefix_path(repository, prefix, argument.as_bytes())?;
            *argument = OsString::from_vec(converted);
        }
    }
    if skip_checks {
        return Ok(());
    }
    if !prefix.is_empty() && !cone {
        return Err(Error::fatal("please run from the toplevel directory in non-cone mode"));
    }
    if cone {
        for argument in arguments.iter() {
            let bytes = argument.as_bytes();
            if bytes.first() == Some(&b'/') {
                return Err(Error::fatal("specify directories rather than patterns (no leading slash)"));
            }
            if bytes.first() == Some(&b'!') {
                return Err(Error::fatal(
                    "specify directories rather than patterns.  If your directory starts with a '!', pass --skip-checks",
                ));
            }
            if bytes.iter().any(|&byte| matches!(byte, b'*' | b'?' | b'[' | b']')) {
                return Err(Error::fatal(
                    "specify directories rather than patterns.  If your directory really has any of '*?[]\\' in it, pass --skip-checks",
                ));
            }
        }
    }
    for argument in arguments.iter() {
        let bytes = argument.as_bytes();
        let found = match index.find(bytes, xgit_core::index::Stage::Merged) {
            Ok(found) => found,
            Err(Error::Unsupported(_)) => None,
            Err(error) => return Err(error),
        };
        let Some(entry) = found else { continue };
        if entry.mode.is_directory() {
            continue;
        }
        if cone {
            return Err(Error::Fatal(message([
                &"'" as _,
                &bytes as _,
                &"' is not a directory; to treat it as a directory anyway, rerun with --skip-checks" as _,
            ])));
        }
        notices.warning(message([
            &"pass a leading slash before paths such as '" as _,
            &bytes as _,
            &"' if you want a single file (see NON-CONE PROBLEMS in the git-sparse-checkout manual)." as _,
        ]));
    }
    Ok(())
}
