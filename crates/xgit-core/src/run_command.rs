//! Starting other programs, exchanging data with them and waiting for them.
//!
//! Ported from upstream `run-command.c`.

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::rc::Rc;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;

use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process, waitid};

use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::odb::{Notice, Notices};
use crate::trace2;

pub mod parallel;

/// Upstream `SHELL_PATH`.
const SHELL: &str = "/bin/sh";
const SHELL_SYNTAX: &[u8] = b"|&;<>()$`\\\"' \t\n*?[#~=%";

/// The `git` multicall binary this process belongs to.
///
/// `std::env::current_exe` can name a symlink such as `bin/git-receive-pack`, which the
/// dispatcher treats as that dashed command. Resolving the symlink and mapping the install
/// directories back to the prefix keeps re-executed subcommands on the multicall binary.
///
/// # Errors
///
/// Returns an error when the path of the current executable cannot be read.
pub fn git_executable() -> io::Result<PathBuf> {
    Ok(git_binary(std::env::current_exe()?))
}

fn git_binary(exe: PathBuf) -> PathBuf {
    let exe = fs::canonicalize(&exe).unwrap_or(exe);
    let directory = exe.parent().unwrap_or_else(|| Path::new("/"));
    let prefix = ["libexec/git-core", "bin"].iter().find(|suffix| directory.ends_with(suffix)).map_or(
        directory,
        |suffix| {
            directory.ancestors().nth(Path::new(suffix).components().count()).unwrap_or(directory)
        },
    );
    let installed = prefix.join("bin/git");
    if installed.is_file() {
        return installed;
    }
    let sibling = directory.join("git");
    if sibling.is_file() {
        return sibling;
    }
    exe
}

/// The children a signal must end along with this process.
static CHILDREN: Mutex<Vec<Pid>> = Mutex::new(Vec::new());

fn children() -> MutexGuard<'static, Vec<Pid>> {
    CHILDREN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// For the signal owner, just before the process dies: sends the signal on to every child started
/// with `clean_on_exit`, and lets no other thread start or finish such a child afterwards.
pub fn kill_children(signal: i32) {
    let children = children();
    if let Some(signal) = Signal::from_named_raw(signal) {
        for &child in children.iter() {
            let _ = kill_process(child, signal);
        }
    }
    std::mem::forget(children);
}

/// What a child has as one of its standard streams.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Stream {
    /// The one of this process.
    #[default]
    Inherit,
    /// `/dev/null`.
    Null,
    /// A pipe, whose other end [`Running`] holds.
    Pipe,
}

impl From<Stream> for Stdio {
    fn from(stream: Stream) -> Self {
        match stream {
            Stream::Inherit => Self::inherit(),
            Stream::Null => Self::null(),
            Stream::Pipe => Self::piped(),
        }
    }
}

/// A program to run. Upstream `struct child_process`.
#[derive(Clone, Debug)]
pub struct ChildProcess<'a> {
    /// The program and its arguments. A name without a slash is looked up in `PATH`.
    pub arguments: Vec<OsString>,
    /// What `argv[0]` the child sees, when it is not the program path. Upstream runs the local
    /// receive-pack command through the shell as written, so its command line starts with `git`
    /// or `git-receive-pack`, while xgit executes its own binary.
    pub arg0: Option<OsString>,
    /// Whether the program is a shell command, to which the shell appends the arguments. The shell
    /// is left out if the command is a single plain word.
    pub shell: bool,
    /// All that the child gets. Use [`Cow::to_mut`] for changes that only the child sees.
    pub environment: Cow<'a, Environment>,
    /// The directory that counts as the current one, if this process is in another. Upstream moves
    /// to the root of the worktree at the start and xgit not always. Traces do not mention it.
    pub base: Option<&'a Path>,
    /// Where the child starts, from `base`.
    pub directory: Option<&'a Path>,
    pub stdin: Stream,
    /// An open file that the child reads instead of `stdin`.
    pub stdin_file: Option<Rc<File>>,
    pub stdout: Stream,
    /// Whether standard output goes where standard error goes, whatever `stdout` says.
    pub stdout_to_stderr: bool,
    pub stderr: Stream,
    /// Whether a signal that ends this process also goes to the child.
    pub clean_on_exit: bool,
    /// Whether a missing program is reported as an error, as `git-<name>` probing is not.
    pub silent_exec_failure: bool,
    /// What traces call the purpose of the child, such as `editor`.
    pub class: Option<&'a str>,
    /// The hook that the child runs, for traces.
    pub hook: Option<&'a str>,
}

