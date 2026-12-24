//! Structured traces of what a command does: `GIT_TRACE2`, `GIT_TRACE2_PERF` and
//! `GIT_TRACE2_EVENT`, or `trace2.*` in the system and global configuration.
//!
//! `main` calls [`start`] and [`finish`]; everything between may call the other functions, on
//! any thread. They do nothing when no target is enabled, and a trace that cannot be written
//! never changes what the command prints or returns.
//!
//! Ported from upstream `trace2.c` and `trace2/`.

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::panic::Location;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Instant;

use crate::config::{Config, Scope, parse_bool};
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::repository::Repository;
use crate::{quote, wildmatch};

mod destination;
mod event;
pub mod json;
mod normal;
mod perf;
mod session_id;
mod settings;
#[cfg(test)]
mod tests;
mod thread;

use destination::Destination;
use session_id::SessionId;
use settings::{Setting, Settings};
pub use thread::{Counter, Timer};
use thread::{Thread, Totals};

const PARENT_SID: &str = "GIT_TRACE2_PARENT_SID";
const PARENT_NAME: &str = "GIT_TRACE2_PARENT_NAME";

static SESSION: OnceLock<Session> = OnceLock::new();
static SESSION_ID: OnceLock<SessionId> = OnceLock::new();

/// Opens the targets and reports the version and the command line. `arguments` includes the
/// program name. Children find this process as their parent through `environment`.
#[track_caller]
pub fn start(environment: &mut Environment, arguments: &[OsString]) {
    if SESSION.get().is_some() {
        return;
    }
    let clock = Instant::now();
    let settings = Settings::load(environment);
    if !settings.any_target() {
        return;
    }
    let id = SESSION_ID.get_or_init(|| SessionId::new(environment.get(PARENT_SID)));
    let Some(session) = Session::open(environment, &settings, id.clone(), clock) else { return };
    environment.set(PARENT_SID, OsStr::from_bytes(&id.text));
    let session = SESSION.get_or_init(|| session);
    session.begin(Location::caller(), arguments);
}

/// Whether any target is active, for callers that must do work to describe an event.
pub fn enabled() -> bool {
    session().is_some()
}

fn session() -> Option<&'static Session> {
    SESSION.get().filter(|session| session.active.load(Ordering::Relaxed))
}

/// The id that protocol capabilities advertise. It exists with or without a target.
pub fn session_id(environment: &mut Environment) -> Vec<u8> {
    let id = SESSION_ID.get_or_init(|| SessionId::new(environment.get(PARENT_SID)));
    environment.set(PARENT_SID, OsStr::from_bytes(&id.text));
    id.text.clone()
}

/// Reports the exit status and the totals of timers and counters, then closes every target.
#[track_caller]
pub fn finish(status: u8) {
    if let Some(session) = session() {
        session.finish(Location::caller(), status);
    }
}

/// Reports the signal that is about to end the process. Upstream does so for `SIGPIPE` only.
#[track_caller]
pub fn signal(number: i32) {
    if let Some(session) = session() {
        session.emit(Location::caller(), &Event::Signal { elapsed: session.now(), number });
    }
}

/// Reports a message the user sees as `fatal:`, `error:` or `warning:`. `format` is the text
/// without its variable parts, by which readers group messages; leave it out if it is unknown.
#[track_caller]
pub fn error(message: &[u8], format: Option<&str>) {
    if let Some(session) = session() {
        session.emit(Location::caller(), &Event::Error { message, format });
    }
}

/// Reports the command, below the names that parent processes put into `environment`, and adds
/// it there for children. Call [`parameters`] next.
#[track_caller]
pub fn command_name(environment: &mut Environment, name: &[u8]) {
    if let Some(session) = session() {
        session.command_name(Location::caller(), environment, name);
    }
}

/// Reports the settings and environment variables that the user asked to see, once per process.
/// `config` is called only if some setting was asked for.
#[track_caller]
pub fn parameters(environment: &Environment, config: impl FnOnce() -> Option<Config>) {
    if let Some(session) = session() {
        session.parameters(Location::caller(), environment, config);
    }
}

