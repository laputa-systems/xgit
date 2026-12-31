//! The programs that a repository runs at certain points. Ported from upstream `hook.c`.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::num::NonZeroU32;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use rustix::fs::{Access, access};
use rustix::io::Errno;

use crate::config::{self, Config, Entry};
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::odb::Notices;
use crate::repository::Repository;
use crate::run_command::parallel::{self, Tasks};
use crate::run_command::{ChildProcess, Stream};
use crate::{Error, Result};

mod settings;

use settings::Settings;
pub use settings::{Configured, jobs_from_number};

/// The events of upstream `Documentation/githooks.adoc`.
const EVENTS: &[&str] = &[
    "applypatch-msg",
    "commit-msg",
    "fsmonitor-watchman",
    "p4-changelist",
    "p4-post-changelist",
    "p4-pre-submit",
    "p4-prepare-changelist",
    "post-applypatch",
    "post-checkout",
    "post-commit",
    "post-index-change",
    "post-merge",
    "post-receive",
    "post-rewrite",
    "post-update",
    "pre-applypatch",
    "pre-auto-gc",
    "pre-commit",
    "pre-merge-commit",
    "pre-push",
    "pre-rebase",
    "pre-receive",
    "prepare-commit-msg",
    "proc-receive",
    "push-to-checkout",
    "receive-report",
    "reference-transaction",
    "sendemail-validate",
    "update",
];

/// Whether Git itself has an event of this name.
pub fn is_known(event: &[u8]) -> bool {
    EVENTS.iter().any(|known| known.as_bytes() == event)
}

/// Where hooks are looked for and run.
#[derive(Clone, Debug)]
pub struct Place<'a> {
    /// Without one, only settings define hooks.
    pub repository: Option<&'a Repository>,
    /// Where hooks start and relative paths too: the directory that upstream moves to.
    pub directory: &'a Path,
    /// The directory of the user from there, with a slash at the end unless it is empty.
    pub prefix: OsString,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Configured(Configured),
    /// The program in the hook directory, by the name that upstream runs it under.
    Directory(PathBuf),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hook {
    pub source: Source,
    /// Whether `hook.<event>.enabled=false` turns off all hooks of the event.
    pub is_event_disabled: bool,
}

impl Hook {
    /// Whether the hook runs when the event happens.
    pub fn is_enabled(&self) -> bool {
        !self.is_event_disabled && !self.configured().is_some_and(|hook| hook.is_disabled)
    }

    fn configured(&self) -> Option<&Configured> {
        match &self.source {
            Source::Configured(hook) => Some(hook),
            Source::Directory(_) => None,
        }
    }
}

/// How to run the hooks of an event. Upstream `struct run_hooks_opt`.
#[derive(Clone, Copy, Debug, Default)]
pub struct RunOptions<'a> {
    pub arguments: &'a [OsString],
    /// A file that every hook gets as its standard input, from [`Place::directory`].
    pub stdin: Option<&'a Path>,
    /// How many hooks may run at a time, whatever settings say. Otherwise settings decide.
    pub jobs: Option<NonZeroU32>,
    /// Whether it is an error if there is no hook.
    pub is_required: bool,
}

/// [`RunOptions::jobs`] for callers whose hooks must run one at a time, whatever settings say.
/// Upstream `RUN_HOOKS_OPT_INIT_FORCE_SERIAL`.
pub const FORCE_SERIAL: Option<NonZeroU32> = Some(NonZeroU32::MIN);

/// The hooks of a repository.
#[derive(Debug)]
pub struct Hooks<'a> {
    place: Place<'a>,
    config: &'a Config,
    environment: &'a Environment,
    notices: &'a Notices,
    settings: Settings,
    /// `advice.ignoredHook`.
    advises: bool,
    /// Events for which advice was given.
    advised: RefCell<BTreeSet<Vec<u8>>>,
}

impl<'a> Hooks<'a> {
    /// `config` holds all settings in effect. `advises` is `advice.ignoredHook`, see [`advises`].
    ///
    /// # Errors
    ///
    /// Those upstream reports for wrong `hook.*` settings, also of other events.
    pub fn load(
        place: Place<'a>,
        config: &'a Config,
        environment: &'a Environment,
        advises: bool,
        notices: &'a Notices,
    ) -> Result<Self> {
        let settings = Settings::read(config, notices)?;
        Ok(Self { place, config, environment, notices, settings, advises, advised: RefCell::default() })
    }

