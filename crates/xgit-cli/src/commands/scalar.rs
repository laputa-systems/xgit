//! `git scalar`: manage large repositories with Scalar's recommended settings and maintenance.
//!
//! Ported from upstream Git `scalar.c` in Git 2.98.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, IsTerminal as _, Read as _, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use xgit_core::config::{self, Config};
use xgit_core::environment::Environment;
use xgit_core::error::{errno_text, message};
use xgit_core::odb::Notices;
use xgit_core::repository::{Discovery, Repository};
use xgit_core::scalar;
use xgit_core::{Error, Result, trace2};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

const SCALAR_USAGE: &str = "usage: scalar [-C <directory>] [-c <key>=<value>] <command> [<options>]\n\
\n\
Commands:\n\
\tclone\n\
\tlist\n\
\tregister\n\
\tunregister\n\
\trun\n\
\treconfigure\n\
\tdelete\n\
\thelp\n\
\tversion\n\
\tdiagnose\n\
\n";

const RUN_USAGE: &str = "scalar run <task> [<enlistment>]\nTasks:\n\tconfig\n\tcommit-graph\n\tfetch\n\tloose-objects\n\tpack-files\n";

const RULES: Rules = Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false };

#[derive(Clone, Copy, PartialEq, Eq)]
enum NoId {}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CloneId {
    Branch,
    FullClone,
    SingleBranch,
    Src,
    Tags,
    Maintenance,
}

