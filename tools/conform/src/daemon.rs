//! Upstream's `git daemon` for pure runs, as a server outside the subject's confinement.
//!
//! `lib-git-daemon.sh` starts `$LIB_GIT_DAEMON_COMMAND`. A pure run sets it to a client in the
//! scratch directory that asks conform for the server. Conform starts only the command line of
//! that library, inside the script's own trash directory. The daemon finds one `git`: a wrapper,
//! outside the scratch directory, that enters the script's confinement again and runs the subject.

use std::ffi::OsStr;
use std::fs;
use std::io::{Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::confine;
use crate::runner::Group;

const REQUEST_LIMIT: u64 = 1 << 20;

pub struct Daemon {
    /// What the script starts in place of `git daemon`.
    pub client: PathBuf,
    program: PathBuf,
    trash: PathBuf,
    wrapper: PathBuf,
    listener: UnixListener,
    /// The client's connection and the server started for it.
    serving: Option<(UnixStream, Group)>,
}

impl Daemon {
    /// `shell` is the confined shell of the script; `bin` holds the subject.
    pub fn offer(program: PathBuf, shell: &Command, bin: &Path, scratch: &Path, trash: PathBuf) -> Result<Self, String> {
        let fail = |e: std::io::Error| format!("daemon fixture in {}: {e}", scratch.display());
        let mut wrapper = scratch.as_os_str().to_owned();
        wrapper.push("-daemon");
        let wrapper = PathBuf::from(wrapper);
        fs::create_dir_all(&wrapper).map_err(fail)?;
        let git = wrapper.join("git");
        fs::write(&git, wrapped(shell, bin)?).map_err(fail)?;
        fs::set_permissions(&git, fs::Permissions::from_mode(0o755)).map_err(fail)?;
        let client = scratch.join("daemon-client");
        let own = std::env::current_exe().map_err(fail)?;
        fs::copy(own.with_file_name("daemon-client"), &client).map_err(fail)?;
        let listener = UnixListener::bind(scratch.join("daemon.socket")).map_err(fail)?;
        listener.set_nonblocking(true).map_err(fail)?;
        Ok(Self { client, program, trash, wrapper, listener, serving: None })
    }

    /// Answers a waiting client and ends a server whose client is gone.
    pub fn poll(&mut self) -> Result<(), String> {
        if let Some((client, server)) = &mut self.serving {
            let ended = matches!(client.read(&mut [0]), Ok(0)) || !matches!(server.leader.try_wait(), Ok(None));
            if ended {
                self.serving = None;
            }
        }
        if let Ok((client, _)) = self.listener.accept() {
            self.serving = None;
            self.serving = self.serve(client).map_err(|e| format!("daemon fixture: {e}"))?;
        }
        Ok(())
    }

    fn serve(&self, mut client: UnixStream) -> std::io::Result<Option<(UnixStream, Group)>> {
        client.set_nonblocking(false)?;
        client.set_read_timeout(Some(Duration::from_secs(5)))?;
        let (arguments, environment) = match receive(&mut client) {
            // The daemon follows a symlink when it writes its pid file.
            Ok(request)
                if is_library_call(&request.0, &self.trash) && !self.trash.join("daemon.pid").is_symlink() =>
            {
                request
            }
            _ => {
                let _ = client.write_all(b"conform: only the command line of lib-git-daemon.sh is served\n");
                return Ok(None);
            }
        };
        let mut command = Command::new(&self.program);
        command
            .args(arguments)
            .env_clear()
            .envs(environment.iter().filter_map(|entry| entry.split_once('=')).filter(|(name, _)| may_pass(name)))
            .env("PATH", search_path(&self.wrapper))
            .current_dir(&self.trash)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(OwnedFd::from(client.try_clone()?));
        let server = Group::spawn(&mut command)?;
        client.set_read_timeout(Some(Duration::from_millis(1)))?;
        Ok(Some((client, server)))
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.serving = None;
        let _ = fs::remove_dir_all(&self.wrapper);
    }
}

fn search_path(first: &Path) -> std::ffi::OsString {
    let mut path = first.as_os_str().to_owned();
    path.push(":");
    path.push(confine::script_path());
    path
}

/// The arguments and the environment of the client.
fn receive(client: &mut UnixStream) -> std::io::Result<(Vec<String>, Vec<String>)> {
    let mut length = [0; 8];
    client.read_exact(&mut length)?;
    let length = u64::from_be_bytes(length);
    let mut request = String::new();
    if length > REQUEST_LIMIT || client.take(length).read_to_string(&mut request)? as u64 != length {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut entries = request.split_terminator('\0').map(str::to_owned);
    let arguments = entries.by_ref().take_while(|entry| !entry.is_empty()).collect();
    Ok((arguments, entries.collect()))
}

/// The daemon runs unconfined, so nothing in its command line may be the subject's choice.
fn is_library_call(arguments: &[String], trash: &Path) -> bool {
    let [listen, port, reuse, verbose, pid_file, base, options @ .., root] = arguments else { return false };
    let repositories = trash.join("repo").display().to_string();
    listen == "--listen=127.0.0.1"
        && port.strip_prefix("--port=").is_some_and(|port| port.parse::<u16>().is_ok())
        && reuse == "--reuseaddr"
        && verbose == "--verbose"
        && *pid_file == format!("--pid-file={}", trash.join("daemon.pid").display())
        && *base == format!("--base-path={repositories}")
        && options.iter().all(|option| ["--export-all", "--enable=receive-pack"].contains(&option.as_str()))
        && *root == repositories
}

/// `GIT_EXEC_PATH` would let the daemon look for `git` elsewhere, and the trace variables name
/// files that it would write without confinement.
fn may_pass(name: &str) -> bool {
    name == "HOME" || (name.starts_with("GIT_") && name != "GIT_EXEC_PATH" && !name.starts_with("GIT_TRACE"))
}

/// A script that runs the subject through `shell` with its own arguments.
fn wrapped(shell: &Command, bin: &Path) -> Result<String, String> {
    let subject = bin.join("git");
    let words = std::iter::once(shell.get_program())
        .chain(shell.get_args())
        .chain(["-c", "exec \"$0\" \"$@\""].map(OsStr::new))
        .chain([subject.as_os_str()])
        .map(quote)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(format!("#!/bin/sh\nPATH={}\nexport PATH\nexec {} \"$@\"\n", quote(&search_path(bin))?, words.join(" ")))
}

pub fn quote(word: &OsStr) -> Result<String, String> {
    let text = word.to_str().ok_or_else(|| format!("unusable path {}", word.display()))?;
    Ok(format!("'{}'", text.replace('\'', "'\\''")))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRASH: &str = "/s/trash directory.t5700";

    fn call(options: &[&str]) -> Vec<String> {
        let paths = [format!("--pid-file={TRASH}/daemon.pid"), format!("--base-path={TRASH}/repo")];
        let first = ["--listen=127.0.0.1", "--port=5700", "--reuseaddr", "--verbose"].map(str::to_owned);
        let options = options.iter().map(|option| (*option).to_owned());
        first.into_iter().chain(paths).chain(options).chain([format!("{TRASH}/repo")]).collect()
    }

    #[test]
    fn only_the_librarys_own_command_line_is_served() {
        let served = |arguments: &[String]| is_library_call(arguments, Path::new(TRASH));
        assert!(served(&call(&[])));
        assert!(served(&call(&["--export-all"])));
        assert!(served(&call(&["--export-all", "--enable=receive-pack"])));
        assert!(!served(&call(&["--access-hook=/usr/bin/git"])));
        assert!(!served(&call(&["--interpolated-path=/%D"])));
        assert!(!served(&[]));
        for position in 0..call(&[]).len() {
            let mut arguments = call(&[]);
            arguments[position] = "/elsewhere".into();
            assert!(!served(&arguments), "position {position}");
        }
    }

    #[test]
    fn the_daemon_cannot_be_pointed_at_another_git_or_library() {
        assert!(may_pass("HOME") && may_pass("GIT_CONFIG_NOSYSTEM"));
        for name in ["GIT_TRACE", "GIT_TRACE2_EVENT", "GIT_EXEC_PATH", "PATH", "LD_PRELOAD", "DYLD_INSERT_LIBRARIES"] {
            assert!(!may_pass(name), "{name}");
        }
    }

    #[test]
    fn whatever_the_daemon_starts_enters_the_shell_and_runs_the_subject() {
        let root = std::env::temp_dir().join(format!("conform-daemon-{}", std::process::id()));
        fs::create_dir_all(root.join("it's")).unwrap();
        let program = |path: &str, text: &str| {
            fs::write(root.join(path), text).unwrap();
            fs::set_permissions(root.join(path), fs::Permissions::from_mode(0o755)).unwrap();
        };
        program("it's/git", "#!/bin/sh\necho \"$CONFINED:$1:$2:${PATH%%:*}\"\n");
        program("shell", "#!/bin/sh\n[ \"$1\" = 'a b' ] && shift && CONFINED=yes exec /bin/sh \"$@\"\n");
        let mut shell = Command::new(root.join("shell"));
        shell.arg("a b");
        program("git", &wrapped(&shell, &root.join("it's")).unwrap());
        let output = Command::new(root.join("git")).args(["upload-pack", "x  y"]).output().unwrap();
        fs::remove_dir_all(&root).unwrap();
        let expected = format!("yes:upload-pack:x  y:{}\n", root.join("it's").display());
        assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
    }
}
