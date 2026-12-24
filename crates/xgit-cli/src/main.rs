//! The `git` command line: global options, dispatch and exit statuses.

mod commands;
mod context;
mod options;

use std::ffi::{OsStr, OsString};
use std::io::{self, BufWriter, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::process::ExitCode;

use signal_hook::consts::{SIGHUP, SIGINT, SIGPIPE, SIGQUIT, SIGTERM};
use signal_hook::iterator::Signals;
use signal_hook::low_level::emulate_default_handler;
use xgit_core::environment::Environment;
use xgit_core::error::{errno_text, message};
use xgit_core::interrupt::remove_temporaries;
use xgit_core::{Error, Result};

use crate::commands::{COMMANDS, UPSTREAM};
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
    if let Err(error) = die_cleanly_on_signals() {
        report(&Error::fatal(format!("cannot handle signals: {error}")));
        return ExitCode::from(128);
    }
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    let result = run(&mut out);
    let flushed = out.flush();
    let result = match (result, flushed) {
        (Ok(_), Err(error)) => Err(write_error(&error)),
        (result, _) => result,
    };
    match result {
        Ok(status) => ExitCode::from(status),
        Err(error) => {
            report(&error);
            if error == Error::ClosedOutput {
                let _ = emulate_default_handler(SIGPIPE);
            }
            ExitCode::from(error.status())
        }
    }
}

/// Removes lock and temporary files, then lets the signal kill the process as usual.
fn die_cleanly_on_signals() -> io::Result<()> {
    let mut signals = Signals::new([SIGHUP, SIGINT, SIGQUIT, SIGTERM])?;
    std::thread::Builder::new().spawn(move || {
        for signal in signals.forever() {
            remove_temporaries();
            let _ = emulate_default_handler(signal);
        }
    })?;
    Ok(())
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
    let _ = io::stderr().lock().write_all(&[prefix, text, b"\n"].concat());
}

fn run(out: &mut dyn io::Write) -> Result<u8> {
    let mut words = std::env::args_os();
    let program = words.next().unwrap_or_default();
    let words: Vec<OsString> = words.collect();
    let directory = std::env::current_dir().and_then(std::fs::canonicalize).map_err(|e| {
        Error::fatal(format!("Unable to read current working directory: {}", errno_text(&e)))
    })?;
    let mut context =
        Context { environment: Environment::new(std::env::vars_os()), directory, out };

    let name = Path::new(&program).file_name().unwrap_or_default();
    if let Some(command) = name.as_bytes().strip_prefix(b"git-") {
        return dispatch(&mut context, OsStr::from_bytes(command), &words);
    }
    let Some(rest) = global_options(&mut context, &words)? else { return Ok(0) };
    let Some((command, arguments)) = rest.split_first() else {
        return Err(Error::unsupported("the command overview printed by a bare `git`"));
    };
    let command = match command.as_bytes() {
        b"--version" | b"-v" => OsStr::new("version"),
        b"--help" | b"-h" => OsStr::new("help"),
        _ => command,
    };
    dispatch(&mut context, command, arguments)
}

fn dispatch(context: &mut Context<'_>, name: &OsStr, arguments: &[OsString]) -> Result<u8> {
    if name != "help" && arguments.first().is_some_and(|word| word == "--help") {
        return dispatch(context, OsStr::new("help"), &["--exclude-guides".into(), name.to_owned()]);
    }
    if let Some((_, run)) = COMMANDS.iter().find(|(command, _)| name == *command) {
        return run(context, arguments);
    }
    if UPSTREAM.lines().any(|command| name == command) {
        return Err(Error::Unsupported(message([&"command " as _, &name as _])));
    }
    let config = context.config()?;
    let alias = [b"alias.", name.as_bytes()].concat();
    if config.entries().iter().any(|entry| entry.key.eq_ignore_ascii_case(&alias)) {
        return Err(Error::Unsupported(message([&"alias " as _, &name as _])));
    }
    let text = message([&"git: '" as _, &name as _, &"' is not a git command. See 'git --help'.\n" as _]);
    let _ = io::stderr().lock().write_all(&text);
    Err(Error::Status(1))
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
                if context.environment.get("GIT_DIR").is_none() {
                    let directory = context.directory.clone();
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
                return Ok(None);
            }
            ("--list-cmds", true) if attached == Some(OsStr::new("builtins")) => {
                for (command, _) in COMMANDS {
                    context.write(format!("{command}\n").as_bytes())?;
                }
                return Ok(None);
            }
            ("-p" | "--paginate" | "--html-path" | "--man-path" | "--info-path", false)
            | ("--list-cmds" | "--attr-source", _) => {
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
