//! Asking the user for a username and password. Ported from upstream `prompt.c` and
//! `compat/terminal.c`.

use std::ffi::{OsStr, OsString};
use std::io::{Read as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;

use crate::config::Config;
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::odb::Notices;
use crate::run_command::{ChildProcess, Stream};
use crate::{Error, Result};

use super::{Credential, describe, format, maybe_bool};

fn do_askpass(
    program: &[u8],
    prompt: &[u8],
    environment: &Environment,
    notices: &Notices,
) -> Option<Vec<u8>> {
    let mut child = ChildProcess::new(
        environment,
        vec![OsString::from(OsStr::from_bytes(program)), OsString::from(OsStr::from_bytes(prompt))],
    );
    child.stdout = Stream::Pipe;
    let mut running = child.start(notices).ok()?;
    let exchange = running.exchange(b"");
    let status = running.finish();
    if exchange.read.is_err() || status != 0 {
        notices.error(message([
            &"unable to read askpass response from '" as _,
            &program as _,
            &"'" as _,
        ]));
        return None;
    }
    let output = exchange.output;
    let end = output.iter().position(|&byte| byte == b'\r' || byte == b'\n').unwrap_or(output.len());
    Some(output[..end].to_vec())
}

fn terminal_prompt(prompt: &[u8], echo: bool) -> std::io::Result<Option<Vec<u8>>> {
    use rustix::fs::{Mode, OFlags, open};

    let input = open(b"/dev/tty\0".as_slice(), OFlags::RDWR | OFlags::CLOEXEC, Mode::empty())?;
    let input = std::fs::File::from(input);
    let mut output = input.try_clone()?;
    let saved = if echo {
        None
    } else {
        let saved = rustix::termios::tcgetattr(&input)?;
        let mut changed = saved.clone();
        changed.local_modes.remove(rustix::termios::LocalModes::ECHO);
        rustix::termios::tcsetattr(&input, rustix::termios::OptionalActions::Flush, &changed)?;
        Some(saved)
    };
    let result = (|| {
        output.write_all(prompt)?;
        output.flush()?;
        let mut input = &input;
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            match input.read(&mut byte)? {
                0 => {
                    if line.is_empty() {
                        return Ok(None);
                    }
                    break;
                }
                1 if byte[0] == b'\n' => break,
                1 => line.push(byte[0]),
                _ => unreachable!(),
            }
        }
        if !echo {
            output.write_all(b"\n")?;
            output.flush()?;
        }
        Ok(Some(line))
    })();
    if let Some(saved) = saved {
        let _ = rustix::termios::tcsetattr(&input, rustix::termios::OptionalActions::Flush, &saved);
    }
    result
}

/// Upstream `git_prompt`. `askpass` is `PROMPT_ASKPASS`, `echo` is `PROMPT_ECHO`.
fn git_prompt(
    prompt: &[u8],
    askpass: bool,
    echo: bool,
    environment: &Environment,
    config: &Config,
    notices: &Notices,
) -> Result<Vec<u8>> {
    let mut answer = None;
    if askpass {
        let program = if let Some(value) = environment.get("GIT_ASKPASS") {
            Some(value.as_bytes().to_vec())
        } else if let Some(value) = config.get("core.askpass").and_then(|entry| entry.value.clone()) {
            Some(value)
        } else {
            environment.get("SSH_ASKPASS").map(|value| value.as_bytes().to_vec())
        };
        if let Some(program) = program.filter(|program| !program.is_empty()) {
            answer = do_askpass(&program, prompt, environment, notices);
        }
    }
    if let Some(answer) = answer {
        return Ok(answer);
    }
    let enabled = environment.flag("GIT_TERMINAL_PROMPT", true)?;
    let failure = if enabled {
        match terminal_prompt(prompt, echo) {
            Ok(Some(line)) => return Ok(line),
            Ok(None) => "Success".to_string(),
            Err(error) => errno_text(&error),
        }
    } else {
        "terminal prompts disabled".to_string()
    };
    Err(Error::fatal(message([
        &"could not read " as _,
        &prompt as _,
        &failure.as_bytes() as _,
    ])))
}

fn ask_one(
    what: &str,
    c: &Credential,
    echo: bool,
    environment: &Environment,
    config: &Config,
    notices: &Notices,
) -> Result<Vec<u8>> {
    let mut desc = Vec::new();
    if c.sanitize_prompt {
        format(c, &mut desc);
    } else {
        describe(c, &mut desc);
    }
    let mut prompt = Vec::new();
    if !desc.is_empty() {
        prompt.extend_from_slice(what.as_bytes());
        prompt.extend_from_slice(b" for '");
        prompt.extend_from_slice(&desc);
        prompt.extend_from_slice(b"': ");
    } else {
        prompt.extend_from_slice(what.as_bytes());
        prompt.extend_from_slice(b": ");
    }
    git_prompt(&prompt, true, echo, environment, config, notices)
}

/// Upstream `credential_getpass`. `Ok(false)` means interactivity was disabled.
pub fn getpass(
    c: &mut Credential,
    environment: &Environment,
    config: &Config,
    notices: &Notices,
) -> Result<bool> {
    if let Some(entry) = config.get("credential.interactive") {
        if maybe_bool(entry) == Some(false) {
            crate::trace2::data_integer("credential", None, "interactive/skipped", 1);
            return Ok(false);
        }
        if entry.value.as_deref() == Some(b"never") {
            crate::trace2::data_integer("credential", None, "interactive/skipped", 1);
            return Ok(false);
        }
    }
    let region = crate::trace2::Region::new("credential", "interactive", None);
    crate::trace2::region_enter(&region);
    let outcome = (|| -> Result<()> {
        if c.username.is_none() {
            c.username = Some(ask_one("Username", c, true, environment, config, notices)?);
        }
        if c.password.is_none() {
            c.password = Some(ask_one("Password", c, false, environment, config, notices)?);
        }
        Ok(())
    })();
    crate::trace2::region_leave(&region);
    outcome?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_names_the_sanitized_url() {
        let notices = Notices::default();
        let mut c = Credential::new();
        c.protocol = Some(b"https".to_vec());
        c.host = Some(b"example.com".to_vec());
        let mut environment = Environment::new(Vec::new());
        environment.set("GIT_ASKPASS", "/bin/echo");
        environment.set("GIT_TERMINAL_PROMPT", "0");
        let config = Config::default();
        assert_eq!(ask_one("Username", &c, true, &environment, &config, &notices), Ok(b"Username for 'https://example.com': ".to_vec()));
    }
}
