//! The user's editor.

use std::ffi::OsStr;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::Result;
use crate::config::Config;
use crate::environment::Environment;
use crate::error::errno_text;
use crate::run_command::ChildProcess;
use crate::Error;

/// The shell command that edits a message, or `None` when a dumb terminal has no editor
/// configured. Upstream `git_editor`.
pub fn command(environment: &Environment, config: &Config) -> Result<Option<Vec<u8>>> {
    let variable = |name| environment.get(name).map(|value| value.as_bytes().to_vec());
    if let Some(editor) = variable("GIT_EDITOR") {
        return Ok(Some(editor));
    }
    if let Some(entry) = config.get("core.editor") {
        return Ok(Some(entry.string()?.to_vec()));
    }
    let dumb = environment.get("TERM").is_none_or(|term| term == OsStr::new("dumb"));
    let visual = if dumb { None } else { variable("VISUAL") };
    Ok(visual.or_else(|| variable("EDITOR")).or_else(|| (!dumb).then(|| b"vi".to_vec())))
}

/// The shell command that edits a rebase todo list. Upstream `git_sequence_editor`.
pub fn sequence_command(environment: &Environment, config: &Config) -> Result<Option<Vec<u8>>> {
    if let Some(editor) = environment.get("GIT_SEQUENCE_EDITOR") {
        return Ok(Some(editor.as_bytes().to_vec()));
    }
    match config.get("sequence.editor") {
        Some(entry) => Ok(Some(entry.string()?.to_vec())),
        None => command(environment, config),
    }
}

/// Runs the user's editor on `path`, as upstream `launch_specified_editor`. Extra variables
/// from `additions` reach only the editor. A failure has already been reported on standard
/// error and is returned as status 1 so the command can add its own message.
pub fn launch(
    environment: &Environment,
    config: &Config,
    path: &Path,
    additions: &[(&str, std::ffi::OsString)],
) -> Result<()> {
    use std::os::unix::ffi::OsStringExt as _;
    let report = |parts: &[&[u8]]| {
        let mut out = Vec::new();
        out.extend_from_slice(b"error: ");
        for part in parts {
            out.extend_from_slice(part);
        }
        out.push(b'\n');
        let _ = std::io::stderr().lock().write_all(&out);
    };
    let Some(command) = command(environment, config)? else {
        report(&[b"Terminal is dumb, but EDITOR unset"]);
        return Err(Error::Status(1));
    };
    if command != b":" {
        let real = std::fs::canonicalize(path)
            .map_err(|error| Error::fatal(format!("Invalid path '{}': {}", path.display(), errno_text(&error))))?;
        let arguments = vec![std::ffi::OsString::from_vec(command.clone()), real.into_os_string()];
        let mut child_environment = environment.clone();
        for (name, value) in additions {
            child_environment.set(name, value.clone());
        }
        let process = ChildProcess {
            shell: true,
            class: Some("editor"),
            environment: std::borrow::Cow::Owned(child_environment),
            ..ChildProcess::new(environment, arguments)
        };
        let notices = crate::odb::Notices::default();
        let status = process.run(&notices);
        let _ = notices.write_to(&mut std::io::stderr().lock());
        if status == -1 {
            report(&[b"unable to start editor '", &command, b"'"]);
            return Err(Error::Status(1));
        }
        if status != 0 {
            report(&[b"there was a problem with the editor '", &command, b"'"]);
            return Err(Error::Status(1));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editor(variables: &[(&str, &str)]) -> Option<Vec<u8>> {
        let mut environment = Environment::default();
        for (name, value) in variables {
            environment.set(name, value);
        }
        command(&environment, &Config::default()).unwrap()
    }

    #[test]
    fn a_dumb_terminal_ignores_visual_and_has_no_default() {
        assert_eq!(editor(&[]), None);
        assert_eq!(editor(&[("TERM", "dumb"), ("VISUAL", "v"), ("EDITOR", "e")]), Some(b"e".to_vec()));
        assert_eq!(editor(&[("TERM", "xterm"), ("VISUAL", "v"), ("EDITOR", "e")]), Some(b"v".to_vec()));
        assert_eq!(editor(&[("TERM", "xterm")]), Some(b"vi".to_vec()));
        assert_eq!(editor(&[("GIT_EDITOR", ""), ("EDITOR", "e")]), Some(Vec::new()));
    }
}
