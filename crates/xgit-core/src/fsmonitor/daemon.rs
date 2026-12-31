//! The built-in file system monitor daemon and its subcommands.
//!
//! Ported from upstream `builtin/fsmonitor--daemon.c` and the platform listener in
//! `compat/fsmonitor/`.

use std::collections::{HashSet, VecDeque};
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::environment::Environment;
use crate::error::message;
use crate::repository::Repository;
use crate::{Error, Result, trace2};

use super::ipc::{self, ActiveState};
use super::watch::Watch;
use super::{trace_parts, unicode};

const FSMONITOR_DIR: &str = "fsmonitor--daemon";
const COOKIE_DIR: &str = "cookies";
const COMBINE_LIMIT: usize = 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(20);

struct Batch {
    seq: u64,
    pinned: Option<Instant>,
    paths: Vec<Vec<u8>>,
}

struct TokenData {
    id: Vec<u8>,
    batches: VecDeque<Batch>,
}

struct State {
    current: TokenData,
    test_mode: bool,
    test_counter: u64,
    flush_count: u64,
    cookie_seq: u32,
    sync_requested: u64,
    sync_completed: u64,
    shutdown: bool,
}

impl State {
    fn new(environment: &Environment) -> Result<Self> {
        let test_mode = environment.flag("GIT_TEST_FSMONITOR_TOKEN", false)?;
        let mut state = Self {
            current: TokenData { id: Vec::new(), batches: VecDeque::new() },
            test_mode,
            test_counter: 1,
            flush_count: 0,
            cookie_seq: 0,
            sync_requested: 0,
            sync_completed: 0,
            shutdown: false,
        };
        state.reset_token();
        Ok(state)
    }

    fn next_token_id(&mut self) -> Vec<u8> {
        if self.test_mode {
            let id = format!("test_{:08x}", self.test_counter);
            self.test_counter += 1;
            return id.into_bytes();
        }
        let number = self.flush_count;
        self.flush_count += 1;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let seconds = i64::try_from(now.as_secs()).unwrap_or(i64::MAX);
        let date = crate::system::format_time(seconds, false, b"%Y%m%dT%H%M%S").unwrap_or_default();
        let mut id = format!("{number}.{}.", std::process::id()).into_bytes();
        id.extend_from_slice(&date);
        id.extend_from_slice(format!(".{:06}Z", now.subsec_micros()).as_bytes());
        id
    }

    fn reset_token(&mut self) {
        let id = self.next_token_id();
        let pinned = self.test_mode.then(Instant::now);
        let mut batches = VecDeque::new();
        batches.push_front(Batch { seq: 0, pinned, paths: Vec::new() });
        self.current = TokenData { id, batches };
    }

    fn publish(&mut self, paths: Vec<Vec<u8>>) {
        if paths.is_empty() {
            return;
        }
        let Some(head) = self.current.batches.front() else { return };
        if head.pinned.is_some() {
            let seq = head.seq + 1;
            self.current.batches.push_front(Batch { seq, pinned: None, paths });
        } else if head.seq == 0 {
            return;
        } else if head.paths.len() + paths.len() > COMBINE_LIMIT {
            let seq = head.seq + 1;
            self.current.batches.push_front(Batch { seq, pinned: None, paths });
        } else if let Some(head) = self.current.batches.front_mut() {
            head.paths.extend(paths);
        }
    }
}

struct Shared {
    state: Mutex<State>,
    cond: Condvar,
    cookie_dir: PathBuf,
}

fn lock(shared: &Shared) -> std::sync::MutexGuard<'_, State> {
    shared.state.lock().unwrap_or_else(PoisonError::into_inner)
}

fn trace_message(parts: &[&[u8]]) {
    trace_parts(parts);
}

fn wait_for_cookie(shared: &Arc<Shared>) -> bool {
    let mut state = lock(shared);
    let sequence = state.cookie_seq;
    state.cookie_seq += 1;
    let name = format!("{}-{}", std::process::id(), sequence);
    let path = shared.cookie_dir.join(&name);
    match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
        Ok(file) => drop(file),
        Err(_) => {
            trace_message(&[b"cookie-wait: could not create cookie"]);
            return false;
        }
    }
    let _ = fs::remove_file(&path);
    let requested = state.sync_requested + 1;
    state.sync_requested = requested;
    shared.cond.notify_all();
    let deadline = Instant::now() + Duration::from_secs(1);
    while state.sync_completed < requested && !state.shutdown {
        let now = Instant::now();
        if now >= deadline {
            trace_message(&[b"cookie_wait timed out"]);
            return false;
        }
        let (guard, timeout) = shared
            .cond
            .wait_timeout(state, deadline - now)
            .unwrap_or_else(PoisonError::into_inner);
        state = guard;
        if timeout.timed_out() && state.sync_completed < requested {
            trace_message(&[b"cookie_wait timed out"]);
            return false;
        }
    }
    !state.shutdown
}

