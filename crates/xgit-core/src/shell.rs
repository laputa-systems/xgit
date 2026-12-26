//! `git shell`: the restricted login shell. Ported from upstream `shell.c`.

mod split;

use std::ffi::OsString;
use std::io::{BufRead, Write};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::Path;

use rustix::fs::{Access, access};

use crate::ctype;
use crate::environment::Environment;
use crate::odb::Notices;
use crate::quote;
use crate::run_command::ChildProcess;
use crate::{Error, Result};

const COMMAND_DIR: &str = "git-shell-commands";
const HELP_COMMAND: &str = "git-shell-commands/help";
const NOLOGIN_COMMAND: &str = "git-shell-commands/no-interactive-login";
const MAX_INTERACTIVE_COMMAND: usize = 4 * 1024 * 1024;

/// The Git services that the shell lets a client request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Service {
    ReceivePack,
    UploadPack,
    UploadArchive,
}

/// What the caller must still do after the shell has parsed its arguments.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    /// The shell itself has finished with this exit status.
    Done(u8),
    /// Run the requested service with its quoted argument.
    Serve { service: Service, argument: Vec<u8> },
}

fn bad_argument() -> Error {
    Error::fatal("bad argument")
}

fn matched_command(program: &[u8]) -> Option<Result<Action>> {
    const ALLOWED: [(&[u8], Service); 3] = [
        (b"git-receive-pack", Service::ReceivePack),
        (b"git-upload-pack", Service::UploadPack),
        (b"git-upload-archive", Service::UploadArchive),
    ];
    for (name, service) in ALLOWED {
        if program.len() < name.len() || &program[..name.len()] != name {
            continue;
        }
        let argument = match &program[name.len()..] {
            [] => return Some(Err(bad_argument())),
            [b' ', argument @ ..] => argument,
            _ => continue,
        };
        let Some((argument, rest)) = quote::shell_unquote(argument) else {
            return Some(Err(bad_argument()));
        };
        if !rest.is_empty() || argument.first() == Some(&b'-') {
            return Some(Err(bad_argument()));
        }
        return Some(Ok(Action::Serve { service, argument }));
    }
    None
}

fn is_valid_cmd_name(name: &[u8]) -> bool {
    !name.iter().any(|&byte| byte == b'.' || byte == b'/')
}

fn cd_to_homedir(environment: &Environment) -> Result<()> {
    let Some(home) = environment.get("HOME") else {
        return Err(Error::fatal("could not determine user's home directory; HOME is unset"));
    };
    std::env::set_current_dir(Path::new(home))
        .map_err(|_| Error::fatal("could not chdir to user's home directory"))
}

fn command(environment: &Environment, original: &[u8]) -> Result<Action> {
    let mut program = original.to_vec();
    if program.len() >= 4 && &program[..3] == b"git" && ctype::is_space(program[3]) {
        program[3] = b'-';
    }
    if let Some(result) = matched_command(&program) {
        return result;
    }
    cd_to_homedir(environment)?;
    match split::split_cmdline(&program) {
        Ok(words) => {
            if is_valid_cmd_name(&words[0]) {
                let mut path = format!("{COMMAND_DIR}/").into_bytes();
                path.extend_from_slice(&words[0]);
                let mut arguments: Vec<OsString> =
                    words.iter().map(|word| OsString::from_vec(word.clone())).collect();
                arguments[0] = OsString::from_vec(path);
                let notices = Notices::default();
                if let Ok(running) = ChildProcess::new(environment, arguments).start(&notices) {
                    let status = running.finish();
                    return Ok(Action::Done(u8::try_from(status).unwrap_or(1)));
                }
            }
            Err(Error::fatal(crate::error::message([
                &"unrecognized command '" as _,
                &original as _,
                &"'" as _,
            ])))
        }
        Err(reason) => Err(Error::fatal(crate::error::message([
            &"invalid command format '" as _,
            &original as _,
            &"': " as _,
            &reason as _,
        ]))),
    }
}

/// Reads one line as `fgets` does with a buffer of `MAX_INTERACTIVE_COMMAND` bytes.
fn read_line(input: &mut dyn BufRead) -> Option<Vec<u8>> {
    let mut line = Vec::new();
    loop {
        let available = input.fill_buf().ok()?;
        if available.is_empty() {
            return if line.is_empty() { None } else { Some(line) };
        }
        let room = MAX_INTERACTIVE_COMMAND - 1 - line.len();
        if room == 0 {
            return Some(line);
        }
        let take = room.min(available.len());
        let newline = available[..take].iter().position(|&byte| byte == b'\n');
        let count = newline.map_or(take, |position| position + 1);
        let chunk = available[..count].to_vec();
        input.consume(count);
        line.extend_from_slice(&chunk);
        if newline.is_some() || line.len() >= MAX_INTERACTIVE_COMMAND - 1 {
            return Some(line);
        }
    }
}

fn write_error_line(errors: &mut dyn Write, prefix: &[u8], text: &[u8], suffix: &[u8]) {
    let mut line = prefix.to_vec();
    line.extend_from_slice(text);
    line.extend_from_slice(suffix);
    let _ = errors.write_all(&line);
}