static CLONE: Syntax<CloneId> = Syntax {
    usage: &[
        "scalar clone [--single-branch] [--branch <main-branch>] [--full-clone]\n\t[--[no-]src] [--[no-]tags] [--[no-]maintenance] <url> [<enlistment>]",
    ],
    options: &[
        Opt::new(CloneId::Branch, "b", "branch", "branch to checkout after clone").takes("<branch>"),
        Opt::new(CloneId::FullClone, "", "full-clone", "when cloning, create full working directory"),
        Opt::new(
            CloneId::SingleBranch,
            "",
            "single-branch",
            "only download metadata for the branch that will be checked out",
        ),
        Opt::new(CloneId::Src, "", "src", "create repository within 'src' directory"),
        Opt::new(CloneId::Tags, "", "tags", "specify if tags should be fetched during clone"),
        Opt::new(CloneId::Maintenance, "", "maintenance", "specify if background maintenance should be enabled"),
    ],
    rules: RULES,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum RegisterId {
    Maintenance,
}

static REGISTER: Syntax<RegisterId> = Syntax {
    usage: &["scalar register [--[no-]maintenance] [<enlistment>]"],
    options: &[Opt::new(
        RegisterId::Maintenance,
        "",
        "maintenance",
        "specify if background maintenance should be enabled",
    )],
    rules: RULES,
};

static UNREGISTER: Syntax<NoId> = Syntax {
    usage: &["scalar unregister [<enlistment>]"],
    options: &[],
    rules: RULES,
};

static RUN: Syntax<NoId> = Syntax { usage: &[RUN_USAGE], options: &[], rules: RULES };

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReconfigureId {
    All,
    Maintenance,
}

static RECONFIGURE: Syntax<ReconfigureId> = Syntax {
    usage: &["scalar reconfigure [--maintenance=(enable|disable|keep)] [--all | <enlistment>]"],
    options: &[
        Opt::new(ReconfigureId::All, "a", "all", "reconfigure all registered enlistments"),
        Opt::new(
            ReconfigureId::Maintenance,
            "",
            "maintenance",
            "signal how to adjust background maintenance",
        )
        .takes("(enable|disable|keep)"),
    ],
    rules: RULES,
};

static DELETE: Syntax<NoId> = Syntax { usage: &["scalar delete <enlistment>"], options: &[], rules: RULES };

static HELP: Syntax<NoId> = Syntax { usage: &["scalar help"], options: &[], rules: RULES };

#[derive(Clone, Copy, PartialEq, Eq)]
enum VersionId {
    Verbose,
    BuildOptions,
}

static VERSION: Syntax<VersionId> = Syntax {
    usage: &["scalar verbose [-v | --verbose] [--build-options]"],
    options: &[
        Opt::new(VersionId::Verbose, "v", "verbose", "include Git version"),
        Opt::new(VersionId::BuildOptions, "", "build-options", "include Git's build options"),
    ],
    rules: RULES,
};

static DIAGNOSE: Syntax<NoId> = Syntax { usage: &["scalar diagnose [<enlistment>]"], options: &[], rules: RULES };

struct Enlistment {
    root: PathBuf,
    repository: Repository,
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let notices = Notices::default();
    let result = run_inner(context, arguments, &notices);
    let mut stderr = io::stderr().lock();
    let _ = notices.write_to(&mut stderr);
    result
}

fn run_inner(context: &mut Context<'_>, arguments: &[OsString], notices: &Notices) -> Result<u8> {
    let mut rest = arguments;
    while let Some(first) = rest.first() {
        if first.as_bytes().first() != Some(&b'-') {
            break;
        }
        match first.as_bytes() {
            b"-C" => {
                let Some(directory) = rest.get(1) else {
                    return Err(Error::Fatal(b"-C requires a <directory>".to_vec()));
                };
                let path = Path::new(directory);
                if let Err(error) = context.try_change_directory(path) {
                    return Err(Error::Fatal(message([
                        &"could not change to '" as _,
                        &directory.as_os_str() as _,
                        &"': " as _,
                        &errno_text(&error) as _,
                    ])));
                }
                rest = &rest[2..];
            }
            b"-c" => {
                let Some(setting) = rest.get(1) else {
                    return Err(Error::Fatal(b"-c requires a <key>=<value> argument".to_vec()));
                };
                push_parameter(&mut context.environment, setting.as_bytes());
                rest = &rest[2..];
            }
            _ => break,
        }
    }
    let Some((name, arguments)) = rest.split_first() else {
        return Err(scalar_usage());
    };
    match name.as_bytes() {
        b"clone" => cmd_clone(context, arguments, notices),
        b"list" => cmd_list(context, arguments),
        b"register" => cmd_register(context, arguments, notices),
        b"unregister" => cmd_unregister(context, arguments, notices),
        b"run" => cmd_run(context, arguments, notices),
        b"reconfigure" => cmd_reconfigure(context, arguments, notices),
        b"delete" => cmd_delete(context, arguments, notices),
        b"help" => cmd_help(context, arguments),
        b"version" => cmd_version(context, arguments),
        b"diagnose" => cmd_diagnose(context, arguments),
        _ => Err(scalar_usage()),
    }
}

fn scalar_usage() -> Error {
    Error::Usage { text: SCALAR_USAGE.as_bytes().to_vec(), requested: false }
}

fn push_parameter(environment: &mut Environment, setting: &[u8]) {
    match setting.iter().position(|&byte| byte == b'=') {
        Some(at) => environment.push_config(&setting[..at], Some(&setting[at + 1..])),
        None => environment.push_config(setting, None),
    }
}

fn usage_of(error: Error) -> Vec<u8> {
    match error {
        Error::Usage { text, .. } => text,
        _ => Vec::new(),
    }
}

fn fatal_usage(text: &[u8], usage: Vec<u8>) -> Error {
    let mut out = b"fatal: ".to_vec();
    out.extend_from_slice(text);
    out.extend_from_slice(b"\n\n");
    out.extend_from_slice(&usage);
    Error::Usage { text: out, requested: false }
}

fn git_args(words: &[&str]) -> Vec<OsString> {
    words.iter().map(OsString::from).collect()
}

fn is_directory(path: &Path) -> bool {
    fs::metadata(path).map(|metadata| metadata.is_dir()).unwrap_or(false)
}

fn switch_directory(context: &mut Context<'_>, path: &Path) -> Result<()> {
    context.try_change_directory(path).map_err(|error| {
        Error::Fatal(message([
            &"could not switch to '" as _,
            &path as _,
            &"': " as _,
            &errno_text(&error) as _,
        ]))
    })
}

fn same_directory(one: &Path, other: &Path) -> bool {
    match (fs::metadata(one), fs::metadata(other)) {
        (Ok(one), Ok(other)) => one.dev() == other.dev() && one.ino() == other.ino(),
        _ => false,
    }
}

fn absolute_path(context: &Context<'_>, path: &OsStr) -> Result<PathBuf> {
    let bytes = path.as_bytes();
    if bytes.is_empty() {
        return Err(Error::Fatal(b"The empty string is not a valid path".to_vec()));
    }
    if bytes[0] == b'/' {
        return Ok(PathBuf::from(OsString::from_vec(bytes.to_vec())));
    }
    let current = context.directory()?;
    let mut base = match context.environment.get("PWD") {
        Some(pwd) if same_directory(Path::new(pwd), current) => pwd.as_bytes().to_vec(),
        _ => current.as_os_str().as_bytes().to_vec(),
    };
    if !base.ends_with(b"/") {
        base.push(b'/');
    }
    base.extend_from_slice(bytes);
    Ok(PathBuf::from(OsString::from_vec(base)))
}

fn trim_trailing_separator(path: &mut PathBuf) {
    let mut bytes = path.as_os_str().as_bytes().to_vec();
    while bytes.len() > 1 && bytes.last() == Some(&b'/') {
        bytes.pop();
    }
    *path = PathBuf::from(OsString::from_vec(bytes));
}

fn setup_enlistment_directory(
    context: &mut Context<'_>,
    arguments: &[OsString],
    usage: impl Fn() -> Error,
) -> Result<Enlistment> {
    if arguments.len() > 1 {
        return Err(usage());
    }
    let mut path = if let Some(argument) = arguments.first() {
        let absolute = absolute_path(context, argument)?;
        if !is_directory(&absolute) {
            return Err(Error::Fatal(message([
                &"'" as _,
                &absolute.as_path() as _,
                &"' does not exist" as _,
            ])));
        }
        switch_directory(context, &absolute)?;
        absolute
    } else {
        context.directory()?.to_owned()
    };
    trim_trailing_separator(&mut path);
    let base = path.clone();
    let source = path.join("src");
    let is_repo_parent = scalar::is_nonbare_repository_dir(&source);
    if is_repo_parent {
        switch_directory(context, &source)?;
    }
    let repository = context.repository()?;
    let Some(work_tree) = repository.work_tree.clone() else {
        return Err(Error::Fatal(b"Scalar enlistments require a worktree".to_vec()));
    };
    context.follow_setup(&repository)?;
    let root = if is_repo_parent { base } else { work_tree };
    Ok(Enlistment { root, repository })
}

fn write_error(text: &[u8]) {
    let mut line = b"error: ".to_vec();
    line.extend_from_slice(text);
    line.push(b'\n');
    let _ = io::stderr().lock().write_all(&line);
}

fn spawn_git(environment: &Environment, arguments: &[OsString], capture_stdout: bool) -> (i32, Vec<u8>) {
    let trace = trace2::child_start(&trace2::ChildCommand {
        class: None,
        hook: None,
        directory: None,
        git: true,
        shell: false,
        arguments,
    });
    let exe = match std::env::current_exe() {
        Ok(exe) => fs::canonicalize(&exe).unwrap_or(exe),
        Err(error) => {
            trace.exit(None, -1);
            write_error(format!("cannot run git: {error}").as_bytes());
            return (-1, Vec::new());
        }
    };
    let mut command = environment.command(&exe);
    command.arg0("git").args(arguments);
    if capture_stdout {
        command.stdin(Stdio::null()).stdout(Stdio::piped());
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            trace.exit(None, -1);
            write_error(format!("cannot run git: {error}").as_bytes());
            return (-1, Vec::new());
        }
    };
    let pid = child.id();
    let mut output = Vec::new();
    if capture_stdout && let Some(mut stdout) = child.stdout.take() {
        let _ = stdout.read_to_end(&mut output);
    }
    let code = match child.wait() {
        Ok(status) => status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or_default()),
        Err(error) => {
            trace.exit(Some(pid), -1);
            write_error(format!("wait error: {error}").as_bytes());
            return (-1, output);
        }
    };
    trace.exit(Some(pid), code);
    (code, output)
}