fn parse_client_token(command: &[u8]) -> Option<(Vec<u8>, u64)> {
    let rest = command.strip_prefix(b"builtin:")?;
    let colon = rest.iter().position(|&byte| byte == b':')?;
    let id = rest[..colon].to_vec();
    let digits = &rest[colon + 1..];
    if digits.is_empty() {
        return Some((id, 0));
    }
    let text = std::str::from_utf8(digits).ok()?;
    let sequence = text.parse::<u64>().ok()?;
    Some((id, sequence))
}

fn handle_client(mut stream: UnixStream, shared: Arc<Shared>) -> io::Result<()> {
    let Some(command) = ipc::read_request(&mut stream)? else { return Ok(()) };
    trace_message(&[b"requested token: ", &command]);
    if command == b"quit" {
        let mut state = lock(&shared);
        state.shutdown = true;
        shared.cond.notify_all();
        return Ok(());
    }

    let mut do_trivial = false;
    let mut do_flush = false;
    let mut do_cookie = false;
    let mut requested_id: Vec<u8> = Vec::new();
    let mut requested_seq = 0_u64;
    if command == b"flush" {
        do_flush = true;
        do_trivial = true;
    } else if command.starts_with(b"builtin:") {
        match parse_client_token(&command) {
            Some((id, seq)) => {
                requested_id = id;
                requested_seq = seq;
                do_cookie = true;
            }
            None => {
                trace_message(&[b"fsmonitor: invalid V2 protocol token '", &command, b"'"]);
                do_trivial = true;
                do_cookie = true;
            }
        }
    } else {
        trace_message(&[b"fsmonitor: unsupported V1 protocol '", &command, b"'"]);
        do_trivial = true;
        do_cookie = true;
    }

    if do_cookie && !wait_for_cookie(&shared) {
        do_trivial = true;
    }

    let mut state = lock(&shared);
    if do_flush {
        state.reset_token();
    }
    if let Some(head) = state.current.batches.front_mut() {
        head.pinned = Some(Instant::now());
    }
    let head_seq = state.current.batches.front().map_or(0, |batch| batch.seq);
    let tail_seq = state.current.batches.back().map_or(0, |batch| batch.seq);
    let token_id = state.current.id.clone();
    let mut response_token = b"builtin:".to_vec();
    response_token.extend_from_slice(&token_id);
    response_token.push(b':');
    response_token.extend_from_slice(head_seq.to_string().as_bytes());

    if !do_trivial && (requested_id != token_id || requested_seq < tail_seq) {
        do_trivial = true;
    }
    if do_trivial {
        drop(state);
        trace_message(&[b"response token: ", &response_token]);
        let mut payload = response_token;
        payload.push(0);
        payload.extend_from_slice(b"/\0");
        return ipc::write_answer(&mut stream, &[payload]);
    }

    let mut payload = response_token.clone();
    payload.push(0);
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    for batch in &state.current.batches {
        if batch.seq <= requested_seq {
            break;
        }
        for path in &batch.paths {
            if seen.insert(path.clone()) {
                payload.extend_from_slice(path);
                payload.push(0);
            }
        }
    }
    drop(state);
    trace_message(&[b"response token: ", &response_token]);
    ipc::write_answer(&mut stream, &[payload])
}

fn collect_traced_paths(raw: &[u8], out: &mut Vec<Vec<u8>>) {
    let (body, trailing_slash) = match raw.strip_suffix(b"/") {
        Some(body) => (body, true),
        None => (raw, false),
    };
    let mut add = |path: Vec<u8>| {
        trace_parts(&[b"event: ", &path]);
        out.push(path);
    };
    add(raw.to_vec());
    if let Some(mut composed) = unicode::compose(body) {
        if trailing_slash {
            composed.push(b'/');
        }
        if composed != raw {
            add(composed);
        }
    }
}

