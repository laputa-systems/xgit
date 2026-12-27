//! The built-in file system monitor daemon exits when its repository goes away.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(20);

struct World(PathBuf);

impl World {
    fn new(name: &str) -> Self {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("fsmonitor-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("home")).unwrap();
        fs::create_dir_all(root.join("repo")).unwrap();
        let world = Self(fs::canonicalize(root).unwrap());
        fs::write(world.0.join("home/gitconfig"), "").unwrap();
        let output = world.command("repo", &["init", "-q"]).output().unwrap();
        assert!(output.status.success(), "init: {}", String::from_utf8_lossy(&output.stderr));
        world
    }

    fn repo(&self) -> PathBuf {
        self.0.join("repo")
    }

    fn socket(&self) -> PathBuf {
        self.repo().join(".git/fsmonitor--daemon.ipc")
    }

    fn command(&self, directory: &str, arguments: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_xgit"));
        command
            .env_clear()
            .env("HOME", self.0.join("home"))
            .env("XDG_CONFIG_HOME", self.0.join("home/xdg"))
            .env("GIT_CONFIG_GLOBAL", self.0.join("home/gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CEILING_DIRECTORIES", &self.0)
            .current_dir(self.0.join(directory))
            .stdin(Stdio::null())
            .args(arguments);
        command
    }

    fn daemon(&self) -> Daemon {
        let mut command = self.command("repo", &["fsmonitor--daemon", "run", "--detach"]);
        command.stdout(Stdio::null()).stderr(Stdio::null());
        let mut child = command.spawn().unwrap();
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("daemon exited before listening: {status:?}");
            }
            if self.command("repo", &["fsmonitor--daemon", "status"]).output().is_ok_and(|output| output.status.success()) {
                return Daemon(child);
            }
            assert!(Instant::now() < deadline, "daemon did not listen on {}", self.socket().display());
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Daemon(Child);

impl Daemon {
    fn wait_exit(mut self) {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match self.0.try_wait().unwrap() {
                Some(status) => {
                    assert!(status.success(), "daemon exit status: {status:?}");
                    return;
                }
                None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
                None => panic!("daemon did not exit"),
            }
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[test]
fn exits_when_the_worktree_is_removed() {
    let world = World::new("worktree");
    let daemon = world.daemon();
    fs::remove_dir_all(world.repo()).unwrap();
    daemon.wait_exit();
}

#[test]
fn exits_when_the_gitdir_is_removed() {
    let world = World::new("gitdir");
    let daemon = world.daemon();
    fs::remove_dir_all(world.repo().join(".git")).unwrap();
    daemon.wait_exit();
}

#[test]
fn exits_when_the_gitdir_is_renamed() {
    let world = World::new("renamed");
    let daemon = world.daemon();
    fs::rename(world.repo().join(".git"), world.repo().join(".git-away")).unwrap();
    daemon.wait_exit();
}

#[test]
fn exits_when_the_ipc_socket_is_removed() {
    let world = World::new("socket");
    let daemon = world.daemon();
    fs::remove_file(world.socket()).unwrap();
    daemon.wait_exit();
}