fn run_git(environment: &Environment, arguments: &[OsString]) -> i32 {
    spawn_git(environment, arguments, false).0
}

fn toggle_maintenance(context: &Context<'_>, enable: bool) -> i32 {
    let arguments = if enable {
        git_args(&["maintenance", "start"])
    } else {
        git_args(&["maintenance", "unregister", "--force"])
    };
    run_git(&context.environment, &arguments)
}

fn have_fsmonitor_support(repository: &Repository) -> bool {
    xgit_core::fsmonitor::daemon::check_compatible(repository).is_ok()
}

fn start_fsmonitor_daemon(context: &Context<'_>, repository: &Repository) -> i32 {
    if xgit_core::fsmonitor::daemon::watching(repository) {
        return 0;
    }
    run_git(&context.environment, &git_args(&["fsmonitor--daemon", "start"]))
}

fn stop_fsmonitor_daemon(repository: &Repository) -> i32 {
    if !xgit_core::fsmonitor::daemon::watching(repository) {
        return 0;
    }
    match xgit_core::fsmonitor::daemon::stop(repository) {
        Ok(()) => 0,
        Err(_) => -1,
    }
}

fn set_recommended_config(
    context: &Context<'_>,
    repository: &Repository,
    reconfigure: bool,
    notices: &Notices,
) -> Result<()> {
    let with_fsmonitor = have_fsmonitor_support(repository);
    scalar::apply_recommended(&context.environment, repository, reconfigure, with_fsmonitor, notices)
}

