use std::collections::BTreeSet;
use std::fs::{self, File};
use std::os::unix::fs::symlink;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;
use signal_hook::low_level::emulate_default_handler;

use crate::layout::{Layout, Profile, require};
use crate::tap::{self, Report};

pub enum Subject {
    /// The pinned upstream build, run from its own build tree.
    Oracle,
    /// `commands` go to `xgit`, everything else to the oracle.
    Routed { xgit: PathBuf, commands: Vec<String> },
    /// A prefix's `bin` directory with every C Git out of reach.
    Pure(PathBuf),
}

/// Scripts that may run at once on this machine, whoever started them. Oversubscription
/// would turn correct commands into timeouts.
pub fn slots() -> usize {
    let cores = std::thread::available_parallelism().map_or(4, usize::from);
    (cores * 2 / 3).max(1)
}

/// The slots a run may use, best first. An agent waits on a run of a few scripts, so a
/// quarter of the slots is kept for those; an acceptance run may use the rest, and a full run,
/// which lasts over an hour, only half.
fn slot_order(slots: usize, scripts: usize) -> Vec<usize> {
    let limit = match scripts {
        0..=5 => return (0..slots).rev().collect(),
        6..=150 => slots * 3 / 4,
        _ => slots / 2,
    };
    (0..limit.max(1)).rev().collect()
}

