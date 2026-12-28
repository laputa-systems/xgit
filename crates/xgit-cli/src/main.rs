//! The `git` command line: global options, dispatch and exit statuses.

mod commands;
mod context;
mod options;

use std::ffi::{OsStr, OsString};
use std::io::{self, BufWriter, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use signal_hook::consts::{SIGHUP, SIGINT, SIGPIPE, SIGQUIT, SIGTERM};
use signal_hook::iterator::Signals;
use signal_hook::low_level::emulate_default_handler;
use xgit_core::ctype;
use xgit_core::config::Config;
use xgit_core::environment::Environment;
use xgit_core::error::{errno_text, message};
use xgit_core::help;
use xgit_core::interrupt::remove_temporaries;
use xgit_core::odb::Notices;
use xgit_core::quote;
use xgit_core::run_command::{ChildProcess, kill_children};
use xgit_core::{Error, Result, trace2};

use crate::commands::{COMMANDS, Setup, UPSTREAM, setup};
use crate::context::{Context, write_error};

const USAGE: &str = "\
usage: git [-v | --version] [-h | --help] [-C <path>] [-c <name>=<value>]
           [--exec-path[=<path>]] [--html-path] [--man-path] [--info-path]
           [-p | --paginate | -P | --no-pager] [--no-replace-objects] [--no-lazy-fetch]
           [--no-optional-locks] [--no-advice] [--bare] [--git-dir=<path>]
           [--work-tree=<path>] [--namespace=<name>] [--config-env=<name>=<envvar>]
           <command> [<args>]
";

fn main() -> ExitCode {
    let words: Vec<OsString> = std::env::args_os().collect();
    let mut environment = Environment::new(std::env::vars_os());
    // Before anything opens a file: a trace may go to a descriptor by number.
    trace2::start(&mut environment, &words);
    if trace2::enabled() {
        let names = xgit_core::system::process_ancestry();
        if !names.is_empty() {
            let borrowed: Vec<&[u8]> = names.iter().map(Vec::as_slice).collect();
            trace2::command_ancestry(&borrowed);
        }
    }
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    let mut context = Context::new(environment, &mut out);
    let result = die_cleanly_on_signals()
        .map_err(|error| Error::fatal(format!("cannot handle signals: {error}")))
        .and_then(|()| run(&mut context, &words));
    let flushed = context.out.flush();
    let result = match (result, flushed) {
        (Ok(_), Err(error)) => Err(write_error(&error)),
        (result, _) => result,
    };
    let status = match result {
        Ok(status) => status,
        Err(error) => {
            trace_error(&mut context, &error);
            report(&error);
            if error == Error::ClosedOutput {
                trace2::signal(SIGPIPE);
                let _ = emulate_default_handler(SIGPIPE);
            }
            error.status()
        }
    };
    trace2::finish(status);
    ExitCode::from(status)
}

/// Passes the signal on to children and removes lock and temporary files, then lets the signal
/// kill the process as usual.
fn die_cleanly_on_signals() -> io::Result<()> {
    let mut signals = Signals::new([SIGHUP, SIGINT, SIGQUIT, SIGTERM])?;
    std::thread::Builder::new().spawn(move || {
        for signal in signals.forever() {
            kill_children(signal);
            remove_temporaries();
            let _ = emulate_default_handler(signal);
        }
    })?;
    Ok(())
}

/// Traces what [`report`] is about to print, as upstream `die`, `error` and `usage` do.
fn trace_error(context: &mut Context<'_>, error: &Error) {
    match error {
        Error::Fatal(text) | Error::Failed { message: text, .. } => trace2::error(text, None),
        Error::Unsupported(what) => trace2::error(&message([&"unsupported: " as _, what as _]), None),
        Error::Usage { text, requested: false } => {
            let (reason, usage) = split_usage(text);
            if let Some(reason) = reason {
                trace2::error(reason, None);
            }
            if is_plain_usage(usage) {
                context.trace_command(b"_usage_");
            }
        }
        Error::Usage { requested: true, .. } | Error::Status(_) | Error::ClosedOutput => {}
    }
}

/// Separates the `error:` or `fatal:` message, if there is one, from the usage text. The empty
/// line that upstream `usage_msg_opt` puts between them is part of its message.
fn split_usage(text: &[u8]) -> (Option<&[u8]>, &[u8]) {
    let Some(rest) = text.strip_prefix(b"error: ").or_else(|| text.strip_prefix(b"fatal: ")) else {
        return (None, text);
    };
    match rest.windows(8).position(|window| window == b"\nusage: ") {
        Some(end) => (Some(&rest[..end]), &rest[end..]),
        None => (Some(rest.strip_suffix(b"\n").unwrap_or(rest)), &[]),
    }
}

/// Upstream traces `_usage_` in `usage` but not in `usage_with_options`, whose text, printed from
/// an option table, always ends with an empty line.
fn is_plain_usage(text: &[u8]) -> bool {
    let has_usage = text.starts_with(b"usage: ") || text.windows(8).any(|window| window == b"\nusage: ");
    has_usage && !text.ends_with(b"\n\n")
}

fn report(error: &Error) {
    let (prefix, text): (&[u8], &[u8]) = match error {
        Error::Usage { text, requested: true } => {
            let _ = io::stdout().lock().write_all(text);
            return;
        }
        Error::Usage { text, requested: false } => {
            let _ = io::stderr().lock().write_all(text);
            return;
        }
        Error::Status(_) | Error::ClosedOutput => return,
        Error::Fatal(text) => (b"fatal: ", text),
        Error::Failed { message, .. } => (b"error: ", message),
        Error::Unsupported(what) => (b"xgit: unsupported: ", what),
    };
    let _ = io::stderr().lock().write_all(&[prefix, &ctype::without_controls(text), b"\n"].concat());
}

fn run(context: &mut Context<'_>, words: &[OsString]) -> Result<u8> {
    let (program, words) = words.split_first().map_or((OsStr::new(""), words), |(first, rest)| (first.as_os_str(), rest));
    let name = Path::new(program).file_name().unwrap_or_default();
    if let Some(command) = name.as_bytes().strip_prefix(b"git-") {
        setup_path(context)?;
        return dispatch_dashed(context, OsStr::from_bytes(command), words);
    }
    if name == "scalar" {
        setup_path(context)?;
        if let Some((_, run)) = COMMANDS.iter().find(|(command, _)| *command == "scalar") {
            trace_command(context, OsStr::new("scalar"), words);
            let mut argv: Vec<&[u8]> = Vec::with_capacity(words.len() + 1);
            argv.push(b"scalar");
            argv.extend(words.iter().map(|word| word.as_bytes()));
            xgit_core::trace::builtin_argv(&argv);
            return run(context, words);
        }
    }
    let Some(rest) = global_options(context, words)? else { return Ok(0) };
    setup_path(context)?;
    let Some((command, arguments)) = rest.split_first() else {
        context.write(&help::common_help())?;
        return Ok(1);
    };
    let command = match command.as_bytes() {
        b"--version" | b"-v" => OsStr::new("version"),
        b"--help" | b"-h" => OsStr::new("help"),
        _ => command,
    };
    dispatch(context, command, arguments)
}

/// Names the command in the trace where upstream does: after it has looked for the repository
/// that the command table asks for, unless that ends the command.
fn trace_command(context: &mut Context<'_>, name: &OsStr, arguments: &[OsString]) {
    if !trace2::enabled() {
        return;
    }
    let help = matches!(arguments, [word] if word == "-h" || word == "--help-all");
    let setup = setup(name);
    let reached = setup == Setup::Later
        || match (context.repository_if_any(), setup) {
            (Err(_), _) => false,
            (Ok(_), Setup::Later | Setup::Optional) => true,
            (Ok(repository), Setup::Required) => help || repository.is_some(),
            (Ok(repository), Setup::WorkTree) => help || repository.is_some_and(|found| !found.is_bare()),
        };
    if reached {
        context.trace_command(name.as_bytes());
    }
}

/// A `git-<name>` invocation runs the compiled command of that name and nothing else: upstream
/// dies here instead of starting another program or expanding an alias.
fn dispatch_dashed(context: &mut Context<'_>, name: &OsStr, arguments: &[OsString]) -> Result<u8> {
    let found = COMMANDS.iter().find(|(command, _)| name == *command).map(|(_, run)| *run);
    match found {
        Some(run) => run_builtin(context, name, arguments, run),
        None => {
            let text = message([&"cannot handle " as _, &name.as_bytes() as _, &" as a builtin" as _]);
            Err(Error::fatal(text))
        }
    }
}

fn run_builtin(context: &mut Context<'_>, name: &OsStr, arguments: &[OsString], run: commands::Run) -> Result<u8> {
    trace_command(context, name, arguments);
    let mut argv: Vec<&[u8]> = Vec::with_capacity(arguments.len() + 1);
    argv.push(name.as_bytes());
    argv.extend(arguments.iter().map(|word| word.as_bytes()));
    xgit_core::trace::builtin_argv(&argv);
    run(context, arguments)
}

fn dispatch(context: &mut Context<'_>, name: &OsStr, arguments: &[OsString]) -> Result<u8> {
    if name != "help" && arguments.first().is_some_and(|word| word == "--help") {
        return dispatch(context, OsStr::new("help"), &["--exclude-guides".into(), name.to_owned()]);
    }
    let mut words = Vec::with_capacity(arguments.len() + 1);
    words.push(name.to_os_string());
    words.extend_from_slice(arguments);
    let mut expanded: Vec<Vec<u8>> = Vec::new();
    let mut helped = false;
    loop {
        let command = words[0].clone();
        let arguments = words[1..].to_vec();
        let deprecated = help::deprecated_commands().iter().any(|builtin| builtin == command.as_bytes());
        if deprecated && expand_alias(context, &mut words, &mut expanded)? {
            continue;
        }
        if let Some((_, run)) = COMMANDS.iter().find(|(candidate, _)| command == *candidate) {
            return run_builtin(context, &command, &arguments, *run);
        }
        if matches!(arguments.as_slice(), [word] if word == "-h") {
            if let Some(usage) = help::unimplemented_usage(command.as_bytes()) {
                return Err(Error::Usage { text: usage.to_vec(), requested: true });
            }
            if command == "pickaxe" {
                // Upstream's undocumented alias of blame, whose usage `-h` prints.
                if let Some((_, run)) = COMMANDS.iter().find(|(candidate, _)| *candidate == "blame") {
                    return run_builtin(context, &command, &arguments, *run);
                }
            }
        }
        if UPSTREAM.lines().any(|candidate| command == candidate) {
            return Err(Error::Unsupported(message([&"command " as _, &command.as_bytes() as _])));
        }
        if let Some(status) = run_dashed(context, &command, &arguments)? {
            return Ok(status);
        }
        if expand_alias(context, &mut words, &mut expanded)? {
            continue;
        }
        if !helped {
            helped = true;
            let directory = context.directory()?.to_owned();
            let exec = exec_path(&context.environment)?;
            let answer = help::unknown_command(
                &context.environment,
                &directory,
                Some(Path::new(&exec)),
                command.as_bytes(),
            )?;
            match answer {
                help::Unknown::Exit { stderr } => {
                    let _ = io::stderr().lock().write_all(&stderr);
                    return Ok(1);
                }
                help::Unknown::Assumed { stderr, command: assumed } => {
                    let _ = io::stderr().lock().write_all(&stderr);
                    words[0] = OsString::from_vec(assumed);
                    continue;
                }
            }
        }
        let text = message([
            &"failed to run command '" as _,
            &command.as_bytes() as _,
            &"': No such file or directory\n" as _,
        ]);
        let _ = io::stderr().lock().write_all(&text);
        return Ok(1);
    }
}

/// Upstream `handle_alias`: replaces the command with the alias words, keeping the arguments
/// the user gave. Shell aliases and aliases with global options are refused.
fn expand_alias(context: &mut Context<'_>, words: &mut Vec<OsString>, expanded: &mut Vec<Vec<u8>>) -> Result<bool> {
    let name = words[0].as_bytes().to_vec();
    let directory = context.directory()?.to_owned();
    let config = Config::load_early(&context.environment, &directory)?;
    let Some(alias) = help::alias_lookup(&config, &name)? else { return Ok(false) };
    if words.len() == 2 && words[1] == "-h" {
        let line = message([&"'" as _, &name as _, &"' is aliased to '" as _, &alias as _, &"'\n" as _]);
        let _ = io::stderr().lock().write_all(&line);
    }
    if alias.starts_with(b"!") {
        return Err(Error::Unsupported(message([&"shell alias " as _, &name as _])));
    }
    let split = quote::split_cmdline(&alias).map_err(|reason| {
        let text = message([&"bad alias." as _, &name as _, &" string: " as _, &reason.as_bytes() as _]);
        Error::fatal(text)
    })?;
    let Some(first) = split.first() else {
        return Err(Error::fatal(message([&"empty alias for " as _, &name as _])));
    };
    if first.starts_with(b"-") {
        return Err(Error::Unsupported(message([&"options in alias " as _, &name as _])));
    }
    if *first == name {
        return Err(Error::fatal(message([&"recursive alias: " as _, &name as _])));
    }
    expanded.push(name);
    if let Some(seen) = expanded.iter().position(|item| item == first) {
        let mut text = message([
            &"alias loop detected: expansion of '" as _,
            &expanded[0] as _,
            &"' does not terminate:" as _,
        ]);
        for (index, item) in expanded.iter().enumerate() {
            text.extend_from_slice(b"\n  ");
            text.extend_from_slice(item);
            if index == seen {
                text.extend_from_slice(b" <==");
            } else if index + 1 == expanded.len() {
                text.extend_from_slice(b" ==>");
            }
        }
        return Err(Error::fatal(text));
    }
    let tail: Vec<OsString> = words[1..].to_vec();
    *words = split.into_iter().map(OsString::from_vec).collect();
    words.extend(tail);
    Ok(true)
}

/// Upstream `execv_dashed_external`: runs the installed `git-<name>` program on `PATH`, or
/// reports that there is none.
fn run_dashed(context: &mut Context<'_>, name: &OsStr, arguments: &[OsString]) -> Result<Option<u8>> {
    let program = [b"git-".as_slice(), name.as_bytes()].concat();
    if help::find_in_path(&context.environment, &program).is_none() {
        return Ok(None);
    }
    let notices = Notices::default();
    let mut child_words = Vec::with_capacity(arguments.len() + 1);
    child_words.push(OsString::from_vec(program));
    child_words.extend_from_slice(arguments);
    let mut child = ChildProcess::new(&context.environment, child_words);
    child.clean_on_exit = true;
    child.class = Some("dashed");
    let status = child.run(&notices);
    if status < 0 {
        let mut err = io::stderr().lock();
        let _ = notices.write_to(&mut err);
        return Ok(Some(128));
    }
    Ok(Some(status as u8))
}

fn misuse(text: &str) -> Error {
    Error::Usage { text: format!("{text}\n{USAGE}").into_bytes(), requested: false }
}

/// Applies the options before the command name and returns what follows them, or `None`
/// when an option such as `--exec-path` was itself the request.
fn global_options<'w>(context: &mut Context<'_>, words: &'w [OsString]) -> Result<Option<&'w [OsString]>> {
    let mut rest = words;
    while let Some((word, tail)) = rest.split_first() {
        let bytes = word.as_bytes();
        if !bytes.starts_with(b"-") || matches!(bytes, b"--help" | b"-h" | b"--version" | b"-v") {
            break;
        }
        rest = tail;
        let (name, attached) = match bytes.iter().position(|&byte| byte == b'=') {
            Some(at) if bytes.starts_with(b"--") => (&bytes[..at], Some(OsStr::from_bytes(&bytes[at + 1..]))),
            _ => (bytes, None),
        };
        let name = std::str::from_utf8(name).unwrap_or_default();
        let mut value = |missing: &str| match (attached, rest.split_first()) {
            (Some(value), _) => Ok(value),
            (None, Some((value, tail))) => {
                rest = tail;
                Ok(value.as_os_str())
            }
            (None, None) => Err(misuse(missing)),
        };
        match (name, attached.is_some()) {
            ("--git-dir", _) => {
                let path = value("no directory given for '--git-dir' option")?;
                context.environment.set("GIT_DIR", path);
            }
            ("--work-tree", _) => {
                let path = value("no directory given for '--work-tree' option")?;
                context.environment.set("GIT_WORK_TREE", path);
            }
            ("--namespace", _) => {
                let namespace = value("no namespace given for --namespace")?;
                context.environment.set("GIT_NAMESPACE", namespace);
            }
            ("--config-env", _) => {
                let spec = value("no config key given for --config-env")?;
                push_config_env(&mut context.environment, spec)?;
            }
            ("--shallow-file", false) => {
                let path = value("no file given for '--shallow-file' option")?;
                context.environment.set("GIT_SHALLOW_FILE", path);
            }
            ("--attr-source", _) => {
                let tree = value("no attribute source given for --attr-source")?;
                context.environment.set("GIT_ATTR_SOURCE", tree);
            }
            ("-c", _) => {
                let setting = value("-c expects a configuration string")?.as_bytes();
                match setting.iter().position(|&byte| byte == b'=') {
                    Some(at) => context.environment.push_config(&setting[..at], Some(&setting[at + 1..])),
                    None => context.environment.push_config(setting, None),
                }
            }
            ("-C", _) => {
                let path = value("no directory given for '-C' option")?;
                if !path.is_empty() {
                    context.change_directory(Path::new(path))?;
                }
            }
            ("--bare", false) => {
                context.is_forced_bare = true;
                if context.environment.get("GIT_DIR").is_none() {
                    let directory = context.directory()?.to_owned();
                    context.environment.set("GIT_DIR", directory);
                }
                context.environment.set("GIT_IMPLICIT_WORK_TREE", "0");
            }
            ("--no-lazy-fetch", false) => context.environment.set("GIT_NO_LAZY_FETCH", "1"),
            ("--no-replace-objects", false) => context.environment.set("GIT_NO_REPLACE_OBJECTS", "1"),
            ("--no-optional-locks", false) => context.environment.set("GIT_OPTIONAL_LOCKS", "0"),
            ("--no-advice", false) => context.environment.set("GIT_ADVICE", "0"),
            ("--literal-pathspecs", false) => context.environment.set("GIT_LITERAL_PATHSPECS", "1"),
            ("--no-literal-pathspecs", false) => context.environment.set("GIT_LITERAL_PATHSPECS", "0"),
            ("--glob-pathspecs", false) => context.environment.set("GIT_GLOB_PATHSPECS", "1"),
            ("--noglob-pathspecs", false) => context.environment.set("GIT_NOGLOB_PATHSPECS", "1"),
            ("--icase-pathspecs", false) => context.environment.set("GIT_ICASE_PATHSPECS", "1"),
            ("-P" | "--no-pager", false) => {}
            ("--exec-path", true) => {
                context.environment.set("GIT_EXEC_PATH", attached.unwrap_or_default());
            }
            ("--exec-path", false) => {
                let path = exec_path(&context.environment)?;
                context.write(&[path.as_bytes(), b"\n"].concat())?;
                context.trace_command(b"_query_");
                return Ok(None);
            }
            ("--list-cmds", true) => {
                context.trace_command(b"_query_");
                let spec = attached.map(OsStr::as_bytes).unwrap_or_default();
                if spec == b"parseopt" {
                    let mut out = Vec::new();
                    for command in help::parseopt_commands() {
                        out.extend_from_slice(&command);
                        out.push(b' ');
                    }
                    context.write(&out)?;
                } else {
                    list_cmds(context, spec)?;
                }
                return Ok(None);
            }
            ("-p" | "--paginate" | "--html-path" | "--man-path" | "--info-path", false) => {
                return Err(Error::Unsupported(message([&"global option " as _, &word.as_os_str() as _])));
            }
            _ => {
                let text = message([&"unknown option: " as _, &bytes as _, &"\n" as _, &USAGE as _]);
                return Err(Error::Usage { text, requested: false });
            }
        }
    }
    Ok(Some(rest))
}

/// The groups `--list-cmds=<groups>` accepts, matching upstream `list_cmds`, plus `implemented`.
enum ListingGroup {
    Builtins,
    Implemented,
    Main,
    Others,
    NoHelpers,
    Alias,
    Config,
    Deprecated,
    Category(Vec<u8>),
}

impl ListingGroup {
    fn parse(token: &[u8]) -> Option<Self> {
        Some(match token {
            b"builtins" => Self::Builtins,
            b"implemented" => Self::Implemented,
            b"main" => Self::Main,
            b"others" => Self::Others,
            b"nohelpers" => Self::NoHelpers,
            b"alias" => Self::Alias,
            b"config" => Self::Config,
            b"deprecated" => Self::Deprecated,
            _ => match token.strip_prefix(b"list-") {
                Some(category) if !category.is_empty() => Self::Category(category.to_vec()),
                _ => return None,
            },
        })
    }
}

/// Upstream `list_cmds`: each comma-separated group appends to the list that is printed at
/// the end. All groups but `implemented` describe what upstream prints; `implemented` is
/// xgit's finished commands, which the router, the prefix script and the debt file consult.
fn list_cmds(context: &mut Context<'_>, spec: &[u8]) -> Result<()> {
    let mut list: Vec<Vec<u8>> = Vec::new();
    let mut rest = spec;
    while !rest.is_empty() {
        let (token, tail) = match rest.iter().position(|&byte| byte == b',') {
            Some(at) => (&rest[..at], Some(&rest[at + 1..])),
            None => (rest, None),
        };
        let Some(group) = ListingGroup::parse(token) else {
            let text = message([
                &"unsupported command listing type '" as _,
                &rest as _,
                &"'" as _,
            ]);
            return Err(Error::fatal(text));
        };
        match group {
            ListingGroup::Builtins => list.extend(help::builtin_commands()),
            ListingGroup::Implemented => {
                list.extend(COMMANDS.iter().map(|(command, _)| command.as_bytes().to_vec()));
            }
            ListingGroup::Main | ListingGroup::Others => {
                let exec = exec_path(&context.environment)?;
                let exec = Path::new(&exec);
                let names = if matches!(group, ListingGroup::Main) {
                    help::list_all_main_cmds(&context.environment, Some(exec))
                } else {
                    help::list_all_other_cmds(&context.environment, Some(exec))
                };
                list.extend(names);
            }
            ListingGroup::NoHelpers => {
                list.retain(|name| !name.windows(2).any(|window| window == b"--"));
            }
            ListingGroup::Alias => {
                let directory = context.directory()?.to_owned();
                let config = Config::load_early(&context.environment, &directory)?;
                list.extend(help::list_aliases(&config)?.into_iter().map(|alias| alias.name));
            }
            ListingGroup::Config => {
                let config = context.config()?;
                help::list_cmds_by_config(&mut list, &config)?;
            }
            ListingGroup::Deprecated => list.extend(help::deprecated_commands()),
            ListingGroup::Category(category) => {
                list.extend(help::list_cmds_by_category(&category)?);
            }
        }
        match tail {
            Some(tail) => rest = tail,
            None => break,
        }
    }
    let mut out = Vec::new();
    for name in list {
        out.extend_from_slice(&name);
        out.push(b'\n');
    }
    context.write(&out)
}

/// `--config-env=<name>=<envvar>` keeps the value out of the process list.
fn push_config_env(environment: &mut Environment, spec: &OsStr) -> Result<()> {
    let bytes = spec.as_bytes();
    let invalid = || Error::Fatal(message([&"invalid config format: " as _, &bytes as _]));
    let at = bytes.iter().rposition(|&byte| byte == b'=').ok_or_else(invalid)?;
    let (name, variable) = (&bytes[..at], &bytes[at + 1..]);
    if variable.is_empty() {
        return Err(Error::Fatal(message([
            &"missing environment variable name for configuration '" as _,
            &name as _,
            &"'" as _,
        ])));
    }
    let value = std::str::from_utf8(variable).ok().and_then(|variable| environment.get(variable));
    let value = value.map(|value| value.as_bytes().to_vec()).ok_or_else(|| {
        Error::Fatal(message([
            &"missing environment variable '" as _,
            &variable as _,
            &"' for configuration '" as _,
            &name as _,
            &"'" as _,
        ]))
    })?;
    environment.push_config(name, Some(&value));
    Ok(())
}

/// Upstream `setup_path`: children find `git-*` helpers at the exec path before PATH.
fn setup_path(context: &mut Context<'_>) -> Result<()> {
    let exec_path = exec_path(&context.environment)?;
    let exec_path = if Path::new(&exec_path).is_absolute() {
        exec_path
    } else {
        std::path::absolute(&exec_path).unwrap_or_else(|_| PathBuf::from(&exec_path)).into_os_string()
    };
    let mut path = exec_path.as_bytes().to_vec();
    path.push(b':');
    match context.environment.get("PATH") {
        Some(old) => path.extend_from_slice(old.as_bytes()),
        None => path.extend_from_slice(b"/usr/local/bin:/usr/bin:/bin"),
    }
    context.environment.set("PATH", OsStr::from_bytes(&path).to_os_string());
    Ok(())
}

/// Helpers live beside the binary in a relocatable prefix: `bin/git`, `libexec/git-core`.
fn exec_path(environment: &Environment) -> Result<OsString> {
    if let Some(path) = environment.get("GIT_EXEC_PATH").filter(|path| !path.is_empty()) {
        return Ok(path.to_owned());
    }
    let binary = std::env::current_exe().and_then(std::fs::canonicalize);
    let binary = binary.map_err(|e| Error::fatal(format!("cannot locate git: {}", errno_text(&e))))?;
    let prefix = binary.parent().and_then(Path::parent).unwrap_or(Path::new("/"));
    Ok(prefix.join("libexec/git-core").into_os_string())
}