impl<'a> ChildProcess<'a> {
    pub fn new(environment: &'a Environment, arguments: Vec<OsString>) -> Self {
        Self {
            arguments,
            arg0: None,
            shell: false,
            environment: Cow::Borrowed(environment),
            base: None,
            directory: None,
            stdin: Stream::default(),
            stdin_file: None,
            stdout: Stream::default(),
            stdout_to_stderr: false,
            stderr: Stream::default(),
            clean_on_exit: false,
            silent_exec_failure: false,
            class: None,
            hook: None,
        }
    }

    /// Starts the program. Failure is reported in `notices` as upstream `start_command` does; the
    /// caller adds what the program was for. `notices` also gets what [`Running::finish`] reports.
    ///
    /// # Errors
    ///
    /// Why there is no child: the program is missing or cannot be executed.
    pub fn start(&self, notices: &Notices) -> io::Result<Running> {
        let trace = trace2::child_start(&trace2::ChildCommand {
            class: self.class,
            hook: self.hook,
            directory: self.directory,
            git: false,
            shell: self.shell,
            arguments: &self.arguments,
        });
        self.trace_run_command();
        let name = self.arguments.first().map_or_else(Vec::new, |name| name.as_bytes().to_vec());
        let silent = |error: &io::Error| {
            self.silent_exec_failure && error.raw_os_error() == Some(libc::ENOENT)
        };
        let started = self.program().inspect_err(|error| {
            if !silent(error) {
                notices.error(message([&"cannot run " as _, &name as _, &": " as _, &errno_text(error) as _]));
            }
        });
        let started = started.and_then(|words| {
            trace_argv(b"trace: start_command:", &words);
            self.spawn(&words).inspect_err(|error| {
                if !silent(error) {
                    notices.push(self.spawn_failure(&name, error));
                }
            })
        });
        let mut child = match started {
            Ok(child) => child,
            Err(error) => {
                trace.exit(None, -1);
                return Err(error);
            }
        };
        Ok(Running {
            stdin: child.stdin.take(),
            stdout: child.stdout.take(),
            stderr: child.stderr.take(),
            child,
            name,
            is_finished: false,
            notices: notices.clone(),
            trace,
        })
    }

    /// Runs the program to its end and returns its exit status, or -1 if it did not start. Upstream
    /// `run_command`. Do not use it with a [`Stream::Pipe`], which nobody would read or write.
    pub fn run(&self, notices: &Notices) -> i32 {
        self.start(notices).map_or(-1, Running::finish)
    }

    /// Upstream `trace_run_command`: the words before the shell or the path are prepared.
    fn trace_run_command(&self) {
        if !crate::trace::TRACE.want() {
            return;
        }
        let mut line = b"trace: run_command:".to_vec();
        if let Some(directory) = self.directory {
            line.extend_from_slice(b" cd ");
            crate::quote::shell_if_needed(directory.as_os_str().as_bytes(), &mut line);
            line.push(b';');
        }
        for argument in &self.arguments {
            line.push(b' ');
            crate::quote::shell_if_needed(argument.as_bytes(), &mut line);
        }
        crate::trace::TRACE.printf(&line);
    }

    /// The words to execute, the first being the path of a file. Upstream `prepare_cmd`.
    fn program(&self) -> io::Result<Vec<OsString>> {
        let mut words = self.shell_words();
        let missing = || io::Error::from_raw_os_error(libc::ENOENT);
        let program = words.first_mut().ok_or_else(missing)?;
        if !program.as_bytes().contains(&b'/') {
            *program = self.locate(program).ok_or_else(missing)?.into_os_string();
        }
        Ok(words)
    }