fn run_server(repository: &Repository, environment: &Environment) -> Result<()> {
    let worktree = repository
        .work_tree
        .clone()
        .ok_or_else(|| Error::fatal("fsmonitor--daemon requires a worktree"))?;
    let gitdir = repository.git_dir.clone();
    let watch = Watch::new(&worktree, &gitdir);
    let mut snapshot = watch.initial().map_err(|error| Error::io("cannot watch", &worktree, &error))?;
    let fsmonitor_dir = gitdir.join(FSMONITOR_DIR);
    let cookie_dir = fsmonitor_dir.join(COOKIE_DIR);
    let _ = fs::create_dir(&fsmonitor_dir);
    let _ = fs::create_dir(&cookie_dir);
    let socket = ipc::socket_path(repository);
    let listener: UnixListener =
        ipc::bind(&socket).map_err(|error| Error::io("could not start IPC thread pool on", &socket, &error))?;
    let socket_meta = fs::symlink_metadata(&socket).map_err(|error| Error::io("cannot access", &socket, &error))?;
    let socket_id = (socket_meta.dev(), socket_meta.ino());
    let shared = Arc::new(Shared {
        state: Mutex::new(State::new(environment)?),
        cond: Condvar::new(),
        cookie_dir,
    });

    let gitdir_gone = Arc::new(AtomicBool::new(false));
    let stop_watch = Arc::new(AtomicBool::new(false));
    let watch_flag = Arc::clone(&gitdir_gone);
    let watch_stop = Arc::clone(&stop_watch);
    let watch_dir = gitdir.clone();
    let _gitdir_watch = std::thread::Builder::new()
        .name("fsm-gitdir".to_owned())
        .spawn(move || {
            while !watch_stop.load(Ordering::Relaxed) {
                if fs::symlink_metadata(&watch_dir).is_err() {
                    watch_flag.store(true, Ordering::SeqCst);
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        })
        .map_err(|error| Error::fatal(format!("could not start fsmonitor watcher thread: {error}")))?;
    let accept_shared = Arc::clone(&shared);
    let _accept = std::thread::Builder::new()
        .name("fsm-ipc".to_owned())
        .spawn(move || {
            for incoming in listener.incoming() {
                let Ok(stream) = incoming else { break };
                let shared = Arc::clone(&accept_shared);
                let _ = std::thread::Builder::new().name("fsm-worker".to_owned()).spawn(move || {
                    let _ = handle_client(stream, shared);
                });
            }
        })
        .map_err(|error| Error::fatal(format!("could not start fsmonitor IPC thread: {error}")))?;

    let mut completed = 0_u64;
    let outcome = loop {
        let start_requested = {
            let state = lock(&shared);
            if state.shutdown {
                break Ok(());
            }
            state.sync_requested
        };
        let scan = match watch.scan(&snapshot) {
            Ok(scan) => scan,
            Err(error) => break Err(Error::io("could not read", &worktree, &error)),
        };
        let mut paths = Vec::new();
        for raw in &scan.events {
            collect_traced_paths(raw, &mut paths);
        }
        let socket_intact = fs::symlink_metadata(&socket)
            .is_ok_and(|meta| (meta.dev(), meta.ino()) == socket_id);
        let shutdown = scan
            .shutdown
            .or_else(|| gitdir_gone.load(Ordering::SeqCst).then_some("gitdir removed"))
            .or_else(|| (!socket_intact).then_some("socket removed"));
        {
            let mut state = lock(&shared);
            state.publish(paths);
            completed = completed.max(start_requested);
            if state.sync_completed < completed {
                state.sync_completed = completed;
                shared.cond.notify_all();
            }
            if let Some(reason) = shutdown {
                trace_parts(&[b"event: ", reason.as_bytes()]);
                state.shutdown = true;
                shared.cond.notify_all();
            }
        }
        if shutdown.is_some() {
            break Ok(());
        }
        snapshot = scan.snapshot;
        let mut state = lock(&shared);
        loop {
            if state.shutdown || state.sync_requested > state.sync_completed {
                break;
            }
            let (guard, timeout) = shared
                .cond
                .wait_timeout(state, POLL_INTERVAL)
                .unwrap_or_else(PoisonError::into_inner);
            state = guard;
            if timeout.timed_out() {
                break;
            }
        }
        if state.shutdown {
            break Ok(());
        }
    };
    stop_watch.store(true, Ordering::Relaxed);
    if fs::symlink_metadata(&socket).is_ok_and(|meta| (meta.dev(), meta.ino()) == socket_id) {
        let _ = fs::remove_file(&socket);
    }
    outcome
}

fn worktree_bytes(repository: &Repository) -> Vec<u8> {
    repository
        .work_tree
        .as_deref()
        .map(|path| path.as_os_str().as_bytes().to_vec())
        .unwrap_or_else(|| repository.git_dir.as_os_str().as_bytes().to_vec())
}

pub fn worktree_display(repository: &Repository) -> Vec<u8> {
    worktree_bytes(repository)
}

/// Upstream `fsm_settings__set_ipc` compatibility refusal for every daemon subcommand.
pub fn check_compatible(repository: &Repository) -> Result<()> {
    let Some(reason) = super::incompatible(repository, true)? else { return Ok(()) };
    Err(Error::fatal(super::incompatible_message(repository, &reason)))
}

pub fn watching(repository: &Repository) -> bool {
    ipc::active_state(&ipc::socket_path(repository)) == ActiveState::Listening
}

fn already_running(repository: &Repository) -> Error {
    let worktree = worktree_bytes(repository);
    Error::fatal(message([&"fsmonitor--daemon is already running '" as _, &worktree as _, &"'" as _]))
}

pub fn start(
    repository: &Repository,
    environment: &Environment,
    ipc_threads: i64,
    start_timeout: i64,
) -> Result<()> {
    if watching(repository) {
        return Err(already_running(repository));
    }
    let exe = crate::run_command::git_executable()
        .map_err(|error| Error::failed(format!("cannot locate current executable: {error}")))?;
    let arguments: Vec<OsString> = vec![
        OsString::from("fsmonitor--daemon"),
        OsString::from("run"),
        OsString::from("--detach"),
        OsString::from(format!("--ipc-threads={ipc_threads}")),
    ];
    let trace = trace2::child_start(&trace2::ChildCommand {
        class: Some("fsmonitor"),
        git: true,
        arguments: &arguments,
        ..Default::default()
    });
    let mut command = environment.command(&exe);
    command.args(&arguments).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    if let Some(directory) = repository.work_tree.as_deref() {
        command.current_dir(directory);
    }
    // The detached daemon must not inherit the caller's pipes and files; upstream marks
    // every descriptor above stderr close-on-exec for this spawn.
    let _cloexec = crate::system::CloexecAboveStderr::new();
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(_) => {
            trace.exit(None, -1);
            return Err(Error::failed("daemon failed to start"));
        }
    };
    let pid = child.id();
    let timeout = if start_timeout <= 0 { Duration::ZERO } else { Duration::from_secs(start_timeout as u64) };
    let deadline = Instant::now() + timeout;
    loop {
        if watching(repository) {
            trace.ready(Some(pid), "ready");
            return Ok(());
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                trace.exit(Some(pid), status.code().unwrap_or(1));
                return Err(Error::failed("daemon terminated"));
            }
            _ => {}
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            trace.exit(Some(pid), -1);
            return Err(Error::failed("daemon not online yet"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn run(repository: &Repository, _environment: &Environment, detach: bool, ipc_threads: i64) -> Result<()> {
    if watching(repository) {
        return Err(already_running(repository));
    }
    let _ = ipc_threads;
    if detach {
        let _ = rustix::process::setsid();
    }
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        let path = PathBuf::from(&home);
        if let Err(error) = std::env::set_current_dir(&path) {
            return Err(Error::io("could not cd home", &path, &error));
        }
    }
    run_server(repository, _environment)
}

pub fn stop(repository: &Repository) -> Result<()> {
    if !watching(repository) {
        return Err(Error::fatal("fsmonitor--daemon is not running"));
    }
    let path = ipc::socket_path(repository);
    let mut stream = match ipc::connect(&path) {
        Ok(stream) => stream,
        Err(_) => return Err(Error::fatal("fsmonitor--daemon is not running")),
    };
    ipc::send_command(&mut stream, b"quit").map_err(|_| Error::failed("could not send 'quit' command to fsmonitor--daemon"))?;
    let _ = ipc::read_answer(&mut stream);
    let deadline = Instant::now() + Duration::from_secs(30);
    while ipc::active_state(&path) == ActiveState::Listening {
        if Instant::now() >= deadline {
            return Err(Error::failed("daemon did not stop within 30 seconds"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

pub fn status(repository: &Repository) -> bool {
    watching(repository)
}
