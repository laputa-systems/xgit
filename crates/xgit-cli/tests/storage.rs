//! Object publication under a full disk and when the process is killed, with a second hash.

#![expect(clippy::unwrap_used, reason = "the lint exempts only functions marked as tests")]

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use xgit_core::object::{self, ObjectKind};
use xgit_core::oid::HashKind;

/// A repository with `extensions.compatObjectFormat` and a home away from the user's settings.
struct Repo(PathBuf);

impl Repo {
    fn dual(name: &str) -> Self {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("storage-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for directory in ["home", "repo/.git/objects/pack", "repo/.git/refs"] {
            fs::create_dir_all(root.join(directory)).unwrap();
        }
        fs::write(root.join("home/gitconfig"), "").unwrap();
        fs::write(root.join("repo/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(
            root.join("repo/.git/config"),
            "[core]\n\trepositoryformatversion = 1\n\tfilemode = true\n\tbare = false\n\
             [extensions]\n\tcompatobjectformat = sha256\n",
        )
        .unwrap();
        Self(fs::canonicalize(root.join("repo")).unwrap())
    }

    fn configure(&self, command: &mut Command) {
        let home = self.0.parent().unwrap().join("home");
        command
            .env_clear()
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join("xdg"))
            .env("GIT_CONFIG_GLOBAL", home.join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CEILING_DIRECTORIES", self.0.parent().unwrap())
            .env("GIT_TEST_FSYNC", "false")
            .current_dir(&self.0);
    }

    fn command(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_xgit"));
        command.args(arguments).stdin(Stdio::null());
        self.configure(&mut command);
        command
    }

    fn run(&self, arguments: &[&str]) -> Output {
        self.command(arguments).output().unwrap()
    }

    fn succeed(&self, arguments: &[&str]) {
        let output = self.run(arguments);
        assert!(output.status.success(), "{arguments:?}: {}", String::from_utf8_lossy(&output.stderr));
    }

    fn objects(&self) -> PathBuf {
        self.0.join(".git/objects")
    }

    fn index(&self) -> PathBuf {
        self.0.join(".git/index")
    }

    fn map(&self) -> PathBuf {
        self.objects().join("loose-object-idx")
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    fn loose(&self, oid: &xgit_core::oid::Oid) -> PathBuf {
        let hex = oid.to_string();
        self.objects().join(&hex[..2]).join(&hex[2..])
    }

    fn temporary_directories(&self) -> Vec<PathBuf> {
        fs::read_dir(self.objects())
            .unwrap()
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.file_name().is_some_and(|name| name.as_encoded_bytes().starts_with(b"tmp_objdir-")))
            .collect()
    }

    fn published_files(&self) -> Vec<PathBuf> {
        let mut found = Vec::new();
        collect_files(&self.objects(), &self.objects(), &mut found);
        found.sort();
        found
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.0.parent().unwrap());
    }
}

fn collect_files(root: &Path, directory: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            if path.file_name().is_some_and(|name| name.as_encoded_bytes().starts_with(b"tmp_objdir-")) {
                continue;
            }
            collect_files(root, &path, found);
        } else {
            found.push(path.strip_prefix(root).unwrap().to_owned());
        }
    }
}

/// Pseudo-random bytes: zlib cannot shrink them below the file size limit.
fn incompressible(length: usize) -> Vec<u8> {
    let mut state = 0x2545_f491_4f6c_dd1du64;
    (0..length)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

#[test]
fn a_full_disk_during_a_dual_hash_write_leaves_the_index_the_map_and_the_objects_unchanged() {
    let repo = Repo::dual("full-disk");
    fs::write(repo.file("file"), b"kept\n").unwrap();
    repo.succeed(&["update-index", "--add", "file"]);
    let index_before = fs::read(repo.index()).unwrap();
    let map_before = fs::read(repo.map()).unwrap();
    let objects_before = repo.published_files();
    fs::write(repo.file("big"), incompressible(64 * 1024)).unwrap();

    let mut command = Command::new("/bin/sh");
    command.args(["-c", "trap '' XFSZ; ulimit -f 8; exec \"$@\"", "sh"]).arg(env!("CARGO_BIN_EXE_xgit"));
    command.args(["-C", repo.0.to_str().unwrap(), "update-index", "--add", "big"]);
    repo.configure(&mut command);
    let output = command.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(128), "{stderr}");
    assert!(stderr.contains("fatal: unable to write loose object file: File too large"), "{stderr}");
    assert_eq!(fs::read(repo.index()).unwrap(), index_before);
    assert_eq!(fs::read(repo.map()).unwrap(), map_before);
    assert_eq!(repo.published_files(), objects_before);
    assert!(repo.temporary_directories().is_empty());
    assert!(!repo.0.join(".git/index.lock").exists());
}

#[test]
fn a_dual_hash_write_killed_before_commit_becomes_visible_only_when_it_runs_again() {
    let repo = Repo::dual("interrupt");
    fs::write(repo.file("file"), b"kept\n").unwrap();
    repo.succeed(&["update-index", "--add", "file"]);
    let index_before = fs::read(repo.index()).unwrap();
    let map_before = fs::read(repo.map()).unwrap();
    fs::write(repo.file("pending"), b"pending\n").unwrap();
    let native = object::hash_object(HashKind::Sha1, ObjectKind::Blob, b"pending\n").unwrap();
    let compat = object::hash_object(HashKind::Sha256, ObjectKind::Blob, b"pending\n").unwrap();

    let mut child = repo
        .command(&["update-index", "--add", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(b"pending\n").unwrap();
    input.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let staged = loop {
        if repo.temporary_directories().iter().any(|directory| repo_has_files(directory)) {
            break true;
        }
        if Instant::now() >= deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(staged, "the object was not written below a temporary object directory");
    child.kill().unwrap();
    let status = child.wait().unwrap();
    drop(input);
    assert!(status.code().is_none());
    assert!(!repo.loose(&native).exists());
    assert!(!repo.loose(&compat).exists());
    assert_eq!(fs::read(repo.index()).unwrap(), index_before);
    assert_eq!(fs::read(repo.map()).unwrap(), map_before);
    assert!(repo.0.join(".git/index.lock").exists());
    let missing = repo.run(&["cat-file", "-t", &compat.to_string()]);
    assert!(!missing.status.success());

    fs::remove_file(repo.0.join(".git/index.lock")).unwrap();
    repo.succeed(&["update-index", "--add", "pending"]);
    assert!(repo.loose(&native).exists());
    let map = fs::read_to_string(repo.map()).unwrap();
    assert!(map.contains(&format!("{native} {compat}")));
    let output = repo.run(&["cat-file", "-t", &compat.to_string()]);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(output.stdout, b"blob\n");
}

fn repo_has_files(directory: &Path) -> bool {
    match fs::read_dir(directory) {
        Ok(entries) => entries.filter_map(|entry| entry.ok()).any(|entry| {
            let path = entry.path();
            path.is_dir() && repo_has_files(&path) || path.is_file()
        }),
        Err(_) => false,
    }
}