    /// Upstream `prepare_shell_cmd`.
    fn shell_words(&self) -> Vec<OsString> {
        let Some(command) = self.arguments.first().filter(|_| self.shell) else { return self.arguments.clone() };
        if !command.as_bytes().iter().any(|byte| SHELL_SYNTAX.contains(byte)) {
            return self.arguments.clone();
        }
        let mut script = command.clone();
        if self.arguments.len() > 1 {
            script.push(" \"$@\"");
        }
        [SHELL.into(), "-c".into(), script].into_iter().chain(self.arguments.iter().cloned()).collect()
    }

    /// Upstream `locate_in_PATH`.
    fn locate(&self, name: &OsStr) -> Option<PathBuf> {
        let path = self.environment.get("PATH").filter(|path| !path.is_empty())?;
        let directories = path.as_bytes().split(|&byte| byte == b':');
        directories
            .map(|directory| if directory.is_empty() { b"." } else { directory })
            .map(|directory| Path::new(OsStr::from_bytes(directory)).join(name))
            .find(|file| is_executable(&self.base.unwrap_or(Path::new("")).join(file)))
    }

    /// A file that the system does not recognize as a program is run by the shell.
    fn spawn(&self, words: &[OsString]) -> io::Result<Child> {
        let started = self.spawn_words(words);
        match started {
            Err(error) if error.raw_os_error() == Some(libc::ENOEXEC) => {
                self.spawn_words(&[&[SHELL.into()], words].concat())
            }
            started => started,
        }
    }

    fn spawn_words(&self, words: &[OsString]) -> io::Result<Child> {
        let (program, arguments) = words.split_first().ok_or(io::ErrorKind::InvalidInput)?;
        let mut command = self.environment.command(program);
        if let Some(arg0) = &self.arg0 {
            use std::os::unix::process::CommandExt as _;
            command.arg0(arg0);
        }
        command.args(arguments).stdin(self.stdin).stdout(self.stdout).stderr(self.stderr);
        if let Some(file) = &self.stdin_file {
            command.stdin(file.try_clone()?);
        }
        let mut merged = None;
        if self.stdout_to_stderr {
            match self.stderr {
                Stream::Inherit => command.stdout(io::stderr()),
                Stream::Null => command.stdout(Stream::Null),
                Stream::Pipe => {
                    let (reader, writer) = io::pipe()?;
                    merged = Some(reader);
                    command.stdout(writer.try_clone()?).stderr(writer)
                }
            };
        }
        if let Some(directory) = self.start_directory() {
            command.current_dir(directory);
        }
        let mut child = if self.clean_on_exit { spawn_registered(&mut command)? } else { command.spawn()? };
        if let Some(reader) = merged {
            child.stderr = Some(OwnedFd::from(reader).into());
        }
        Ok(child)
    }

    fn start_directory(&self) -> Option<PathBuf> {
        match (self.base, self.directory) {
            (Some(base), directory) => Some(base.join(directory.unwrap_or(Path::new("")))),
            (None, directory) => directory.map(Path::to_owned),
        }
    }

    /// Upstream `child_err_spew`, which reports as `die` does.
    fn spawn_failure(&self, name: &[u8], error: &io::Error) -> Notice {
        let reason = errno_text(error);
        let directory = self.directory.filter(|_| self.start_directory().is_some_and(|path| !path.is_dir()));
        Notice::Plain(match directory {
            Some(directory) => message([
                &"fatal: exec '" as _,
                &name as _,
                &"': cd to '" as _,
                &directory as _,
                &"' failed: " as _,
                &reason as _,
            ]),
            None => message([&"fatal: cannot exec '" as _, &name as _, &"': " as _, &reason as _]),
        })
    }
}

/// Starts and records the child as one step, so no signal falls between them.
fn spawn_registered(command: &mut Command) -> io::Result<Child> {
    let mut children = children();
    let child = command.spawn()?;
    children.push(Pid::from_child(&child));
    Ok(child)
}