    /// All hooks for the event in the order they run, with those that are disabled. Upstream
    /// `list_hooks`.
    pub fn list(&self, event: &OsStr) -> Result<Vec<Hook>> {
        let is_event_disabled = self.settings.disabled_events.contains(event.as_bytes());
        let configured = self.settings.hooks(event).iter().cloned();
        let program = self.find(event)?;
        let sources = configured.map(Source::Configured).chain(program.map(Source::Directory));
        Ok(sources.map(|source| Hook { source, is_event_disabled }).collect())
    }

    /// Whether anything runs when the event happens. Upstream `hook_exists`.
    pub fn exist(&self, event: &OsStr) -> Result<bool> {
        Ok(self.list(event)?.iter().any(Hook::is_enabled))
    }

    /// The program in the hook directory. Upstream `find_hook`.
    fn find(&self, event: &OsStr) -> Result<Option<PathBuf>> {
        let Some(repository) = self.place.repository else { return Ok(None) };
        let path = self.path(repository, event)?;
        match access(self.place.directory.join(&path), Access::EXEC_OK) {
            Ok(()) => return Ok(Some(path)),
            Err(Errno::ACCESS) if self.advises && self.environment.flag("GIT_ADVICE", true)? => {}
            Err(_) => return Ok(None),
        }
        if self.advised.borrow_mut().insert(event.as_bytes().to_vec()) {
            self.notices.hint(message([
                &"The '" as _,
                &path.as_path() as _,
                &"' hook was ignored because it's not set as executable.\n\
                  You can disable this warning with `git config set advice.ignoredHook false`." as _,
            ]));
        }
        Ok(None)
    }

    /// The path as upstream spells it, which hooks see as their name.
    fn path(&self, repository: &Repository, event: &OsStr) -> Result<PathBuf> {
        let configured = self.config.get("core.hookspath").map(|entry| entry.path(self.environment)).transpose()?;
        let mut path = match configured.flatten() {
            Some(directory) => directory.into_os_string().into_vec(),
            None => repository.setup.common_dir.join("hooks").into_os_string().into_vec(),
        };
        path.push(b'/');
        path.extend_from_slice(event.as_bytes());
        if let Some(rest) = path.strip_prefix(b"./") {
            let slashes = rest.iter().take_while(|&&byte| byte == b'/').count();
            path = rest[slashes..].to_vec();
        }
        Ok(OsString::from_vec(path).into())
    }

    /// Runs the hooks of the event and returns all their exit statuses joined by a bitwise or.
    /// What they print goes to standard error unless the options keep the streams apart. Notices
    /// are written there too, as soon as they arise. The caller must have flushed its standard
    /// output. Upstream `run_hooks_opt`.
    pub fn run(&self, event: &OsStr, options: &RunOptions<'_>) -> Result<i32> {
        self.run_inner(event, options, None, true)
    }

    /// Runs the hooks as [`Hooks::run`] does, keeping what they print to standard output apart
    /// from standard error unless parallel execution merges the two. Upstream `run_pre_push_hook`
    /// clears `stdout_to_stderr`.
    pub(crate) fn run_keeping_streams_apart(&self, event: &OsStr, options: &RunOptions<'_>) -> Result<i32> {
        self.run_inner(event, options, None, false)
    }

    /// Runs the hooks as [`Hooks::run`] does, with `stdin_content` fed to each hook instead of a
    /// file from [`RunOptions::stdin`]. Upstream `feed_pipe`.
    pub(crate) fn run_with_input(
        &self,
        event: &OsStr,
        options: &RunOptions<'_>,
        stdin_content: Option<&[u8]>,
    ) -> Result<i32> {
        self.run_inner(event, options, stdin_content, true)
    }

