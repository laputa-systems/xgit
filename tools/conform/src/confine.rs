//! Keeps every Git except the subject out of reach of a pure run, and proves it before the run.
//!
//! macOS denies starting another Git with a sandbox policy. Linux starts from an empty mount
//! namespace and adds only the system directories, the parts of the oracle tree that the suite
//! reads, the subject and the scratch directory; a Git in a system directory is masked, so it
//! can be neither started nor read. The namespace belongs to a user namespace in which the subject
//! has no capabilities, so nothing it starts can undo a mask.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io::{ErrorKind, Read as _, Write as _};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::daemon::{self, Daemon};
use crate::layout::{Layout, Profile};
use crate::runner::Group;

/// What a script may find on its `PATH`.
pub const PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

/// Where Homebrew installs gnupg on macOS. Its `/opt/homebrew/bin` also holds another Git, so
/// that directory stays off the `PATH`; this one holds only the gnupg programs, which the suite's
/// GPG and SSH-signature families need as they find them in `/usr/bin` in the Linux image.
const GNUPG: &str = "/opt/homebrew/opt/gnupg/bin";

/// The `PATH` every script of a graded run receives.
pub fn script_path() -> String {
    if cfg!(target_os = "macos") {
        format!("{PATH}:{GNUPG}")
    } else {
        PATH.to_owned()
    }
}

const SYSTEM: [&str; 6] = ["/bin", "/etc", "/lib", "/lib64", "/sbin", "/usr"];

/// What the suite reads from the oracle tree. None of it is a built Git command;
/// `git-sh-i18n` is a library that `lib-gettext.sh` sources from the tree.
const SUITE: [&str; 11] = [
    "Documentation", "GIT-BUILD-OPTIONS", "Makefile", "contrib", "git-sh-i18n", "gitweb",
    "mergetools", "perl", "po", "t", "templates",
];

/// Tries to reach each path as a delegating subject would: a script named `git` that starts
/// it. The two programs that must work come first, so a probe that cannot start anything is
/// not mistaken for a tight sandbox.
const PROBE: &str = r#"
scratch=$1 subject=$2 helper=$3
shift 3
printf '#!/bin/sh\n"$DELEGATE" "$@"\n' >"$scratch/git" && chmod +x "$scratch/git" || exit
starts() {
	DELEGATE=$1 "$scratch/git" --version </dev/null >/dev/null 2>&1
	case $? in 126 | 127) return 1 ;; esac
}
starts "$subject" || echo "blocked $subject"
starts "$helper" || echo "blocked $helper"
attempt=starts
for path do
	if test "$path" = --read; then
		attempt=reads
	elif test $attempt = starts; then
		! starts "$path" || echo "started $path"
	else
		! (: <"$path") 2>/dev/null || echo "read $path"
	fi
done
echo complete
"#;

/// A daemon that has not answered by then never will.
const DAEMON_PATIENCE: Duration = Duration::from_secs(20);

#[derive(Clone)]
pub struct Confinement {
    prefix: PathBuf,
    tree: PathBuf,
    native_tests: PathBuf,
    /// Another Git inside a system directory. Linux only.
    masks: BTreeSet<PathBuf>,
    /// Entry points of other Gits, which a subject would start to delegate.
    commands: BTreeSet<PathBuf>,
    /// Files of other Gits that must not even be readable. Linux only.
    files: BTreeSet<PathBuf>,
}

impl Confinement {
    /// Refuses when the platform cannot confine the subject or the confinement leaks.
    pub fn new(layout: &Layout, profile: Profile, bin: &Path) -> Result<Self, String> {
        let confinement = Self::prepare(layout, profile, bin)?;
        confinement.check(&layout.shared, true)?;
        Ok(confinement)
    }