/// Reports a setting the command has just written, if the user asked to see it.
#[track_caller]
pub fn setting_written(key: &[u8], value: Option<&[u8]>) {
    if let Some(session) = session()
        && session.wants_setting(key)
    {
        session.parameter(Location::caller(), None, key, value);
    }
}

/// One value that influences the command. `scope` is `None` where upstream says `unknown`.
#[track_caller]
pub fn parameter(scope: Option<Scope>, name: &[u8], value: Option<&[u8]>) {
    if let Some(session) = session() {
        session.parameter(Location::caller(), scope, name, value);
    }
}

/// The path of the running executable.
#[track_caller]
pub fn command_path(path: &Path) {
    if let Some(session) = session() {
        session.emit(Location::caller(), &Event::CommandPath(path.as_os_str().as_bytes()));
    }
}

/// The names of the parent process, its parent and so on.
#[track_caller]
pub fn command_ancestry(names: &[&[u8]]) {
    if let Some(session) = session() {
        let names: Words<'_> = names.iter().map(|&name| Cow::Borrowed(name)).collect();
        session.emit(Location::caller(), &Event::CommandAncestry(&names));
    }
}

/// The variant of a command that does different things, such as `branch` or `path` for checkout.
#[track_caller]
pub fn command_mode(mode: &[u8]) {
    if let Some(session) = session() {
        session.emit(Location::caller(), &Event::CommandMode(mode));
    }
}

/// An alias and the words that replace it.
#[track_caller]
pub fn alias(name: &[u8], arguments: &[OsString]) {
    if let Some(session) = session() {
        let words: Words<'_> = arguments.iter().map(|word| Cow::Borrowed(word.as_bytes())).collect();
        session.emit(Location::caller(), &Event::Alias { name, arguments: &words });
    }
}

/// A child process as its trace describes it.
#[derive(Clone, Copy, Debug, Default)]
pub struct ChildCommand<'a> {
    /// What the child is for, such as `editor` or `pager`.
    pub class: Option<&'a str>,
    /// The hook the child runs; it takes the place of `class`.
    pub hook: Option<&'a str>,
    /// The directory the child starts in, if not the current one.
    pub directory: Option<&'a Path>,
    /// Whether the child is `git` with `arguments`, which then do not repeat that word.
    pub git: bool,
    pub shell: bool,
    pub arguments: &'a [OsString],
}

/// A child whose start was reported.
#[derive(Clone, Copy, Debug)]
#[must_use = "every started child must report how it ended"]
pub struct Child {
    id: u32,
    /// `None` when tracing was off at the start.
    started: Option<u64>,
}

/// Call before the child is spawned, also if that may fail.
#[track_caller]
pub fn child_start(command: &ChildCommand<'_>) -> Child {
    match session() {
        Some(session) => session.child_start(Location::caller(), command),
        None => Child { id: 0, started: None },
    }
}

impl Child {
    /// `code` is the exit status, 128 plus the signal, or -1; `pid` is `None` if the child
    /// never ran.
    #[track_caller]
    pub fn exit(self, pid: Option<u32>, code: i32) {
        if let Some(session) = session() {
            let (elapsed, running) = self.times(session);
            session.emit(Location::caller(), &Event::ChildExit { elapsed, id: self.id, pid, code, running });
        }
    }

    /// For a child left in the background: `state` is `ready`, `timeout` or `error`.
    #[track_caller]
    pub fn ready(&self, pid: Option<u32>, state: &str) {
        if let Some(session) = session() {
            let (elapsed, running) = self.times(session);
            session.emit(Location::caller(), &Event::ChildReady { elapsed, id: self.id, pid, state, running });
        }
    }

    fn times(&self, session: &Session) -> (u64, u64) {
        let now = session.now();
        (now, self.started.map_or(0, |started| now.saturating_sub(started)))
    }
}

/// An attempt to replace this process that was reported.
#[derive(Clone, Copy, Debug)]
pub struct Exec(u32);

/// Call before replacing this process. `program` is given when `arguments` do not begin with it.
#[track_caller]
pub fn exec(program: Option<&OsStr>, arguments: &[OsString]) -> Option<Exec> {
    let session = session()?;
    let id = session.next_exec.fetch_add(1, Ordering::Relaxed);
    let arguments = session.redacted(arguments);
    let program = program.map(OsStr::as_bytes);
    session.emit(Location::caller(), &Event::Exec { elapsed: session.now(), id, program, arguments: &arguments });
    Some(Exec(id))
}

