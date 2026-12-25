use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use xgit_core::config::Config;
use xgit_core::error::{errno_text, message};
use xgit_core::odb::Notices;
use xgit_core::oid::HashKind;
use xgit_core::permissions::Sharing;
use xgit_core::repo::{self, Request, create_parents};
use xgit_core::repository::shared_directory;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Template,
    Bare,
    Shared,
    Quiet,
    SeparateGitDir,
    InitialBranch,
    ObjectFormat,
    RefStorageFormat,
    ObjectStorageFormat,
}

const USAGE: &str = "\
git init [-q | --quiet] [--bare] [--template=<template-directory>]
         [--separate-git-dir <git-dir>] [--object-format=<format>]
         [--ref-storage-format=<format>] [--object-storage-format=<format>]
         [-b <branch-name> | --initial-branch=<branch-name>]
         [--shared[=<permissions>]] [<directory>]";

const SYNTAX: Syntax<Id> = Syntax {
    usage: &[USAGE],
    options: &[
        Opt::new(Id::Template, "", "template", "directory from which templates will be used").takes("template-directory"),
        Opt::new(Id::Bare, "", "bare", "create a bare repository"),
        Opt::new(Id::Shared, "", "shared", "specify that the git repository is to be shared amongst several users")
            .may_take("permissions")
            .no_negation(),
        Opt::new(Id::Quiet, "q", "quiet", "be quiet"),
        Opt::new(Id::SeparateGitDir, "", "separate-git-dir", "separate git dir from working tree").takes("gitdir"),
        Opt::new(Id::InitialBranch, "b", "initial-branch", "override the name of the initial branch").takes("name"),
        Opt::new(Id::ObjectFormat, "", "object-format", "specify the hash algorithm to use").takes("hash"),
        Opt::new(Id::RefStorageFormat, "", "ref-storage-format", "specify the reference storage format to use")
            .takes("format"),
        Opt::new(Id::RefStorageFormat, "", "ref-format", "alias of --ref-storage-format").takes("format").hidden(),
        Opt::new(Id::ObjectStorageFormat, "", "object-storage-format", "specify the object storage format to use")
            .takes("format"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Default)]
struct Options {
    template: Option<OsString>,
    is_bare: Option<bool>,
    sharing: Option<Sharing>,
    quiet: bool,
    separate_git_dir: Option<OsString>,
    initial_branch: Option<OsString>,
    object_format: Option<OsString>,
    refs: Option<OsString>,
    objects: Option<OsString>,
}

pub fn run(context: &mut Context<'_>, words: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, words)?;
    let mut options = Options { is_bare: context.is_forced_bare.then_some(true), ..Options::default() };
    for event in parsed.events {
        let value = event.value;
        match event.id {
            Id::Template => options.template = value,
            Id::Bare => options.is_bare = Some(!event.negated),
            Id::Shared => {
                options.sharing = Some(match value {
                    Some(value) => Sharing::parse(value.as_bytes())?,
                    None => Sharing::parse(b"group")?,
                });
            }
            Id::Quiet => options.quiet = !event.negated,
            Id::SeparateGitDir => options.separate_git_dir = value,
            Id::InitialBranch => options.initial_branch = value,
            Id::ObjectFormat => options.object_format = value,
            Id::RefStorageFormat => options.refs = value,
            Id::ObjectStorageFormat => options.objects = value,
        }
    }
    let notices = Notices::default();
    let created = init(context, options, &parsed.arguments, &notices);
    let _ = notices.write_to(&mut io::stderr().lock());
    created
}

fn init(context: &mut Context<'_>, options: Options, arguments: &[OsString], notices: &Notices) -> Result<u8> {
    let is_bare_option = options.is_bare == Some(true);
    if options.separate_git_dir.is_some() && is_bare_option {
        return Err(Error::fatal("options '--separate-git-dir' and '--bare' cannot be used together"));
    }
    // Both name places from here, also when the repository goes into another directory.
    let start = context.directory()?.to_owned();
    let separate_git_dir = options.separate_git_dir.map(|path| start.join(path));
    let template = options.template.map(|path| if path.is_empty() { path } else { start.join(path).into_os_string() });

    match arguments {
        [] => {}
        [directory] => {
            repo::check_defaults(&Config::load(&context.environment, None)?)?;
            enter(context, Path::new(directory))?;
        }
        _ => return Err(Error::Usage { text: format!("usage: {USAGE}\n").into_bytes(), requested: false }),
    }
    if is_bare_option && (!arguments.is_empty() || context.environment.get("GIT_DIR").is_none()) {
        let directory = context.directory()?.to_owned();
        context.environment.set("GIT_DIR", directory);
    }
    let hash = options.object_format.map(|name| {
        let unknown = || Error::Fatal(message([&"unknown hash algorithm '" as _, &name.as_os_str() as _, &"'" as _]));
        HashKind::from_name(name.as_bytes()).ok_or_else(unknown)
    });
    let hash = hash.transpose()?;

    let named = context.environment.get("GIT_DIR").map(PathBuf::from);
    let mut work_tree = context.environment.get("GIT_WORK_TREE").map(PathBuf::from);
    if work_tree.is_some() && (named.is_none() || is_bare_option) {
        return Err(Error::fatal(
            "GIT_WORK_TREE (or --work-tree=<directory>) not allowed without \
             specifying GIT_DIR (or --git-dir=<directory>)",
        ));
    }
    let mut git_dir = named.unwrap_or_else(|| PathBuf::from(".git"));
    if separate_git_dir.is_some()
        && let Some(shared) = shared_directory(&context.environment, &context.directory()?.join(&git_dir))?
    {
        // In a linked worktree the whole repository moves, not the worktree's part of it.
        let main = shared.as_os_str().as_bytes();
        let main = PathBuf::from(OsStr::from_bytes(main.strip_suffix(b"/.git").unwrap_or(main)));
        context.try_change_directory(&main).map_err(|error| failure("cannot chdir to ", &main, &error))?;
        git_dir = shared;
    }

    if options.is_bare.unwrap_or_else(|| is_probably_bare(&git_dir, context.directory().ok())) {
        if separate_git_dir.is_some() {
            return Err(Error::fatal("--separate-git-dir incompatible with bare repository"));
        }
    } else {
        let path = match work_tree {
            Some(path) => path,
            None => directory_above(&git_dir)?.unwrap_or(context.directory()?.to_owned()),
        };
        repo::check_work_tree(&path)?;
        work_tree = Some(path);
    }

    let request = Request {
        directory: context.directory()?,
        git_dir: &git_dir,
        separate_git_dir: separate_git_dir.as_deref(),
        work_tree: work_tree.as_deref(),
        template: template.as_deref(),
        hash,
        refs: options.refs.as_deref(),
        objects: options.objects.as_deref(),
        sharing: options.sharing,
        initial_branch: options.initial_branch.as_deref(),
        quiet: options.quiet,
    };
    let created = repo::create(&request, &context.environment, notices)?;
    if !options.quiet {
        let start = if created.existed { "Reinitialized existing" } else { "Initialized empty" };
        let shared = if created.is_shared { " shared" } else { "" };
        let slash = if created.git_dir.as_os_str().as_bytes().ends_with(b"/") { "" } else { "/" };
        let start = format!("{start}{shared} Git repository in ");
        context.write(&message([&start as _, &created.git_dir.as_path() as _, &slash as _, &"\n" as _]))?;
    }
    Ok(0)
}

fn failure(start: &str, path: &Path, error: &io::Error) -> Error {
    Error::Fatal(message([&start as _, &path as _, &format!(": {}", errno_text(error)) as _]))
}

/// Goes to a directory, which is made if it does not exist.
fn enter(context: &mut Context<'_>, path: &Path) -> Result<()> {
    if context.try_change_directory(path).is_ok() {
        return Ok(());
    }
    create_parents(path, Sharing::Umask)
        .and_then(|()| std::fs::create_dir(path))
        .map_err(|error| failure("cannot mkdir ", path, &error))?;
    context.try_change_directory(path).map_err(|error| failure("cannot chdir to ", path, &error))
}

/// Upstream `guess_repository_type`.
fn is_probably_bare(git_dir: &Path, directory: Option<&Path>) -> bool {
    let name = git_dir.as_os_str().as_bytes();
    name == b"." || Some(git_dir) == directory || !(name == b".git" || name.ends_with(b"/.git"))
}

/// What comes before the last slash.
fn directory_above(path: &Path) -> Result<Option<PathBuf>> {
    let name = path.as_os_str().as_bytes();
    match name.iter().rposition(|&byte| byte == b'/') {
        Some(0) => Err(Error::fatal("The empty string is not a valid path")),
        Some(at) => Ok(Some(PathBuf::from(OsStr::from_bytes(&name[..at])))),
        None => Ok(None),
    }
}
