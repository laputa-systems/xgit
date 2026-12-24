//! Alone in its binary: after `kill_children` this process can never start such a child again.

use std::ffi::OsString;
use std::io::Read as _;

use xgit_core::environment::Environment;
use xgit_core::odb::Notices;
use xgit_core::run_command::{ChildProcess, Stream, kill_children};

#[test]
fn a_signal_is_passed_on_to_children_that_ask_for_it() {
    let environment = Environment::new(std::env::vars_os());
    let notices = Notices::default();
    let command = "trap 'echo got it; exit' TERM; echo ready; while :; do sleep 0.05; done";
    let mut child = ChildProcess {
        shell: true,
        stdout: Stream::Pipe,
        clean_on_exit: true,
        ..ChildProcess::new(&environment, vec![OsString::from(command)])
    }
    .start(&notices)
    .unwrap();
    let mut output = child.stdout.take().unwrap();
    let mut ready = [0; 6];
    output.read_exact(&mut ready).unwrap();
    kill_children(15);
    let mut rest = String::new();
    output.read_to_string(&mut rest).unwrap();
    assert_eq!(rest, "got it\n");
    std::mem::forget(child);
}