fn run_shell(
    environment: &Environment,
    input: &mut dyn BufRead,
    output: &mut dyn Write,
    errors: &mut dyn Write,
) -> Result<u8> {
    if access(Path::new(NOLOGIN_COMMAND), Access::empty()).is_ok() {
        let notices = Notices::default();
        let status = ChildProcess::new(environment, vec![OsString::from(NOLOGIN_COMMAND)]).run(&notices);
        let _ = notices.write_to(errors);
        return Ok(if status < 0 { 127 } else { u8::try_from(status).unwrap_or(1) });
    }
    let _ = ChildProcess::new(environment, vec![OsString::from(HELP_COMMAND)]).run(&Notices::default());
    let mut done = false;
    while !done {
        let _ = errors.write_all(b"git> ");
        let _ = output.flush();
        let Some(bytes) = read_line(input) else {
            let _ = errors.write_all(b"\n");
            break;
        };
        let len = bytes.iter().position(|&byte| byte == 0).unwrap_or(bytes.len());
        if len >= MAX_INTERACTIVE_COMMAND - 1 {
            return Err(Error::fatal("invalid command format: input too long"));
        }
        let mut raw = &bytes[..len];
        if raw.last() == Some(&b'\n') {
            raw = &raw[..raw.len() - 1];
            if raw.last() == Some(&b'\r') {
                raw = &raw[..raw.len() - 1];
            }
        }
        let words = match split::split_cmdline(raw) {
            Ok(words) => words,
            Err(reason) => {
                write_error_line(errors, b"invalid command format '", raw, b"': ");
                let _ = errors.write_all(reason.as_bytes());
                let _ = errors.write_all(b"\n");
                continue;
            }
        };
        let program = words.first().map_or(&b""[..], Vec::as_slice);
        if program.is_empty() {
        } else if matches!(program, b"quit" | b"logout" | b"exit" | b"bye") {
            done = true;
        } else if is_valid_cmd_name(program) {
            let mut path = format!("{COMMAND_DIR}/").into_bytes();
            path.extend_from_slice(program);
            let mut arguments: Vec<OsString> =
                words.iter().map(|word| OsString::from_vec(word.clone())).collect();
            arguments[0] = OsString::from_vec(path);
            let notices = Notices::default();
            match ChildProcess::new(environment, arguments).start(&notices) {
                Ok(running) => {
                    let _ = running.finish();
                }
                Err(error) if error.raw_os_error() == Some(libc::ENOENT) => {
                    write_error_line(errors, b"unrecognized command '", program, b"'\n");
                }
                Err(_) => {}
            }
        } else {
            write_error_line(errors, b"invalid command format '", program, b"'\n");
        }
    }
    Ok(0)
}

/// Runs `git shell` with its arguments and streams, returning what remains for the caller.
pub fn dispatch(
    environment: &Environment,
    arguments: &[OsString],
    input: &mut dyn BufRead,
    output: &mut dyn Write,
    errors: &mut dyn Write,
) -> Result<Action> {
    match arguments {
        [] => {
            cd_to_homedir(environment)?;
            if access(Path::new(COMMAND_DIR), Access::READ_OK | Access::EXEC_OK).is_err() {
                return Err(Error::fatal(
                    "Interactive git shell is not enabled.\n\
                     hint: ~/git-shell-commands should exist and have read and execute access.",
                ));
            }
            run_shell(environment, input, output, errors).map(Action::Done)
        }
        [only] if only.as_bytes() == b"cvs server" => command(environment, b"cvs server"),
        [flag, command_line] if flag.as_bytes() == b"-c" => command(environment, command_line.as_bytes()),
        _ => Err(Error::fatal("Run with no arguments or with -c cmd")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn serve(original: &[u8]) -> Option<Result<Action>> {
        let mut program = original.to_vec();
        if program.len() >= 4 && &program[..3] == b"git" && ctype::is_space(program[3]) {
            program[3] = b'-';
        }
        matched_command(&program)
    }

    #[test]
    fn allowed_commands_require_a_quoted_non_option_argument() {
        assert_eq!(
            serve(b"git-upload-pack '.'"),
            Some(Ok(Action::Serve { service: Service::UploadPack, argument: b".".to_vec() }))
        );
        assert_eq!(
            serve(b"git upload-pack 'a b'"),
            Some(Ok(Action::Serve { service: Service::UploadPack, argument: b"a b".to_vec() }))
        );
        assert_eq!(
            serve(b"git-receive-pack '/r'"),
            Some(Ok(Action::Serve { service: Service::ReceivePack, argument: b"/r".to_vec() }))
        );
        assert_eq!(
            serve(b"git-upload-archive ''"),
            Some(Ok(Action::Serve { service: Service::UploadArchive, argument: Vec::new() }))
        );
        assert_eq!(serve(b"git-upload-pack"), Some(Err(bad_argument())));
        assert_eq!(serve(b"git-upload-pack "), Some(Err(bad_argument())));
        assert_eq!(serve(b"git-upload-pack x"), Some(Err(bad_argument())));
        assert_eq!(serve(b"git-upload-pack '-x'"), Some(Err(bad_argument())));
        assert_eq!(serve(b"git-upload-pack 'x"), Some(Err(bad_argument())));
        assert_eq!(serve(b"git-upload-packx '/x'"), None);
        assert_eq!(serve(b"/usr/libexec/git-core/git-upload-pack '/x'"), None);
    }

    #[test]
    fn command_names_contain_no_dots_or_slashes() {
        assert!(is_valid_cmd_name(b"ping"));
        assert!(is_valid_cmd_name(b""));
        assert!(!is_valid_cmd_name(b"a.b"));
        assert!(!is_valid_cmd_name(b"a/b"));
    }
}