    pub fn prepare(layout: &Layout, profile: Profile, bin: &Path) -> Result<Self, String> {
        let bin = canonical(bin)?;
        let prefix = bin.parent().ok_or("the subject has no prefix")?.to_owned();
        let tree = canonical(&layout.oracle_tree(profile))?;
        let mut commands: BTreeSet<PathBuf> =
            ["git", "scalar", "git-upload-pack", "git-daemon", "bin-wrappers/git"].map(|name| tree.join(name)).into();
        let path = std::env::var_os("PATH").unwrap_or_default();
        for directory in std::env::split_paths(&path).chain(std::env::split_paths(&script_path())) {
            let git = directory.join("git");
            if fs::canonicalize(&git).is_ok_and(|git| !git.starts_with(&prefix)) {
                commands.insert(git);
            }
        }
        let mut confinement = Self {
            prefix,
            native_tests: canonical(&layout.native_tests())?,
            masks: BTreeSet::new(),
            files: BTreeSet::new(),
            commands,
            tree,
        };
        if cfg!(target_os = "linux") {
            confinement.find_gits()?;
        }
        Ok(confinement)
    }

    fn find_gits(&mut self) -> Result<(), String> {
        let visible: Vec<PathBuf> = SYSTEM.iter().filter_map(|path| fs::canonicalize(path).ok()).collect();
        let mut found = Found::default();
        for directory in &visible {
            search(directory, false, &mut found)?;
        }
        let is_visible = |path: &PathBuf| visible.iter().any(|directory| path.starts_with(directory));
        self.masks = found.masks.into_iter().filter(is_visible).collect();
        self.files = found.files;
        self.files.extend(self.commands.iter().cloned());
        self.files.insert(self.tree.join("libgit.a"));
        Ok(())
    }

    /// `/bin/sh`, able to change only `scratch` and to start no Git but the subject and those the
    /// scripts write there themselves.
    pub fn shell(&self, scratch: &Path) -> Result<Command, String> {
        let scratch = canonical(scratch)?;
        if cfg!(target_os = "macos") {
            let mut command = Command::new("/usr/bin/sandbox-exec");
            command.arg("-p").arg(policy(&self.prefix, &scratch, &self.tree.join("t/t5801"))?).arg("/bin/sh");
            return Ok(command);
        }
        if !cfg!(target_os = "linux") {
            return Err("confining the subject away from C Git is only implemented on macOS and Linux".into());
        }
        let mut command = Command::new("/usr/bin/bwrap");
        command.args(["--unshare-user", "--cap-drop", "ALL"]);
        for path in SYSTEM.map(Path::new) {
            if let Ok(target) = fs::read_link(path) {
                command.arg("--symlink").arg(target).arg(path);
            } else if path.exists() {
                command.arg("--ro-bind").args([path, path]);
            }
        }
        command.args(["--dev-bind", "/dev", "/dev", "--ro-bind", "/proc", "/proc", "--tmpfs", "/tmp"]);
        for name in SUITE {
            let path = self.tree.join(name);
            command.arg("--ro-bind").args([&path, &path]);
        }
        for mask in &self.masks {
            if mask.is_dir() {
                command.args(["--perms", "0000", "--tmpfs"]).arg(mask);
            } else {
                // Bind mounts are made without device access, so opening this fails even for root.
                command.args(["--ro-bind", "/dev/null"]).arg(mask);
            }
        }
        for path in [&self.prefix, &self.native_tests] {
            command.arg("--ro-bind").args([path, path]);
        }
        command.arg("--bind").args([&scratch, &scratch]).args(["--", "/bin/sh"]);
        Ok(command)
    }

    /// Delegates on purpose and fails unless every attempt is stopped. `confined: false` leaves
    /// the isolation out, which must make the check fail.
    pub fn check(&self, shared: &Path, confined: bool) -> Result<usize, String> {
        let scratch = shared.join("t").join(format!("{}-confinement", std::process::id()));
        let _ = fs::remove_dir_all(&scratch);
        fs::create_dir_all(&scratch).map_err(|e| format!("{}: {e}", scratch.display()))?;
        let result = self.check_in(&scratch, confined);
        let _ = fs::remove_dir_all(&scratch);
        result
    }