/// Upstream `trace_argv_printf`: `prefix` then the words, quoted as upstream
/// `sq_quote_argv_pretty` does, written when `GIT_TRACE` names a destination.
pub fn trace_argv(prefix: &[u8], arguments: &[OsString]) {
    if !crate::trace::TRACE.want() {
        return;
    }
    let mut line = prefix.to_vec();
    for argument in arguments {
        line.push(b' ');
        crate::quote::shell_if_needed(argument.as_bytes(), &mut line);
    }
    crate::trace::TRACE.printf(&line);
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o100 != 0)
}

/// A child that was started. Dropping it closes the pipes and waits for the child to end.
#[derive(Debug)]
pub struct Running {
    /// The pipes, until the caller takes them.
    pub stdin: Option<ChildStdin>,
    pub stdout: Option<ChildStdout>,
    pub stderr: Option<ChildStderr>,
    child: Child,
    name: Vec<u8>,
    is_finished: bool,
    notices: Notices,
    trace: trace2::Child,
}

/// What came of [`Running::exchange`].
#[derive(Debug)]
pub struct Exchange {
    /// All that the child wrote, or what was read before an error.
    pub output: Vec<u8>,
    pub read: io::Result<()>,
    /// Success also if the child stopped reading before the end of the input.
    pub write: io::Result<()>,
}

impl Running {
    /// Feeds `input` to the child while reading what it writes, so that neither side waits for the
    /// other, and closes both pipes.
    pub fn exchange(&mut self, input: &[u8]) -> Exchange {
        let stdin = self.stdin.take();
        let stdout = self.stdout.take();
        let feed = move || match stdin.map_or(Ok(()), |mut stdin| stdin.write_all(input)) {
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
            result => result,
        };
        let mut output = Vec::new();
        thread::scope(|scope| {
            let writer = thread::Builder::new().spawn_scoped(scope, feed);
            let read = stdout.map_or(Ok(0), |mut stdout| stdout.read_to_end(&mut output)).map(|_| ());
            let failed = || Err(io::Error::other("the writing thread failed"));
            let write = writer.and_then(|writer| writer.join().unwrap_or_else(|_| failed()));
            Exchange { output: std::mem::take(&mut output), read, write }
        })
    }

    /// Asks the child to end. It still has to be waited for.
    pub fn terminate(&self) {
        let _ = kill_process(Pid::from_child(&self.child), Signal::TERM);
    }

    /// Closes the pipes that are left, waits, and returns the exit status as a shell reports it:
    /// 128 plus the signal that killed the child. Such a signal is reported unless users send it
    /// themselves. -1 if waiting failed. Upstream `finish_command`.
    pub fn finish(mut self) -> i32 {
        self.wait()
    }

    fn wait(&mut self) -> i32 {
        self.is_finished = true;
        (self.stdin, self.stdout, self.stderr) = (None, None, None);
        let pid = Pid::from_child(&self.child);
        // Until the child is reaped its id cannot belong to another process, so a signal that
        // arrives now is sent to the right one.
        while waitid(WaitId::Pid(pid), WaitIdOptions::EXITED | WaitIdOptions::NOWAIT)
            .is_err_and(|error| error == rustix::io::Errno::INTR)
        {}
        let status = {
            let mut children = children();
            children.retain(|&child| child != pid);
            self.child.wait()
        };
        let code = match status {
            Ok(status) => status.code().unwrap_or_else(|| self.killed(status.signal().unwrap_or_default())),
            Err(error) => {
                let reason = errno_text(&error);
                let text = message([&"waitpid for " as _, &self.name as _, &" failed: " as _, &reason as _]);
                self.notices.error(text);
                -1
            }
        };
        self.trace.exit(Some(self.child.id()), code);
        code
    }

    fn killed(&self, signal: i32) -> i32 {
        if ![libc::SIGINT, libc::SIGQUIT, libc::SIGPIPE].contains(&signal) {
            self.notices.error(message([&self.name as _, &format!(" died of signal {signal}") as _]));
        }
        128 + signal
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if !self.is_finished {
            self.wait();
        }
    }
}

#[cfg(test)]
mod tests;
