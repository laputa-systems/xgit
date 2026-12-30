//! Running the hooks of `git receive-pack`. Ported from `run_receive_hook`, `run_update_hook`,
//! `run_update_post_hook` and `prepare_sideband_async` of upstream `builtin/receive-pack.c`.

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver};
use std::thread;

use crate::config::Config;
use crate::environment::Environment;
use crate::error::message;
use crate::hooks::{self, Hook, Hooks, Place, Source};
use crate::interrupt;
use crate::odb::Notices;
use crate::repository::Repository;
use crate::run_command::{ChildProcess, Stream};
use crate::tempfile;
use crate::{Error, Result};

use super::wire::{self, Diagnostics};

pub(super) struct HookOutcome {
    pub status: i32,
    pub invoked: bool,
}

/// Creates a private temporary file in `directory`, removed if a signal arrives.
pub(super) fn create_temporary_file(directory: &Path, prefix: &str) -> Result<(PathBuf, File)> {
    for _ in 0..32 {
        let path = directory.join(format!("{prefix}{}", tempfile::random_suffix()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true).mode(0o600);
        match interrupt::create_temporary(&path, || options.open(&path)) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(Error::io("unable to create", &path, &error)),
        }
    }
    Err(Error::fatal("unable to create a file for hook input"))
}

fn write_hook_input(directory: &Path, content: &[u8]) -> Result<PathBuf> {
    let (path, mut file) = create_temporary_file(directory, ".receive-hook-")?;
    let written = file.write_all(content).and_then(|()| file.flush());
    if let Err(error) = written {
        drop(file);
        let _ = interrupt::finish_temporary(&path, || fs::remove_file(&path));
        return Err(wire::write_failure(error));
    }
    Ok(path)
}

fn remove_input(path: &Option<PathBuf>) {
    if let Some(path) = path {
        let _ = interrupt::finish_temporary(path, || fs::remove_file(path));
    }
}

/// The environment upstream gives a hook child: the variables of the receive-pack process, with
/// its prefix and git directory as `hooks.rs` sets them.
pub(super) fn child_environment(
    repository: &Repository,
    config: &Config,
    directory: &Path,
    base: &Environment,
) -> Environment {
    let mut environment = base.clone();
    environment.set("GIT_PREFIX", OsString::new());
    let was_searched = base.get("GIT_DIR").is_none();
    if was_searched && directory.starts_with(&repository.git_dir) {
        environment.set("GIT_IMPLICIT_WORK_TREE", "0");
    }
    let has_named_work_tree =
        base.get("GIT_WORK_TREE").is_some() || config.get("core.worktree").is_some();
    let name = repository.setup.git_dir.as_path();
    if !was_searched || has_named_work_tree || repository.is_bare() || name != Path::new(".git") {
        environment.set("GIT_DIR", name);
    }
    environment
}

/// The traditional hook program of an event, as upstream `find_hook` returns it.
pub(super) fn directory_hook(
    repository: &Repository,
    config: &Config,
    directory: &Path,
    event: &str,
    environment: &Environment,
    diag: &mut Diagnostics<'_>,
) -> Result<Option<PathBuf>> {
    let notices = Notices::default();
    let place = Place { repository: Some(repository), directory, prefix: OsString::new() };
    let hooks = Hooks::load(place, config, environment, hooks::advises(config)?, &notices)?;
    let program = hooks.list(OsStr::new(event))?.into_iter().find_map(|hook| match hook.source {
        Source::Directory(path) => Some(path),
        Source::Configured(_) => None,
    });
    let mut sink = wire::Sink {
        out: &mut *diag.out,
        err: &mut *diag.err,
        use_sideband: diag.use_sideband,
    };
    let _ = notices.write_to(&mut sink);
    Ok(program)
}

struct OutputReader {
    receiver: Receiver<Vec<u8>>,
    handle: thread::JoinHandle<io::Result<()>>,
}

