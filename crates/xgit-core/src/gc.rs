//! `git gc`: clean up and optimize a repository.
//!
//! Ported from upstream Git `builtin/gc.c` and the files backend of `odb/source-files.c`.

mod odb;
mod spawn;

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::{Config, Entry};
use crate::date;
use crate::environment::Environment;
use crate::error::errno_text;
use crate::hooks::{self, Hooks, Place, RunOptions};
use crate::lockfile::{Lock, LockOptions};
use crate::odb::Notices;
use crate::repository::Repository;
use crate::{Error, Result};

/// What `--prune` said on the command line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Prune {
    #[default]
    Unset,
    Never,
    Date(Vec<u8>),
}

/// The parsed command line of `git gc`.
#[derive(Clone, Debug)]
pub struct Options {
    pub quiet: bool,
    pub aggressive: bool,
    pub auto: bool,
    pub detach: Option<bool>,
    pub force: bool,
    pub keep_largest_pack: Option<bool>,
    pub prune: Prune,
    pub cruft: Option<bool>,
    pub max_cruft_size: Option<u64>,
    pub expire_to: Option<Vec<u8>>,
    pub skip_foreground_tasks: bool,
    pub daemonized: bool,
    pub replay: Vec<OsString>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            quiet: false,
            aggressive: false,
            auto: false,
            detach: None,
            force: false,
            keep_largest_pack: None,
            prune: Prune::Unset,
            cruft: None,
            max_cruft_size: None,
            expire_to: None,
            skip_foreground_tasks: false,
            daemonized: false,
            replay: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
struct GcConfig {
    pack_refs: i32,
    prune_reflogs: bool,
    cruft_packs: bool,
    max_cruft_size: u64,
    aggressive_depth: i64,
    aggressive_window: i64,
    detach_auto: bool,
    gc_log_expire: Vec<u8>,
    prune_expire: Option<Vec<u8>>,
    prune_worktrees_expire: Vec<u8>,
    repack_expire_to: Option<Vec<u8>>,
}

pub(super) struct Run<'a> {
    repository: &'a Repository,
    environment: &'a Environment,
    directory: &'a Path,
    options: &'a Options,
    config: &'a GcConfig,
    stderr: &'a mut dyn Write,
}

pub(super) fn config_int(config: &Config, key: &str, default: i64) -> Result<i64> {
    match config.get(key) {
        Some(entry) => entry.small_integer(),
        None => Ok(default),
    }
}

fn config_flag(config: &Config, key: &str, default: bool) -> Result<bool> {
    Ok(config.get(key).map(Entry::flag).transpose()?.unwrap_or(default))
}

fn config_size(config: &Config, key: &str) -> Result<u64> {
    Ok(config.get(key).map(Entry::size).transpose()?.unwrap_or(0))
}

fn is_timestamp_never(config: &Config, environment: &Environment, key: &str) -> Result<bool> {
    let Some(entry) = config.get(key) else { return Ok(false) };
    let Some(value) = &entry.value else { return Ok(false) };
    let now = date::now(environment);
    let Some(expire) = date::parse_expiry_date(value, now) else {
        let mut text = b"failed to parse '".to_vec();
        text.extend_from_slice(key.as_bytes());
        text.extend_from_slice(b"' value '");
        text.extend_from_slice(value);
        text.push(b'\'');
        return Err(Error::Fatal(text));
    };
    Ok(expire == 0)
}

fn expiry_setting(
    config: &Config,
    environment: &Environment,
    stderr: &mut dyn Write,
    key: &str,
    default: &[u8],
) -> Result<Vec<u8>> {
    let Some(entry) = config.get(key) else { return Ok(default.to_vec()) };
    let value = entry.string()?.to_vec();
    if value != b"now" {
        let now = date::now(environment);
        if date::approxidate(&value, now) >= now {
            let mut line = b"error: Invalid ".to_vec();
            line.extend_from_slice(key.as_bytes());
            line.extend_from_slice(b": '");
            line.extend_from_slice(&value);
            line.extend_from_slice(b"'\n");
            let _ = stderr.write_all(&line);
            return Err(Error::Fatal(entry.refusal()));
        }
    }
    Ok(value)
}

