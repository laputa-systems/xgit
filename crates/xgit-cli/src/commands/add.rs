//! `git add`: stage changes from the worktree into the index.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use xgit_core::add::{self, Options};
use xgit_core::convert::Precompose;
use xgit_core::environment::Environment;
use xgit_core::index::{FullIndex, Index, Worktree, WritePolicy};
use xgit_core::lockfile::Lock;
use xgit_core::odb::Notices;
use xgit_core::odb::Odb;
use xgit_core::pathspec::{Global, Magic, ParseFlags, ParseOptions, Pathspec};
use xgit_core::quote;
use xgit_core::refs::Refs;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{self, Event, Opt, Rules, Syntax};

struct FlushNotices(Notices);

impl Drop for FlushNotices {
    fn drop(&mut self) {
        let _ = self.0.write_to(&mut io::stderr().lock());
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Group,
    DryRun,
    Verbose,
    Interactive,
    Patch,
    AutoAdvance,
    Unified,
    InterHunkContext,
    Edit,
    Force,
    Update,
    Renormalize,
    Resolved,
    IntentToAdd,
    All,
    IgnoreRemoval,
    Refresh,
    IgnoreErrors,
    IgnoreMissing,
    Sparse,
    Chmod,
    WarnEmbeddedRepo,
    PathspecFromFile,
    PathspecFileNul,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git add [<options>] [--] <pathspec>..."],
    options: &[
        Opt::new(Id::DryRun, "n", "dry-run", "dry run"),
        Opt::new(Id::Verbose, "v", "verbose", "be verbose"),
        Opt::group(Id::Group, ""),
        Opt::new(Id::Interactive, "i", "interactive", "interactive picking"),
        Opt::new(Id::Patch, "p", "patch", "select hunks interactively"),
        Opt::new(
            Id::AutoAdvance,
            "",
            "auto-advance",
            "auto advance to the next file when selecting hunks interactively",
        ),
        Opt::new(Id::Unified, "U", "unified", "generate diffs with <n> lines context")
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
        Opt::new(Id::Edit, "e", "edit", "edit current diff and apply"),
        Opt::new(Id::Force, "f", "force", "allow adding otherwise ignored files"),
        Opt::new(Id::Update, "u", "update", "update tracked files"),
        Opt::new(
            Id::Renormalize,
            "",
            "renormalize",
            "renormalize EOL of tracked files (implies -u)",
        ),
        Opt::new(
            Id::Resolved,
            "",
            "resolved",
            "add conflict-resolved tracked files",
        ),
        Opt::new(
            Id::IntentToAdd,
            "N",
            "intent-to-add",
            "record only the fact that the path will be added later",
        ),
        Opt::new(
            Id::All,
            "A",
            "all",
            "add changes from all tracked and untracked files",
        ),
        Opt::new(
            Id::IgnoreRemoval,
            "",
            "ignore-removal",
            "ignore paths removed in the working tree (same as --no-all)",
        ),
        Opt::new(Id::Refresh, "", "refresh", "don't add, only refresh the index"),
        Opt::new(
            Id::IgnoreErrors,
            "",
            "ignore-errors",
            "just skip files which cannot be added because of errors",
        ),
        Opt::new(
            Id::IgnoreMissing,
            "",
            "ignore-missing",
            "check if - even missing - files are ignored in dry run",
        ),
        Opt::new(
            Id::Sparse,
            "",
            "sparse",
            "allow updating entries outside of the sparse-checkout cone",
        ),
        Opt::new(
            Id::Chmod,
            "",
            "chmod",
            "override the executable bit of the listed files",
        )
        .takes("(+|-)x"),
        Opt::new(
            Id::WarnEmbeddedRepo,
            "",
            "warn-embedded-repo",
            "warn when adding an embedded repository",
        )
        .hidden(),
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
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

struct ParsedAdd {
    dry_run: bool,
    verbose: i32,
    add_interactive: bool,
    patch_interactive: bool,
    edit_interactive: bool,
    auto_advance: bool,
    context: i32,
    interhunk_context: i32,
    ignored_too: i32,
    take_worktree_changes: bool,
    add_renormalize: bool,
    add_resolved: bool,
    intent_to_add: bool,
    addremove_explicit: i32,
    refresh_only: bool,
    ignore_add_errors: bool,
    ignore_missing: bool,
    include_sparse: bool,
    chmod: Option<OsString>,
    warn_on_embedded_repo: bool,
    pathspec_from_file: Option<OsString>,
    pathspec_file_nul: bool,
}

impl ParsedAdd {
    fn new(default_ignore_errors: bool) -> Self {
        Self {
            dry_run: false,
            verbose: 0,
            add_interactive: false,
            patch_interactive: false,
            edit_interactive: false,
            auto_advance: true,
            context: -1,
            interhunk_context: -1,
            ignored_too: 0,
            take_worktree_changes: false,
            add_renormalize: false,
            add_resolved: false,
            intent_to_add: false,
            addremove_explicit: -1,
            refresh_only: false,
            ignore_add_errors: default_ignore_errors,
            ignore_missing: false,
            include_sparse: false,
            chmod: None,
            warn_on_embedded_repo: true,
            pathspec_from_file: None,
            pathspec_file_nul: false,
        }
    }

    fn apply(&mut self, event: Event<Id>) -> Result<()> {
        let on = !event.negated;
        match event.id {
            Id::Group => {}
            Id::DryRun => self.dry_run = on,
            Id::Verbose => self.verbose += if on { 1 } else { -1 },
            Id::Interactive => self.add_interactive = on,
            Id::Patch => self.patch_interactive = on,
            Id::AutoAdvance => self.auto_advance = on,
            Id::Unified => {
                self.context = options::small_integer("option `unified'", event.value.as_deref())?
            }
            Id::InterHunkContext => {
                self.interhunk_context =
                    options::small_integer("option `inter-hunk-context'", event.value.as_deref())?
            }
            Id::Edit => self.edit_interactive = on,
            Id::Force => self.ignored_too += if on { 1 } else { -1 },
            Id::Update => self.take_worktree_changes = on,
            Id::Renormalize => self.add_renormalize = on,
            Id::Resolved => self.add_resolved = on,
            Id::IntentToAdd => self.intent_to_add = on,
            Id::All => self.addremove_explicit = if on { 1 } else { 0 },
            Id::IgnoreRemoval => self.addremove_explicit = if on { 0 } else { 1 },
            Id::Refresh => self.refresh_only = on,
            Id::IgnoreErrors => self.ignore_add_errors = on,
            Id::IgnoreMissing => self.ignore_missing = on,
            Id::Sparse => self.include_sparse = on,
            Id::Chmod => self.chmod = event.value,
            Id::WarnEmbeddedRepo => self.warn_on_embedded_repo = on,
            Id::PathspecFromFile => self.pathspec_from_file = event.value,
            Id::PathspecFileNul => self.pathspec_file_nul = on,
        }
        Ok(())
    }
}

fn default_ignore_errors(config: &xgit_core::config::Config) -> Result<bool> {
    let mut result = false;
    for entry in config.entries() {
        if entry.key == b"add.ignoreerrors" || entry.key == b"add.ignore-errors" {
            result = entry.flag()?;
        }
    }
    Ok(result)
}

fn incompatible_options(parsed: &ParsedAdd) -> Result<()> {
    let mut names = Vec::new();
    if parsed.take_worktree_changes {
        names.push("-u/--update");
    }
    if parsed.addremove_explicit > 0 {
        names.push("-A/--all");
    }
    if parsed.add_resolved {
        names.push("--resolved");
    }
    match names.as_slice() {
        [] | [_] => Ok(()),
        [one, two] => Err(Error::fatal(format!(
            "options '{one}' and '{two}' cannot be used together"
        ))),
        _ => {
            let last = names.pop().unwrap_or_default();
            let joined = names.join("', '");
            Err(Error::fatal(format!(
                "options '{joined}', and '{last}' cannot be used together"
            )))
        }
    }
}

fn pathspec_options<'a>(
    repository: &'a xgit_core::repository::Repository,
    context: &Environment,
    prefix: &'a [u8],
) -> Result<ParseOptions<'a>> {
    Ok(ParseOptions {
        flags: ParseFlags {
            prefer_full: true,
            symlink_leading_path: true,
            ..ParseFlags::default()
        },
        globals: Global::from_environment(context)?,
        prefix: (!prefix.is_empty()).then_some(prefix),
        work_tree: repository.work_tree.as_deref(),
        git_dir: Some(repository.git_dir.as_path()),
    })
}

fn pathspec_file_lines(file: &OsStr, nul: bool) -> Result<Vec<Vec<u8>>> {
    let mut data = Vec::new();
    if file.as_bytes() == b"-" {
        io::stdin()
            .lock()
            .read_to_end(&mut data)
            .map_err(|error| Error::fatal(format!("read error from stdin: {}", xgit_core::error::errno_text(&error))))?;
    } else {
        let path = Path::new(file);
        data = fs::read(path).map_err(|error| Error::io("could not open", path, &error))?;
    }
    let delimiter = if nul { b'\0' } else { b'\n' };
    let mut lines = Vec::new();
    let mut start = 0usize;
    while start < data.len() {
        let Some(offset) = data[start..].iter().position(|&byte| byte == delimiter) else {
            let mut line = data[start..].to_vec();
            if !nul && line.last() == Some(&b'\r') {
                line.pop();
            }
            lines.push(line);
            break;
        };
        let mut line = data[start..start + offset].to_vec();
        if !nul && line.last() == Some(&b'\r') {
            line.pop();
        }
        lines.push(line);
        start += offset + 1;
    }
    if !nul {
        for line in &mut lines {
            if line.first() == Some(&b'"') {
                let Some((unquoted, _)) = quote::unquote_c_style(line) else {
                    return Err(Error::fatal(
                        xgit_core::error::message([&"line is badly quoted: " as _, &line.as_slice() as _]),
                    ));
                };
                *line = unquoted;
            }
        }
    }
    Ok(lines)
}

fn parse_pathspec_from_file(
    repository: &xgit_core::repository::Repository,
    environment: &Environment,
    prefix: &[u8],
    file: &OsStr,
    nul: bool,
) -> Result<Pathspec> {
    let lines = pathspec_file_lines(file, nul)?;
    let borrowed: Vec<&[u8]> = lines.iter().map(Vec::as_slice).collect();
    let parse_options = pathspec_options(repository, environment, prefix)?;
    Pathspec::parse_with_attrs(&parse_options, Magic::NONE, &borrowed)
}

fn answer_help(environment: &Environment, arguments: &[OsString]) -> Option<Result<u8>> {
    matches!(arguments, [word] if word == "-h" || word == "--help-all")
        .then(|| SYNTAX.parse(environment, arguments).map(|_| 0))
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    if let Some(answer) = answer_help(&context.environment, arguments) {
        return answer;
    }
    let repository = context.repository()?;
    let precompose = Precompose::from_config(&repository.config)?;
    let arguments = precompose.arguments(arguments);
    let default_ignore = default_ignore_errors(&repository.config)?;
    let parsed_options = SYNTAX.parse(&context.environment, &arguments)?;
    let mut parsed = ParsedAdd::new(default_ignore);
    for event in parsed_options.events {
        parsed.apply(event)?;
    }
    if parsed.context < -1 {
        return Err(Error::fatal("'--unified' cannot be negative"));
    }
    if parsed.interhunk_context < -1 {
        return Err(Error::fatal("'--inter-hunk-context' cannot be negative"));
    }
    if parsed.patch_interactive {
        parsed.add_interactive = true;
    }
    if parsed.add_interactive {
        if parsed.dry_run {
            return Err(Error::fatal(
                "options '--dry-run' and '--interactive/--patch' cannot be used together",
            ));
        }
        if parsed.pathspec_from_file.is_some() {
            return Err(Error::fatal(
                "options '--pathspec-from-file' and '--interactive/--patch' cannot be used together",
            ));
        }
    } else {
        if parsed.context != -1 {
            return Err(Error::fatal(
                "the option '--unified' requires '--interactive/--patch'",
            ));
        }
        if parsed.interhunk_context != -1 {
            return Err(Error::fatal(
                "the option '--inter-hunk-context' requires '--interactive/--patch'",
            ));
        }
        if !parsed.auto_advance {
            return Err(Error::fatal(
                "the option '--no-auto-advance' requires '--interactive/--patch'",
            ));
        }
    }
    if parsed.edit_interactive && parsed.pathspec_from_file.is_some() {
        return Err(Error::fatal(
            "options '--pathspec-from-file' and '--edit' cannot be used together",
        ));
    }
    let mut addremove = if parsed.addremove_explicit >= 0 {
        parsed.addremove_explicit != 0
    } else {
        !parsed.take_worktree_changes
    };
    incompatible_options(&parsed)?;
    if !parsed.dry_run && parsed.ignore_missing {
        return Err(Error::fatal(
            "the option '--ignore-missing' requires '--dry-run'",
        ));
    }
    let chmod = match &parsed.chmod {
        None => None,
        Some(value) if value.as_bytes() == b"+x" => Some(true),
        Some(value) if value.as_bytes() == b"-x" => Some(false),
        Some(value) => {
            return Err(Error::fatal(xgit_core::error::message([
                &"--chmod param '" as _,
                &value.as_bytes() as _,
                &"' must be either -x or +x" as _,
            ])));
        }
    };
    let prefix = context.enter_work_tree(&repository)?;
    let prefix_bytes = precompose.bytes(prefix.as_bytes());
    let directory = context.directory()?.to_owned();
    let parse_options = pathspec_options(&repository, &context.environment, &prefix_bytes)?;
    let path_arguments: Vec<&[u8]> = parsed_options
        .arguments
        .iter()
        .map(|argument| argument.as_bytes())
        .collect();
    if parsed.add_interactive {
        let pathspec = Pathspec::parse(&parse_options, Magic::NONE, &path_arguments)?;
        let refs = Refs::open(&repository)?;
        let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
        let mut input = io::stdin().lock();
        let mut err = io::stderr().lock();
        let options = xgit_core::interactive::Options {
            context: parsed.context,
            interhunkcontext: parsed.interhunk_context,
            auto_advance: parsed.auto_advance,
        };
        let result = if parsed.patch_interactive {
            xgit_core::interactive::run_add_p(
                &context.environment,
                &repository,
                &odb,
                &directory,
                &prefix_bytes,
                &pathspec,
                options,
                &mut input,
                context.out,
                &mut err,
            )
        } else {
            xgit_core::interactive::run_add_i(
                &context.environment,
                &repository,
                &odb,
                &directory,
                &prefix_bytes,
                &pathspec,
                options,
                &mut input,
                context.out,
                &mut err,
            )
        };
        let _ = odb.notices().write_to(&mut err);
        let _ = context.out.flush();
        return result;
    }
    if parsed.edit_interactive {
        let pathspec = Pathspec::parse(&parse_options, Magic::NONE, &path_arguments)?;
        let refs = Refs::open(&repository)?;
        let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
        let mut err = io::stderr().lock();
        let result = xgit_core::interactive::run_edit(
            &context.environment,
            &repository,
            &odb,
            &directory,
            &prefix_bytes,
            &pathspec,
            context.out,
            &mut err,
        );
        let _ = odb.notices().write_to(&mut err);
        let _ = context.out.flush();
        return result;
    }
    let mut pathspec = Pathspec::parse_with_attrs(&parse_options, Magic::NONE, &path_arguments)?;
    if let Some(file) = &parsed.pathspec_from_file {
        if !pathspec.items.is_empty() {
            return Err(Error::fatal(
                "'--pathspec-from-file' and pathspec arguments cannot be used together",
            ));
        }
        pathspec = parse_pathspec_from_file(
            &repository,
            &context.environment,
            &prefix_bytes,
            file,
            parsed.pathspec_file_nul,
        )?;
    } else if parsed.pathspec_file_nul {
        return Err(Error::fatal(
            "the option '--pathspec-file-nul' requires '--pathspec-from-file'",
        ));
    }
    if !parsed.take_worktree_changes && !parsed.add_resolved && parsed.addremove_explicit < 0
        && !pathspec.items.is_empty()
    {
        addremove = true;
    }
    let require_pathspec = !(parsed.take_worktree_changes
        || parsed.addremove_explicit > 0
        || parsed.add_resolved);
    let options = Options {
        verbose: parsed.verbose > 0,
        dry_run: parsed.dry_run,
        ignore_add_errors: parsed.ignore_add_errors,
        intent_to_add: parsed.intent_to_add,
        take_worktree_changes: parsed.take_worktree_changes,
        addremove,
        add_renormalize: parsed.add_renormalize,
        add_resolved: parsed.add_resolved,
        refresh_only: parsed.refresh_only,
        ignored_too: parsed.ignored_too > 0,
        include_sparse: parsed.include_sparse,
        ignore_missing: parsed.ignore_missing,
        warn_on_embedded_repo: parsed.warn_on_embedded_repo,
        chmod,
        prefix: prefix_bytes.clone(),
        require_pathspec,
    };
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
    let _flush_notices = FlushNotices(odb.notices().clone());
    let index_path = Index::path(&repository, &context.environment, &directory);
    let prefix_os = OsStr::from_bytes(&prefix_bytes);
    let policy = WritePolicy::load(&repository, &context.environment, prefix_os, &Notices::default())?;
    let lock = Lock::acquire(&index_path, policy.lock_options())?;
    let mut index = Index::read_with_sparsity(
        &repository,
        &context.environment,
        &odb,
        &index_path,
        FullIndex::NotRequired,
    )?;
    policy.prepare(&mut index)?;
    let worktree = Worktree::open(&repository, &context.environment, &odb)?;
    worktree.begin_transaction()?;
    let outcome = add::run(
        &repository,
        &context.environment,
        &odb,
        &mut index,
        &worktree,
        &pathspec,
        &options,
        context.out,
    );
    let result = match outcome {
        Ok(status) => (|| -> Result<u8> {
            worktree.commit_transaction()?;
            if index.is_changed() {
                index.write(
                    lock,
                    &policy,
                    &worktree,
                    odb.notices(),
                    || Error::fatal("unable to write new index file"),
                )?;
            }
            Ok(status)
        })(),
        Err(error) => {
            worktree.abort_transaction();
            Err(error)
        }
    };
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_is_answered_without_a_repository() {
        for (word, hidden) in [("-h", false), ("--help-all", true)] {
            let answer = answer_help(&Environment::default(), &[OsString::from(word)]);
            let Some(Err(Error::Usage { text, requested: true })) = answer else {
                panic!("{word} was not answered as requested usage");
            };
            let text = String::from_utf8(text).unwrap();
            assert!(text.starts_with("usage: git add [<options>] [--] <pathspec>...\n\n"));
            assert!(text.contains("-v, --[no-]verbose    be verbose\n\n    -i,"));
            assert_eq!(text.contains("--[no-]warn-embedded-repo"), hidden);
        }
        for arguments in [
            vec![OsString::from("-h"), OsString::from("x")],
            vec![OsString::from("-n")],
            vec![],
        ] {
            assert!(answer_help(&Environment::default(), &arguments).is_none());
        }
    }
}