impl Exec {
    /// The attempt failed with this `errno`.
    #[track_caller]
    pub fn failed(self, code: i32) {
        if let Some(session) = session() {
            session.emit(Location::caller(), &Event::ExecResult { elapsed: session.now(), id: self.0, code });
        }
    }
}

/// Call first on a new thread. On the main thread this opens a region instead.
#[track_caller]
pub fn thread_start(name: &str) {
    if let Some(session) = session() {
        session.thread_start(Location::caller(), name);
    }
}

/// Call last on a thread that called [`thread_start`].
#[track_caller]
pub fn thread_exit() {
    if let Some(session) = session() {
        session.thread_exit(Location::caller());
    }
}

/// How events name a repository.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RepositoryId(u32);

impl RepositoryId {
    /// Upstream numbers repositories with a worktree and gives all others zero.
    pub fn of(repository: &Repository) -> Self {
        let (Some(session), Some(root)) = (session(), &repository.work_tree) else { return Self(0) };
        session.repository_id(root)
    }
}

/// Reports a repository the first time the process opens it.
#[track_caller]
pub fn define_repository(repository: &Repository) {
    if let (Some(session), Some(root)) = (session(), &repository.work_tree) {
        session.define_repository(Location::caller(), root);
    }
}

/// A stretch of work worth timing. Regions nest and must be left in reverse order.
#[derive(Clone, Copy, Debug, Default)]
pub struct Region<'a> {
    pub category: Option<&'a str>,
    pub label: Option<&'a str>,
    pub repository: Option<RepositoryId>,
    pub message: Option<&'a [u8]>,
}

impl<'a> Region<'a> {
    pub fn new(category: &'a str, label: &'a str, repository: Option<RepositoryId>) -> Self {
        Self { category: Some(category), label: Some(label), repository, message: None }
    }
}

#[track_caller]
pub fn region_enter(region: &Region<'_>) {
    if let Some(session) = session() {
        session.region_enter(Location::caller(), region);
    }
}

#[track_caller]
pub fn region_leave(region: &Region<'_>) {
    if let Some(session) = session() {
        session.region_leave(Location::caller(), region);
    }
}

/// A fact about the current region or thread.
#[track_caller]
pub fn data(category: &str, repository: Option<RepositoryId>, key: &str, value: &[u8]) {
    if let Some(session) = session() {
        session.data(Location::caller(), &Data { category, repository, key, value: Value::Text(value) });
    }
}

#[track_caller]
pub fn data_integer(category: &str, repository: Option<RepositoryId>, key: &str, value: i64) {
    if let Some(session) = session() {
        let value = value.to_string();
        let value = Value::Text(value.as_bytes());
        session.data(Location::caller(), &Data { category, repository, key, value });
    }
}

#[track_caller]
pub fn data_json(category: &str, repository: Option<RepositoryId>, key: &str, value: &json::Value) {
    if let Some(session) = session() {
        session.data(Location::caller(), &Data { category, repository, key, value: Value::Json(value) });
    }
}

/// Free text.
#[track_caller]
pub fn print(message: &[u8]) {
    if let Some(session) = session() {
        session.emit(Location::caller(), &Event::Printf { elapsed: session.now(), message });
    }
}

/// Starts a stopwatch that sums up over the whole process. Nested starts count once.
pub fn timer_start(timer: Timer) {
    if let Some(session) = session() {
        session.on_thread(|thread| thread.timer_start(timer));
    }
}

pub fn timer_stop(timer: Timer) {
    if let Some(session) = session() {
        session.on_thread(|thread| thread.timer_stop(timer));
    }
}

/// Adds to a count that is reported when the process ends.
pub fn counter_add(counter: Counter, amount: u64) {
    if let Some(session) = session() {
        session.on_thread(|thread| thread.counter_add(counter, amount));
    }
}

type Words<'a> = Vec<Cow<'a, [u8]>>;