/// Waits for one of the shared slots; it is free again when the file closes, even if this
/// process dies.
fn slot(directory: &Path, scripts: usize) -> Result<File, String> {
    let fail = |e: std::io::Error| format!("{}: {e}", directory.display());
    fs::create_dir_all(directory).map_err(fail)?;
    loop {
        for number in slot_order(slots(), scripts) {
            let file = File::create(directory.join(number.to_string())).map_err(fail)?;
            if file.try_lock().is_ok() {
                return Ok(file);
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub struct Job {
    pub script: String,
    pub timeout: Duration,
}

pub struct Outcome {
    pub script: String,
    pub report: Report,
    pub timed_out: bool,
    pub elapsed: Duration,
}

struct Installed {
    bin: PathBuf,
    /// Overrides the subject's own exec path.
    exec: Option<PathBuf>,
}

pub struct Runner<'a> {
    pub layout: &'a Layout,
    pub profile: Profile,
    pub subject: Subject,
    /// Extra `test-lib.sh` options, such as `-v` for diagnosis.
    pub options: Vec<String>,
    /// Receives `<script>.out` (TAP), `<script>.err` and `<script>.log` (verbose).
    pub logs: PathBuf,
}

impl Runner<'_> {
    pub fn run(&self, jobs: &[Job], width: usize, done: impl Fn(&Outcome) + Sync) -> Result<Vec<Outcome>, String> {
        let tree = self.layout.oracle_tree(self.profile);
        require(&tree.join("t/helper/test-tool"), "make oracle")?;
        verify_pristine(&tree)?;
        let installed = match &self.subject {
            Subject::Oracle => None,
            Subject::Pure(bin) => {
                require(&bin.join("git"), "make prefix")?;
                Some(Installed { bin: bin.clone(), exec: None })
            }
            Subject::Routed { xgit, commands } => Some(self.route(&tree, xgit, commands)?),
        };
        fs::create_dir_all(&self.logs).map_err(|e| format!("{}: {e}", self.logs.display()))?;
        let next = AtomicUsize::new(0);
        let outcomes = Mutex::new(Ok(Vec::with_capacity(jobs.len())));
        std::thread::scope(|scope| {
            for _ in 0..width.clamp(1, jobs.len().max(1)) {
                scope.spawn(|| {
                    while let Some(job) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let result = self.run_one(&tree, installed.as_ref(), job, jobs.len());
                        if let Ok(outcome) = &result {
                            done(outcome);
                        }
                        let mut outcomes = outcomes.lock().unwrap_or_else(|e| e.into_inner());
                        match (&mut *outcomes, result) {
                            (Ok(all), Ok(outcome)) => all.push(outcome),
                            (Ok(_), Err(error)) => {
                                *outcomes = Err(error);
                                next.store(jobs.len(), Ordering::Relaxed);
                            }
                            (Err(_), _) => {}
                        }
                    }
                });
            }
        });
        if let Some(route) = installed.filter(|i| i.exec.is_some()).and_then(|i| i.bin.parent().map(Path::to_owned)) {
            remove_tree(&route);
        }
        let mut outcomes = outcomes.into_inner().unwrap_or_else(|e| e.into_inner())?;
        outcomes.sort_by(|a, b| a.script.cmp(&b.script));
        Ok(outcomes)
    }

    fn run_one(&self, tree: &Path, installed: Option<&Installed>, job: &Job, scripts: usize) -> Result<Outcome, String> {
        let _slot = slot(&self.layout.shared.join("slots"), scripts)?;
        let tests = tree.join("t");
        let native = self.layout.native_tests().join(format!("{}.sh", job.script));
        let script = if native.exists() { native } else { tests.join(format!("{}.sh", job.script)) };
        let number = job.script.split('-').next().unwrap_or(&job.script);
        let scratch = self.layout.shared.join("t").join(format!("{}-{number}", std::process::id()));
        remove_tree(&scratch);
        fs::create_dir_all(&scratch).map_err(|e| format!("{}: {e}", scratch.display()))?;

        let _ = fs::remove_file(self.logs.join(format!("{}.trace", job.script)));
        let log = |suffix: &str| {
            let path = self.logs.join(format!("{}.{suffix}", job.script));
            File::create(&path).map_err(|e| format!("{}: {e}", path.display()))
        };
        let mut command = self.shell(&scratch)?;
        command
            .arg(&script)
            .arg("--verbose-log")
            .args(&self.options)
            .current_dir(&tests)
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", &scratch)
            .env("TMPDIR", &scratch)
            .env("TERM", "dumb")
            .env("TEST_DIRECTORY", &tests)
            .env("TEST_OUTPUT_DIRECTORY", &scratch)
            .envs(self.profile.environment().iter().copied())
            .stdin(Stdio::null())
            .stdout(log("out")?)
            .stderr(log("err")?);
        if let Some(installed) = installed {
            command.env("GIT_TEST_INSTALLED", &installed.bin);
            if let Some(exec) = &installed.exec {
                command.env("GIT_TEST_EXEC_PATH", exec);
                command.env("CONFORM_TRACE", self.logs.join(format!("{}.trace", job.script)));
            }
        }

        let started = Instant::now();
        let mut group = Group::spawn(&mut command).map_err(|e| format!("{}: {e}", script.display()))?;
        let mut timed_out = false;
        while group.leader.try_wait().map_err(|e| format!("{}: {e}", job.script))?.is_none() {
            if started.elapsed() > job.timeout {
                timed_out = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let elapsed = started.elapsed();
        drop(group);
        let verbose = scratch.join("test-results").join(format!("{}.out", job.script));
        if verbose.exists() {
            let kept = self.logs.join(format!("{}.log", job.script));
            fs::copy(&verbose, &kept).map_err(|e| format!("{}: {e}", kept.display()))?;
        }
        remove_tree(&scratch);

        let out = self.logs.join(format!("{}.out", job.script));
        let bytes = fs::read(&out).map_err(|e| format!("{}: {e}", out.display()))?;
        let report = tap::parse(&String::from_utf8_lossy(&bytes));
        Ok(Outcome { script: job.script.clone(), report, timed_out, elapsed })
    }

    /// Builds a `bin` and exec-path pair in which every Git entry point is the router.
    fn route(&self, tree: &Path, xgit: &Path, commands: &[String]) -> Result<Installed, String> {
        let root = self.layout.shared.join("t").join(format!("{}-route", std::process::id()));
        remove_tree(&root);
        let (bin, exec) = (root.join("bin"), root.join("exec"));
        let fail = |path: &Path, e: std::io::Error| format!("{}: {e}", path.display());
        for directory in [&bin, &exec] {
            fs::create_dir_all(directory).map_err(|e| fail(directory, e))?;
        }
        let own = std::env::current_exe().map_err(|e| format!("cannot locate conform: {e}"))?;
        let router = root.join("git");
        fs::copy(own.with_file_name("git-route"), &router).map_err(|e| fail(&own, e))?;
        let oracle = tree.join("git");
        let mut routes = if commands.is_empty() { String::new() } else { xgit.display().to_string() };
        routes.push_str(&format!("\n{}\n{}\n", oracle.display(), commands.join("\n")));
        fs::write(root.join("routes"), routes).map_err(|e| fail(&root, e))?;

        for name in ["git", "scalar", "git-shell", "git-receive-pack", "git-upload-archive", "git-upload-pack"] {
            symlink(&router, bin.join(name)).map_err(|e| fail(&bin, e))?;
        }
        symlink(&router, exec.join("git")).map_err(|e| fail(&exec, e))?;
        for entry in fs::read_dir(tree).map_err(|e| fail(tree, e))? {
            let entry = entry.map_err(|e| fail(tree, e))?;
            let name = entry.file_name();
            let text = name.to_string_lossy();
            if !text.starts_with("git-") || text.contains('.') || !entry.path().is_file() {
                continue;
            }
            // Shell libraries are sourced by path, so they cannot be programs that route.
            let library = ["git-sh-setup", "git-sh-i18n", "git-mergetool--lib"].contains(&&*text);
            let target = if library { entry.path() } else { router.clone() };
            symlink(target, exec.join(&name)).map_err(|e| fail(&exec, e))?;
        }
        Ok(Installed { bin, exec: Some(exec) })
    }

    fn shell(&self, scratch: &Path) -> Result<Command, String> {
        let Subject::Pure(bin) = &self.subject else {
            return Ok(Command::new("/bin/sh"));
        };
        if !cfg!(target_os = "macos") {
            return Err("confining the subject away from C Git is only implemented on macOS".into());
        }
        let mut command = Command::new("/usr/bin/sandbox-exec");
        command.arg("-p").arg(confinement(bin, scratch)?).arg("/bin/sh");
        Ok(command)
    }
}

/// A policy that makes delegating to any other Git fail with EPERM instead of passing a
/// case. Programs named `git`, `git-*` or `scalar` run only from the subject's prefix and
/// from the scratch directory, where scripts write their own fixtures. The last match wins.
fn confinement(bin: &Path, scratch: &Path) -> Result<String, String> {
    let allowed = |path: &Path| {
        let path = fs::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let text = path.to_str().filter(|text| !text.contains(['"', '\\']));
        text.map(|text| format!("(subpath \"{text}\")")).ok_or(format!("unusable path {}", path.display()))
    };
    let prefix = bin.parent().ok_or("the subject has no prefix")?;
    Ok(format!(
        "(version 1)(allow default)\
         (deny process-exec (regex #\"/(git|git-[^/]*|scalar)$\"))\
         (allow process-exec {}{})",
        allowed(prefix)?,
        allowed(scratch)?
    ))
}

/// An edited test tree would let a lane move the goalposts.
fn verify_pristine(tree: &Path) -> Result<(), String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(tree)
        .args(["status", "--porcelain", "--untracked-files=normal"])
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if output.status.success() && output.stdout.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{} differs from its pin; run `make oracle-reset`\n{}",
        tree.display(),
        String::from_utf8_lossy(&output.stdout)
    ))
}