fn add_or_remove_enlistment(context: &Context<'_>, repository: &Repository, add: bool) -> Result<i32> {
    let Some(work_tree) = repository.work_tree.as_deref() else {
        return Err(Error::Fatal(b"Scalar enlistments require a worktree".to_vec()));
    };
    let work_tree = work_tree.as_os_str().to_owned();
    let mut get = git_args(&["config", "--global", "--get", "--fixed-value", "scalar.repo"]);
    get.push(work_tree.clone());
    let found = run_git(&context.environment, &get);
    if (add && found == 0) || (!add && found != 0) {
        return Ok(0);
    }
    let mut change = git_args(&[
        "config",
        "--global",
        if add { "--add" } else { "--unset" },
        if add { "--no-fixed-value" } else { "--fixed-value" },
        "scalar.repo",
    ]);
    change.push(work_tree);
    Ok(run_git(&context.environment, &change))
}

fn register_dir(context: &Context<'_>, repository: &Repository, maintenance: bool, notices: &Notices) -> Result<()> {
    if add_or_remove_enlistment(context, repository, true)? != 0 {
        return Err(Error::Failed { message: b"could not add enlistment".to_vec(), status: 1 });
    }
    let with_fsmonitor = have_fsmonitor_support(repository);
    if set_recommended_config(context, repository, false, notices).is_err() {
        return Err(Error::Failed { message: b"could not set recommended config".to_vec(), status: 1 });
    }
    if maintenance && toggle_maintenance(context, true) != 0 {
        notices.warning(b"could not toggle maintenance".to_vec());
    }
    if with_fsmonitor && start_fsmonitor_daemon(context, repository) != 0 {
        return Err(Error::Failed { message: b"could not start the FSMonitor daemon".to_vec(), status: 1 });
    }
    Ok(())
}

fn unregister_dir(context: &Context<'_>, repository: &Repository, notices: &Notices) -> Result<i32> {
    let mut result = 0;
    if toggle_maintenance(context, false) != 0 {
        notices.error(b"could not turn off maintenance".to_vec());
        result = -1;
    }
    if add_or_remove_enlistment(context, repository, false)? != 0 {
        notices.error(b"could not remove enlistment".to_vec());
        result = -1;
    }
    Ok(result)
}

fn remove_deleted_enlistment(context: &Context<'_>, base: &Path, path: &Path) -> Result<i32> {
    let real = scalar::realpath_forgiving(base, path);
    let bytes = real.as_os_str().as_bytes().to_owned();
    let mut result = 0;
    for key in ["scalar.repo", "maintenance.repo"] {
        let arguments = vec![
            OsString::from("config"),
            OsString::from("--global"),
            OsString::from("--unset"),
            OsString::from("--fixed-value"),
            OsString::from(key),
            OsString::from_vec(bytes.clone()),
        ];
        if run_git(&context.environment, &arguments) < 0 {
            result = -1;
        }
    }
    Ok(result)
}

fn delete_enlistment(
    context: &mut Context<'_>,
    repository: &Repository,
    enlistment: &Path,
    notices: &Notices,
) -> Result<i32> {
    if unregister_dir(context, repository, notices)? != 0 {
        notices.error(b"failed to unregister repository".to_vec());
        return Ok(-1);
    }
    let parent = scalar::parent_of_enlistment(enlistment);
    if let Err(error) = context.try_change_directory(&parent) {
        notices.error(message([
            &"could not switch to '" as _,
            &parent.as_path() as _,
            &"': " as _,
            &errno_text(&error) as _,
        ]));
        return Ok(-1);
    }
    if have_fsmonitor_support(repository) && stop_fsmonitor_daemon(repository) != 0 {
        notices.error(b"failed to stop the FSMonitor daemon".to_vec());
        return Ok(-1);
    }
    if scalar::remove_dir_recursively(enlistment).is_err() {
        notices.error(b"failed to delete enlistment directory".to_vec());
        return Ok(-1);
    }
    Ok(0)
}

fn cmd_list(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    if !arguments.is_empty() {
        return Err(Error::Fatal(b"`scalar list` does not take arguments".to_vec()));
    }
    if run_git(&context.environment, &git_args(&["config", "--global", "--get-all", "scalar.repo"])) < 0 {
        return Err(Error::Status(1));
    }
    Ok(0)
}