    fn run_inner(
        &self,
        event: &OsStr,
        options: &RunOptions<'_>,
        stdin_content: Option<&[u8]>,
        stdout_to_stderr: bool,
    ) -> Result<i32> {
        let hooks = self.list(event)?;
        let jobs = self.jobs(event, options, &hooks)?;
        if hooks.is_empty() {
            if options.is_required {
                return Err(Error::failed(message([&"cannot find a hook named " as _, &event as _])));
            }
            return Ok(0);
        }
        let temporary;
        let stdin: Option<&Path> = match (options.stdin, stdin_content) {
            (Some(path), None) => {
                temporary = None;
                Some(path)
            }
            (None, Some(content)) if !content.is_empty() => {
                temporary = Some(self.write_stdin(content)?);
                temporary.as_deref()
            }
            (None, Some(_)) | (None, None) => {
                temporary = None;
                None
            }
            (Some(_), Some(_)) => {
                return Err(Error::fatal("BUG: stdin path and stdin content are mutually exclusive"));
            }
        };
        let options = RunOptions { stdin, ..*options };
        let name = event.to_string_lossy();
        let group = parallel::Options {
            category: "hook",
            label: &name,
            processes: jobs,
            ungroup: jobs == NonZeroU32::MIN,
        };
        let environment = self.child_environment();
        let mut tasks = Event {
            name: &name,
            hooks: hooks.iter(),
            directory: self.place.directory,
            environment: &environment,
            options: &options,
            stdout_to_stderr: stdout_to_stderr || jobs > NonZeroU32::MIN,
            status: 0,
        };
        let result = parallel::run(&group, &mut tasks, self.notices);
        if let Some(path) = &temporary {
            let _ = crate::interrupt::finish_temporary(path, || std::fs::remove_file(path));
        }
        result?;
        Ok(tasks.status)
    }

