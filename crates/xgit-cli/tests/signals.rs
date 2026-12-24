use std::io::Write as _;
use std::os::unix::process::ExitStatusExt as _;
use std::process::{Child, Command, Stdio};

fn stripspace() -> std::io::Result<Child> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xgit"));
    command.arg("stripspace").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    command.spawn()
}

#[test]
fn an_interrupt_kills_the_process_by_that_signal() {
    let mut child = stripspace().unwrap();
    child.stdin.as_mut().unwrap().write_all(b"started\n").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));
    let id = child.id().to_string();
    assert!(Command::new("/bin/kill").args(["-INT", &id]).status().unwrap().success());
    assert_eq!(child.wait().unwrap().signal(), Some(2));
}

#[test]
fn a_closed_reader_ends_the_process_silently_by_sigpipe() {
    let mut child = stripspace().unwrap();
    drop(child.stdout.take());
    child.stdin.take().unwrap().write_all(&b"line\n".repeat(50_000)).unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.signal(), Some(13));
    assert!(output.stderr.is_empty());
}