fn cmd_register(context: &mut Context<'_>, arguments: &[OsString], notices: &Notices) -> Result<u8> {
    let parsed = REGISTER.parse(&context.environment, arguments)?;
    let mut maintenance = true;
    for event in &parsed.events {
        match event.id {
            RegisterId::Maintenance => maintenance = !event.negated,
        }
    }
    if parsed.arguments.len() > 1 {
        return Err(REGISTER.misuse(None));
    }
    let enlistment = setup_enlistment_directory(context, &parsed.arguments, || REGISTER.misuse(None))?;
    register_dir(context, &enlistment.repository, maintenance, notices)?;
    Ok(0)
}

fn cmd_unregister(context: &mut Context<'_>, arguments: &[OsString], notices: &Notices) -> Result<u8> {
    let parsed = UNREGISTER.parse(&context.environment, arguments)?;
    if parsed.arguments.len() > 1 {
        return Err(UNREGISTER.misuse(None));
    }
    if let Some(argument) = parsed.arguments.first() {
        let path = Path::new(argument);
        if !is_directory(&path.join("src").join(".git")) && !is_directory(&path.join(".git")) {
            let base = context.directory()?.to_owned();
            let mut result: i32 = -1;
            for candidate in [path.join("src"), path.to_owned()] {
                let status = remove_deleted_enlistment(context, &base, &candidate)?;
                if status == 0 {
                    result = 0;
                }
            }
            return if result == 0 { Ok(0) } else { Err(Error::Status(1)) };
        }
    }
    let enlistment = setup_enlistment_directory(context, &parsed.arguments, || UNREGISTER.misuse(None))?;
    let result = unregister_dir(context, &enlistment.repository, notices)?;
    if result != 0 { Err(Error::Status(1)) } else { Ok(0) }
}

fn cmd_delete(context: &mut Context<'_>, arguments: &[OsString], notices: &Notices) -> Result<u8> {
    let cwd = context.directory()?.to_owned();
    let parsed = DELETE.parse(&context.environment, arguments)?;
    if parsed.arguments.len() != 1 {
        return Err(DELETE.misuse(None));
    }
    let enlistment = setup_enlistment_directory(context, &parsed.arguments, || DELETE.misuse(None))?;
    if scalar::path_is_inside(&cwd, &enlistment.root) {
        notices.error(b"refusing to delete current working directory".to_vec());
        return Err(Error::Status(1));
    }
    let result = delete_enlistment(context, &enlistment.repository, &enlistment.root, notices)?;
    if result != 0 { Err(Error::Status(1)) } else { Ok(0) }
}

fn cmd_run(context: &mut Context<'_>, arguments: &[OsString], notices: &Notices) -> Result<u8> {
    let parsed = RUN.parse(&context.environment, arguments)?;
    if parsed.arguments.is_empty() {
        return Err(RUN.misuse(None));
    }
    let task_name = parsed.arguments[0].as_bytes();
    let task_index = if task_name == b"all" {
        None
    } else {
        let Some(index) = scalar::RUN_TASKS.iter().position(|task| task.name.as_bytes() == task_name) else {
            notices.error(message([&"no such task: '" as _, &task_name as _, &"'" as _]));
            return Err(RUN.misuse(None));
        };
        Some(index)
    };
    let enlistment = setup_enlistment_directory(context, &parsed.arguments[1..], || RUN.misuse(None))?;
    let repository = enlistment.repository;
    let run_task = |context: &Context<'_>, maintenance: &str| {
        run_git(
            &context.environment,
            &["maintenance", "run", "--task", maintenance].map(OsString::from),
        )
    };
    match task_index {
        Some(0) => {
            register_dir(context, &repository, true, notices)?;
            Ok(0)
        }
        Some(index) => {
            let Some(maintenance) = scalar::RUN_TASKS[index].maintenance else { return Ok(0) };
            if run_task(context, maintenance) != 0 { Err(Error::Status(1)) } else { Ok(0) }
        }
        None => {
            register_dir(context, &repository, true, notices)?;
            for task in &scalar::RUN_TASKS[1..] {
                let Some(maintenance) = task.maintenance else { continue };
                if run_task(context, maintenance) != 0 {
                    return Err(Error::Status(1));
                }
            }
            Ok(0)
        }
    }
}

fn cmd_help(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = HELP.parse(&context.environment, arguments)?;
    if !parsed.arguments.is_empty() {
        return Err(HELP.misuse(None));
    }
    if run_git(&context.environment, &git_args(&["help", "scalar"])) != 0 {
        Err(Error::Status(1))
    } else {
        Ok(0)
    }
}