fn load_config(repository: &Repository, environment: &Environment, stderr: &mut dyn Write) -> Result<GcConfig> {
    let config = &repository.config;
    let mut pack_refs = 1;
    if let Some(entry) = config.get("gc.packrefs") {
        if entry.value.as_deref() == Some(b"notbare") {
            pack_refs = -1;
        } else {
            pack_refs = i32::from(entry.flag()?);
        }
    }
    let prune_reflogs = !(is_timestamp_never(config, environment, "gc.reflogexpire")?
        && is_timestamp_never(config, environment, "gc.reflogexpireunreachable")?);
    let aggressive_window = config_int(config, "gc.aggressivewindow", 250)?;
    let aggressive_depth = config_int(config, "gc.aggressivedepth", 50)?;
    let detach_auto = config_flag(config, "gc.autodetach", true)?;
    let cruft_packs = config_flag(config, "gc.cruftpacks", true)?;
    let max_cruft_size = config_size(config, "gc.maxcruftsize")?;
    let prune_expire = expiry_setting(config, environment, stderr, "gc.pruneexpire", b"2.weeks.ago")?;
    let prune_worktrees_expire =
        expiry_setting(config, environment, stderr, "gc.worktreepruneexpire", b"3.months.ago")?;
    let gc_log_expire = expiry_setting(config, environment, stderr, "gc.logexpiry", b"1.day.ago")?;
    Ok(GcConfig {
        pack_refs,
        prune_reflogs,
        cruft_packs,
        max_cruft_size,
        aggressive_depth,
        aggressive_window,
        detach_auto,
        gc_log_expire,
        prune_expire: Some(prune_expire),
        prune_worktrees_expire,
        repack_expire_to: None,
    })
}

struct PidGuard {
    path: PathBuf,
}

impl Drop for PidGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

enum PidLock {
    Acquired(PidGuard),
    Locked { host: Vec<u8>, pid: u64 },
}

fn whitespace(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

fn parse_gc_pid(text: &[u8]) -> Option<(u64, Vec<u8>)> {
    let start = text.iter().position(|&byte| !whitespace(byte))?;
    let rest = &text[start..];
    let end = rest.iter().position(|&byte| whitespace(byte)).unwrap_or(rest.len());
    let digits = &rest[..end];
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let pid = std::str::from_utf8(digits).ok()?.parse::<u64>().ok()?;
    let after = &rest[end..];
    let host_start = after.iter().position(|&byte| !whitespace(byte))?;
    let host = &after[host_start..];
    let host_end = host.iter().position(|&byte| whitespace(byte)).unwrap_or(host.len());
    Some((pid, host[..host_end].to_vec()))
}

fn process_alive(pid: u64) -> bool {
    let Ok(pid) = i32::try_from(pid) else { return false };
    let Some(pid) = rustix::process::Pid::from_raw(pid) else { return false };
    matches!(rustix::process::test_kill_process(pid), Ok(()) | Err(rustix::io::Errno::PERM))
}

fn now_seconds() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |duration| duration.as_secs() as i64)
}

fn lock_repo_for_gc(repository: &Repository, force: bool) -> Result<PidLock> {
    let path = repository.git_dir.join("gc.pid");
    let mut lock = Lock::acquire(&path, LockOptions::default())?;
    let my_host = crate::system::hostname();
    if !force
        && let Ok(metadata) = fs::metadata(&path)
        && now_seconds() - metadata.mtime() <= 12 * 3600
        && let Ok(text) = fs::read(&path)
        && let Some((pid, host)) = parse_gc_pid(&text)
        && (host != my_host || process_alive(pid))
    {
        drop(lock);
        return Ok(PidLock::Locked { host, pid });
    }
    let mut content = std::process::id().to_string().into_bytes();
    content.push(b' ');
    content.extend_from_slice(&my_host);
    lock.write_all(&content)
        .map_err(|error| Error::io("unable to write", &path, &error))?;
    lock.commit().map_err(|error| Error::io("unable to write", &path, &error))?;
    Ok(PidLock::Acquired(PidGuard { path }))
}