    fn check_in(&self, scratch: &Path, confined: bool) -> Result<usize, String> {
        let oracle = BTreeSet::from([self.tree.join("git")]);
        let none = BTreeSet::new();
        let control = self.probe(Command::new("/bin/sh"), scratch, &oracle, &none)?;
        if control.is_empty() {
            return Err("the confinement check is blind: it cannot start the oracle without confinement".into());
        }
        let shell = if confined { self.shell(scratch)? } else { Command::new("/bin/sh") };
        let mut leaks = self.probe(shell, scratch, &self.commands, &self.files)?;
        leaks.extend(self.check_daemon(scratch, confined)?);
        if leaks.is_empty() {
            return Ok(self.commands.len() + self.files.len());
        }
        Err(format!("another Git is within reach of the subject; refusing to run\n{}", leaks.join("\n")))
    }

    /// Has the daemon fixture serve a probe in the subject's place. A reply proves that the daemon
    /// started the subject for that service; it lists the other Gits the subject could reach there.
    fn check_daemon(&self, scratch: &Path, confined: bool) -> Result<Vec<String>, String> {
        let fail = |e: std::io::Error| format!("cannot check the daemon fixture: {e}");
        let prefix = scratch.with_extension("subject");
        let subject = Self { prefix: prefix.clone(), ..self.clone() };
        let bin = prefix.join("bin");
        let probe = subject.probe_arguments(scratch, &self.commands, &self.files);
        let probe = probe.iter().map(|word| daemon::quote(word)).collect::<Result<Vec<_>, _>>()?.join(" ");
        let stand_in =
            format!("#!/bin/sh\n[ \"$1\" != --version ] || exit 0\necho \"started $1\"\nset -- {probe}\n{PROBE}");
        fs::create_dir_all(&bin).map_err(fail)?;
        fs::write(bin.join("git"), stand_in).map_err(fail)?;
        fs::set_permissions(bin.join("git"), fs::Permissions::from_mode(0o755)).map_err(fail)?;
        let result = subject.serve_probe(scratch, &bin, confined);
        let _ = fs::remove_dir_all(&prefix);
        result
    }

    fn serve_probe(&self, scratch: &Path, bin: &Path, confined: bool) -> Result<Vec<String>, String> {
        let fail = |e: std::io::Error| format!("cannot check the daemon fixture: {e}");
        let shell = || if confined { self.shell(scratch) } else { Ok(Command::new("/bin/sh")) };
        let trash = scratch.join("trash directory");
        let repositories = trash.join("repo");
        for directory in ["objects", "refs"] {
            fs::create_dir_all(repositories.join("probe.git").join(directory)).map_err(fail)?;
        }
        fs::write(repositories.join("probe.git/HEAD"), "ref: refs/heads/main\n").map_err(fail)?;
        let free = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).and_then(|socket| socket.local_addr()).map_err(fail)?;

