//! The user's editor.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;

use crate::Result;
use crate::config::Config;
use crate::environment::Environment;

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