fn cmd_version(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = VERSION.parse(&context.environment, arguments)?;
    let mut build_options = false;
    for event in &parsed.events {
        match event.id {
            VersionId::BuildOptions => build_options = !event.negated,
            VersionId::Verbose => {}
        }
    }
    if !parsed.arguments.is_empty() {
        return Err(VERSION.misuse(None));
    }
    let version_arguments = if build_options {
        vec![OsString::from("--build-options")]
    } else {
        Vec::new()
    };
    let mut out = Vec::new();
    {
        let mut scratch = Context::new(context.environment.clone(), &mut out);
        super::version::run(&mut scratch, &version_arguments)?;
    }
    io::stderr().lock().write_all(&out).map_err(|error| Error::fatal(format!("write error: {error}")))?;
    Ok(0)
}

fn cmd_diagnose(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = DIAGNOSE.parse(&context.environment, arguments)?;
    let _enlistment = setup_enlistment_directory(context, &parsed.arguments, || DIAGNOSE.misuse(None))?;
    Err(Error::unsupported("scalar diagnose"))
}

fn remote_default_branch(context: &Context<'_>, url: &OsStr, notices: &Notices) -> Result<Option<Vec<u8>>> {
    let mut arguments = vec![OsString::from("ls-remote"), OsString::from("--symref")];
    arguments.push(url.to_owned());
    arguments.push(OsString::from("HEAD"));
    let (status, output) = spawn_git(&context.environment, &arguments, true);
    if status == 0 {
        let mut rest: &[u8] = &output;
        while !rest.is_empty() {
            let (line, tail) = match rest.iter().position(|&byte| byte == b'\n') {
                Some(at) => (&rest[..at], &rest[at + 1..]),
                None => (rest, &b""[..]),
            };
            rest = tail;
            let Some(after) = line.strip_prefix(b"ref: ") else { continue };
            let Some(name) = after.strip_suffix(b"\tHEAD") else { continue };
            if let Some(branch) = name.strip_prefix(b"refs/heads/") {
                return Ok(Some(branch.to_vec()));
            }
            notices.error(message([&"remote HEAD is not a branch: '" as _, &name as _, &"'" as _]));
            return Ok(None);
        }
    }
    notices.warning(b"failed to get default branch name from remote; using local default".to_vec());
    let (status, output) = spawn_git(&context.environment, &git_args(&["symbolic-ref", "--short", "HEAD"]), true);
    if status == 0 {
        let mut start = 0usize;
        let mut end = output.len();
        while start < end && xgit_core::ctype::is_space(output[start]) {
            start += 1;
        }
        while end > start && xgit_core::ctype::is_space(output[end - 1]) {
            end -= 1;
        }
        return Ok(Some(output[start..end].to_vec()));
    }
    notices.error(b"failed to get default branch name".to_vec());
    Ok(None)
}

