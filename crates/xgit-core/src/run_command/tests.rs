use super::*;
use crate::odb::tests::Scratch;
use std::os::unix::fs::symlink;

fn environment() -> Environment {
    let mut environment = Environment::default();
    environment.set("PATH", std::env::var_os("PATH").unwrap());
    environment
}

fn shell<'a>(environment: &'a Environment, arguments: &[&str]) -> ChildProcess<'a> {
    let arguments = arguments.iter().map(OsString::from).collect();
    ChildProcess { shell: true, stdin: Stream::Pipe, stdout: Stream::Pipe, ..ChildProcess::new(environment, arguments) }
}

fn texts(notices: &Notices) -> String {
    let mut out = Vec::new();
    notices.write_to(&mut out).unwrap();
    String::from_utf8(out).unwrap()
}

#[test]
fn the_shell_runs_only_commands_that_need_it() {
    let environment = environment();
    let words = |arguments: &[&str]| shell(&environment, arguments).shell_words();
    assert_eq!(words(&["plain", "a b"]), ["plain", "a b"]);
    assert_eq!(words(&["exit 3"]), ["/bin/sh", "-c", "exit 3", "exit 3"]);
    assert_eq!(words(&["f x", "a b"]), ["/bin/sh", "-c", "f x \"$@\"", "f x", "a b"]);
    let mut child = shell(&environment, &["printf '%s|' \"$0\"", "a b", "c"]).start(&Notices::default()).unwrap();
    assert_eq!(child.exchange(b"").output, b"printf '%s|' \"$0\"|a b|c|");
    assert_eq!(child.finish(), 0);
}

#[test]
fn more_data_than_a_pipe_holds_goes_both_ways() {
    let environment = environment();
    let notices = Notices::default();
    let data = vec![b'x'; 1 << 20];
    let mut child = shell(&environment, &["cat"]).start(&notices).unwrap();
    let exchange = child.exchange(&data);
    assert!(exchange.read.is_ok() && exchange.write.is_ok());
    assert!(exchange.output == data);
    assert_eq!(child.finish(), 0);
    let mut child = shell(&environment, &["exit 0"]).start(&notices).unwrap();
    assert!(child.exchange(&data).write.is_ok());
    assert_eq!(child.finish(), 0);
    assert_eq!(texts(&notices), "");
}

#[test]
fn exit_statuses_read_as_in_a_shell() {
    let environment = environment();
    let notices = Notices::default();
    let run = |command: &str| shell(&environment, &[command]).start(&notices).unwrap().finish();
    assert_eq!(run("exit 7"), 7);
    // Dying of it takes the default action, although this process ignores SIGPIPE.
    assert_eq!(run("kill -PIPE $$"), 128 + 13);
    assert_eq!(run("kill -INT $$"), 128 + 2);
    assert_eq!(texts(&notices), "");
    assert_eq!(run("kill -TERM $$"), 128 + 15);
    assert_eq!(texts(&notices), "error: kill -TERM $$ died of signal 15\n");
    let child = shell(&environment, &["cat"]).start(&notices).unwrap();
    child.terminate();
    assert_eq!(child.finish(), 128 + 15);
}

#[test]
fn programs_are_found_in_path_and_failures_are_reported() {
    let scratch = Scratch::new("run-command");
    let script = |name: &str, mode: u32| {
        let path = scratch.path().join(name);
        fs::write(&path, "echo \"$0 $1\"\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
    };
    script("no-shebang", 0o755);
    script("not-executable", 0o644);
    let mut environment = environment();
    environment.set("PATH", ":/nonexistent");
    let notices = Notices::default();
    let process = |name: &str| ChildProcess {
        base: Some(scratch.path()),
        stdout: Stream::Pipe,
        ..ChildProcess::new(&environment, vec![name.into(), "one".into()])
    };
    let mut child = process("no-shebang").start(&notices).unwrap();
    assert_eq!(child.exchange(b"").output, b"./no-shebang one\n");
    assert_eq!(child.finish(), 0);
    assert_eq!(texts(&notices), "");

    assert!(process("not-executable").start(&notices).is_err());
    assert_eq!(texts(&notices), "error: cannot run not-executable: No such file or directory\n");
    assert!(process("./not-executable").start(&notices).is_err());
    assert_eq!(texts(&notices), "fatal: cannot exec './not-executable': Permission denied\n");
    let lost = ChildProcess { directory: Some(Path::new("lost")), ..process("/bin/sh") };
    assert_eq!(lost.run(&notices), -1);
    assert_eq!(texts(&notices), "fatal: exec '/bin/sh': cd to 'lost' failed: No such file or directory\n");
}

#[test]
fn only_the_child_sees_changes_of_its_environment() {
    let mut environment = environment();
    environment.set("XGIT_REMOVED", "1");
    let mut process = shell(&environment, &["echo \"$XGIT_ADDED-$XGIT_REMOVED\""]);
    process.environment.to_mut().set("XGIT_ADDED", "yes");
    process.environment.to_mut().remove("XGIT_REMOVED");
    let mut child = process.start(&Notices::default()).unwrap();
    assert_eq!(child.exchange(b"").output, b"yes-\n");
    assert!(environment.get("XGIT_ADDED").is_none() && environment.get("XGIT_REMOVED").is_some());
}

#[test]
fn reexecution_resolves_dashed_symlinks_to_the_multicall_binary() {
    let scratch = Scratch::new("run-command-git");
    let bin = scratch.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    fs::write(bin.join("git"), "").unwrap();
    symlink("git", bin.join("git-receive-pack")).unwrap();
    assert_eq!(git_binary(bin.join("git-receive-pack")), bin.join("git"));

    let libexec = scratch.path().join("libexec/git-core");
    fs::create_dir_all(&libexec).unwrap();
    fs::write(libexec.join("git-receive-pack"), "").unwrap();
    assert_eq!(git_binary(libexec.join("git-receive-pack")), bin.join("git"));

    let elsewhere = scratch.path().join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::write(elsewhere.join("git"), "").unwrap();
    fs::write(elsewhere.join("git-receive-pack"), "").unwrap();
    assert_eq!(git_binary(elsewhere.join("git-receive-pack")), elsewhere.join("git"));

    let solo = scratch.path().join("solo");
    fs::create_dir_all(&solo).unwrap();
    let alone = solo.join("xgit");
    fs::write(&alone, "").unwrap();
    assert_eq!(git_binary(alone.clone()), alone);
}

#[test]
fn dropping_a_child_waits_for_it() {
    let environment = environment();
    let scratch = Scratch::new("run-command-drop");
    let process = ChildProcess {
        base: Some(scratch.path()),
        clean_on_exit: true,
        ..shell(&environment, &["cat >/dev/null; sleep 0.1; echo done >done"])
    };
    drop(process.start(&Notices::default()).unwrap());
    assert!(scratch.path().join("done").exists());
}