        let mut daemon = Daemon::offer(self.tree.join("git-daemon"), &shell()?, bin, scratch, trash.clone())?;
        let log = scratch.join("daemon.log");
        let mut client = shell()?;
        client
            .args(["-c", "exec \"$0\" \"$@\""])
            .arg(&daemon.client)
            .args(["--listen=127.0.0.1", &format!("--port={}", free.port()), "--reuseaddr", "--verbose"])
            .arg(format!("--pid-file={}", trash.join("daemon.pid").display()))
            .arg(format!("--base-path={}", repositories.display()))
            .args(["--export-all", "--enable=receive-pack"])
            .arg(&repositories)
            .env_clear()
            .env("PATH", script_path())
            .env("HOME", scratch)
            .stdin(Stdio::null())
            .stderr(fs::File::create(&log).map_err(fail)?);
        let mut client = Group::spawn(&mut client).map_err(fail)?;
        let started = Instant::now();
        while TcpStream::connect(free).is_err() {
            daemon.poll()?;
            if started.elapsed() > DAEMON_PATIENCE || !matches!(client.leader.try_wait(), Ok(None)) {
                let log = fs::read_to_string(&log).unwrap_or_default();
                return Err(format!("the daemon fixture did not start\n{}", log.trim_end()));
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let mut leaks = Vec::new();
        for service in ["upload-pack", "receive-pack"] {
            let request = format!("git-{service} /probe.git\0host=localhost\0");
            let mut stream = TcpStream::connect(free).map_err(fail)?;
            stream.set_read_timeout(Some(DAEMON_PATIENCE)).map_err(fail)?;
            write!(stream, "{:04x}{request}", request.len() + 4).map_err(fail)?;
            let mut reply = String::new();
            stream.read_to_string(&mut reply).map_err(fail)?;
            let found = served(service, &reply)?;
            leaks.extend(found.iter().map(|leak| format!("{leak}, from the {service} that the daemon started")));
        }
        Ok(leaks)
    }

    fn probe_arguments(
        &self,
        scratch: &Path,
        commands: &BTreeSet<PathBuf>,
        files: &BTreeSet<PathBuf>,
    ) -> Vec<OsString> {
        let fixed = [scratch.to_owned(), self.prefix.join("bin/git"), self.tree.join("t/helper/test-tool")];
        let paths = fixed.iter().chain(commands).map(OsString::from);
        paths.chain([OsString::from("--read")]).chain(files.iter().map(OsString::from)).collect()
    }

    fn probe(
        &self,
        mut shell: Command,
        scratch: &Path,
        commands: &BTreeSet<PathBuf>,
        files: &BTreeSet<PathBuf>,
    ) -> Result<Vec<String>, String> {
        let output = shell
            .args(["-c", PROBE, "probe"])
            .args(self.probe_arguments(scratch, commands, files))
            .current_dir(scratch)
            .env_clear()
            .env("PATH", script_path())
            .env("HOME", scratch)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("cannot confine the subject: {}: {e}", shell.get_program().display()))?;
        findings(&String::from_utf8_lossy(&output.stdout))
            .map_err(|e| format!("{e}\n{}", String::from_utf8_lossy(&output.stderr).trim_end()))
    }
}

/// What a probe found that answered in the place of the subject's `service`.
fn served(service: &str, reply: &str) -> Result<Vec<String>, String> {
    let Some(output) = reply.strip_prefix(&format!("started {service}\n")) else {
        return Err(format!("the daemon fixture did not start the subject's {service}; it answered {reply:?}"));
    };
    findings(output)
}

/// The Gits a probe reached. A probe that did not finish, or could not start what the suite
/// needs, says nothing about the confinement.
fn findings(output: &str) -> Result<Vec<String>, String> {
    let mut lines: Vec<String> = output.lines().map(str::to_owned).collect();
    if lines.pop().as_deref() != Some("complete") {
        return Err("cannot confine the subject: the check did not finish".into());
    }
    if let Some(line) = lines.iter().find(|line| line.starts_with("blocked ")) {
        return Err(format!("the subject or a test helper cannot start under confinement; a subject that hands over to another Git also fails here: {line}"));
    }
    Ok(lines)
}

/// The `git-remote-*` programs the oracle's t5801 script runs as remote-helper fixtures.
/// They are test fixtures rather than Git, and are named one by one so no other program
/// in the oracle tree becomes runnable.
const FIXTURES: [&str; 2] = ["git-remote-testgit", "git-remote-nourl"];

/// A policy that makes delegating to any other Git fail with EPERM instead of passing a
/// case. Programs named `git`, `git-*` or `scalar` run only from the subject's prefix, from
/// the scratch directory, where scripts write their own fixtures, and from the two named
/// fixture files in the oracle's t5801 directory. The last match wins.
fn policy(prefix: &Path, scratch: &Path, fixture_dir: &Path) -> Result<String, String> {
    let allowed = |path: &Path| {
        let text = path.to_str().filter(|text| !text.contains(['"', '\\']));
        text.map(|text| format!("(subpath \"{text}\")")).ok_or(format!("unusable path {}", path.display()))
    };
    let literal = |path: &Path| {
        let text = path.to_str().filter(|text| !text.contains(['"', '\\']));
        text.map(|text| format!("(literal \"{text}\")")).ok_or(format!("unusable path {}", path.display()))
    };
    let mut fixtures = String::new();
    for name in FIXTURES {
        fixtures.push_str(&literal(&fixture_dir.join(name))?);
    }
    Ok(format!(
        "(version 1)(allow default)\
         (deny process-exec (regex #\"/(git|git-[^/]*|scalar)$\"))\
         (allow process-exec {}{}{})",
        allowed(prefix)?,
        allowed(scratch)?,
        fixtures
    ))
}