fn cmd_clone(context: &mut Context<'_>, arguments: &[OsString], notices: &Notices) -> Result<u8> {
    let parsed = CLONE.parse(&context.environment, arguments)?;
    let mut branch: Option<Vec<u8>> = None;
    let mut full_clone = false;
    let mut single_branch = false;
    let mut src = true;
    let mut tags = true;
    let mut maintenance = true;
    for event in &parsed.events {
        let on = !event.negated;
        match event.id {
            CloneId::Branch => {
                branch = if event.negated { None } else { event.value.as_ref().map(|value| value.as_bytes().to_vec()) };
            }
            CloneId::FullClone => full_clone = on,
            CloneId::SingleBranch => single_branch = on,
            CloneId::Src => src = on,
            CloneId::Tags => tags = on,
            CloneId::Maintenance => maintenance = on,
        }
    }
    let (url, enlistment) = match parsed.arguments.as_slice() {
        [url, enlistment] => (url.clone(), enlistment.clone()),
        [url] => {
            let Some(name) = scalar::enlistment_from_url(url.as_bytes()) else {
                return Err(Error::Fatal(message([
                    &"cannot deduce worktree name from '" as _,
                    &url.as_os_str() as _,
                    &"'" as _,
                ])));
            };
            (url.clone(), OsString::from_vec(name))
        }
        _ => {
            return Err(fatal_usage(
                b"You must specify a repository to clone.",
                usage_of(CLONE.misuse(None)),
            ));
        }
    };
    let url_bytes = url.as_bytes().to_vec();
    let enlistment_path = PathBuf::from(&enlistment);
    if is_directory(&enlistment_path) {
        return Err(Error::Fatal(message([
            &"directory '" as _,
            &enlistment_path.as_path() as _,
            &"' exists already" as _,
        ])));
    }
    let dir = if src { enlistment_path.join("src") } else { enlistment_path.clone() };
    let local_branch = match &branch {
        Some(name) => name.clone(),
        None => {
            let config = Config::load(&context.environment, None)?;
            xgit_core::refname::default_branch(&context.environment, &config)?
        }
    };
    let init_setting = message([&"init.defaultBranch=" as _, &local_branch as _]);
    let mut init_arguments = vec![
        OsString::from("-c"),
        OsString::from_vec(init_setting),
        OsString::from("init"),
        OsString::from("--"),
    ];
    init_arguments.push(dir.as_os_str().to_owned());
    if run_git(&context.environment, &init_arguments) != 0 {
        return Err(Error::Status(1));
    }
    if let Err(error) = context.try_change_directory(&dir) {
        notices.error(message([
            &"could not switch to '" as _,
            &dir.as_path() as _,
            &"': " as _,
            &errno_text(&error) as _,
        ]));
        return Err(Error::Status(1));
    }
    let repository = context.repository()?;
    let branch = match branch {
        Some(name) => name,
        None => match remote_default_branch(context, &url, notices)? {
            Some(name) => name,
            None => {
                notices.error(message([
                    &"failed to get default branch for '" as _,
                    &url.as_os_str() as _,
                    &"'" as _,
                ]));
                return Err(Error::Status(1));
            }
        },
    };
    let pattern = if single_branch { branch.clone() } else { (b"*").to_vec() };
    let fetchspec = message([&"+refs/heads/" as _, &pattern as _, &":refs/remotes/origin/" as _, &pattern as _]);
    let mut configured = true;
    for (key, value) in [
        ("remote.origin.url", url_bytes.as_slice()),
        ("remote.origin.fetch", fetchspec.as_slice()),
        ("remote.origin.promisor", &b"true"[..]),
        ("remote.origin.partialCloneFilter", &b"blob:none"[..]),
    ] {
        if scalar::set_config(&context.environment, &repository, key.as_bytes(), Some(value), notices).is_err() {
            configured = false;
            break;
        }
    }
    if !configured {
        notices.error(message([&"could not configure remote in '" as _, &dir.as_path() as _, &"'" as _]));
        return Err(Error::Status(1));
    }
    if !tags
        && scalar::set_config(&context.environment, &repository, b"remote.origin.tagOpt", Some(&b"--no-tags"[..]), notices)
            .is_err()
    {
        notices.error(message([&"could not disable tags in '" as _, &dir.as_path() as _, &"'" as _]));
        return Err(Error::Status(1));
    }
    if !full_clone && run_git(&context.environment, &git_args(&["sparse-checkout", "init", "--cone"])) != 0 {
        return Err(Error::Status(1));
    }
    if set_recommended_config(context, &repository, false, notices).is_err() {
        notices.error(message([&"could not configure '" as _, &dir.as_path() as _, &"'" as _]));
        return Err(Error::Status(1));
    }
    let show_progress = io::stderr().is_terminal();
    let progress = if show_progress { "--progress" } else { "--no-progress" };
    let mut fetch_arguments = vec![
        OsString::from("fetch"),
        OsString::from("--quiet"),
        OsString::from(progress),
        OsString::from("origin"),
    ];
    if !tags {
        fetch_arguments.push(OsString::from("--no-tags"));
    }
    if run_git(&context.environment, &fetch_arguments) != 0 {
        notices.warning(b"partial clone failed; attempting full clone".to_vec());
        let mut unset = true;
        for key in ["remote.origin.promisor", "remote.origin.partialCloneFilter"] {
            if scalar::set_config(&context.environment, &repository, key.as_bytes(), None, notices).is_err() {
                unset = false;
            }
        }
        if !unset {
            notices.error(b"could not configure for full clone".to_vec());
            return Err(Error::Status(1));
        }
        let retry = vec![
            OsString::from("fetch"),
            OsString::from("--quiet"),
            OsString::from(progress),
            OsString::from("origin"),
        ];
        if run_git(&context.environment, &retry) != 0 {
            return Err(Error::Status(1));
        }
    }
    let remote_key = message([&"branch." as _, &branch as _, &".remote" as _]);
    if scalar::set_config(&context.environment, &repository, remote_key.as_slice(), Some(&b"origin"[..]), notices).is_err() {
        return Err(Error::Status(1));
    }
    let merge_key = message([&"branch." as _, &branch as _, &".merge" as _]);
    let merge_value = message([&"refs/heads/" as _, &branch as _]);
    if scalar::set_config(&context.environment, &repository, merge_key.as_slice(), Some(merge_value.as_slice()), notices).is_err() {
        return Err(Error::Status(1));
    }
    let target = message([&"origin/" as _, &branch as _]);
    let checkout_arguments = vec![
        OsString::from("checkout"),
        OsString::from("-f"),
        OsString::from("-t"),
        OsString::from_vec(target),
    ];
    if run_git(&context.environment, &checkout_arguments) != 0 {
        return Err(Error::Status(1));
    }
    let repository = context.repository()?;
    register_dir(context, &repository, maintenance, notices)?;
    Ok(0)
}