    /// Writes hook input to a private file that every hook opens as its standard input.
    fn write_stdin(&self, content: &[u8]) -> Result<PathBuf> {
        let base = self
            .place
            .repository
            .map_or(self.place.directory, |repository| repository.git_dir.as_path());
        let base = std::path::absolute(base).unwrap_or_else(|_| base.to_path_buf());
        let path = base.join(format!(".hook-stdin-{}", crate::tempfile::random_suffix()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true).mode(0o600);
        let mut file = crate::interrupt::create_temporary(&path, || options.open(&path))
            .map_err(|error| Error::io("could not create temporary file", &path, &error))?;
        let written = file.write_all(content).and_then(|()| file.flush());
        if let Err(error) = written {
            drop(file);
            let _ = crate::interrupt::finish_temporary(&path, || std::fs::remove_file(&path));
            return Err(Error::io("could not write temporary file", &path, &error));
        }
        Ok(path)
    }

    /// Upstream exports these when it sets up the repository. An ordinary `.git` that was found
    /// by searching is not named.
    fn child_environment(&self) -> Environment {
        let mut environment = self.environment.clone();
        environment.set("GIT_PREFIX", &self.place.prefix);
        let Some(repository) = self.place.repository else { return environment };
        let was_searched = self.environment.get("GIT_DIR").is_none();
        if was_searched && self.place.directory.join(&self.place.prefix).starts_with(&repository.git_dir) {
            environment.set("GIT_IMPLICIT_WORK_TREE", "0");
        }
        let has_named_work_tree =
            self.environment.get("GIT_WORK_TREE").is_some() || self.config.get("core.worktree").is_some();
        let name = repository.setup.git_dir.as_path();
        if !was_searched || has_named_work_tree || repository.is_bare() || name != Path::new(".git") {
            environment.set("GIT_DIR", name);
        }
        environment
    }

    /// How many hooks may run at a time. Upstream `get_hook_jobs`.
    fn jobs(&self, event: &OsStr, options: &RunOptions<'_>, hooks: &[Hook]) -> Result<NonZeroU32> {
        let serial_only = || hooks.iter().filter_map(Hook::configured).filter(|hook| !hook.is_parallel);
        let jobs = match options.jobs {
            Some(jobs) => jobs,
            None => {
                let configured = self.configured_jobs(event)?;
                if serial_only().next().is_some() { NonZeroU32::MIN } else { configured }
            }
        };
        if jobs > NonZeroU32::MIN {
            for hook in serial_only() {
                self.notices.warning(message([
                    &"hook '" as _,
                    &hook.name as _,
                    &"' is not marked as parallel=true, running in parallel anyway due to -j" as _,
                    &jobs.to_string() as _,
                ]));
            }
        }
        Ok(jobs)
    }

    fn configured_jobs(&self, event: &OsStr) -> Result<NonZeroU32> {
        if self.place.repository.is_some() {
            let of_event = self.settings.event_jobs.get(event.as_bytes()).copied();
            return Ok(of_event.or(self.settings.jobs).unwrap_or(NonZeroU32::MIN));
        }
        let of_event = message([&"hook." as _, &event as _, &".jobs" as _]);
        let mut jobs = NonZeroU32::MIN;
        for key in [b"hook.jobs", of_event.as_slice()] {
            jobs = self.last_jobs(key)?.unwrap_or(jobs);
        }
        Ok(jobs)
    }

    /// Outside a repository upstream reads the last setting once more, and a value that is not a
    /// number is fatal. Upstream `resolve_hook_config_jobs`.
    fn last_jobs(&self, key: &[u8]) -> Result<Option<NonZeroU32>> {
        let canonical = match config::canonical_key(key) {
            Ok(canonical) => canonical,
            Err(Error::Failed { message, .. }) => {
                self.notices.error(message);
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let Some(entry) = self.config.entries().iter().rev().find(|entry| entry.key == canonical) else {
            return Ok(None);
        };
        // A name without a value reads like an empty number here.
        let value = Some(entry.value.clone().unwrap_or_default());
        let number = Entry { value, ..entry.clone() }.small_integer()?;
        let jobs = i32::try_from(number).ok().and_then(jobs_from_number);
        if jobs.is_none() {
            let value = number.to_string();
            let expected = " must be a positive integer or -1, ignoring: ";
            self.notices.warning(message([&key as _, &expected as _, &value as _]));
        }
        Ok(jobs)
    }
}

/// The hooks that `git hook list` shows outside a repository: upstream then knows only the system
/// and global settings and does not look at `hook.<event>.enabled`.
pub fn list_without_repository(environment: &Environment, event: &OsStr, notices: &Notices) -> Result<Vec<Hook>> {
    let settings = Settings::read(&Config::load_very_early(environment), notices)?;
    let sources = settings.hooks(event).iter().cloned().map(Source::Configured);
    Ok(sources.map(|source| Hook { source, is_event_disabled: false }).collect())
}

/// The setting `advice.ignoredHook` as commands see it that read the default settings. Others
/// always give the advice.
pub fn advises(config: &Config) -> Result<bool> {
    let mut advises = true;
    for entry in config.get_all("advice.ignoredhook") {
        advises = entry.flag()?;
    }
    Ok(advises)
}

/// The hooks of one event while they run.
struct Event<'a> {
    name: &'a str,
    hooks: std::slice::Iter<'a, Hook>,
    directory: &'a Path,
    environment: &'a Environment,
    options: &'a RunOptions<'a>,
    stdout_to_stderr: bool,
    status: i32,
}

impl Tasks for Event<'_> {
    /// Upstream `pick_next_hook`.
    fn next(&mut self) -> Result<Option<ChildProcess<'_>>> {
        let Some(hook) = self.hooks.by_ref().find(|hook| hook.is_enabled()) else { return Ok(None) };
        let (program, shell) = match &hook.source {
            Source::Configured(hook) => (OsString::from_vec(hook.command.clone().unwrap_or_default()), true),
            Source::Directory(path) => (path.clone().into_os_string(), false),
        };
        let open = |path: &Path| {
            File::open(self.directory.join(path)).map(Rc::new).map_err(|error| {
                let reason = errno_text(&error);
                Error::Fatal(message([
                    &"could not open '" as _,
                    &path as _,
                    &"' for reading: " as _,
                    &reason as _,
                ]))
            })
        };
        let stdin_file = self.options.stdin.map(open).transpose()?;
        let mut arguments = vec![program];
        arguments.extend_from_slice(self.options.arguments);
        Ok(Some(ChildProcess {
            shell,
            environment: Cow::Borrowed(self.environment),
            base: Some(self.directory),
            stdin: Stream::Null,
            stdin_file,
            stdout_to_stderr: self.stdout_to_stderr,
            hook: Some(self.name),
            ..ChildProcess::new(self.environment, arguments)
        }))
    }

    fn start_failed(&mut self) {
        self.status |= 1;
    }

    fn finished(&mut self, status: i32) {
        self.status |= status;
    }
}

/// Fails if something would run when the event `name` happens, or if settings of hooks are wrong,
/// for a caller that cannot run hooks yet: what they do or forbid must not be skipped. Warnings
/// about hooks are left for the caller that will run them.
pub fn refuse(repository: &Repository, environment: &Environment, name: &str) -> Result<()> {
    let notices = Notices::default();
    // Some commands move to the worktree and others stay, and a relative directory follows.
    let directories = [Some(repository.setup.directory.as_path()), repository.work_tree.as_deref()];
    for directory in directories.into_iter().flatten() {
        let place = Place { repository: Some(repository), directory, prefix: OsString::new() };
        let config = &repository.config;
        let hooks = Hooks::load(place, config, environment, false, &notices).map_err(|error| match error {
            Error::Fatal(reason) | Error::Failed { message: reason, .. } => {
                Error::Unsupported(message([&"wrong settings of hooks: " as _, &reason as _]))
            }
            error => error,
        })?;
        if hooks.exist(OsStr::new(name))? {
            return Err(Error::Unsupported(message([&"running the hook " as _, &name as _])));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
