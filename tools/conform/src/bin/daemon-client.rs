//! Stands in for `git daemon` inside a confined script. It asks conform for the server, relays
//! what the server logs, and the server ends with it.

use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::net::UnixStream;

fn main() -> std::io::Result<()> {
    let mut request = Vec::new();
    for argument in std::env::args_os().skip(1) {
        request.extend([argument.as_bytes(), b"\0"].concat());
    }
    request.push(0);
    for (name, value) in std::env::vars_os() {
        request.extend([name.as_bytes(), b"=", value.as_bytes(), b"\0"].concat());
    }
    let mut server = UnixStream::connect(std::env::current_exe()?.with_file_name("daemon.socket"))?;
    server.write_all(&(request.len() as u64).to_be_bytes())?;
    server.write_all(&request)?;
    std::io::copy(&mut server, &mut std::io::stderr())?;
    Err(std::io::Error::other("the daemon ended"))
}
