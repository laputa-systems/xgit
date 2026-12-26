//! Running the hooks of `git receive-pack`. Ported from `run_receive_hook` and
//! `run_update_hook` of upstream `builtin/receive-pack.c`.

use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::environment::Environment;
use crate::hooks::{self, Hooks, Place, RunOptions};
use crate::interrupt;
use crate::odb::Notices;
use crate::repository::Repository;
use crate::tempfile;
use crate::{Error, Result};

use super::wire::write_failure;

pub(super) struct HookOutcome {
    pub status: i32,
    pub invoked: bool,
}

fn write_hook_input(directory: &Path, content: &[u8]) -> Result<PathBuf> {
    for _ in 0..32 {
        let path = directory.join(format!(".receive-hook-{}", tempfile::random_suffix()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true).mode(0o600);
        let created = interrupt::create_temporary(&path, || options.open(&path));
        match created {
            Ok(mut file) => {
                file.write_all(content).map_err(write_failure)?;
                file.flush().map_err(write_failure)?;
                return Ok(path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(Error::io("unable to create", &path, &error)),
        }
    }
    Err(Error::fatal("unable to create a file for hook input"))
}

/// Runs every hook of `event` with the given arguments and standard input.
#[allow(clippy::too_many_arguments)]
pub(super) fn run_hook(
    repository: &Repository,
    config: &Config,
    directory: &Path,
    event: &str,
    arguments: &[OsString],
    stdin_content: Option<&[u8]>,
    environment: &Environment,
) -> Result<HookOutcome> {
    let notices = Notices::default();
    let place = Place { repository: Some(repository), directory, prefix: OsString::new() };
    let hooks = Hooks::load(place, config, environment, hooks::advises(config)?, &notices)?;
    if !hooks.exist(OsStr::new(event))? {
        let _ = notices.write_to(&mut std::io::stderr());
        return Ok(HookOutcome { status: 0, invoked: false });
    }
    let stdin_path = match stdin_content {
        Some(content) => Some(write_hook_input(directory, content)?),
        None => None,
    };
    let options = RunOptions { arguments, stdin: stdin_path.as_deref(), ..RunOptions::default() };
    let status = hooks.run(OsStr::new(event), &options);
    if let Some(path) = stdin_path {
        let _ = interrupt::finish_temporary(&path, || fs::remove_file(&path));
    }
    let _ = notices.write_to(&mut std::io::stderr());
    Ok(HookOutcome { status: status?, invoked: true })
}

/// The environment of pre-receive and post-receive: push options are passed as variables.
pub(super) fn with_push_options(base: &Environment, push_options: &[Vec<u8>]) -> Environment {
    let mut environment = base.clone();
    environment.set("GIT_PUSH_OPTION_COUNT", push_options.len().to_string());
    for (index, option) in push_options.iter().enumerate() {
        environment.set(
            &format!("GIT_PUSH_OPTION_{index}"),
            OsString::from_vec(option.clone()),
        );
    }
    environment
}
