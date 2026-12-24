//! Settings reach every command through the one reader of configuration.

#![allow(clippy::unwrap_used, reason = "the lint exempts only functions marked as tests")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// A repository on branch `topic` and a home directory, away from the user's own settings.
struct World(PathBuf);

impl World {
    fn new(name: &str) -> Self {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("config-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for directory in ["home", "repo/sub", "repo/.git/objects", "repo/.git/refs"] {
            fs::create_dir_all(root.join(directory)).unwrap();
        }
        let world = Self(fs::canonicalize(root).unwrap());
        world.write("home/gitconfig", "");
        world.write("repo/.git/HEAD", "ref: refs/heads/topic\n");
        world.write("repo/.git/config", "[core]\n\trepositoryformatversion = 0\n");
        world
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    fn write(&self, name: &str, text: &str) {
        fs::write(self.path(name), text).unwrap();
    }

    fn command(&self, directory: &str, arguments: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_xgit"));
        command
            .env_clear()
            .env("HOME", self.path("home"))
            .env("XDG_CONFIG_HOME", self.path("home/xdg"))
            .env("GIT_CONFIG_GLOBAL", self.path("home/gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CEILING_DIRECTORIES", &self.0)
            .current_dir(self.path(directory))
            .stdin(Stdio::null())
            .args(arguments);
        command
    }

    fn run(&self, directory: &str, arguments: &[&str]) -> Output {
        self.command(directory, arguments).output().unwrap()
    }

    fn output(&self, directory: &str, arguments: &[&str]) -> String {
        let output = self.run(directory, arguments);
        assert!(output.status.success(), "{arguments:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap()
    }

    fn failure(&self, directory: &str, arguments: &[&str]) -> (Option<i32>, String) {
        let output = self.run(directory, arguments);
        (output.status.code(), String::from_utf8(output.stderr).unwrap())
    }

    /// The object name of `file` after the conversions that settings ask for.
    fn hash(&self) -> String {
        self.output("repo", &["hash-object", "file"])
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const RAW: &str = "a\r\n";

#[test]
fn hash_object_converts_as_a_conditional_include_says() {
    for (condition, holds) in [
        ("gitdir:repo/", true),
        ("gitdir:other/", false),
        ("onbranch:top*", true),
        ("onbranch:main", false),
    ] {
        let world = World::new("convert");
        world.write("repo/file", RAW);
        let raw = world.hash();
        world.write("home/crlf", "[core]\n\tautocrlf = input\n");
        world.write("home/gitconfig", "[core]\n\tautocrlf = input\n");
        let converted = world.hash();
        assert_ne!(raw, converted);
        world.write("home/gitconfig", &format!("[includeIf \"{condition}\"]\n\tpath = crlf\n"));
        assert_eq!(world.hash(), if holds { converted } else { raw }, "{condition}");
    }
}

#[test]
fn var_sees_an_editor_from_a_conditional_include() {
    let world = World::new("var");
    world.write("home/work", "[core]\n\teditor = from-gitdir\n");
    world.write("repo/.git/topic", "[core]\n\teditor = from-branch\n");
    world.write("home/gitconfig", "[includeIf \"gitdir:repo/\"]\n\tpath = work\n");
    assert_eq!(world.output("repo/sub", &["var", "GIT_EDITOR"]), "from-gitdir\n");
    let config = "[core]\n\trepositoryformatversion = 0\n[includeIf \"onbranch:topic\"]\n\tpath = topic\n";
    world.write("repo/.git/config", config);
    assert_eq!(world.output("repo/sub", &["var", "GIT_EDITOR"]), "from-branch\n");
    world.write("repo/.git/HEAD", "ref: refs/heads/main\n");
    assert_eq!(world.output("repo/sub", &["var", "GIT_EDITOR"]), "from-gitdir\n");
}

#[test]
fn bad_includes_stop_every_command() {
    let world = World::new("bad-include");
    world.write("repo/file", RAW);
    let relative = ["-c", "include.path=relative", "hash-object", "file"];
    let message = "error: relative config includes must come from files\nfatal: unable to parse command-line config\n";
    assert_eq!(world.failure("repo", &relative), (Some(128), message.to_owned()));
    world.write("repo/.git/config", "[include]\n\tpath = config\n");
    let message = "fatal: exceeded maximum include depth (10) while including\n\t.git/config\nfrom\n\t.git/config\n\
                   This might be due to circular includes.\n";
    for command in [&["hash-object", "file"][..], &["var", "GIT_EDITOR"], &["config", "list"]] {
        assert_eq!(world.failure("repo", command), (Some(128), message.to_owned()), "{command:?}");
    }
}

#[test]
fn safe_bare_repository_only_counts_in_protected_configuration() {
    let world = World::new("protected");
    fs::rename(world.path("repo/.git"), world.path("bare")).unwrap();
    let bare = "[core]\n\trepositoryformatversion = 0\n\tbare = true\n";
    world.write("bare/config", &format!("{bare}[safe]\n\tbareRepository = explicit\n"));
    let inside = ["config", "get", "core.bare"];
    assert_eq!(world.output("bare", &inside), "true\n");
    world.write("home/gitconfig", "[include]\n\tpath = safe\n");
    world.write("home/safe", "[safe]\n\tbareRepository = explicit\n");
    let (status, message) = world.failure("bare", &["hash-object", "-w", "/dev/null"]);
    assert_eq!(status, Some(128));
    assert!(message.contains("safe.bareRepository"), "{message}");
}
