//! The client side of the built-in file system monitor: querying the daemon and starting it.

use std::ffi::OsString;
use std::io;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use crate::environment::Environment;
use crate::odb::Odb;
use crate::repository::Repository;
use crate::run_command::{ChildProcess, Stream};
use crate::trace2;

use super::ipc;

const WAIT_STEP: Duration = Duration::from_millis(50);
const CONNECTION_TIMEOUT: Duration = Duration::from_millis(1000);

fn connect_wait(path: &std::path::Path, wait_if_not_found: bool) -> Option<UnixStream> {
    let start = Instant::now();
    loop {
        match ipc::connect(path) {
            Ok(stream) => return Some(stream),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if !wait_if_not_found {
                    return None;
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionRefused | io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) => {}
            Err(_) => return None,
        }
        if start.elapsed() >= CONNECTION_TIMEOUT {
            return None;
        }
        std::thread::sleep(WAIT_STEP);
    }
}

fn spawn_daemon(repository: &Repository, environment: &Environment, odb: &Odb) -> bool {
    let arguments = [OsString::from("git"), OsString::from("fsmonitor--daemon"), OsString::from("start")];
    let mut child = ChildProcess::new(environment, arguments.to_vec());
    child.class = Some("fsmonitor");
    child.directory = repository.work_tree.as_deref();
    child.stdin = Stream::Null;
    child.stdout = Stream::Null;
    child.stderr = Stream::Null;
    child.run(odb.notices()) == 0
}

/// Upstream `fsmonitor_ipc__send_query`: connect, starting a daemon on the first try when none
/// answers, and return the complete packetized answer.
pub fn query_daemon(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    token: &[u8],
) -> Option<Vec<u8>> {
    let path = ipc::socket_path(repository);
    let region = trace2::Region::new("fsm_client", "query", None);
    trace2::region_enter(&region);
    trace2::data("fsm_client", None, "query/command", token);
    let result = (|| {
        let mut stream = match connect_wait(&path, false) {
            Some(stream) => stream,
            None => {
                if !spawn_daemon(repository, environment, odb) {
                    return None;
                }
                connect_wait(&path, true)?
            }
        };
        ipc::send_command(&mut stream, token).ok()?;
        let answer = ipc::read_answer(&mut stream).ok()?;
        trace2::data_integer("fsm_client", None, "query/response-length", answer.len() as i64);
        Some(answer)
    })();
    trace2::region_leave(&region);
    result
}