/// Leaders of the process groups this run started. Scripts leave the terminal's group, so
/// an interrupt reaches them only through here.
static GROUPS: Mutex<BTreeSet<u32>> = Mutex::new(BTreeSet::new());

/// One script and everything it started; all of it dies with this value.
struct Group {
    leader: Child,
}

impl Group {
    fn spawn(command: &mut Command) -> std::io::Result<Self> {
        let mut groups = GROUPS.lock().unwrap_or_else(|e| e.into_inner());
        let leader = command.process_group(0).spawn()?;
        groups.insert(leader.id());
        Ok(Self { leader })
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        let mut groups = GROUPS.lock().unwrap_or_else(|e| e.into_inner());
        kill_group(self.leader.id());
        let _ = self.leader.wait();
        groups.remove(&self.leader.id());
    }
}

/// Makes an interrupt stop the scripts and remove their scratch before conform dies.
pub fn stop_on_signals(layout: &Layout) -> Result<(), String> {
    let mut signals = Signals::new([SIGHUP, SIGINT, SIGTERM]).map_err(|e| format!("signals: {e}"))?;
    let scratch = layout.shared.join("t");
    std::thread::spawn(move || {
        for signal in signals.forever() {
            let groups = GROUPS.lock().unwrap_or_else(|e| e.into_inner());
            groups.iter().copied().for_each(kill_group);
            let own = format!("{}-", std::process::id());
            for entry in fs::read_dir(&scratch).into_iter().flatten().flatten() {
                if entry.file_name().to_string_lossy().starts_with(&own) {
                    remove_tree(&entry.path());
                }
            }
            let _ = emulate_default_handler(signal);
        }
    });
    Ok(())
}

fn kill_group(leader: u32) {
    let _ = Command::new("/bin/kill")
        .args(["-KILL", "--", &format!("-{leader}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn remove_tree(path: &Path) {
    if path.exists() && fs::remove_dir_all(path).is_err() {
        let _ = Command::new("/bin/chmod").args(["-R", "u+rwx"]).arg(path).stderr(Stdio::null()).status();
        let _ = fs::remove_dir_all(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn longer_runs_leave_slots_that_shorter_runs_try_first() {
        assert_eq!(slot_order(12, 1)[..3], [11, 10, 9]);
        assert_eq!(slot_order(12, 1).len(), 12);
        assert_eq!(slot_order(12, 40), (0..9).rev().collect::<Vec<_>>());
        assert_eq!(slot_order(12, 900), (0..6).rev().collect::<Vec<_>>());
        assert_eq!(slot_order(1, 900), [0]);
    }
}