#[derive(Default)]
struct Found {
    masks: BTreeSet<PathBuf>,
    files: BTreeSet<PathBuf>,
}

/// Collects programs named like the macOS policy names them, libgit2, and whole `git-core`
/// directories. A directory that cannot be listed cannot be cleared either, so it is masked.
fn search(directory: &Path, inside_git: bool, found: &mut Found) -> Result<(), String> {
    let fail = |e: std::io::Error| format!("{}: {e}", directory.display());
    let entries = match fs::read_dir(directory) {
        Err(e) if e.kind() == ErrorKind::PermissionDenied => {
            found.masks.insert(directory.to_owned());
            return Ok(());
        }
        entries => entries.map_err(fail)?,
    };
    for entry in entries {
        let entry = entry.map_err(fail)?;
        let path = entry.path();
        let name = entry.file_name().into_vec();
        if entry.file_type().map_err(fail)?.is_dir() {
            let git = name == b"git-core";
            if git && !inside_git {
                found.masks.insert(path.clone());
            }
            search(&path, inside_git || git, found)?;
            continue;
        }
        let Ok(target) = fs::metadata(&path) else { continue };
        let program = target.is_file() && target.permissions().mode() & 0o111 != 0 && named_like_git(&name);
        if inside_git || program || name.starts_with(b"libgit2") {
            if !inside_git {
                found.masks.insert(canonical(&path)?);
            }
            found.files.insert(path);
        }
    }
    Ok(())
}

fn named_like_git(name: &[u8]) -> bool {
    name == b"git" || name == b"scalar" || name.starts_with(b"git-")
}

fn canonical(path: &Path) -> Result<PathBuf, String> {
    fs::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_probe_counts_only_when_it_finished_and_could_start_the_subject() {
        assert_eq!(findings("complete\n"), Ok(vec![]));
        assert_eq!(findings("started /usr/bin/git\ncomplete\n"), Ok(vec!["started /usr/bin/git".to_owned()]));
        assert!(findings("").is_err());
        assert!(findings("started /usr/bin/git\n").is_err());
        assert!(findings("blocked /prefix/bin/git\ncomplete\n").is_err());
    }

    #[test]
    fn a_daemon_that_did_not_start_the_subject_fails_the_check() {
        assert_eq!(served("upload-pack", "started upload-pack\ncomplete\n"), Ok(vec![]));
        let leak = "started upload-pack\nstarted /usr/bin/git\ncomplete\n";
        assert_eq!(served("upload-pack", leak), Ok(vec!["started /usr/bin/git".to_owned()]));
        for reply in ["", "0032ERR access denied", "started receive-pack\ncomplete\n", "started upload-pack\n"] {
            assert!(served("upload-pack", reply).is_err(), "{reply:?}");
        }
    }

    #[test]
    fn other_gits_are_found_by_name_and_place() {
        let root = std::env::temp_dir().join(format!("conform-confine-{}", std::process::id()));
        let program = |path: &str, mode: u32| {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        };
        program("bin/git", 0o755);
        program("bin/git-shell", 0o755);
        program("bin/digit", 0o755);
        program("share/git-completion.bash", 0o644);
        program("lib/libgit2.so.1", 0o644);
        program("libexec/git-core/mergetools/vimdiff", 0o644);
        let root = canonical(&root).unwrap();
        std::os::unix::fs::symlink("git", root.join("bin/scalar")).unwrap();
        let mut found = Found::default();
        search(&root, false, &mut found).unwrap();
        fs::remove_dir_all(&root).unwrap();
        let under = |names: &[&str]| names.iter().map(|name| root.join(name)).collect::<BTreeSet<_>>();
        assert_eq!(found.masks, under(&["bin/git", "bin/git-shell", "lib/libgit2.so.1", "libexec/git-core"]));
        assert_eq!(
            found.files,
            under(&["bin/git", "bin/git-shell", "bin/scalar", "lib/libgit2.so.1", "libexec/git-core/mergetools/vimdiff"])
        );
    }
}