fn cmd_reconfigure(context: &mut Context<'_>, arguments: &[OsString], notices: &Notices) -> Result<u8> {
    let parsed = RECONFIGURE.parse(&context.environment, arguments)?;
    let mut all = false;
    let mut maintenance_str: Option<Vec<u8>> = None;
    for event in &parsed.events {
        match event.id {
            ReconfigureId::All => all = !event.negated,
            ReconfigureId::Maintenance => {
                maintenance_str = if event.negated {
                    None
                } else {
                    event.value.as_ref().map(|value| value.as_bytes().to_vec())
                };
            }
        }
    }
    if !all {
        let enlistment = setup_enlistment_directory(context, &parsed.arguments, || RECONFIGURE.misuse(None))?;
        set_recommended_config(context, &enlistment.repository, true, notices)?;
        return Ok(0);
    }
    if !parsed.arguments.is_empty() {
        return Err(fatal_usage(
            b"--all or <enlistment>, but not both",
            usage_of(RECONFIGURE.misuse(None)),
        ));
    }
    let maintenance: i32 = match maintenance_str.as_deref() {
        None => 1,
        Some(b"enable") => 1,
        Some(b"disable") => 0,
        Some(b"keep") => -1,
        Some(other) => {
            return Err(Error::Fatal(message([&"unknown mode for --maintenance option: " as _, &other as _])));
        }
    };
    let config = Config::load(&context.environment, None)?;
    let key = config::canonical_key(b"scalar.repo")?;
    let mut repositories: Vec<Vec<u8>> = Vec::new();
    for entry in config.entries().iter().filter(|entry| entry.key == key) {
        match &entry.value {
            Some(value) => repositories.push(value.clone()),
            None => {
                notices.error(b"missing value for 'scalar.repo'".to_vec());
                return Err(Error::Fatal(entry.refusal()));
            }
        }
    }
    let mut result = 0;
    for bytes in repositories {
        let dir = PathBuf::from(OsString::from_vec(bytes));
        let mut succeeded = false;
        match context.try_change_directory(&dir) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let base = context.directory()?.to_owned();
                let status = remove_deleted_enlistment(context, &base, &dir)?;
                if status != 0 {
                    notices.error(message([
                        &"could not remove stale scalar.repo '" as _,
                        &dir.as_path() as _,
                        &"'" as _,
                    ]));
                } else {
                    notices.warning(message([
                        &"removed stale scalar.repo '" as _,
                        &dir.as_path() as _,
                        &"'" as _,
                    ]));
                    succeeded = true;
                }
            }
            Err(error) => {
                notices.warning(message([
                    &"could not switch to '" as _,
                    &dir.as_path() as _,
                    &"': " as _,
                    &errno_text(&error) as _,
                ]));
            }
            Ok(()) => match Repository::discover(&context.environment, &dir) {
                Ok(Discovery::Found(repository)) => {
                    succeeded = true;
                    let _ = set_recommended_config(context, &repository, true, notices);
                    if maintenance >= 0 {
                        let status = toggle_maintenance(context, maintenance == 1);
                        if status >= 0 {
                            succeeded = true;
                        }
                    }
                }
                Ok(Discovery::NotFound(error)) => {
                    let text = match &error {
                        Error::Fatal(text) => text.as_slice(),
                        _ => &b""[..],
                    };
                    if text.starts_with(b"detected dubious ownership") {
                        notices.warning(message([
                            &"repository at '" as _,
                            &dir.as_path() as _,
                            &"' has different owner" as _,
                        ]));
                    } else {
                        notices.warning(message([
                            &"repository not found in '" as _,
                            &dir.as_path() as _,
                            &"'" as _,
                        ]));
                    }
                }
                Err(_) => {
                    notices.warning(message([
                        &"repository at '" as _,
                        &dir.as_path() as _,
                        &"' has a format issue" as _,
                    ]));
                }
            },
        }
        if !succeeded {
            result = -1;
            notices.warning(message([
                &"to unregister this repository from Scalar, run\n\tgit config --global --unset --fixed-value scalar.repo \"" as _,
                &dir.as_path() as _,
                &"\"" as _,
            ]));
        }
    }
    if result != 0 { Err(Error::Status(1)) } else { Ok(0) }
}
