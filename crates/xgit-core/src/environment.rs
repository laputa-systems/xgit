use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;
use std::process::Command;

use crate::quote;
use crate::{Error, Result};

const CONFIG_PARAMETERS: &str = "GIT_CONFIG_PARAMETERS";

/// The environment as this invocation sees it: the inherited one plus what global options
/// such as `--git-dir` and `-c` add. Child processes get exactly this environment.
#[derive(Clone, Debug, Default)]
pub struct Environment {
    variables: BTreeMap<OsString, OsString>,
}

impl Environment {
    pub fn new(variables: impl IntoIterator<Item = (OsString, OsString)>) -> Self {
        Self { variables: variables.into_iter().collect() }
    }

    pub fn get(&self, name: &str) -> Option<&OsStr> {
        self.variables.get(OsStr::new(name)).map(OsString::as_os_str)
    }

    pub fn set(&mut self, name: &str, value: impl Into<OsString>) {
        self.variables.insert(name.into(), value.into());
    }

    pub fn remove(&mut self, name: &str) {
        self.variables.remove(OsStr::new(name));
    }

    /// Upstream `git_env_bool`: unset means `default`, and a malformed value is fatal.
    pub fn flag(&self, name: &str, default: bool) -> Result<bool> {
        let Some(value) = self.get(name) else { return Ok(default) };
        crate::config::parse_bool(value.as_bytes()).ok_or_else(|| {
            let mut message = b"bad boolean environment value '".to_vec();
            message.extend_from_slice(value.as_bytes());
            message.extend_from_slice(format!("' for '{name}'").as_bytes());
            Error::Fatal(message)
        })
    }

    /// Records `-c name=value` where this process and every child will find it.
    pub fn push_config(&mut self, name: &[u8], value: Option<&[u8]>) {
        let mut parameters = self.get(CONFIG_PARAMETERS).map_or_else(Vec::new, |p| p.as_bytes().to_vec());
        if !parameters.is_empty() {
            parameters.push(b' ');
        }
        quote::shell(name, &mut parameters);
        parameters.push(b'=');
        if let Some(value) = value {
            quote::shell(value, &mut parameters);
        }
        self.set(CONFIG_PARAMETERS, OsStr::from_bytes(&parameters));
    }

    pub fn command(&self, program: impl AsRef<OsStr>) -> Command {
        let mut command = Command::new(program);
        command.env_clear().envs(&self.variables);
        command
    }
}