fn report_last_gc_error(run: &mut Run<'_>, gc_log_expire_time: u64) -> Result<u8> {
    let path = run.repository.git_dir.join("gc.log");
    let metadata = match fs::metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => {
            let mut line = b"fatal: cannot stat '".to_vec();
            line.extend_from_slice(path.as_os_str().as_bytes());
            line.extend_from_slice(b"': ");
            line.extend_from_slice(errno_text(&error).as_bytes());
            line.push(b'\n');
            let _ = run.stderr.write_all(&line);
            return Ok(1);
        }
    };
    if (metadata.mtime() as i128) < (gc_log_expire_time as i128) {
        return Ok(0);
    }
    let content = match fs::read(&path) {
        Ok(content) => content,
        Err(error) => {
            let mut line = b"fatal: cannot read '".to_vec();
            line.extend_from_slice(path.as_os_str().as_bytes());
            line.extend_from_slice(b"': ");
            line.extend_from_slice(errno_text(&error).as_bytes());
            line.push(b'\n');
            let _ = run.stderr.write_all(&line);
            return Ok(1);
        }
    };
    if content.is_empty() {
        return Ok(0);
    }
    let mut warning = b"warning: The last gc run reported the following. Please correct the root cause\nand remove "
        .to_vec();
    warning.extend_from_slice(path.as_os_str().as_bytes());
    warning.extend_from_slice(b"\nAutomatic cleanup will not be performed until the file is removed.\n\n");
    warning.extend_from_slice(&content);
    warning.push(b'\n');
    let _ = run.stderr.write_all(&warning);
    Ok(1)
}

fn failed_run(run: &mut Run<'_>, name: &[u8]) -> Result<()> {
    let mut line = b"error: failed to run ".to_vec();
    line.extend_from_slice(name);
    line.push(b'\n');
    let _ = run.stderr.write_all(&line);
    Ok(())
}

fn foreground_tasks(run: &mut Run<'_>) -> Result<bool> {
    if run.config.pack_refs != 0 {
        let mut args = vec![b"pack-refs".to_vec(), b"--all".to_vec(), b"--prune".to_vec()];
        if run.options.auto {
            args.push(b"--auto".to_vec());
        }
        if spawn::git(run.environment, run.directory, &args)? != 0 {
            failed_run(run, b"pack-refs")?;
            return Ok(false);
        }
    }
    if run.config.prune_reflogs {
        let args = vec![b"reflog".to_vec(), b"expire".to_vec(), b"--all".to_vec()];
        if spawn::git(run.environment, run.directory, &args)? != 0 {
            failed_run(run, b"reflog")?;
            return Ok(false);
        }
    }
    Ok(true)
}

fn pre_auto_gc_hook(repository: &Repository, environment: &Environment, directory: &Path, stderr: &mut dyn Write) -> Result<i32> {
    let notices = Notices::default();
    let place = Place {
        repository: Some(repository),
        directory: &repository.setup.directory,
        prefix: repository.prefix(directory).unwrap_or_default(),
    };
    let advises = hooks::advises(&repository.config)?;
    let loaded = Hooks::load(place, &repository.config, environment, advises, &notices)?;
    let status = loaded.run(std::ffi::OsStr::new("pre-auto-gc"), &RunOptions::default())?;
    let _ = notices.write_to(stderr);
    Ok(status)
}

fn append_lock(path: &Path) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(".lock");
    PathBuf::from(name)
}

fn finalize_gc_log(log_path: &Path) {
    let lock_path = append_lock(log_path);
    match fs::metadata(&lock_path) {
        Ok(metadata) if metadata.len() == 0 => {
            let _ = fs::remove_file(&lock_path);
            let _ = fs::remove_file(log_path);
        }
        _ => {
            let _ = fs::rename(&lock_path, log_path);
        }
    }
}