/// Everything a target can be told. Times are microseconds: `elapsed` since the process
/// started, the others since what they measure did.
enum Event<'a> {
    Version,
    Start { elapsed: u64, arguments: &'a [Cow<'a, [u8]>] },
    Exit { elapsed: u64, code: u8 },
    AtExit { elapsed: u64, code: u8 },
    Signal { elapsed: u64, number: i32 },
    Error { message: &'a [u8], format: Option<&'a str> },
    CommandPath(&'a [u8]),
    CommandAncestry(&'a [Cow<'a, [u8]>]),
    CommandName { name: &'a [u8], hierarchy: &'a [u8] },
    CommandMode(&'a [u8]),
    Alias { name: &'a [u8], arguments: &'a [Cow<'a, [u8]>] },
    ChildStart { elapsed: u64, id: u32, command: &'a ChildCommand<'a>, arguments: &'a [Cow<'a, [u8]>] },
    ChildExit { elapsed: u64, id: u32, pid: Option<u32>, code: i32, running: u64 },
    ChildReady { elapsed: u64, id: u32, pid: Option<u32>, state: &'a str, running: u64 },
    Exec { elapsed: u64, id: u32, program: Option<&'a [u8]>, arguments: &'a [Cow<'a, [u8]>] },
    ExecResult { elapsed: u64, id: u32, code: i32 },
    ThreadStart { elapsed: u64 },
    ThreadExit { elapsed: u64, running: u64 },
    Parameter { scope: Option<Scope>, name: &'a [u8], value: Option<&'a [u8]> },
    Repository { id: RepositoryId, root: &'a Path },
    RegionEnter { elapsed: u64, region: &'a Region<'a> },
    RegionLeave { elapsed: u64, inside: u64, region: &'a Region<'a> },
    Data { elapsed: u64, inside: u64, data: &'a Data<'a> },
    Printf { elapsed: u64, message: &'a [u8] },
    Timer { timer: Timer, times: thread::Times, last: bool },
    Counter { counter: Counter, value: u64, last: bool },
}

struct Data<'a> {
    category: &'a str,
    repository: Option<RepositoryId>,
    key: &'a str,
    value: Value<'a>,
}

enum Value<'a> {
    Text(&'a [u8]),
    Json(&'a json::Value),
}

/// What the line for an event says besides the event.
struct Origin<'a> {
    site: &'a Location<'a>,
    session: &'a SessionId,
    thread: &'a [u8],
    /// Regions open on the thread, counting the thread itself.
    nesting: usize,
}

#[derive(Clone, Copy, Debug)]
enum Format {
    Normal { brief: bool },
    Perf { brief: bool },
    Event { brief: bool, nesting: usize },
}

impl Format {
    /// `None` for events this format leaves out.
    fn line(self, origin: &Origin<'_>, event: &Event<'_>) -> Option<Vec<u8>> {
        match self {
            Self::Normal { brief } => normal::line(brief, origin, event),
            Self::Perf { brief } => Some(perf::line(brief, origin, event)),
            Self::Event { brief, nesting } => event::line(brief, nesting, origin, event),
        }
    }
}

struct Target {
    setting: Setting,
    format: Format,
    /// `None` once it could not be written to.
    destination: Mutex<Option<Destination>>,
}

struct Session {
    clock: Instant,
    id: SessionId,
    active: AtomicBool,
    redact: bool,
    /// Whether to report that a trace cannot be written.
    warn: bool,
    targets: Vec<Target>,
    patterns: Vec<Vec<u8>>,
    variables: Vec<Vec<u8>>,
    parameters_listed: AtomicBool,
    next_child: AtomicU32,
    next_exec: AtomicU32,
    next_thread: AtomicU32,
    /// Worktrees by number, starting at one.
    repositories: Mutex<Vec<PathBuf>>,
    totals: Mutex<Totals>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Session {
    /// `None` when no target could be opened. The calling thread becomes the main thread.
    fn open(environment: &Environment, settings: &Settings, id: SessionId, clock: Instant) -> Option<Self> {
        let brief = |setting| settings.get(setting).and_then(parse_bool).unwrap_or(false);
        let nesting = settings.number(Setting::EventNesting).filter(|&limit| limit > 0).unwrap_or(2);
        let formats = [
            (Setting::Normal, Format::Normal { brief: brief(Setting::NormalBrief) }),
            (Setting::Perf, Format::Perf { brief: brief(Setting::PerfBrief) }),
            (Setting::Event, Format::Event { brief: brief(Setting::EventBrief), nesting }),
        ];
        let targets: Vec<Target> = formats
            .into_iter()
            .filter_map(|(setting, format)| {
                let destination = Destination::open(setting, settings, &id)?;
                Some(Target { setting, format, destination: Mutex::new(Some(destination)) })
            })
            .collect();
        if targets.is_empty() {
            return None;
        }
        let list = |setting| settings.get(setting).map_or_else(Vec::new, split_list);
        let session = Self {
            clock,
            id,
            active: AtomicBool::new(true),
            // A malformed value is not a request to show credentials.
            redact: environment.flag("GIT_TRACE2_REDACT", true).unwrap_or(true),
            warn: settings.warns(),
            targets,
            patterns: list(Setting::ConfigParameters),
            variables: list(Setting::EnvironmentVariables),
            parameters_listed: AtomicBool::new(false),
            next_child: AtomicU32::new(0),
            next_exec: AtomicU32::new(0),
            next_thread: AtomicU32::new(0),
            repositories: Mutex::default(),
            totals: Mutex::default(),
        };
        let number = session.next_thread.fetch_add(1, Ordering::Relaxed);
        Thread::main(number).install();
        Some(session)
    }

    fn now(&self) -> u64 {
        u64::try_from(self.clock.elapsed().as_micros()).unwrap_or(u64::MAX)
    }

    /// A thread that never announced itself is traced as `unknown`.
    fn on_thread<T>(&self, action: impl FnOnce(&mut Thread) -> T) -> T {
        Thread::with_current(
            || Thread::new(self.next_thread.fetch_add(1, Ordering::Relaxed), "unknown", self.now()),
            action,
        )
    }

    fn emit(&self, site: &Location<'_>, event: &Event<'_>) {
        let (thread, nesting) = self.on_thread(|thread| (thread.name.clone(), thread.regions.len()));
        let origin = Origin { site, session: &self.id, thread: &thread, nesting };
        for target in &self.targets {
            let mut destination = lock(&target.destination);
            let Some(open) = destination.as_mut() else { continue };
            let Some(line) = target.format.line(&origin, event) else { continue };
            let Err(error) = open.write_line(line) else { continue };
            *destination = None;
            drop(destination);
            if self.warn {
                let name = target.setting.variable();
                let text = format!("unable to write trace to '{name}': {}", errno_text(&error));
                self.emit(site, &Event::Error { message: text.as_bytes(), format: Some("unable to write trace to '%s': %s") });
                warn(text.as_bytes());
            }
        }
    }

    fn begin(&self, site: &Location<'_>, arguments: &[OsString]) {
        self.emit(site, &Event::Version);
        for target in &self.targets {
            let mut destination = lock(&target.destination);
            if let (Format::Event { brief, .. }, Some(open)) = (target.format, destination.as_mut())
                && open.discarding
            {
                let origin = Origin { site, session: &self.id, thread: b"main", nesting: 1 };
                let _ = open.write_line(event::too_many_files(brief, &origin));
            }
        }
        let arguments = self.redacted(arguments);
        self.emit(site, &Event::Start { elapsed: self.now(), arguments: &arguments });
    }

    fn finish(&self, site: &Location<'_>, code: u8) {
        self.emit(site, &Event::Exit { elapsed: self.now(), code });
        let elapsed = self.now();
        self.on_thread(Thread::unwind);
        self.emit_thread_totals(site);
        let totals = {
            let mut totals = lock(&self.totals);
            self.on_thread(|thread| totals.add(&thread.totals));
            *totals
        };
        for (timer, times) in totals.timers() {
            self.emit(site, &Event::Timer { timer, times, last: true });
        }
        for (counter, value) in totals.counters() {
            self.emit(site, &Event::Counter { counter, value, last: true });
        }
        self.emit(site, &Event::AtExit { elapsed, code });
        self.active.store(false, Ordering::Relaxed);
        for target in &self.targets {
            *lock(&target.destination) = None;
        }
    }

    /// The parts of this thread's totals that are also reported per thread.
    fn emit_thread_totals(&self, site: &Location<'_>) {
        let totals = self.on_thread(|thread| thread.totals);
        for (timer, times) in totals.timers().filter(|(timer, _)| timer.per_thread()) {
            self.emit(site, &Event::Timer { timer, times, last: false });
        }
        for (counter, value) in totals.counters().filter(|(counter, _)| counter.per_thread()) {
            self.emit(site, &Event::Counter { counter, value, last: false });
        }
    }

    fn command_name(&self, site: &Location<'_>, environment: &mut Environment, name: &[u8]) {
        let mut hierarchy = match environment.get(PARENT_NAME) {
            Some(parent) if !parent.is_empty() => [parent.as_bytes(), b"/"].concat(),
            _ => Vec::new(),
        };
        hierarchy.extend_from_slice(name);
        environment.set(PARENT_NAME, OsStr::from_bytes(&hierarchy));
        self.emit(site, &Event::CommandName { name, hierarchy: &hierarchy });
    }

    fn parameters(
        &self,
        site: &Location<'_>,
        environment: &Environment,
        config: impl FnOnce() -> Option<Config>,
    ) {
        if self.parameters_listed.swap(true, Ordering::Relaxed) {
            return;
        }
        let config = if self.patterns.is_empty() { None } else { config() };
        for entry in config.iter().flat_map(Config::entries) {
            if self.wants_setting(&entry.key) {
                self.parameter(site, Some(entry.scope), &entry.key, entry.value.as_deref());
            }
        }
        for name in &self.variables {
            let value = std::str::from_utf8(name).ok().and_then(|name| environment.get(name));
            if let Some(value) = value.filter(|value| !value.is_empty()) {
                self.parameter(site, Some(Scope::Command), name, Some(value.as_bytes()));
            }
        }
    }

    fn wants_setting(&self, key: &[u8]) -> bool {
        let flags = wildmatch::Flags { ignore_case: true, pathname: false };
        self.patterns.iter().any(|pattern| wildmatch::matches(pattern, key, flags))
    }

    fn parameter(&self, site: &Location<'_>, scope: Option<Scope>, name: &[u8], value: Option<&[u8]>) {
        let value = value.map(|value| self.redacted_word(value));
        self.emit(site, &Event::Parameter { scope, name, value: value.as_deref() });
    }

    fn child_start(&self, site: &Location<'_>, command: &ChildCommand<'_>) -> Child {
        let id = self.next_child.fetch_add(1, Ordering::Relaxed);
        let elapsed = self.now();
        let arguments = self.redacted(command.arguments);
        self.emit(site, &Event::ChildStart { elapsed, id, command, arguments: &arguments });
        Child { id, started: Some(elapsed) }
    }

    fn thread_start(&self, site: &Location<'_>, name: &str) {
        if Thread::is_main() {
            let message = format!("thread-proc on main: {name}");
            self.region_enter(site, &Region { message: Some(message.as_bytes()), ..Region::default() });
            return;
        }
        let elapsed = self.now();
        Thread::new(self.next_thread.fetch_add(1, Ordering::Relaxed), name, elapsed).install();
        self.emit(site, &Event::ThreadStart { elapsed });
    }

    fn thread_exit(&self, site: &Location<'_>) {
        if Thread::is_main() {
            self.region_leave(site, &Region { message: Some(b"thread-proc on main"), ..Region::default() });
            return;
        }
        let elapsed = self.now();
        let running = self.on_thread(|thread| {
            thread.unwind();
            thread.inside(elapsed)
        });
        self.emit_thread_totals(site);
        self.on_thread(|thread| lock(&self.totals).add(&thread.totals));
        self.emit(site, &Event::ThreadExit { elapsed, running });
        Thread::remove();
    }

    fn repository_id(&self, root: &Path) -> RepositoryId {
        let known = lock(&self.repositories).iter().position(|known| known == root);
        RepositoryId(known.and_then(|index| u32::try_from(index + 1).ok()).unwrap_or(0))
    }

    fn define_repository(&self, site: &Location<'_>, root: &Path) {
        {
            let mut repositories = lock(&self.repositories);
            if repositories.iter().any(|known| known == root) {
                return;
            }
            repositories.push(root.to_owned());
        }
        self.emit(site, &Event::Repository { id: self.repository_id(root), root });
    }

    fn region_enter(&self, site: &Location<'_>, region: &Region<'_>) {
        let elapsed = self.now();
        self.emit(site, &Event::RegionEnter { elapsed, region });
        self.on_thread(|thread| thread.regions.push(elapsed));
    }

    fn region_leave(&self, site: &Location<'_>, region: &Region<'_>) {
        let elapsed = self.now();
        let inside = self.on_thread(|thread| {
            let inside = thread.inside(elapsed);
            thread.regions.pop();
            inside
        });
        self.emit(site, &Event::RegionLeave { elapsed, inside, region });
    }

    fn data(&self, site: &Location<'_>, data: &Data<'_>) {
        let elapsed = self.now();
        let inside = self.on_thread(|thread| thread.inside(elapsed));
        self.emit(site, &Event::Data { elapsed, inside, data });
    }

    fn redacted<'a>(&self, words: &'a [OsString]) -> Words<'a> {
        words.iter().map(|word| self.redacted_word(word.as_bytes())).collect()
    }

    fn redacted_word<'a>(&self, word: &'a [u8]) -> Cow<'a, [u8]> {
        if self.redact { redact(word) } else { Cow::Borrowed(word) }
    }
}

/// Hides the password of an HTTP URL. Upstream `redact_arg`.
fn redact(word: &[u8]) -> Cow<'_, [u8]> {
    let Some(rest) = word.strip_prefix(b"https://").or_else(|| word.strip_prefix(b"http://")) else {
        return Cow::Borrowed(word);
    };
    let Some(end) = rest.iter().position(|byte| matches!(byte, b'@' | b'/')) else {
        return Cow::Borrowed(word);
    };
    let colon = rest[..end].iter().position(|&byte| byte == b':');
    match colon {
        Some(colon) if rest[end] == b'@' => {
            let before = &word[..word.len() - rest.len() + colon];
            Cow::Owned([before, b":<REDACTED>", &rest[end..]].concat())
        }
        _ => Cow::Borrowed(word),
    }
}

fn split_list(text: &[u8]) -> Vec<Vec<u8>> {
    text.split(|&byte| byte == b',').map(|item| item.trim_ascii().to_vec()).collect()
}

/// Upstream `warning`, for the few problems with a target that the user hears about.
fn warn(text: &[u8]) {
    let mask = |&byte: &u8| if byte.is_ascii_control() && byte != b'\t' && byte != b'\n' { b'?' } else { byte };
    let line: Vec<u8> = message([&"warning: " as _, &text as _]).iter().map(mask).chain(*b"\n").collect();
    let _ = std::io::stderr().lock().write_all(&line);
}

/// Appends shell words separated by spaces, quoting only those that need it. Upstream
/// `sq_append_quote_argv_pretty`.
fn append_words(words: &[Cow<'_, [u8]>], out: &mut Vec<u8>) {
    for (index, word) in words.iter().enumerate() {
        if index > 0 {
            out.push(b' ');
        }
        append_word(word, out);
    }
}

/// Upstream `sq_quote_buf_pretty`.
fn append_word(word: &[u8], out: &mut Vec<u8>) {
    let plain = |byte: &u8| byte.is_ascii_alphanumeric() || b"+,-./:=@_^".contains(byte);
    if !word.is_empty() && word.iter().all(plain) {
        out.extend_from_slice(word);
    } else {
        quote::shell(word, out);
    }
}

fn append(out: &mut Vec<u8>, text: std::fmt::Arguments<'_>) {
    let _ = out.write_fmt(text);
}

fn scope_name(scope: Option<Scope>) -> &'static str {
    scope.map_or("unknown", Scope::name)
}

/// How formats print the process id of a child that never ran.
fn pid_number(pid: Option<u32>) -> i64 {
    pid.map_or(-1, i64::from)
}

fn seconds(microseconds: u64) -> f64 {
    microseconds as f64 / 1_000_000.0
}

/// The text of an `errno`, for the formats that print it.
fn exec_error(code: i32) -> Option<String> {
    (code > 0).then(|| errno_text(&std::io::Error::from_raw_os_error(code)))
}
