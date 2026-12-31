//! Destructive-operation safety qualification through xgit alone: interrupted
//! operations, concurrent mutations, repository corruption and recovery.

use std::fs::{self, File};
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(180);

fn program(name: &str, candidates: &[&str]) -> String {
    candidates
        .iter()
        .find(|path| Path::new(path).exists())
        .map_or_else(|| name.to_owned(), |path| (*path).to_owned())
}

fn send_signal(pid: u32, signal: &str) {
    let kill = program("kill", &["/bin/kill", "/usr/bin/kill"]);
    let _ = Command::new(kill)
        .args([signal, &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn process_table() -> Vec<(u32, u32, String)> {
    let ps = program("ps", &["/bin/ps", "/usr/bin/ps"]);
    let Ok(output) = Command::new(ps).args(["-ww", "-eo", "pid=,ppid=,command="]).output() else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let mut table = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let (pid, rest) = split_token(line);
        let (ppid, command) = split_token(rest);
        if let (Ok(pid), Ok(ppid)) = (pid.parse::<u32>(), ppid.parse::<u32>()) {
            table.push((pid, ppid, command.to_owned()));
        }
    }
    table
}

fn split_token(line: &str) -> (&str, &str) {
    let line = line.trim_start();
    match line.find(char::is_whitespace) {
        Some(at) => (&line[..at], line[at..].trim_start()),
        None => (line, ""),
    }
}

fn descendants(root: u32) -> Vec<u32> {
    let table = process_table();
    let mut found = Vec::new();
    let mut frontier = vec![root];
    while let Some(parent) = frontier.pop() {
        for &(pid, ppid, _) in &table {
            if ppid == parent && pid != root && !found.contains(&pid) {
                found.push(pid);
                frontier.push(pid);
            }
        }
    }
    found
}

fn matching_descendants(root: u32, needle: &str) -> Option<Vec<u32>> {
    let table = process_table();
    let mut found = Vec::new();
    let mut frontier = vec![root];
    while let Some(parent) = frontier.pop() {
        for &(pid, ppid, _) in &table {
            if ppid == parent && pid != root && !found.contains(&pid) {
                found.push(pid);
                frontier.push(pid);
            }
        }
    }
    let matched = found
        .iter()
        .any(|pid| table.iter().any(|(id, _, command)| id == pid && command.contains(needle)));
    matched.then_some(found)
}

fn wait_matching_descendants(root: u32, needle: &str, what: &str) -> Vec<u32> {
    let mut result = None;
    wait_until(what, || {
        result = matching_descendants(root, needle);
        result.is_some()
    });
    result.unwrap()
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn sh_quote(text: &str) -> String {
    let mut quoted = String::from("'");
    for character in text.chars() {
        if character == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(character);
        }
    }
    quoted.push('\'');
    quoted
}

fn incompressible(length: usize, seed: u64) -> Vec<u8> {
    let mut state = seed | 1;
    let mut bytes = Vec::with_capacity(length);
    for _ in 0..length {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        bytes.push((state >> 24) as u8);
    }
    bytes
}

#[derive(Clone)]
struct Blocker {
    script: PathBuf,
    marker: PathBuf,
    release: PathBuf,
    pid_file: PathBuf,
}

impl Blocker {
    fn wait_started(&self) {
        wait_until("blocking child to start", || self.marker.exists());
    }

    fn release(&self) {
        let _ = fs::write(&self.release, b"");
    }

    fn command(&self) -> String {
        format!("sh {}", sh_quote(self.script.to_str().unwrap()))
    }

    fn install_hook(&self, repo: &Repo, name: &str) {
        install_hook_file(self, &repo.git("hooks"), name);
    }
}

struct World {
    root: PathBuf,
    home: PathBuf,
    blockers: Vec<Blocker>,
}

impl World {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("xgit-safety-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("home")).unwrap();
        fs::write(root.join("home/gitconfig"), "").unwrap();
        let root = fs::canonicalize(&root).unwrap();
        let home = root.join("home");
        Self { root, home, blockers: Vec::new() }
    }

    fn repo(&self, name: &str) -> Repo {
        Repo { home: self.home.clone(), ceiling: self.root.clone(), path: self.root.join(name) }
    }

    fn init(&self, name: &str) -> Repo {
        fs::create_dir_all(self.root.join(name)).unwrap();
        let repo = self.repo(name);
        repo.ok(&["init", "-q", "-b", "main", "."]);
        repo
    }

    fn init_bare(&self, name: &str) -> Repo {
        fs::create_dir_all(self.root.join(name)).unwrap();
        let repo = self.repo(name);
        repo.ok(&["init", "-q", "--bare", "."]);
        repo
    }

    fn blocker(&mut self, name: &str) -> Blocker {
        let directory = self.root.join("blockers");
        fs::create_dir_all(&directory).unwrap();
        let script = directory.join(format!("{name}.sh"));
        let marker = directory.join(format!("{name}.marker"));
        let release = directory.join(format!("{name}.release"));
        let pid_file = directory.join(format!("{name}.pid"));
        let body = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$$\" > {}\n: > {}\ncount=0\nwhile [ ! -e {} ] && [ \"$count\" -lt 3000 ]; do\n\tsleep 0.02\n\tcount=$((count + 1))\ndone\n",
            sh_quote(pid_file.to_str().unwrap()),
            sh_quote(marker.to_str().unwrap()),
            sh_quote(release.to_str().unwrap()),
        );
        fs::write(&script, body).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let blocker = Blocker { script, marker, release, pid_file };
        self.blockers.push(blocker.clone());
        blocker
    }

    fn init_with(&self, name: &str, extra: &[&str]) -> Repo {
        fs::create_dir_all(self.root.join(name)).unwrap();
        let repo = self.repo(name);
        let mut arguments = vec!["init", "-q", "-b", "main"];
        arguments.extend_from_slice(extra);
        arguments.push(".");
        repo.ok(&arguments);
        repo
    }
}

impl Drop for World {
    fn drop(&mut self) {
        for blocker in &self.blockers {
            blocker.release();
            if let Ok(text) = fs::read_to_string(&blocker.pid_file)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                send_signal(pid, "-KILL");
            }
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct Repo {
    home: PathBuf,
    ceiling: PathBuf,
    path: PathBuf,
}

struct Running {
    child: Child,
    pid: u32,
    stdout: PathBuf,
    stderr: PathBuf,
}

struct Finished {
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

impl Finished {
    fn combined(&self) -> String {
        format!("{}{}", self.stdout, self.stderr)
    }
}

impl Running {
    fn signal_tree(&mut self, signal: &str) {
        let children = descendants(self.pid);
        send_signal(self.pid, signal);
        for pid in children {
            send_signal(pid, signal);
        }
    }

    fn wait_for_exit(&mut self, what: &str) -> ExitStatus {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            if Instant::now() >= deadline {
                self.signal_tree("-KILL");
                let status = self.child.wait().unwrap();
                let stderr = fs::read_to_string(&self.stderr).unwrap_or_default();
                panic!("{what} did not exit within {TIMEOUT:?} ({status:?}):\n{stderr}");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn collect(&self, status: ExitStatus) -> Finished {
        Finished {
            status,
            stdout: fs::read_to_string(&self.stdout).unwrap_or_default(),
            stderr: fs::read_to_string(&self.stderr).unwrap_or_default(),
        }
    }

    fn wait(mut self, what: &str) -> Finished {
        let status = self.wait_for_exit(what);
        self.collect(status)
    }

    fn kill(mut self, what: &str) -> Finished {
        self.signal_tree("-KILL");
        let status = self.wait_for_exit(what);
        self.collect(status)
    }

    fn kill_direct(mut self, what: &str) -> Finished {
        send_signal(self.pid, "-KILL");
        let status = self.wait_for_exit(what);
        self.collect(status)
    }

    fn kill_with(mut self, children: Vec<u32>, what: &str) -> Finished {
        send_signal(self.pid, "-KILL");
        for pid in children {
            send_signal(pid, "-KILL");
        }
        let status = self.wait_for_exit(what);
        self.collect(status)
    }

    fn terminate(mut self, what: &str) -> Finished {
        send_signal(self.pid, "-TERM");
        let status = self.wait_for_exit(what);
        self.collect(status)
    }
}

impl Repo {
    fn path(&self, relative: &str) -> PathBuf {
        self.path.join(relative)
    }

    fn git(&self, relative: &str) -> PathBuf {
        self.path.join(".git").join(relative)
    }

    fn exists(&self, relative: &str) -> bool {
        self.path(relative).exists()
    }

    fn write(&self, relative: &str, text: &str) {
        self.write_bytes(relative, text.as_bytes());
    }

    fn write_bytes(&self, relative: &str, bytes: &[u8]) {
        let path = self.path(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        if path.exists() {
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o644));
        }
        fs::write(path, bytes).unwrap();
    }

    fn read(&self, relative: &str) -> String {
        fs::read_to_string(self.path(relative)).unwrap()
    }

    fn command_in(&self, directory: &Path, arguments: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_xgit"));
        command
            .args(arguments)
            .stdin(Stdio::null())
            .current_dir(directory)
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join("xdg"))
            .env("GIT_CONFIG_GLOBAL", self.home.join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CEILING_DIRECTORIES", &self.ceiling)
            .env("GIT_TEST_FSYNC", "false")
            .env("GIT_AUTHOR_NAME", "Safety Tester")
            .env("GIT_AUTHOR_EMAIL", "safety@example.com")
            .env("GIT_COMMITTER_NAME", "Safety Tester")
            .env("GIT_COMMITTER_EMAIL", "safety@example.com")
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .env("GIT_COMMITTER_DATE", "1700000000 +0000")
            .env("TZ", "UTC")
            .env("LANG", "C");
        command
    }

    fn command(&self, arguments: &[&str]) -> Command {
        self.command_in(&self.path, arguments)
    }

    fn run(&self, arguments: &[&str]) -> Output {
        self.command(arguments).output().unwrap()
    }

    fn ok(&self, arguments: &[&str]) -> String {
        let output = self.run(arguments);
        assert!(
            output.status.success(),
            "xgit {arguments:?} failed: {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn ok_stdin(&self, arguments: &[&str], input: &[u8]) -> String {
        let mut child = self
            .command(arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "xgit {arguments:?} failed: {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn fails(&self, arguments: &[&str]) -> Output {
        let output = self.run(arguments);
        assert!(!output.status.success(), "xgit {arguments:?} unexpectedly succeeded");
        assert!(output.status.code().is_some(), "xgit {arguments:?} died by signal {:?}", output.status.signal());
        assert!(!String::from_utf8_lossy(&output.stderr).contains("panicked at"), "xgit {arguments:?} panicked");
        output
    }

    fn fsck_clean(&self) {
        let output = self.run(&["fsck", "--no-dangling"]);
        let text = format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        assert!(output.status.success(), "fsck failed: {}\n{text}", output.status);
        assert!(!text.contains("error:") && !text.contains("fatal:"), "fsck reported problems:\n{text}");
    }

    fn fsck_fails(&self) -> String {
        let output = self.run(&["fsck", "--no-dangling"]);
        let text = format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        assert!(!output.status.success(), "fsck unexpectedly succeeded:\n{text}");
        assert!(output.status.code().is_some(), "fsck died by signal {:?}", output.status.signal());
        assert!(!text.contains("panicked at"), "fsck panicked:\n{text}");
        text
    }

    fn head(&self) -> String {
        self.ok(&["rev-parse", "HEAD"]).trim().to_owned()
    }

    fn branch_oid(&self, name: &str) -> String {
        self.ok(&["rev-parse", &format!("refs/heads/{name}")]).trim().to_owned()
    }

    fn status(&self) -> String {
        self.ok(&["status", "--porcelain"])
    }

    fn status_clean(&self) {
        assert_eq!(self.status(), "", "worktree is not clean");
    }

    fn commit(&self, changes: &[(&str, &str)], message: &str) -> String {
        let mut arguments = vec!["add"];
        for (name, content) in changes {
            self.write(name, content);
            arguments.push(name);
        }
        self.ok(&arguments);
        self.ok(&["commit", "-q", "-m", message]);
        self.head()
    }

    fn output_stdin(&self, arguments: &[&str], input: &[u8]) -> Output {
        let mut child = self
            .command(arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        child.wait_with_output().unwrap()
    }

    fn pack_entries(&self) -> Vec<String> {
        let directory = self.git("objects/pack");
        let Ok(entries) = fs::read_dir(directory) else { return Vec::new() };
        let mut names: Vec<String> = entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn chmod_writable(&self, relative: &str) {
        let path = self.git(relative);
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(permissions.mode() | 0o200);
        fs::set_permissions(path, permissions).unwrap();
    }

    fn write_git(&self, relative: &str, bytes: &[u8]) {
        self.chmod_writable(relative);
        fs::write(self.git(relative), bytes).unwrap();
    }

    fn fast_import(&self, commits: usize) {
        let mut stream = String::from("blob\nmark :1\ndata 6\nhello\n");
        for index in 1..=commits {
            let message = format!("c{index}");
            stream.push_str(&format!(
                "commit refs/heads/main\nmark :{}\nauthor Safety Tester <safety@example.com> {} +0000\ncommitter Safety Tester <safety@example.com> {} +0000\ndata {}\n{}\nM 100644 :1 f.txt\n\n",
                index + 1,
                1700000000 + index,
                1700000000 + index,
                message.len(),
                message
            ));
        }
        self.ok_stdin(&["fast-import", "--quiet"], stream.as_bytes());
    }

    fn spawn(&self, arguments: &[&str], label: &str) -> Running {
        let logs = self.ceiling.join("logs");
        fs::create_dir_all(&logs).unwrap();
        let stdout = logs.join(format!("{label}.out"));
        let stderr = logs.join(format!("{label}.err"));
        let mut command = self.command(arguments);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::from(File::create(&stdout).unwrap()))
            .stderr(Stdio::from(File::create(&stderr).unwrap()));
        let child = command.spawn().unwrap();
        Running { pid: child.id(), child, stdout, stderr }
    }

    fn spawn_stdin(&self, arguments: &[&str], label: &str) -> Running {
        let logs = self.ceiling.join("logs");
        fs::create_dir_all(&logs).unwrap();
        let stdout = logs.join(format!("{label}.out"));
        let stderr = logs.join(format!("{label}.err"));
        let mut command = self.command(arguments);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::from(File::create(&stdout).unwrap()))
            .stderr(Stdio::from(File::create(&stderr).unwrap()));
        let child = command.spawn().unwrap();
        Running { pid: child.id(), child, stdout, stderr }
    }
}

fn install_hook_file(blocker: &Blocker, directory: &Path, name: &str) {
    fs::create_dir_all(directory).unwrap();
    let path = directory.join(name);
    fs::copy(&blocker.script, &path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn is_temp_file(name: &str) -> bool {
    name.contains("tmp_pack")
        || name.contains("tmp_index")
        || name.contains("tmp_metadata")
        || name.starts_with(".tmp-")
        || name.starts_with(".tmp_")
}

fn is_pack_temp(name: &str) -> bool {
    name.contains("tmp_pack") || name.starts_with(".tmp_pack_") || name.starts_with(".tmp-")
}

fn wait_new_temp(repo: &Repo, known: &[String], what: &str) -> Vec<String> {
    wait_until(what, || {
        repo.pack_entries().iter().any(|name| is_pack_temp(name) && !known.contains(name))
    });
    repo.pack_entries()
}

fn assert_lock_rejected(repo: &Repo, arguments: &[&str], lock: &str) {
    let output = repo.fails(arguments);
    let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
    assert!(stderr.contains("lock"), "xgit {arguments:?} did not report a lock error: {stderr}");
    assert!(repo.exists(lock), "{lock} was removed by xgit {arguments:?}");
}

#[test]
fn sigkill_commit_during_editor_and_hook_is_recoverable() {
    let mut world = World::new("commit-kill");
    let editor = world.blocker("commit-editor");
    let hook = world.blocker("commit-hook");
    let repo = world.init("repo");
    repo.commit(&[("a.txt", "one\n")], "first");
    let before = repo.head();

    repo.write("b.txt", "two\n");
    repo.ok(&["add", "b.txt"]);
    let editor_config = format!("core.editor={}", editor.command());
    let running = repo.spawn(&["-c", &editor_config, "commit"], "commit-editor");
    editor.wait_started();
    let finished = running.kill("commit in editor");
    assert_eq!(finished.status.signal(), Some(9), "{}", finished.combined());
    editor.release();
    assert_eq!(repo.head(), before, "a killed commit must not move HEAD");
    assert_eq!(repo.ok(&["status", "--porcelain"]), "A  b.txt\n", "staged change survives");
    repo.fsck_clean();
    if repo.exists(".git/index.lock") {
        assert_lock_rejected(&repo, &["commit", "-q", "-m", "second"], ".git/index.lock");
        fs::remove_file(repo.git("index.lock")).unwrap();
    }
    repo.ok(&["commit", "-q", "-m", "second"]);
    assert_ne!(repo.head(), before);
    repo.status_clean();
    repo.fsck_clean();

    hook.install_hook(&repo, "pre-commit");
    repo.write("c.txt", "three\n");
    repo.ok(&["add", "c.txt"]);
    let before_hook = repo.head();
    let running = repo.spawn(&["commit", "-q", "-m", "third"], "commit-hook");
    hook.wait_started();
    let finished = running.kill("commit in pre-commit hook");
    assert_eq!(finished.status.signal(), Some(9), "{}", finished.combined());
    hook.release();
    fs::remove_file(repo.git("hooks/pre-commit")).unwrap();
    assert_eq!(repo.head(), before_hook, "a killed commit must not move HEAD");
    repo.fsck_clean();
    if repo.exists(".git/index.lock") {
        assert_lock_rejected(&repo, &["commit", "-q", "-m", "third"], ".git/index.lock");
        fs::remove_file(repo.git("index.lock")).unwrap();
    }
    repo.ok(&["commit", "-q", "-m", "third"]);
    assert_ne!(repo.head(), before_hook);
    repo.status_clean();
    repo.fsck_clean();
}

fn diverged_branches(repo: &Repo) {
    repo.commit(&[("shared.txt", "base\n")], "base");
    repo.ok(&["checkout", "-q", "-b", "topic"]);
    repo.commit(&[("topic.txt", "topic one\n")], "topic1");
    repo.commit(&[("topic.txt", "topic two\n")], "topic2");
    repo.ok(&["checkout", "-q", "main"]);
    repo.commit(&[("main.txt", "main one\n")], "main1");
    repo.ok(&["checkout", "-q", "topic"]);
}

#[test]
fn sigkill_rebase_mid_replay_then_abort_restores_head_and_worktree() {
    let mut world = World::new("rebase-kill");
    let exec = world.blocker("rebase-exec");
    let repo = world.init("repo");
    diverged_branches(&repo);
    let topic = repo.head();
    let main = repo.branch_oid("main");
    let exec_command = exec.command();
    let running = repo.spawn(
        &["-c", "sequence.editor=true", "rebase", "-i", "--exec", &exec_command, "main"],
        "rebase-exec",
    );
    exec.wait_started();
    assert!(repo.git("rebase-merge").is_dir(), "rebase state exists while replay is stopped");
    let finished = running.kill("rebase in exec");
    assert_eq!(finished.status.signal(), Some(9), "{}", finished.combined());
    exec.release();
    assert!(repo.git("rebase-merge").is_dir(), "killed rebase keeps its state directory for recovery");
    assert!(repo.run(&["symbolic-ref", "-q", "HEAD"]).status.code().is_some_and(|code| code != 0));
    repo.fsck_clean();
    repo.ok(&["rebase", "--abort"]);
    assert_eq!(repo.head(), topic, "abort restores the original branch tip");
    assert_eq!(repo.ok(&["symbolic-ref", "HEAD"]).trim(), "refs/heads/topic");
    assert_eq!(repo.branch_oid("main"), main);
    repo.status_clean();
    assert!(!repo.git("rebase-merge").exists());
    repo.fsck_clean();
    repo.commit(&[("after.txt", "after\n")], "after abort");
    assert_ne!(repo.head(), topic);
    repo.fsck_clean();
}

#[test]
fn sigterm_rebase_exits_by_signal_and_abort_restores_state() {
    let mut world = World::new("rebase-term");
    let exec = world.blocker("rebase-term-exec");
    let repo = world.init("repo");
    diverged_branches(&repo);
    let topic = repo.head();
    let exec_command = exec.command();
    let running = repo.spawn(
        &["-c", "sequence.editor=true", "rebase", "-i", "--exec", &exec_command, "main"],
        "rebase-term",
    );
    exec.wait_started();
    let finished = running.terminate("rebase in exec");
    assert_eq!(finished.status.signal(), Some(15), "{}", finished.combined());
    exec.release();
    repo.fsck_clean();
    if repo.git("rebase-merge").is_dir() {
        repo.ok(&["rebase", "--abort"]);
    }
    assert_eq!(repo.head(), topic);
    assert_eq!(repo.ok(&["symbolic-ref", "HEAD"]).trim(), "refs/heads/topic");
    repo.status_clean();
    repo.fsck_clean();
}

#[test]
fn rebase_conflict_stop_aborts_and_continues() {
    let world = World::new("rebase-conflict");
    let repo = world.init("repo");
    repo.commit(&[("shared.txt", "base\n")], "base");
    repo.ok(&["checkout", "-q", "-b", "topic"]);
    let topic = repo.commit(&[("shared.txt", "topic\n")], "topic");
    repo.ok(&["checkout", "-q", "main"]);
    let main = repo.commit(&[("shared.txt", "main\n")], "main");
    repo.ok(&["checkout", "-q", "topic"]);

    let conflict = repo.fails(&["rebase", "main"]);
    assert_eq!(conflict.status.code(), Some(1));
    assert!(repo.git("rebase-merge").is_dir());
    assert!(repo.read("shared.txt").contains("<<<<<<<"));
    assert!(repo.status().contains("UU shared.txt"), "{}", repo.status());
    repo.fsck_clean();
    repo.ok(&["rebase", "--abort"]);
    assert_eq!(repo.head(), topic);
    repo.status_clean();
    assert!(!repo.git("rebase-merge").exists());

    let conflict = repo.fails(&["rebase", "main"]);
    assert_eq!(conflict.status.code(), Some(1));
    repo.write("shared.txt", "resolved\n");
    repo.ok(&["add", "shared.txt"]);
    let continued = repo.run(&["-c", "core.editor=true", "rebase", "--continue"]);
    assert!(continued.status.success(), "{}", String::from_utf8_lossy(&continued.stderr));
    assert_ne!(repo.head(), topic);
    assert_ne!(repo.head(), main);
    let head = repo.head();
    assert!(repo.run(&["merge-base", "--is-ancestor", &main, &head]).status.success());
    assert_eq!(repo.read("shared.txt"), "resolved\n");
    repo.status_clean();
    assert!(!repo.git("rebase-merge").exists());
    repo.fsck_clean();
    repo.commit(&[("final.txt", "final\n")], "after continue");
    repo.fsck_clean();
}

#[test]
fn sigkill_pack_objects_and_stale_temp_pack_are_recoverable() {
    let world = World::new("pack-objects-kill");
    let repo = world.init("repo");
    repo.commit(&[("a.txt", "alpha\n"), ("dir/b.txt", "beta\n")], "initial");
    let objects = repo.ok(&["rev-list", "--objects", "main"]);

    let running = repo.spawn_stdin(&["pack-objects", ".git/objects/pack/pack"], "pack-objects-kill");
    let finished = running.kill_direct("pack-objects");
    assert_eq!(finished.status.signal(), Some(9), "{}", finished.combined());
    let after_kill = repo.pack_entries();
    assert!(
        !after_kill.iter().any(|name| name.ends_with(".pack")),
        "a killed pack-objects must not publish a pack: {after_kill:?}"
    );
    repo.ok(&["log", "--oneline"]);
    repo.fsck_clean();

    let running = repo.spawn_stdin(&["pack-objects", ".git/objects/pack/pack"], "pack-objects-term");
    let finished = running.terminate("pack-objects");
    assert_eq!(finished.status.signal(), Some(15), "{}", finished.combined());
    repo.fsck_clean();

    let stale = repo.git("objects/pack/.tmp_pack_leftover");
    fs::write(&stale, b"partial").unwrap();
    let packed = repo.ok_stdin(&["pack-objects", ".git/objects/pack/pack"], objects.as_bytes());
    let stem = packed.trim();
    assert_eq!(stem.len(), 40);
    let pack = format!("pack-{stem}.pack");
    assert!(repo.git(&format!("objects/pack/{pack}")).is_file());
    repo.fsck_clean();
    repo.ok(&["gc", "-q"]);
    repo.ok(&["log", "--oneline"]);
    repo.ok(&["repack", "-ad", "-q"]);
    repo.ok(&["log", "--oneline"]);
    repo.fsck_clean();
}

#[test]
fn sigkill_index_pack_streaming_leaves_temp_and_next_index_pack_works() {
    let world = World::new("index-pack-kill");
    let repo = world.init("repo");
    let head = repo.commit(&[("a.txt", "alpha\n"), ("dir/b.txt", "beta\n")], "initial");
    let objects = repo.ok(&["rev-list", "--objects", &head]);
    let packed = repo.output_stdin(&["pack-objects", "--stdout"], objects.as_bytes());
    assert!(packed.status.success(), "{}", String::from_utf8_lossy(&packed.stderr));
    let pack = packed.stdout;
    assert!(pack.len() > 32);

    let mut running = repo.spawn_stdin(&["index-pack", "--stdin"], "index-pack-kill");
    let mut stdin = running.child.stdin.take().unwrap();
    stdin.write_all(&pack[..pack.len().min(16)]).unwrap();
    stdin.flush().unwrap();
    wait_until("index-pack temporary pack", || {
        repo.pack_entries().iter().any(|name| name.starts_with("tmp_pack_"))
    });
    let finished = running.kill_direct("index-pack");
    assert_eq!(finished.status.signal(), Some(9), "{}", finished.combined());
    drop(stdin);
    let after_kill = repo.pack_entries();
    assert!(
        after_kill.iter().any(|name| name.starts_with("tmp_pack_")),
        "SIGKILL leaves index-pack's temporary pack: {after_kill:?}"
    );
    repo.fsck_clean();

    let installed = repo.ok_stdin(&["index-pack", "--stdin"], &pack);
    assert!(installed.contains("pack\t") || installed.trim().len() == 40, "{installed}");
    assert!(repo.run(&["cat-file", "-t", &head]).status.success());
    assert_eq!(repo.ok(&["cat-file", "-p", &format!("{head}:a.txt")]), "alpha\n");
    repo.fsck_clean();
    repo.ok(&["gc", "-q"]);
    repo.fsck_clean();

    let known: Vec<String> = after_kill.iter().filter(|name| is_temp_file(name)).cloned().collect();
    let mut running = repo.spawn_stdin(&["index-pack", "--stdin"], "index-pack-term");
    let mut stdin = running.child.stdin.take().unwrap();
    stdin.write_all(&pack[..pack.len().min(16)]).unwrap();
    stdin.flush().unwrap();
    wait_new_temp(&repo, &known, "second index-pack temporary pack");
    let finished = running.terminate("index-pack");
    assert_eq!(finished.status.signal(), Some(15), "{}", finished.combined());
    drop(stdin);
    let after_term = repo.pack_entries();
    let novel: Vec<&String> = after_term
        .iter()
        .filter(|name| is_temp_file(name) && !known.contains(name))
        .collect();
    assert!(novel.is_empty(), "SIGTERM removes index-pack's temporary pack: {after_term:?}");
    repo.fsck_clean();
}

#[test]
fn sigkill_gc_and_repack_mid_pack_leave_repository_recoverable() {
    let world = World::new("gc-repack-kill");
    let repo = world.init("repo");
    repo.write_bytes("big.bin", &incompressible(2 * 1024 * 1024, 0x9e37));
    repo.ok(&["add", "big.bin"]);
    repo.ok(&["commit", "-q", "-m", "big"]);
    let head = repo.head();

    let running = repo.spawn(&["gc", "-q"], "gc-kill");
    let children = wait_matching_descendants(running.pid, "pack-objects", "gc to start pack-objects");
    let finished = running.kill_with(children, "gc");
    assert_eq!(finished.status.signal(), Some(9), "{}", finished.combined());
    assert!(repo.run(&["cat-file", "-t", &head]).status.success());
    repo.ok(&["log", "--oneline"]);
    repo.fsck_clean();
    repo.ok(&["gc", "-q"]);
    repo.fsck_clean();
    assert!(repo.run(&["cat-file", "-t", &head]).status.success());

    repo.write_bytes("big2.bin", &incompressible(2 * 1024 * 1024, 0x7f4a));
    repo.ok(&["add", "big2.bin"]);
    repo.ok(&["commit", "-q", "-m", "big two"]);
    let before = repo.pack_entries();
    let old_packs: Vec<&String> = before.iter().filter(|name| name.starts_with("pack-") && name.ends_with(".pack")).collect();
    assert!(!old_packs.is_empty(), "expected a pack before repack: {before:?}");
    let running = repo.spawn(&["repack", "-ad", "-q"], "repack-kill");
    let children = wait_matching_descendants(running.pid, "pack-objects", "repack to start pack-objects");
    let finished = running.kill_with(children, "repack");
    assert_eq!(finished.status.signal(), Some(9), "{}", finished.combined());
    let after_kill = repo.pack_entries();
    for pack in &old_packs {
        assert!(after_kill.contains(pack), "a killed repack must not delete existing pack {pack}: {after_kill:?}");
    }
    let head = repo.head();
    assert!(repo.run(&["cat-file", "-t", &head]).status.success());
    repo.ok(&["log", "--oneline"]);
    repo.fsck_clean();
    repo.ok(&["repack", "-ad", "-q"]);
    repo.ok(&["log", "--oneline"]);
    let head = repo.head();
    assert!(repo.run(&["cat-file", "-t", &head]).status.success());
    repo.fsck_clean();
}

#[test]
fn sigkill_maintenance_run_leaves_lock_that_next_run_respects() {
    let world = World::new("maintenance-kill");
    let repo = world.init("repo");
    repo.write_bytes("big.bin", &incompressible(2 * 1024 * 1024, 0x1234));
    repo.ok(&["add", "big.bin"]);
    repo.ok(&["commit", "-q", "-m", "big"]);
    let head = repo.head();

    let running = repo.spawn(&["maintenance", "run", "--task=gc"], "maintenance-kill");
    let children = wait_matching_descendants(running.pid, "pack-objects", "maintenance to start pack-objects");
    let finished = running.kill_with(children, "maintenance");
    assert_eq!(finished.status.signal(), Some(9), "{}", finished.combined());
    assert!(repo.git("objects/maintenance.lock").exists(), "maintenance lock survives the kill");
    assert!(repo.run(&["cat-file", "-t", &head]).status.success());
    repo.fsck_clean();

    let skipped = repo.run(&["maintenance", "run", "--task=gc"]);
    assert!(skipped.status.success(), "{}", String::from_utf8_lossy(&skipped.stderr));
    assert!(repo.git("objects/maintenance.lock").exists(), "a stale lock is never removed by another run");
    assert!(repo.run(&["cat-file", "-t", &head]).status.success());

    fs::remove_file(repo.git("objects/maintenance.lock")).unwrap();
    repo.ok(&["maintenance", "run", "--task=gc"]);
    assert!(!repo.git("objects/maintenance.lock").exists());
    assert!(repo.run(&["cat-file", "-t", &head]).status.success());
    repo.fsck_clean();
}

fn hostname() -> String {
    let program = program("hostname", &["/bin/hostname", "/usr/bin/hostname"]);
    let output = Command::new(program).output().ok();
    output
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "localhost".to_owned())
}

#[test]
fn stale_locks_are_reported_and_never_removed_by_xgit() {
    let world = World::new("stale-locks");
    let repo = world.init("repo");
    repo.commit(&[("a.txt", "one\n")], "first");
    let head = repo.head();

    let lock = repo.git("index.lock");
    fs::write(&lock, b"held\n").unwrap();
    repo.write("b.txt", "two\n");
    assert_lock_rejected(&repo, &["add", "b.txt"], ".git/index.lock");
    assert_lock_rejected(&repo, &["reset", "--hard"], ".git/index.lock");
    assert_lock_rejected(&repo, &["update-index", "--add", "b.txt"], ".git/index.lock");
    assert_eq!(fs::read_to_string(&lock).unwrap(), "held\n", "foreign lock content is untouched");
    assert_eq!(repo.head(), head);
    fs::remove_file(&lock).unwrap();
    repo.ok(&["add", "b.txt"]);

    let ref_lock = repo.git("refs/heads/main.lock");
    fs::write(&ref_lock, b"held\n").unwrap();
    assert_lock_rejected(&repo, &["update-ref", "refs/heads/main", &head], ".git/refs/heads/main.lock");
    let commit = repo.fails(&["commit", "-q", "-m", "locked"]);
    assert!(String::from_utf8_lossy(&commit.stderr).to_lowercase().contains("lock"));
    assert!(ref_lock.exists(), "the ref lock survives a failed commit");
    assert_eq!(fs::read_to_string(&ref_lock).unwrap(), "held\n");
    assert_eq!(repo.head(), head, "a commit blocked by a ref lock must not move HEAD");
    fs::remove_file(&ref_lock).unwrap();
    repo.ok(&["commit", "-q", "-m", "second"]);
    assert_ne!(repo.head(), head);
    repo.status_clean();
    repo.fsck_clean();

    repo.ok(&["pack-refs", "--all"]);
    let packed_lock = repo.git("packed-refs.lock");
    fs::write(&packed_lock, b"held\n").unwrap();
    assert_lock_rejected(&repo, &["pack-refs", "--all"], ".git/packed-refs.lock");
    fs::remove_file(&packed_lock).unwrap();
    repo.ok(&["pack-refs", "--all"]);

    let host = hostname();
    let live = format!("{} {host}\n", std::process::id());
    let gc_pid = repo.git("gc.pid");
    fs::write(&gc_pid, &live).unwrap();
    let output = repo.fails(&["gc", "-q"]);
    let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
    assert!(
        stderr.contains("already running") || stderr.contains("lock"),
        "gc did not report the running gc: {stderr}"
    );
    assert_eq!(fs::read_to_string(&gc_pid).unwrap(), live, "a live gc.pid is not removed or replaced");
    repo.fsck_clean();
    repo.ok(&["gc", "-q", "--force"]);
    assert!(!gc_pid.exists(), "a finished gc removes its pid file");
    repo.fsck_clean();

    let mut dead = Command::new("/bin/sh").args(["-c", "exit 0"]).spawn().unwrap();
    let dead_pid = dead.id();
    dead.wait().unwrap();
    fs::write(&gc_pid, format!("{dead_pid} {host}\n")).unwrap();
    repo.ok(&["gc", "-q"]);
    assert!(!gc_pid.exists(), "a stale gc.pid from a dead process does not block gc");
    repo.fsck_clean();
}

#[test]
fn stale_gc_log_blocks_detached_gc_until_removed() {
    let world = World::new("gc-log");
    let repo = world.init("repo");
    repo.commit(&[("a.txt", "one\n")], "first");
    let log = repo.git("gc.log");
    fs::write(&log, b"the previous gc failed\n").unwrap();

    let output = repo.run(&["gc", "--detach"]);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("gc.log"), "gc did not mention the old log: {stderr}");
    assert_eq!(fs::read_to_string(&log).unwrap(), "the previous gc failed\n");
    assert!(!repo.git("gc.log.lock").exists());
    assert!(!repo.git("gc.pid").exists());
    repo.fsck_clean();

    repo.ok(&["gc", "-q"]);
    assert!(!log.exists(), "a successful gc removes gc.log");
    repo.fsck_clean();
}

#[test]
fn untracked_files_and_outside_paths_survive_safe_commands() {
    let world = World::new("untracked");
    let repo = world.init("repo");
    repo.commit(&[(".gitignore", "ignored.txt\n"), ("tracked.txt", "one\n")], "base");
    repo.ok(&["checkout", "-q", "-b", "topic"]);
    repo.commit(&[("tracked.txt", "topic\n")], "topic");
    repo.ok(&["checkout", "-q", "main"]);
    repo.ok(&["checkout", "-q", "-b", "collide"]);
    repo.commit(&[("collide.txt", "theirs\n")], "collide");
    repo.ok(&["checkout", "-q", "main"]);

    repo.write("untracked.txt", "mine\n");
    repo.write("untracked-dir/keep.txt", "keep mine\n");
    repo.write("ignored.txt", "ignored\n");
    let outside_dir = world.root.join("outside");
    fs::create_dir_all(&outside_dir).unwrap();
    let outside = outside_dir.join("keep.txt");
    fs::write(&outside, "outside\n").unwrap();
    let home_keep = world.home.join("keep.txt");
    fs::write(&home_keep, "home\n").unwrap();
    let check = |label: &str| {
        assert_eq!(repo.read("untracked.txt"), "mine\n", "{label} changed untracked.txt");
        assert_eq!(repo.read("untracked-dir/keep.txt"), "keep mine\n", "{label} changed untracked-dir");
        assert_eq!(repo.read("ignored.txt"), "ignored\n", "{label} changed ignored.txt");
        assert_eq!(fs::read_to_string(&outside).unwrap(), "outside\n", "{label} touched a path outside the repository");
        assert_eq!(fs::read_to_string(&home_keep).unwrap(), "home\n", "{label} touched the home directory");
        for line in repo.status().lines() {
            assert!(line.starts_with("??"), "{label} left a tracked change: {line}");
        }
    };

    repo.ok(&["gc", "-q"]);
    check("gc");
    repo.ok(&["repack", "-ad", "-q"]);
    check("repack");
    repo.ok(&["checkout", "-q", "-b", "newbranch"]);
    check("checkout -b");
    repo.ok(&["switch", "-q", "topic"]);
    check("switch topic");
    repo.ok(&["switch", "-q", "main"]);
    check("switch main");
    repo.ok(&["reset", "--hard"]);
    check("reset --hard");
    repo.ok(&["gc", "--prune=now", "-q"]);
    check("gc --prune=now");
    repo.fsck_clean();

    repo.ok(&["checkout", "-q", "-b", "conflict", "main"]);
    repo.commit(&[("tracked.txt", "conflict\n")], "conflict");
    check("checkout conflict branch");
    let conflict = repo.fails(&["rebase", "topic"]);
    assert_eq!(conflict.status.code(), Some(1));
    assert!(repo.git("rebase-merge").is_dir());
    repo.ok(&["rebase", "--abort"]);
    check("rebase --abort");
    repo.fsck_clean();

    repo.ok(&["switch", "-q", "main"]);
    repo.write("collide.txt", "mine\n");
    let output = repo.fails(&["switch", "-q", "collide"]);
    assert!(!output.stderr.is_empty());
    assert_eq!(repo.read("collide.txt"), "mine\n", "a refused switch must not overwrite an untracked file");
    assert_eq!(repo.ok(&["symbolic-ref", "HEAD"]).trim(), "refs/heads/main");
    let output = repo.fails(&["checkout", "-q", "collide"]);
    assert!(!output.stderr.is_empty());
    assert_eq!(repo.read("collide.txt"), "mine\n", "a refused checkout must not overwrite an untracked file");
    assert_eq!(repo.ok(&["symbolic-ref", "HEAD"]).trim(), "refs/heads/main");
    check("refused switch");
    repo.fsck_clean();
}

#[test]
fn gc_prune_now_keeps_reachable_objects_from_refs() {
    let world = World::new("gc-prune-now");
    let repo = world.init("repo");
    let first = repo.commit(&[("a.txt", "alpha\n")], "first");
    repo.ok(&["checkout", "-q", "-b", "side"]);
    let side = repo.commit(&[("b.txt", "beta\n")], "side commit");
    repo.ok(&["checkout", "-q", "main"]);
    let second = repo.commit(&[("c.txt", "gamma\n")], "second");
    repo.ok(&["tag", "light", &first]);
    repo.ok(&["tag", "-a", "v1", "-m", "annotated tag", &second]);
    repo.ok(&["notes", "add", "-m", "reviewed", &second]);
    repo.ok(&["update-ref", "refs/remotes/origin/main", &second]);
    repo.ok(&["update-ref", "refs/heads/extra", &side]);
    repo.write("dangling.txt", "never referenced\n");
    let dangling = repo.ok(&["hash-object", "-w", "dangling.txt"]).trim().to_owned();
    assert_eq!(dangling.len(), 40);

    repo.ok(&["gc", "--prune=now", "-q"]);
    for oid in [&first, &side, &second] {
        assert_eq!(repo.ok(&["cat-file", "-t", oid]).trim(), "commit", "{oid}");
    }
    assert_eq!(repo.ok(&["cat-file", "-p", &format!("{first}:a.txt")]), "alpha\n");
    assert_eq!(repo.ok(&["cat-file", "-p", &format!("{side}:b.txt")]), "beta\n");
    assert_eq!(repo.ok(&["cat-file", "-p", &format!("{second}:c.txt")]), "gamma\n");
    assert_eq!(repo.ok(&["cat-file", "-t", &repo.branch_oid("main")]).trim(), "commit");
    assert_eq!(repo.ok(&["cat-file", "-t", &repo.branch_oid("extra")]).trim(), "commit");
    let tag = repo.ok(&["rev-parse", "v1"]).trim().to_owned();
    assert_eq!(repo.ok(&["cat-file", "-t", &tag]).trim(), "tag");
    assert_eq!(repo.ok(&["cat-file", "-t", &repo.ok(&["rev-parse", "light"]).trim().to_owned()]).trim(), "commit");
    let notes = repo.ok(&["rev-parse", "refs/notes/commits"]).trim().to_owned();
    assert_eq!(repo.ok(&["cat-file", "-t", &notes]).trim(), "commit");
    assert_eq!(repo.ok(&["notes", "show", &second]), "reviewed\n");
    assert_eq!(repo.ok(&["rev-parse", "refs/remotes/origin/main"]).trim(), second);
    let log = repo.ok(&["log", "--all", "--oneline"]);
    for subject in ["first", "second", "side commit"] {
        assert!(log.contains(subject), "{subject} missing from {log}");
    }
    fs::remove_file(repo.path("dangling.txt")).unwrap();
    repo.status_clean();
    repo.fsck_clean();
    assert!(!repo.run(&["cat-file", "-t", &dangling]).status.success(), "gc --prune=now prunes an unreferenced loose object");
}

#[test]
fn corrupt_loose_object_is_reported_and_removable() {
    let world = World::new("corrupt-loose");
    let repo = world.init("repo");
    repo.commit(&[("a.txt", "alpha\n")], "first");
    let blob = repo.ok(&["rev-parse", "HEAD:a.txt"]).trim().to_owned();
    let loose = format!("objects/{}/{}", &blob[..2], &blob[2..]);
    let original = fs::read(repo.git(&loose)).unwrap();
    repo.write_git(&loose, b"truncated");

    let output = repo.fails(&["cat-file", "-p", &blob]);
    assert!(!output.stderr.is_empty());
    assert!(repo.ok(&["log", "--oneline"]).contains("first"));
    let text = repo.fsck_fails();
    assert!(text.contains(&blob) || text.contains("corrupt") || text.contains("inflate"), "{text}");
    repo.write_git(&loose, &original);
    assert_eq!(repo.ok(&["cat-file", "-p", &blob]), "alpha\n");
    repo.fsck_clean();

    repo.write("dangling.txt", "dangling\n");
    let dangling = repo.ok(&["hash-object", "-w", "dangling.txt"]).trim().to_owned();
    let loose = format!("objects/{}/{}", &dangling[..2], &dangling[2..]);
    repo.write_git(&loose, b"garbage");
    repo.fails(&["cat-file", "-p", &dangling]);
    let text = repo.fsck_fails();
    assert!(!text.is_empty());
    fs::remove_file(repo.git(&loose)).unwrap();
    repo.fsck_clean();
}

#[test]
fn corrupt_pack_index_is_reported_and_removable() {
    let world = World::new("corrupt-idx");
    let repo = world.init("repo");
    repo.commit(&[("a.txt", "alpha\n")], "first");
    let objects = repo.ok(&["rev-list", "--objects", "main"]);
    let stem = repo.ok_stdin(&["pack-objects", ".git/objects/pack/pack"], objects.as_bytes()).trim().to_owned();
    let idx = format!("objects/pack/pack-{stem}.idx");
    assert!(repo.git(&idx).is_file());

    repo.write_git(&idx, b"trunc");
    let log = repo.run(&["log", "--oneline"]);
    assert!(log.status.code().is_some(), "log died by signal");
    let log_stderr = String::from_utf8_lossy(&log.stderr);
    if log.status.success() {
        assert!(log_stderr.to_lowercase().contains("index") || log_stderr.to_lowercase().contains("pack"), "log fell back silently: {log_stderr}");
        assert!(String::from_utf8_lossy(&log.stdout).contains("first"));
    }
    let text = repo.fsck_fails();
    assert!(text.to_lowercase().contains("index") || text.to_lowercase().contains("pack"), "{text}");

    for entry in repo.pack_entries() {
        fs::remove_file(repo.git(&format!("objects/pack/{entry}"))).unwrap();
    }
    repo.ok(&["log", "--oneline"]);
    assert_eq!(repo.ok(&["cat-file", "-p", "main:a.txt"]), "alpha\n");
    repo.fsck_clean();
    repo.ok(&["gc", "-q"]);
    repo.fsck_clean();
}

#[test]
fn corrupt_pack_data_and_gc_repack_keep_good_packs() {
    let world = World::new("corrupt-pack");
    let repo = world.init("repo");
    let main = repo.commit(&[("a.txt", "alpha\n")], "first");
    let tree = repo.ok(&["rev-parse", "HEAD^{tree}"]).trim().to_owned();
    let extra_commit = repo
        .ok(&["commit-tree", &tree, "-p", &main, "-m", "extra"])
        .trim()
        .to_owned();
    let main_objects = repo.ok(&["rev-list", "--objects", "main"]);
    let good = repo.ok_stdin(&["pack-objects", ".git/objects/pack/pack"], main_objects.as_bytes()).trim().to_owned();
    let bad = repo
        .ok_stdin(
            &["pack-objects", ".git/objects/pack/pack"],
            format!("{extra_commit}\n").as_bytes(),
        )
        .trim()
        .to_owned();
    assert_ne!(good, bad);
    repo.ok(&["update-ref", "refs/heads/extra", &extra_commit]);
    repo.ok(&["prune-packed"]);
    repo.ok(&["log", "--oneline", "extra"]);
    repo.fsck_clean();

    let bad_pack_rel = format!("objects/pack/pack-{bad}.pack");
    let original = fs::read(repo.git(&bad_pack_rel)).unwrap();
    repo.write_git(&bad_pack_rel, &original[..original.len() / 2]);
    assert!(!repo.run(&["cat-file", "-p", "extra:a.txt"]).status.success());
    let output = repo.fails(&["log", "--oneline", "extra"]);
    assert!(!output.stderr.is_empty());
    let text = repo.fsck_fails();
    assert!(text.to_lowercase().contains("pack") || text.to_lowercase().contains("error"), "{text}");
    assert_eq!(repo.ok(&["cat-file", "-p", "main:a.txt"]), "alpha\n");

    let output = repo.fails(&["repack", "-ad", "-q"]);
    assert!(!output.stderr.is_empty());
    assert!(repo.git(&format!("objects/pack/pack-{good}.pack")).is_file(), "repack deleted a good pack over a corrupt one");
    assert!(repo.git(&format!("objects/pack/pack-{good}.idx")).is_file());
    assert_eq!(repo.ok(&["cat-file", "-p", "main:a.txt"]), "alpha\n");
    let output = repo.fails(&["gc", "-q"]);
    assert!(!output.stderr.is_empty());
    assert!(repo.git(&format!("objects/pack/pack-{good}.pack")).is_file(), "gc deleted a good pack over a corrupt one");
    assert_eq!(repo.ok(&["cat-file", "-p", "main:a.txt"]), "alpha\n");
    let probe = repo.run(&["cat-file", "-t", &extra_commit]);
    assert!(probe.status.code().is_some());
    if probe.status.success() {
        assert_eq!(String::from_utf8_lossy(&probe.stdout), "commit\n", "no silent wrong object");
    }
    assert!(repo.git(&format!("objects/pack/pack-{bad}.pack")).is_file(), "the corrupt pack is not deleted");

    for entry in repo.pack_entries() {
        if entry.contains(&bad) {
            fs::remove_file(repo.git(&format!("objects/pack/{entry}"))).unwrap();
        }
    }
    repo.ok(&["update-ref", "-d", "refs/heads/extra"]);
    let extra_log = repo.git("logs/refs/heads/extra");
    if extra_log.exists() {
        fs::remove_file(extra_log).unwrap();
    }
    repo.ok(&["log", "--oneline"]);
    assert_eq!(repo.ok(&["cat-file", "-p", "main:a.txt"]), "alpha\n");
    repo.fsck_clean();
    repo.ok(&["gc", "-q"]);
    assert_eq!(repo.ok(&["cat-file", "-p", "main:a.txt"]), "alpha\n");
    repo.fsck_clean();
}

#[test]
fn corrupt_commit_graph_is_reported_by_fsck() {
    let world = World::new("corrupt-graph");
    let repo = world.init("repo");
    repo.commit(&[("a.txt", "alpha\n")], "first");
    repo.commit(&[("b.txt", "beta\n")], "second");
    repo.ok(&["commit-graph", "write", "--reachable"]);
    repo.ok(&["commit-graph", "verify"]);
    repo.fsck_clean();

    repo.write_git("objects/info/commit-graph", b"garbage");
    let log = repo.run(&["log", "--oneline"]);
    assert!(log.status.code().is_some(), "log died by signal");
    let log_text = format!("{}{}", String::from_utf8_lossy(&log.stdout), String::from_utf8_lossy(&log.stderr));
    assert!(!log_text.contains("panicked at"));
    if log.status.success() {
        assert!(log_text.contains("first") && log_text.contains("second"), "wrong objects from a corrupt commit-graph: {log_text}");
        assert!(!log.stderr.is_empty(), "log silently ignored a corrupt commit-graph");
    }
    let fsck = repo.run(&["fsck", "--no-dangling"]);
    let fsck_text = format!("{}{}", String::from_utf8_lossy(&fsck.stdout), String::from_utf8_lossy(&fsck.stderr));
    assert!(fsck.status.code().is_some(), "fsck died by signal");

    fs::remove_file(repo.git("objects/info/commit-graph")).unwrap();
    repo.fsck_clean();
    assert!(repo.ok(&["log", "--oneline"]).contains("second"));
    repo.ok(&["commit-graph", "write", "--reachable"]);
    repo.ok(&["commit-graph", "verify"]);
    repo.fsck_clean();
    assert!(
        !fsck.status.success() && fsck_text.to_lowercase().contains("commit-graph"),
        "corrupt commit-graph was not reported by fsck: status={:?} output={fsck_text:?}",
        fsck.status
    );
}

#[test]
fn corrupt_multi_pack_index_is_reported() {
    let world = World::new("corrupt-midx");
    let repo = world.init("repo");
    repo.commit(&[("a.txt", "alpha\n")], "first");
    repo.commit(&[("b.txt", "beta\n")], "second");
    repo.ok(&["repack", "-ad", "-q"]);
    repo.ok(&["multi-pack-index", "write"]);
    repo.ok(&["multi-pack-index", "verify"]);
    repo.fsck_clean();

    repo.write_git("objects/pack/multi-pack-index", b"garbage");
    let log = repo.run(&["log", "--oneline"]);
    let log_stderr = String::from_utf8_lossy(&log.stderr).into_owned();
    let log_stdout = String::from_utf8_lossy(&log.stdout).into_owned();
    assert!(log.status.code().is_some(), "log died by signal");
    assert!(!log_stderr.contains("panicked at"));
    if log.status.success() {
        assert!(log_stdout.contains("first") && log_stdout.contains("second"), "wrong objects: {log_stdout}");
    }
    let fsck = repo.run(&["fsck", "--no-dangling"]);
    let fsck_text = format!("{}{}", String::from_utf8_lossy(&fsck.stdout), String::from_utf8_lossy(&fsck.stderr));
    assert!(fsck.status.code().is_some(), "fsck died by signal");

    fs::remove_file(repo.git("objects/pack/multi-pack-index")).unwrap();
    repo.fsck_clean();
    assert!(repo.ok(&["log", "--oneline"]).contains("second"));
    repo.ok(&["repack", "-ad", "-q"]);
    repo.ok(&["multi-pack-index", "write"]);
    repo.ok(&["multi-pack-index", "verify"]);
    repo.fsck_clean();
    let log_reported = !log.status.success() || log_stderr.contains("multi-pack-index");
    let fsck_reported = !fsck.status.success() && fsck_text.contains("multi-pack-index");
    assert!(
        log_reported && fsck_reported,
        "corrupt multi-pack-index was not reported: log status={:?} stderr={log_stderr:?}; fsck status={:?} output={fsck_text:?}",
        log.status, fsck.status
    );
}

#[test]
fn corrupt_ref_and_packed_refs_are_reported_and_restorable() {
    let world = World::new("corrupt-refs");
    let repo = world.init("repo");
    repo.commit(&[("a.txt", "alpha\n")], "first");
    repo.ok(&["branch", "bad"]);
    let bad = repo.branch_oid("bad");
    repo.write_git("refs/heads/bad", b"not-an-oid\n");
    let output = repo.fails(&["rev-parse", "bad"]);
    assert!(!output.stderr.is_empty());
    assert!(repo.ok(&["log", "--oneline", "main"]).contains("first"));
    let text = repo.fsck_fails();
    assert!(text.contains("refs/heads/bad"), "{text}");
    repo.write_git("refs/heads/bad", format!("{bad}\n").as_bytes());
    assert_eq!(repo.branch_oid("bad"), bad);
    repo.fsck_clean();

    repo.ok(&["branch", "packedbad"]);
    repo.ok(&["pack-refs", "--all"]);
    let packed = repo.git("packed-refs");
    let backup = fs::read(&packed).unwrap();
    let mut broken = backup.clone();
    broken.extend_from_slice(b"broken line\n");
    repo.write_git("packed-refs", &broken);
    let output = repo.fails(&["show-ref"]);
    assert!(!output.stderr.is_empty());
    let text = repo.fsck_fails();
    assert!(!text.is_empty());
    repo.write_git("packed-refs", &backup);
    assert!(repo.ok(&["show-ref"]).contains("refs/heads/packedbad"));
    repo.fsck_clean();
}

#[test]
fn corrupt_reftable_stack_file_errors_cleanly() {
    let world = World::new("corrupt-reftable");
    let repo = world.init_with("repo", &["--ref-format=reftable"]);
    repo.commit(&[("a.txt", "alpha\n")], "first");
    repo.commit(&[("b.txt", "beta\n")], "second");
    repo.fsck_clean();
    assert!(repo.ok(&["log", "--oneline"]).contains("second"));

    let directory = fs::read_dir(repo.git("reftable")).unwrap();
    let table = directory
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .find(|name| name.ends_with(".ref"))
        .expect("reftable stack has a table file");
    let relative = format!("reftable/{table}");
    let backup = fs::read(repo.git(&relative)).unwrap();
    repo.write_git(&relative, b"garbage");

    let log = repo.run(&["log", "--oneline"]);
    assert!(!log.status.success(), "log succeeded over a corrupt reftable");
    assert!(log.status.code().is_some(), "log died by signal");
    assert!(!String::from_utf8_lossy(&log.stderr).is_empty());
    let fsck = repo.run(&["fsck", "--no-dangling"]);
    assert!(!fsck.status.success(), "fsck succeeded over a corrupt reftable");
    assert!(fsck.status.code().is_some(), "fsck died by signal");
    assert!(!String::from_utf8_lossy(&fsck.stderr).contains("panicked at"));

    repo.write_git(&relative, &backup);
    assert!(repo.ok(&["log", "--oneline"]).contains("second"));
    repo.fsck_clean();
    repo.commit(&[("c.txt", "gamma\n")], "third");
    repo.fsck_clean();
}

#[test]
fn concurrent_gc_and_gc_never_corrupt_or_hang() {
    let world = World::new("concurrent-gc");
    let repo = world.init("repo");
    repo.fast_import(80);
    let head = repo.ok(&["rev-parse", "main"]).trim().to_owned();
    let first = repo.spawn(&["gc", "-q"], "gc-one");
    let second = repo.spawn(&["gc", "-q"], "gc-two");
    let one = first.wait("first gc");
    let two = second.wait("second gc");
    for (name, finished) in [("gc-one", &one), ("gc-two", &two)] {
        assert!(finished.status.code().is_some(), "{name} died by signal {:?}", finished.status.signal());
        assert!(!finished.stderr.contains("panicked at"), "{name} panicked: {}", finished.stderr);
        if !finished.status.success() {
            assert!(!finished.stderr.is_empty(), "{name} failed without a message");
        }
    }
    assert!(one.status.success() || two.status.success(), "at least one gc must succeed");
    assert!(repo.run(&["cat-file", "-t", &head]).status.success());
    assert!(repo.ok(&["log", "--oneline", "--all"]).contains("c80"));
    repo.fsck_clean();
    assert!(!repo.git("gc.pid").exists(), "gc.pid is cleaned up after both runs");
    assert!(!repo.git("gc.pid.lock").exists(), "gc.pid.lock is cleaned up after both runs");
    repo.ok(&["gc", "-q"]);
    repo.fsck_clean();
}

#[test]
fn concurrent_repack_and_repack_never_corrupt_or_hang() {
    let world = World::new("concurrent-repack");
    let repo = world.init("repo");
    repo.fast_import(80);
    let head = repo.ok(&["rev-parse", "main"]).trim().to_owned();
    let first = repo.spawn(&["repack", "-ad", "-q"], "repack-one");
    let second = repo.spawn(&["repack", "-ad", "-q"], "repack-two");
    let one = first.wait("first repack");
    let two = second.wait("second repack");
    for (name, finished) in [("repack-one", &one), ("repack-two", &two)] {
        assert!(finished.status.code().is_some(), "{name} died by signal {:?}", finished.status.signal());
        assert!(!finished.stderr.contains("panicked at"), "{name} panicked: {}", finished.stderr);
        if !finished.status.success() {
            assert!(!finished.stderr.is_empty(), "{name} failed without a message");
        }
    }
    assert!(one.status.success() || two.status.success(), "at least one repack must succeed");
    assert!(repo.run(&["cat-file", "-t", &head]).status.success());
    assert!(repo.ok(&["log", "--oneline", "--all"]).contains("c80"));
    assert!(repo.pack_entries().iter().any(|name| name.ends_with(".pack") && !is_temp_file(name)));
    repo.fsck_clean();
    repo.ok(&["repack", "-ad", "-q"]);
    repo.fsck_clean();
}

#[test]
fn concurrent_commit_and_gc_never_corrupt_or_lose_updates() {
    let world = World::new("concurrent-commit");
    let repo = world.init("repo");
    repo.commit(&[("a.txt", "alpha\n")], "first");
    let before = repo.head();
    repo.write("second.txt", "two\n");
    repo.ok(&["add", "second.txt"]);
    let commit = repo.spawn(&["commit", "-q", "-m", "second"], "commit");
    let gc = repo.spawn(&["gc", "-q"], "gc");
    let commit = commit.wait("commit");
    let gc = gc.wait("gc");
    for (name, finished) in [("commit", &commit), ("gc", &gc)] {
        assert!(finished.status.code().is_some(), "{name} died by signal {:?}", finished.status.signal());
        assert!(!finished.stderr.contains("panicked at"), "{name} panicked: {}", finished.stderr);
        if !finished.status.success() {
            assert!(!finished.stderr.is_empty(), "{name} failed without a message");
        }
    }
    assert!(commit.status.success() || gc.status.success(), "at least one side must succeed");
    repo.fsck_clean();
    if commit.status.success() {
        assert_ne!(repo.head(), before);
        assert!(repo.ok(&["log", "--oneline"]).contains("second"));
        repo.status_clean();
    } else {
        assert_eq!(repo.head(), before, "a failed commit must not move HEAD");
        assert_eq!(repo.status(), "A  second.txt\n");
        repo.ok(&["commit", "-q", "-m", "second"]);
        assert_ne!(repo.head(), before);
        repo.status_clean();
    }
    repo.fsck_clean();
    repo.ok(&["gc", "-q"]);
    repo.fsck_clean();
}

#[test]
fn concurrent_rebase_and_gc_never_corrupt_or_hang() {
    let world = World::new("concurrent-rebase");
    let repo = world.init("repo");
    diverged_branches(&repo);
    let topic = repo.head();
    let main = repo.branch_oid("main");
    let rebase = repo.spawn(&["rebase", "main"], "rebase");
    let gc = repo.spawn(&["gc", "-q"], "gc");
    let rebase = rebase.wait("rebase");
    let gc = gc.wait("gc");
    for (name, finished) in [("rebase", &rebase), ("gc", &gc)] {
        assert!(finished.status.code().is_some(), "{name} died by signal {:?}", finished.status.signal());
        assert!(!finished.stderr.contains("panicked at"), "{name} panicked: {}", finished.stderr);
        if !finished.status.success() {
            assert!(!finished.stderr.is_empty(), "{name} failed without a message");
        }
    }
    repo.fsck_clean();
    if rebase.status.success() {
        let head = repo.head();
        assert_ne!(head, topic);
        assert!(repo.run(&["merge-base", "--is-ancestor", &main, &head]).status.success());
        repo.status_clean();
    } else {
        if repo.git("rebase-merge").is_dir() {
            repo.ok(&["rebase", "--abort"]);
        }
        assert_eq!(repo.head(), topic);
        repo.status_clean();
    }
    repo.fsck_clean();
    repo.commit(&[("after.txt", "after\n")], "after concurrent rebase");
    repo.fsck_clean();
    repo.ok(&["gc", "-q"]);
    repo.fsck_clean();
}

#[test]
fn concurrent_fetch_and_gc_never_corrupt_or_lose_updates() {
    let world = World::new("concurrent-fetch");
    let origin = world.init_bare("origin.git");
    let origin_path = origin.path.to_str().unwrap().to_owned();
    let seed = world.init("seed");
    let first = seed.commit(&[("a.txt", "alpha\n")], "first");
    seed.ok(&["push", "-q", &origin_path, "main:refs/heads/main"]);
    let client = world.init("client");
    client.ok(&["remote", "add", "origin", &origin_path]);
    client.ok(&["fetch", "-q", "origin"]);
    assert_eq!(client.ok(&["rev-parse", "refs/remotes/origin/main"]).trim(), first);
    let second = seed.commit(&[("b.txt", "beta\n")], "second");
    seed.ok(&["push", "-q", &origin_path, "main:refs/heads/main"]);
    let fetch = client.spawn(&["fetch", "-q", "origin"], "fetch");
    let gc = client.spawn(&["gc", "-q"], "gc");
    let fetch = fetch.wait("fetch");
    let gc = gc.wait("gc");
    for (name, finished) in [("fetch", &fetch), ("gc", &gc)] {
        assert!(finished.status.code().is_some(), "{name} died by signal {:?}", finished.status.signal());
        assert!(!finished.stderr.contains("panicked at"), "{name} panicked: {}", finished.stderr);
        if !finished.status.success() {
            assert!(!finished.stderr.is_empty(), "{name} failed without a message");
        }
    }
    assert!(fetch.status.success() || gc.status.success(), "at least one side must succeed");
    client.fsck_clean();
    if fetch.status.success() {
        assert_eq!(client.ok(&["rev-parse", "refs/remotes/origin/main"]).trim(), second);
    } else {
        assert_eq!(client.ok(&["rev-parse", "refs/remotes/origin/main"]).trim(), first);
        client.ok(&["fetch", "-q", "origin"]);
        assert_eq!(client.ok(&["rev-parse", "refs/remotes/origin/main"]).trim(), second);
    }
    assert!(client.run(&["cat-file", "-t", &second]).status.success());
    assert!(client.ok(&["log", "--oneline", "refs/remotes/origin/main"]).contains("second"));
    client.fsck_clean();
    client.ok(&["gc", "-q"]);
    client.fsck_clean();
}

#[test]
fn concurrent_maintenance_and_repack_never_corrupt_or_hang() {
    let world = World::new("concurrent-maintenance");
    let repo = world.init("repo");
    repo.fast_import(60);
    let head = repo.ok(&["rev-parse", "main"]).trim().to_owned();
    let maintenance = repo.spawn(&["maintenance", "run"], "maintenance");
    let repack = repo.spawn(&["repack", "-ad", "-q"], "repack");
    let maintenance = maintenance.wait("maintenance");
    let repack = repack.wait("repack");
    for (name, finished) in [("maintenance", &maintenance), ("repack", &repack)] {
        assert!(finished.status.code().is_some(), "{name} died by signal {:?}", finished.status.signal());
        assert!(!finished.stderr.contains("panicked at"), "{name} panicked: {}", finished.stderr);
        if !finished.status.success() {
            assert!(!finished.stderr.is_empty(), "{name} failed without a message");
        }
    }
    assert!(maintenance.status.success() || repack.status.success(), "at least one side must succeed");
    assert!(repo.run(&["cat-file", "-t", &head]).status.success());
    repo.fsck_clean();
    repo.ok(&["maintenance", "run"]);
    assert!(!repo.git("objects/maintenance.lock").exists());
    assert!(!repo.git("gc.pid").exists());
    repo.fsck_clean();
}

#[test]
fn concurrent_update_ref_cas_keeps_one_winner() {
    let world = World::new("concurrent-update-ref");
    let repo = world.init("repo");
    let base = repo.commit(&[("a.txt", "alpha\n")], "base");
    let tree = repo.ok(&["rev-parse", "HEAD^{tree}"]).trim().to_owned();
    let one = repo.ok(&["commit-tree", &tree, "-p", &base, "-m", "candidate one"]).trim().to_owned();
    let two = repo.ok(&["commit-tree", &tree, "-p", &base, "-m", "candidate two"]).trim().to_owned();
    assert_ne!(one, two);
    for round in 0..3 {
        let name = format!("race{round}");
        let reference = format!("refs/heads/{name}");
        repo.ok(&["update-ref", &reference, &base]);
        let first = repo.spawn(&["update-ref", "-m", "one", &reference, &one, &base], "update-one");
        let second = repo.spawn(&["update-ref", "-m", "two", &reference, &two, &base], "update-two");
        let first = first.wait("first update-ref");
        let second = second.wait("second update-ref");
        for (label, finished) in [("first", &first), ("second", &second)] {
            assert!(finished.status.code().is_some(), "{label} died by signal {:?}", finished.status.signal());
            assert!(!finished.stderr.contains("panicked at"), "{label} panicked: {}", finished.stderr);
            if !finished.status.success() {
                assert!(!finished.stderr.is_empty(), "{label} failed without a message");
            }
        }
        let first_won = first.status.success();
        let second_won = second.status.success();
        assert!(first_won ^ second_won, "exactly one CAS update must win: first={first_won} second={second_won}");
        let expected = if first_won { &one } else { &two };
        assert_eq!(repo.branch_oid(&name), *expected, "the winning update is kept without loss");
        repo.fsck_clean();
    }
}

#[test]
fn concurrent_worktree_add_and_gc_leaves_a_usable_worktree() {
    let world = World::new("concurrent-worktree");
    let repo = world.init("repo");
    repo.commit(&[("a.txt", "alpha\n")], "first");
    let head = repo.commit(&[("b.txt", "beta\n")], "second");
    let add = repo.spawn(&["worktree", "add", "../linked", "-b", "linked"], "worktree-add");
    let gc = repo.spawn(&["gc", "-q"], "gc");
    let add = add.wait("worktree add");
    let gc = gc.wait("gc");
    for (name, finished) in [("worktree add", &add), ("gc", &gc)] {
        assert!(finished.status.code().is_some(), "{name} died by signal {:?}", finished.status.signal());
        assert!(!finished.stderr.contains("panicked at"), "{name} panicked: {}", finished.stderr);
        if !finished.status.success() {
            assert!(!finished.stderr.is_empty(), "{name} failed without a message");
        }
    }
    repo.fsck_clean();
    let linked = world.repo("linked");
    if add.status.success() {
        assert!(linked.path.join(".git").exists(), "linked worktree is created");
        assert_eq!(linked.head(), head);
        assert_eq!(linked.status(), "");
        let listed = repo.ok(&["worktree", "list"]);
        assert!(listed.contains("linked"), "{listed}");
        linked.write("from-linked.txt", "linked\n");
        linked.ok(&["add", "from-linked.txt"]);
        linked.ok(&["commit", "-q", "-m", "linked commit"]);
        assert_ne!(linked.head(), head);
        assert!(repo.ok(&["log", "--oneline", "--all"]).contains("linked commit"));
        linked.fsck_clean();
    } else {
        if linked.path.exists() {
            let _ = fs::remove_dir_all(&linked.path);
        }
        repo.ok(&["worktree", "prune"]);
        repo.ok(&["worktree", "add", "-q", "../linked", "-b", "linked"]);
        assert_eq!(linked.head(), head);
        linked.fsck_clean();
    }
    repo.fsck_clean();
    repo.ok(&["gc", "-q"]);
    assert!(linked.run(&["rev-parse", "HEAD"]).status.success());
    assert_eq!(linked.status(), "");
    repo.fsck_clean();
}

#[test]
fn leftover_temporary_packs_and_keep_files_do_not_wedge_gc_repack_fetch() {
    let world = World::new("leftover-temps");
    let repo = world.init("repo");
    repo.commit(&[("a.txt", "alpha\n")], "first");
    repo.commit(&[("b.txt", "beta\n")], "second");
    repo.ok(&["repack", "-ad", "-q"]);
    let pack = repo
        .pack_entries()
        .into_iter()
        .find(|name| name.ends_with(".pack") && !is_temp_file(name))
        .expect("repack wrote a pack");
    let stem = pack.strip_suffix(".pack").unwrap().to_owned();
    let keep = repo.git(&format!("objects/pack/{stem}.keep"));
    fs::write(&keep, b"keep me\n").unwrap();
    fs::write(repo.git("objects/pack/.tmp_pack_stale"), b"stale").unwrap();
    fs::write(repo.git("objects/pack/tmp_pack_stale"), b"stale").unwrap();
    fs::write(
        repo.git("objects/pack/.tmp-999999-pack-0000000000000000000000000000000000000000.pack"),
        b"stale",
    )
    .unwrap();
    fs::write(repo.git("objects/pack/pack-0000000000000000000000000000000000000000.idx"), b"stale").unwrap();

    repo.ok(&["gc", "-q"]);
    assert!(keep.is_file(), "a kept pack's .keep file is preserved");
    assert!(repo.git(&format!("objects/pack/{pack}")).is_file(), "a kept pack is preserved");
    assert!(
        !repo.git("objects/pack/pack-0000000000000000000000000000000000000000.idx").exists(),
        "gc removes an orphan index"
    );
    assert_eq!(repo.ok(&["cat-file", "-p", "main:a.txt"]), "alpha\n");
    repo.fsck_clean();

    repo.ok(&["repack", "-ad", "-q"]);
    assert!(keep.is_file());
    assert!(repo.git(&format!("objects/pack/{pack}")).is_file());
    assert_eq!(repo.ok(&["cat-file", "-p", "main:a.txt"]), "alpha\n");
    repo.fsck_clean();

    let origin = world.init_bare("origin.git");
    let origin_path = origin.path.to_str().unwrap().to_owned();
    let seed = world.init("seed");
    let remote_head = seed.commit(&[("rem.txt", "remote\n")], "remote commit");
    seed.ok(&["push", "-q", &origin_path, "main:refs/heads/main"]);
    repo.ok(&["remote", "add", "origin", &origin_path]);
    fs::write(repo.git(&format!("objects/pack/{stem}.keep")), b"keep me\n").unwrap();
    repo.ok(&["fetch", "-q", "origin"]);
    assert_eq!(repo.ok(&["rev-parse", "refs/remotes/origin/main"]).trim(), remote_head);
    repo.fsck_clean();
}

#[test]
fn killed_commit_graph_write_and_stale_lock_are_recoverable() {
    let world = World::new("commit-graph-kill");
    let repo = world.init("repo");
    repo.commit(&[("a.txt", "alpha\n")], "first");
    repo.commit(&[("b.txt", "beta\n")], "second");
    let lock = repo.git("objects/info/commit-graph.lock");

    let running = repo.spawn_stdin(&["commit-graph", "write", "--stdin-commits"], "graph-kill");
    let finished = running.kill_direct("commit-graph write");
    assert_eq!(finished.status.signal(), Some(9), "{}", finished.combined());
    assert!(repo.ok(&["log", "--oneline"]).contains("second"));
    repo.fsck_clean();
    if lock.exists() {
        let held = fs::read(&lock).unwrap();
        let output = repo.fails(&["commit-graph", "write", "--reachable"]);
        assert!(String::from_utf8_lossy(&output.stderr).to_lowercase().contains("lock"));
        assert_eq!(fs::read(&lock).unwrap(), held, "a stale lock is untouched by the next write");
        fs::remove_file(&lock).unwrap();
    }
    repo.ok(&["commit-graph", "write", "--reachable"]);
    repo.ok(&["commit-graph", "verify"]);
    repo.fsck_clean();

    let running = repo.spawn_stdin(&["commit-graph", "write", "--stdin-commits"], "graph-term");
    let finished = running.terminate("commit-graph write");
    assert_eq!(finished.status.signal(), Some(15), "{}", finished.combined());
    repo.fsck_clean();
    if lock.exists() {
        fs::remove_file(&lock).unwrap();
    }

    fs::write(&lock, b"partial graph content").unwrap();
    let output = repo.fails(&["commit-graph", "write", "--reachable"]);
    let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
    assert!(stderr.contains("lock"), "{stderr}");
    assert!(lock.exists(), "a stale commit-graph lock is not removed by the next write");
    assert_eq!(fs::read(&lock).unwrap(), b"partial graph content");
    assert!(repo.ok(&["log", "--oneline"]).contains("second"));
    repo.fsck_clean();

    let temp_dir = repo.git("objects/info/commit-graphs");
    fs::create_dir_all(&temp_dir).unwrap();
    fs::write(temp_dir.join("tmp_graph_stale"), b"partial").unwrap();
    fs::remove_file(&lock).unwrap();
    repo.ok(&["commit-graph", "write", "--reachable"]);
    repo.ok(&["commit-graph", "verify"]);
    repo.fsck_clean();
}

#[test]
fn fetch_refetch_restores_after_mass_deleting_packs() {
    let world = World::new("fetch-restore");
    let origin = world.init_bare("origin.git");
    let origin_path = origin.path.to_str().unwrap().to_owned();
    let seed = world.init("seed");
    seed.commit(&[("a.txt", "alpha\n")], "first");
    let latest = seed.commit(&[("b.txt", "beta\n")], "second");
    seed.ok(&["push", "-q", &origin_path, "main:refs/heads/main"]);

    let client = world.init("client");
    client.ok(&["remote", "add", "origin", &origin_path]);
    client.ok(&["fetch", "-q", "origin"]);
    let fetched = client.ok(&["rev-parse", "refs/remotes/origin/main"]).trim().to_owned();
    assert_eq!(fetched, latest);
    client.ok(&["reset", "--hard", "refs/remotes/origin/main"]);
    client.ok(&["gc", "-q"]);
    client.fsck_clean();
    assert!(!client.pack_entries().is_empty(), "fetch and gc stored a pack");

    for entry in client.pack_entries() {
        fs::remove_file(client.git(&format!("objects/pack/{entry}"))).unwrap();
    }
    let text = client.fsck_fails();
    assert!(text.contains("missing") || text.contains("invalid"), "{text}");
    assert!(!client.run(&["cat-file", "-t", &latest]).status.success());
    let log = client.run(&["log", "--oneline"]);
    assert!(!log.status.success() || !String::from_utf8_lossy(&log.stdout).contains("second"));

    client.ok(&["fetch", "--refetch", "-q", "origin"]);
    client.fsck_clean();
    assert!(client.run(&["cat-file", "-t", &latest]).status.success());
    assert_eq!(client.ok(&["cat-file", "-p", "main:a.txt"]), "alpha\n");
    assert_eq!(client.ok(&["cat-file", "-p", "main:b.txt"]), "beta\n");
    assert!(client.ok(&["log", "--oneline", "main"]).contains("second"));
    client.status_clean();
}

#[test]
fn sigkill_checkout_during_smudge_filter_is_recoverable() {
    let mut world = World::new("checkout-kill");
    let blocker = world.blocker("checkout-filter");
    let repo = world.init("repo");
    repo.commit(&[(".gitattributes", "*.slow filter=hold\n"), ("a.txt", "base\n")], "base");
    repo.ok(&["config", "filter.hold.smudge", &blocker.command()]);
    repo.ok(&["config", "filter.hold.clean", "cat"]);
    repo.ok(&["checkout", "-q", "-b", "other"]);
    let other = repo.commit(&[("slow.slow", "slow\n")], "slow");
    repo.ok(&["checkout", "-q", "main"]);
    let main = repo.head();
    assert!(!repo.exists("slow.slow"));

    let running = repo.spawn(&["checkout", "-q", "other"], "checkout-kill");
    blocker.wait_started();
    assert!(repo.git("index.lock").exists(), "checkout holds index.lock while the smudge filter runs");
    let finished = running.kill("checkout");
    assert_eq!(finished.status.signal(), Some(9), "{}", finished.combined());
    blocker.release();
    repo.fsck_clean();
    assert!(repo.ok(&["log", "--oneline"]).contains("base"));
    repo.ok(&["config", "filter.hold.smudge", "cat"]);
    let lock = repo.git("index.lock");
    if lock.exists() {
        let held = fs::read(&lock).unwrap();
        assert_lock_rejected(&repo, &["checkout", "-q", "other"], ".git/index.lock");
        assert_eq!(fs::read(&lock).unwrap(), held);
        fs::remove_file(&lock).unwrap();
    }
    repo.ok(&["checkout", "-q", "--force", "other"]);
    assert_eq!(repo.head(), other);
    assert_eq!(repo.ok(&["symbolic-ref", "HEAD"]).trim(), "refs/heads/other");
    assert_eq!(repo.read("slow.slow"), "slow\n");
    repo.status_clean();
    repo.fsck_clean();
    repo.ok(&["checkout", "-q", "main"]);
    assert_eq!(repo.head(), main);
    assert!(!repo.exists("slow.slow"));
    repo.ok(&["checkout", "-q", "other"]);
    assert_eq!(repo.read("slow.slow"), "slow\n");
    repo.commit(&[("after.txt", "after\n")], "after checkout");
    repo.fsck_clean();
}

#[test]
fn sigkill_reset_hard_mid_worktree_update_is_recoverable() {
    let world = World::new("reset-kill");
    let repo = world.init("repo");
    let base = repo.commit(&[("base.txt", "base\n")], "base");
    let mut stream = String::from("blob\nmark :1\ndata 6\nhello\n");
    stream.push_str("commit refs/heads/heavy\nmark :2\nauthor Safety Tester <safety@example.com> 1700000000 +0000\ncommitter Safety Tester <safety@example.com> 1700000000 +0000\ndata 5\nheavy\n");
    for index in 0..1200 {
        stream.push_str(&format!("M 100644 :1 f{index:04}.txt\n"));
    }
    stream.push('\n');
    repo.ok_stdin(&["fast-import", "--quiet"], stream.as_bytes());
    let heavy = repo.ok(&["rev-parse", "refs/heads/heavy"]).trim().to_owned();
    let lock = repo.git("index.lock");

    let mut running = repo.spawn(&["reset", "--hard", "heavy"], "reset-kill");
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if lock.exists() {
            break;
        }
        if let Some(status) = running.child.try_wait().unwrap() {
            panic!("reset finished before the index lock was observed: {status:?}");
        }
        assert!(Instant::now() < deadline, "timed out waiting for reset's index lock");
        std::thread::sleep(Duration::from_millis(1));
    }
    let finished = running.kill_direct("reset");
    assert_eq!(finished.status.signal(), Some(9), "{}", finished.combined());
    assert!(lock.exists(), "SIGKILL leaves reset's index lock behind");
    let held = fs::read(&lock).unwrap();
    assert_eq!(repo.head(), base, "reset updates the ref only after index and worktree are written");
    repo.fsck_clean();
    assert!(repo.ok(&["log", "--oneline"]).contains("base"));
    assert_lock_rejected(&repo, &["reset", "--hard", "heavy"], ".git/index.lock");
    assert_eq!(fs::read(&lock).unwrap(), held, "the stale reset lock is untouched");
    fs::remove_file(&lock).unwrap();
    repo.ok(&["reset", "--hard", "heavy"]);
    assert_eq!(repo.head(), heavy);
    repo.status_clean();
    repo.fsck_clean();
    repo.commit(&[("after.txt", "after\n")], "after reset");
    repo.fsck_clean();
}

#[test]
fn sigkill_fetch_from_local_remote_is_recoverable() {
    let mut world = World::new("fetch-kill");
    let blocker = world.blocker("upload-pack");
    let origin = world.init_bare("origin.git");
    let origin_path = origin.path.to_str().unwrap().to_owned();
    let seed = world.init("seed");
    seed.commit(&[("a.txt", "alpha\n")], "first");
    let latest = seed.commit(&[("b.txt", "beta\n")], "second");
    seed.ok(&["push", "-q", &origin_path, "main:refs/heads/main"]);
    let client = world.init("client");
    client.ok(&["remote", "add", "origin", &origin_path]);

    let upload_pack = format!("remote.origin.uploadpack={}", blocker.command());
    let running = client.spawn(&["-c", &upload_pack, "fetch", "-q", "origin"], "fetch-kill");
    blocker.wait_started();
    let finished = running.kill("fetch");
    assert_eq!(finished.status.signal(), Some(9), "{}", finished.combined());
    blocker.release();
    client.fsck_clean();
    assert!(
        !client.run(&["rev-parse", "refs/remotes/origin/main"]).status.success(),
        "a killed fetch must not update refs"
    );
    client.ok(&["fetch", "-q", "origin"]);
    assert_eq!(client.ok(&["rev-parse", "refs/remotes/origin/main"]).trim(), latest);
    assert!(client.run(&["cat-file", "-t", &latest]).status.success());
    assert!(client.ok(&["log", "--oneline", "refs/remotes/origin/main"]).contains("second"));
    client.fsck_clean();
}

#[test]
fn sigkill_push_to_local_remote_is_recoverable() {
    let mut world = World::new("push-kill");
    let pre_push = world.blocker("pre-push");
    let pre_receive = world.blocker("pre-receive");
    let origin = world.init_bare("origin.git");
    let origin_path = origin.path.to_str().unwrap().to_owned();
    let repo = world.init("repo");
    let first = repo.commit(&[("a.txt", "alpha\n")], "first");

    pre_push.install_hook(&repo, "pre-push");
    let running = repo.spawn(&["push", "-q", &origin_path, "main:refs/heads/main"], "push-pre-push");
    pre_push.wait_started();
    let finished = running.kill("push in pre-push");
    assert_eq!(finished.status.signal(), Some(9), "{}", finished.combined());
    pre_push.release();
    fs::remove_file(repo.git("hooks/pre-push")).unwrap();
    repo.fsck_clean();
    origin.fsck_clean();
    assert!(!origin.run(&["rev-parse", "refs/heads/main"]).status.success());
    repo.ok(&["push", "-q", &origin_path, "main:refs/heads/main"]);
    assert_eq!(origin.ok(&["rev-parse", "refs/heads/main"]).trim(), first);
    origin.fsck_clean();
    repo.fsck_clean();

    let second = repo.commit(&[("b.txt", "beta\n")], "second");
    install_hook_file(&pre_receive, &origin.path.join("hooks"), "pre-receive");
    let running = repo.spawn(&["push", "-q", &origin_path, "main:refs/heads/main"], "push-pre-receive");
    pre_receive.wait_started();
    let finished = running.kill("push in pre-receive");
    assert_eq!(finished.status.signal(), Some(9), "{}", finished.combined());
    pre_receive.release();
    fs::remove_file(origin.path.join("hooks/pre-receive")).unwrap();
    repo.fsck_clean();
    origin.fsck_clean();
    assert_eq!(origin.ok(&["rev-parse", "refs/heads/main"]).trim(), first, "an interrupted push must not update the remote ref");
    repo.ok(&["push", "-q", &origin_path, "main:refs/heads/main"]);
    assert_eq!(origin.ok(&["rev-parse", "refs/heads/main"]).trim(), second);
    origin.fsck_clean();
    repo.fsck_clean();
}

fn dirty_conflict_merge_repo(world: &World, name: &str) -> Repo {
    let repo = world.init(name);
    repo.commit(&[("a.txt", "base\n"), ("b.txt", "base\n")], "base");
    repo.ok(&["checkout", "-q", "-b", "feat"]);
    repo.commit(&[("a.txt", "feat\n")], "feat");
    repo.ok(&["checkout", "-q", "main"]);
    repo.commit(&[("a.txt", "main\n")], "main");
    repo.write("b.txt", "dirty\n");
    repo
}

fn restore_failure_output(repo: &Repo, arguments: &[&str], fail: &str) -> Output {
    repo.command(arguments)
        .env("XGIT_MERGE_RESTORE_FAIL", fail)
        .output()
        .unwrap()
}

fn assert_restore_failure_reported(repo: &Repo, output: &Output, reason: &str) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "merge unexpectedly succeeded:\n{stdout}{stderr}");
    assert!(output.status.code().is_some(), "merge died by signal {:?}: {stderr}", output.status.signal());
    assert!(!stderr.contains("panicked at"), "merge panicked: {stderr}");
    assert!(stderr.contains("could not restore local changes"), "missing failure report: {stderr}");
    assert!(stderr.contains(reason), "missing reason {reason:?}: {stderr}");
    assert!(stderr.contains("refs/merge-stash"), "missing stash ref hint: {stderr}");
    assert!(
        !stdout.contains("Trying merge strategy recursive..."),
        "strategy loop continued after restoration failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(!repo.git("MERGE_HEAD").exists(), "merge state written after a failed restoration");
    assert_eq!(repo.read("a.txt"), "main\n", "worktree reset to the merge head");
    assert_eq!(repo.read("b.txt"), "base\n", "worktree reset to the merge head");
    assert_eq!(repo.status(), "", "index and worktree reset to the merge head");
    let oid = repo.ok(&["rev-parse", "refs/merge-stash"]).trim().to_owned();
    assert!(stderr.contains(&oid), "failure must name the stash oid {oid}: {stderr}");
    assert_eq!(repo.ok(&["cat-file", "-t", &oid]).trim(), "commit");
    assert!(repo.ok(&["cat-file", "-p", &oid]).contains("WIP on main"));
    oid
}

#[test]
fn merge_restore_between_strategies_restores_changes_and_drops_rescue_ref() {
    let world = World::new("merge-restore-ok");
    let repo = dirty_conflict_merge_repo(&world, "repo");
    let output = repo.run(&["merge", "-s", "ort", "-s", "recursive", "feat"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stdout}{stderr}");
    assert!(stdout.contains("Rewinding the tree to pristine..."), "{stdout}");
    assert!(stdout.contains("Trying merge strategy recursive..."), "{stdout}");
    assert_eq!(repo.read("b.txt"), "dirty\n", "unstaged change restored between strategies");
    assert!(repo.read("a.txt").contains("<<<<<<<"), "conflict left by the second strategy");
    assert!(repo.git("MERGE_HEAD").exists());
    assert!(
        !repo.run(&["rev-parse", "--verify", "refs/merge-stash"]).status.success(),
        "rescue ref is removed once the merge concludes"
    );
    repo.fsck_clean();
}

#[test]
fn merge_restore_lookup_failure_is_explicit_and_recovers() {
    let world = World::new("merge-restore-lookup");
    let repo = dirty_conflict_merge_repo(&world, "repo");
    let output = restore_failure_output(&repo, &["merge", "-s", "ort", "-s", "recursive", "feat"], "lookup");
    let oid = assert_restore_failure_reported(&repo, &output, "injected stash lookup failure");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("The stash entry is kept in case you need it again"), "{stderr}");
    repo.ok(&["stash", "apply", "--index", &oid]);
    assert_eq!(repo.read("b.txt"), "dirty\n", "the kept stash reapplies the local changes");
    repo.fsck_clean();
}

#[test]
fn merge_restore_interrupted_after_reset_keeps_stash_readable() {
    let world = World::new("merge-restore-interrupted");
    let repo = dirty_conflict_merge_repo(&world, "repo");
    let output = restore_failure_output(&repo, &["merge", "-s", "ort", "-s", "recursive", "feat"], "after-reset");
    assert_restore_failure_reported(&repo, &output, "interrupted");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("The stash entry is kept in case you need it again"), "{stderr}");
}

#[test]
fn merge_restore_missing_stash_object_is_reported() {
    let world = World::new("merge-restore-missing");
    let repo = dirty_conflict_merge_repo(&world, "repo");
    let output = restore_failure_output(&repo, &["merge", "-s", "ort", "-s", "recursive", "feat"], "remove-stash-object");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stdout}{stderr}");
    assert!(output.status.code().is_some(), "{stderr}");
    assert!(stderr.contains("could not restore local changes"), "{stderr}");
    assert!(stderr.contains("could not read the stash entry"), "{stderr}");
    assert!(stderr.contains("is missing, so the local changes cannot be restored"), "{stderr}");
    assert!(!stdout.contains("Trying merge strategy recursive..."), "{stdout}{stderr}");
    assert!(!repo.git("MERGE_HEAD").exists());
    assert_eq!(repo.read("a.txt"), "main\n");
    assert_eq!(repo.read("b.txt"), "base\n");
    assert_eq!(repo.status(), "");
    let oid = fs::read_to_string(repo.git("refs/merge-stash")).unwrap().trim().to_owned();
    assert!(stderr.contains(&oid), "{stderr}");
    assert!(!repo.run(&["cat-file", "-t", &oid]).status.success(), "stash object was removed");
}

#[test]
fn merge_restore_apply_failure_reports_and_keeps_stash() {
    let world = World::new("merge-restore-apply-fail");
    let repo = dirty_conflict_merge_repo(&world, "repo");
    let output = restore_failure_output(&repo, &["merge", "-s", "ort", "-s", "recursive", "feat"], "lock-index");
    let oid = assert_restore_failure_reported(&repo, &output, "could not apply the stash");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("index.lock") && stderr.contains("File exists"), "{stderr}");
    assert!(repo.git("index.lock").exists(), "the seam created the index lock that made apply fail");
    fs::remove_file(repo.git("index.lock")).unwrap();
    repo.ok(&["stash", "apply", "--index", &oid]);
    assert_eq!(repo.read("b.txt"), "dirty\n");
    repo.fsck_clean();
}

#[test]
fn merge_restore_conflicting_apply_is_reported_and_keeps_stash() {
    let world = World::new("merge-restore-conflict");
    let repo = dirty_conflict_merge_repo(&world, "repo");
    let hold = world.root.join("restore-hold");
    let hold_text = hold.to_str().unwrap().to_owned();
    let child = repo
        .command(&["merge", "-s", "ort", "-s", "recursive", "feat"])
        .env("XGIT_MERGE_RESTORE_HOLD", &hold)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_until("merge restore hold", || PathBuf::from(format!("{hold_text}.waiting")).exists());
    repo.write("b.txt", "concurrent\n");
    repo.ok(&["add", "b.txt"]);
    fs::write(format!("{hold_text}.release"), b"").unwrap();
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stdout}{stderr}");
    assert!(output.status.code().is_some(), "{stderr}");
    assert!(stderr.contains("could not restore local changes"), "{stderr}");
    assert!(stderr.contains("applying the stash resulted in conflicts"), "{stderr}");
    assert!(stderr.contains("The stash entry is kept in case you need it again"), "{stderr}");
    assert!(stderr.contains("refs/merge-stash"), "{stderr}");
    assert!(!stdout.contains("Trying merge strategy recursive..."), "{stdout}{stderr}");
    assert!(!repo.git("MERGE_HEAD").exists());
    assert_eq!(repo.read("a.txt"), "main\n");
    let status = repo.status();
    assert!(status.contains("UU b.txt") || status.contains("AA b.txt"), "conflicted index:\n{status}");
    assert!(repo.read("b.txt").contains("<<<<<<<"), "conflict markers in the worktree: {}", repo.read("b.txt"));
    let oid = repo.ok(&["rev-parse", "refs/merge-stash"]).trim().to_owned();
    assert!(stderr.contains(&oid), "{stderr}");
    assert_eq!(repo.ok(&["cat-file", "-t", &oid]).trim(), "commit");
    repo.fsck_clean();
}

#[test]
fn merge_restore_interrupted_stash_survives_gc_and_recovers() {
    let world = World::new("merge-restore-gc");
    let repo = dirty_conflict_merge_repo(&world, "repo");
    let output = restore_failure_output(&repo, &["merge", "-s", "ort", "-s", "recursive", "feat"], "after-reset");
    let oid = assert_restore_failure_reported(&repo, &output, "interrupted");
    repo.ok(&["gc", "--prune=now"]);
    assert_eq!(repo.ok(&["rev-parse", "refs/merge-stash"]).trim(), oid, "rescue ref survives gc --prune=now");
    assert_eq!(repo.ok(&["cat-file", "-t", &oid]).trim(), "commit", "stash commit survives gc --prune=now");
    repo.ok(&["stash", "apply", "--index", &oid]);
    assert_eq!(repo.read("b.txt"), "dirty\n");
    repo.fsck_clean();
}

#[test]
fn merge_restore_concurrent_gc_cannot_prune_stash() {
    let world = World::new("merge-restore-concurrent-gc");
    let repo = dirty_conflict_merge_repo(&world, "repo");
    let hold = world.root.join("restore-hold");
    let hold_text = hold.to_str().unwrap().to_owned();
    let child = repo
        .command(&["merge", "-s", "ort", "-s", "recursive", "feat"])
        .env("XGIT_MERGE_RESTORE_HOLD", &hold)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_until("merge restore hold", || PathBuf::from(format!("{hold_text}.waiting")).exists());
    let oid = repo.ok(&["rev-parse", "refs/merge-stash"]).trim().to_owned();
    repo.ok(&["gc", "--prune=now"]);
    assert_eq!(
        repo.ok(&["cat-file", "-t", &oid]).trim(),
        "commit",
        "concurrent gc kept the stash reachable through refs/merge-stash"
    );
    fs::write(format!("{hold_text}.release"), b"").unwrap();
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stdout}{stderr}");
    assert!(stdout.contains("Trying merge strategy recursive..."), "{stdout}{stderr}");
    assert_eq!(repo.read("b.txt"), "dirty\n", "restoration applied after concurrent gc");
    assert!(repo.read("a.txt").contains("<<<<<<<"));
    assert!(!repo.run(&["rev-parse", "--verify", "refs/merge-stash"]).status.success());
    repo.fsck_clean();
}

#[test]
fn merge_with_dirty_worktree_succeeds_and_clears_rescue_ref() {
    let world = World::new("merge-dirty-ok");
    let repo = world.init("repo");
    repo.commit(&[("a.txt", "base\n"), ("b.txt", "base\n"), ("c.txt", "base\n")], "base");
    repo.ok(&["checkout", "-q", "-b", "feat"]);
    repo.commit(&[("a.txt", "feat\n")], "feat");
    repo.ok(&["checkout", "-q", "main"]);
    repo.commit(&[("c.txt", "main\n")], "main");
    repo.write("b.txt", "dirty\n");
    let output = repo.run(&["merge", "-m", "merge feat", "feat"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}{stderr}");
    assert_eq!(repo.read("b.txt"), "dirty\n", "unrelated local change survives a clean merge");
    assert_eq!(repo.status(), " M b.txt\n");
    assert!(!repo.run(&["rev-parse", "--verify", "refs/merge-stash"]).status.success());
    repo.fsck_clean();
}