fn spawn_background(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    options: &Options,
) -> Result<()> {
    let log_path = repository.git_dir.join("gc.log");
    let lock_path = append_lock(&log_path);
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o666)
        .open(&lock_path)
        .map_err(|error| Error::io("unable to create", &lock_path, &error))?;
    let mut arguments: Vec<OsString> = vec![spawn::bytes(b"gc")];
    arguments.extend(options.replay.iter().cloned());
    arguments.push(OsString::from("--no-detach"));
    arguments.push(OsString::from("--skip-foreground-tasks"));
    arguments.push(OsString::from("--daemonized"));
    match spawn::background(environment, directory, &arguments, file) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&lock_path);
            Err(error)
        }
    }
}

fn print_error(stderr: &mut dyn Write, error: &Error) {
    let (prefix, text): (&[u8], &[u8]) = match error {
        Error::Usage { text, requested: true } => {
            let _ = io::stdout().lock().write_all(text);
            return;
        }
        Error::Usage { text, requested: false } => {
            let _ = stderr.write_all(text);
            return;
        }
        Error::Status(_) | Error::ClosedOutput => return,
        Error::Fatal(text) => (b"fatal: ", text),
        Error::Failed { message, .. } => (b"error: ", message),
        Error::Unsupported(what) => (b"xgit: unsupported: ", what),
    };
    let mut line = prefix.to_vec();
    line.extend_from_slice(&crate::ctype::without_controls(text));
    line.push(b'\n');
    let _ = stderr.write_all(&line);
}

/// Runs `git gc` and returns its exit status.
pub fn run(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    options: &Options,
    stderr: &mut dyn Write,
) -> Result<u8> {
    if options.daemonized {
        let log_path = repository.git_dir.join("gc.log");
        let status = match run_inner(repository, environment, directory, options, stderr) {
            Ok(status) => status,
            Err(error) => {
                print_error(stderr, &error);
                error.status()
            }
        };
        let _ = stderr.flush();
        finalize_gc_log(&log_path);
        return Ok(status);
    }
    run_inner(repository, environment, directory, options, stderr)
}