fn spawn_output_reader(mut stream: impl io::Read + Send + 'static) -> io::Result<OutputReader> {
    let (sender, receiver) = mpsc::sync_channel(16);
    let handle = thread::Builder::new()
        .name("receive-hook-output".into())
        .spawn(move || -> io::Result<()> {
            let mut buffer = [0u8; 8192];
            loop {
                match stream.read(&mut buffer) {
                    Ok(0) => return Ok(()),
                    Ok(count) => {
                        if sender.send(buffer[..count].to_vec()).is_err() {
                            return Ok(());
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                }
            }
        })?;
    Ok(OutputReader { receiver, handle })
}

/// Whether any enabled hook runs for `event`. Upstream `hook_exists`.
pub(super) fn hook_exists(
    repository: &Repository,
    config: &Config,
    directory: &Path,
    event: &str,
    environment: &Environment,
) -> Result<bool> {
    let notices = Notices::default();
    let place = Place { repository: Some(repository), directory, prefix: OsString::new() };
    let hooks = Hooks::load(place, config, environment, hooks::advises(config)?, &notices)?;
    hooks.exist(OsStr::new(event))
}

/// Runs every hook of `event` with the given arguments and standard input. With sideband, what
/// the hooks print goes over band 2, as upstream redirects their standard error while they run.
#[allow(clippy::too_many_arguments)]
pub(super) fn run_hook(
    repository: &Repository,
    config: &Config,
    directory: &Path,
    event: &str,
    arguments: &[OsString],
    stdin_content: Option<&[u8]>,
    environment: &Environment,
    diag: &mut Diagnostics<'_>,
) -> Result<HookOutcome> {
    let notices = Notices::default();
    let place = Place { repository: Some(repository), directory, prefix: OsString::new() };
    let hooks = Hooks::load(place, config, environment, hooks::advises(config)?, &notices)?;
    let selected: Vec<Hook> = hooks.list(OsStr::new(event))?.into_iter().filter(Hook::is_enabled).collect();
    let mut sink = wire::Sink {
        out: &mut *diag.out,
        err: &mut *diag.err,
        use_sideband: diag.use_sideband,
    };
    if selected.is_empty() {
        let _ = notices.write_to(&mut sink);
        return Ok(HookOutcome { status: 0, invoked: false });
    }
    let use_sideband = diag.use_sideband;
    let stdin_path = match stdin_content {
        Some(content) => Some(write_hook_input(directory, content)?),
        None => None,
    };
    let stdin_file = match &stdin_path {
        Some(path) => match File::open(directory.join(path)) {
            Ok(file) => Some(Rc::new(file)),
            Err(error) => {
                remove_input(&stdin_path);
                let reason = crate::error::errno_text(&error);
                let shown: &Path = path.as_path();
                return Err(Error::Fatal(message([
                    &"could not open '" as _,
                    &shown as _,
                    &"' for reading: " as _,
                    &reason as _,
                ])));
            }
        },
        None => None,
    };
    let child_env = child_environment(repository, config, directory, environment);
    let mut status = 0;
    for hook in selected {
        let _ = notices.write_to(&mut sink);
        let (program, shell) = match &hook.source {
            Source::Configured(hook) => {
                (OsString::from_vec(hook.command.clone().unwrap_or_default()), true)
            }
            Source::Directory(path) => (path.clone().into_os_string(), false),
        };
        let mut child_arguments = vec![program];
        child_arguments.extend_from_slice(arguments);
        let process = ChildProcess {
            shell,
            environment: Cow::Borrowed(&child_env),
            base: Some(directory),
            stdin: Stream::Null,
            stdin_file: stdin_file.clone(),
            stdout_to_stderr: true,
            stderr: if use_sideband { Stream::Pipe } else { Stream::Inherit },
            clean_on_exit: true,
            hook: Some(event),
            ..ChildProcess::new(&child_env, child_arguments)
        };
        let started = process.start(&notices);
        let Ok(mut running) = started else {
            status |= 1;
            let _ = notices.write_to(&mut sink);
            break;
        };
        let reader = if use_sideband {
            match running.stderr.take() {
                Some(stderr) => match spawn_output_reader(stderr) {
                    Ok(reader) => Some(reader),
                    Err(_) => {
                        running.terminate();
                        let _ = running.finish();
                        remove_input(&stdin_path);
                        return Err(Error::fatal("cannot start a thread to read hook output"));
                    }
                },
                None => None,
            }
        } else {
            None
        };
        let mut write_error = None;
        if let Some(reader) = reader {
            while let Ok(chunk) = reader.receiver.recv() {
                if write_error.is_none()
                    && let Err(error) = sink.write_all(&chunk)
                {
                    write_error = Some(wire::write_failure(error));
                    running.terminate();
                }
            }
            match reader.handle.join() {
                Ok(Ok(())) => {}
                Ok(Err(error)) if write_error.is_none() => {
                    write_error = Some(Error::fatal(format!(
                        "cannot read hook output: {}",
                        crate::error::errno_text(&error)
                    )));
                }
                Err(_) if write_error.is_none() => {
                    write_error = Some(Error::fatal("the hook output reader failed"));
                }
                _ => {}
            }
        }
        let code = running.finish();
        status |= code;
        if let Some(error) = write_error {
            remove_input(&stdin_path);
            return Err(error);
        }
    }
    remove_input(&stdin_path);
    let _ = notices.write_to(&mut sink);
    Ok(HookOutcome { status, invoked: true })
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