fn run_inner(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    options: &Options,
    stderr: &mut dyn Write,
) -> Result<u8> {
    let mut config = load_config(repository, environment, stderr)?;
    if config.pack_refs < 0 {
        config.pack_refs = i32::from(!repository.is_bare());
    }
    let now = date::now(environment);
    let Some(gc_log_expire_time) = date::parse_expiry_date(&config.gc_log_expire, now) else {
        let mut text = b"failed to parse gc.logExpiry value ".to_vec();
        text.extend_from_slice(&config.gc_log_expire);
        return Err(Error::Fatal(text));
    };
    let configured_prune = config.prune_expire.clone();
    if let Some(cruft) = options.cruft {
        config.cruft_packs = cruft;
    }
    if let Some(max_cruft_size) = options.max_cruft_size {
        config.max_cruft_size = max_cruft_size;
    }
    config.repack_expire_to = options.expire_to.clone();
    match &options.prune {
        Prune::Unset => config.prune_expire = configured_prune,
        Prune::Never => config.prune_expire = None,
        Prune::Date(value) => config.prune_expire = Some(value.clone()),
    }
    if let Some(prune) = &config.prune_expire
        && date::parse_expiry_date(prune, now).is_none()
    {
        let mut text = b"failed to parse prune expiry value ".to_vec();
        text.extend_from_slice(prune);
        return Err(Error::Fatal(text));
    }

    let mut detach: i8 = match options.detach {
        Some(true) => 1,
        Some(false) => 0,
        None => -1,
    };
    if options.auto {
        if config.detach_auto && detach < 0 {
            detach = 1;
        }
        if !options.daemonized {
            let mut run = Run {
                repository,
                environment,
                directory,
                options,
                config: &config,
                stderr: &mut *stderr,
            };
            if !odb::optimize_required(&mut run)? {
                return Ok(0);
            }
            let status = pre_auto_gc_hook(repository, environment, directory, &mut *run.stderr)?;
            if status != 0 {
                return Ok(0);
            }
            if !options.quiet {
                let line: &[u8] = if detach > 0 {
                    b"Auto packing the repository in background for optimum performance.\n"
                } else {
                    b"Auto packing the repository for optimum performance.\n"
                };
                let _ = run.stderr.write_all(line);
                let _ = run.stderr.write_all(b"See \"git help gc\" for manual housekeeping.\n");
            }
        }
    }

    if detach > 0 && !options.daemonized {
        {
            let mut run = Run {
                repository,
                environment,
                directory,
                options,
                config: &config,
                stderr: &mut *stderr,
            };
            let ret = report_last_gc_error(&mut run, gc_log_expire_time)?;
            if ret == 1 {
                return Ok(0);
            }
            if !options.skip_foreground_tasks {
                let guard = match lock_repo_for_gc(repository, options.force)? {
                    PidLock::Acquired(guard) => guard,
                    PidLock::Locked { .. } => return Ok(0),
                };
                let ok = foreground_tasks(&mut run)?;
                drop(guard);
                if !ok {
                    return Err(Error::Status(128));
                }
            }
        }
        spawn_background(repository, environment, directory, options)?;
        return Ok(0);
    }

    let mut run = Run { repository, environment, directory, options, config: &config, stderr };
    let guard = match lock_repo_for_gc(repository, options.force)? {
        PidLock::Acquired(guard) => guard,
        PidLock::Locked { host, pid } => {
            if options.auto {
                return Ok(0);
            }
            let mut text = b"gc is already running on machine '".to_vec();
            text.extend_from_slice(&host);
            text.extend_from_slice(b"' pid ");
            text.extend_from_slice(pid.to_string().as_bytes());
            text.extend_from_slice(b" (use --force if not)");
            return Err(Error::Fatal(text));
        }
    };
    if detach <= 0 && !options.skip_foreground_tasks {
        let _ = foreground_tasks(&mut run)?;
    }
    if !config.prune_worktrees_expire.is_empty() {
        let args = vec![
            b"worktree".to_vec(),
            b"prune".to_vec(),
            b"--expire".to_vec(),
            config.prune_worktrees_expire.clone(),
        ];
        if spawn::git(environment, directory, &args)? != 0 {
            return Err(Error::Fatal(b"failed to run worktree".to_vec()));
        }
    }
    let mut rerere_args = vec![b"rerere".to_vec(), b"gc".to_vec()];
    if options.auto {
        rerere_args.push(b"--skip-locked".to_vec());
    }
    if spawn::git(environment, directory, &rerere_args)? != 0 {
        return Err(Error::Fatal(b"failed to run rerere".to_vec()));
    }
    odb::task_odb(&mut run)?;
    odb::clean_pack_garbage(&mut run)?;
    if config_flag(&repository.config, "gc.writecommitgraph", true)? {
        let progress: &[u8] = if options.quiet || options.daemonized {
            b"--no-progress"
        } else {
            b"--progress"
        };
        let args = vec![
            b"commit-graph".to_vec(),
            b"write".to_vec(),
            b"--reachable".to_vec(),
            progress.to_vec(),
        ];
        let _ = spawn::git(environment, directory, &args)?;
    }
    if !options.daemonized {
        let _ = fs::remove_file(repository.git_dir.join("gc.log"));
    }
    drop(guard);
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pid_file_holds_a_pid_and_a_host() {
        assert_eq!(parse_gc_pid(b"1234 host.example"), Some((1234, b"host.example".to_vec())));
        assert_eq!(parse_gc_pid(b" 42\thost\n"), Some((42, b"host".to_vec())));
        assert_eq!(parse_gc_pid(b""), None);
        assert_eq!(parse_gc_pid(b"1234"), None);
        assert_eq!(parse_gc_pid(b"x host"), None);
        assert_eq!(parse_gc_pid(b"12 host extra"), Some((12, b"host".to_vec())));
    }

    #[test]
    fn a_gc_log_is_appended_not_replaced() {
        let path = PathBuf::from("gc.log");
        let lock = append_lock(&path);
        assert_eq!(lock.as_os_str().as_bytes(), b"gc.log.lock");
    }
}
