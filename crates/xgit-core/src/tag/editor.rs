//! Starting the user's editor on the tag message file.

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt as _;
use std::io::Write as _;
use std::path::Path;

use crate::config::Config;
use crate::editor;
use crate::environment::Environment;
use crate::error::errno_text;
use crate::run_command::ChildProcess;
use crate::{Error, Result};

fn stderr_line(parts: &[&[u8]]) {
    let mut out = Vec::new();
    for part in parts {
        out.extend_from_slice(part);
    }
    out.push(b'\n');
    let _ = std::io::stderr().lock().write_all(&out);
}

fn failed() -> Error {
    Error::Status(1)
}

pub(super) fn launch(environment: &Environment, config: &Config, path: &Path) -> Result<Vec<u8>> {
    let Some(command) = editor::command(environment, config)? else {
        stderr_line(&[b"error: Terminal is dumb, but EDITOR unset"]);
        return Err(failed());
    };
    if command != b":" {
        let real = std::fs::canonicalize(path)
            .map_err(|error| Error::fatal(format!("Invalid path '{}': {}", path.display(), errno_text(&error))))?;
        let arguments = vec![OsString::from_vec(command.clone()), real.into_os_string()];
        let process = ChildProcess {
            shell: true,
            class: Some("editor"),
            ..ChildProcess::new(environment, arguments)
        };
        let notices = crate::odb::Notices::default();
        let status = process.run(&notices);
        let _ = notices.write_to(&mut std::io::stderr().lock());
        if status == -1 {
            stderr_line(&[b"error: unable to start editor '", &command, b"'"]);
            return Err(failed());
        }
        if status != 0 {
            stderr_line(&[b"error: there was a problem with the editor '", &command, b"'"]);
            return Err(failed());
        }
    }
    match std::fs::read(path) {
        Ok(data) => Ok(data),
        Err(error) => {
            stderr_line(&[
                b"error: could not read file '",
                path.as_os_str().as_encoded_bytes(),
                b"': ",
                errno_text(&error).as_bytes(),
            ]);
            Err(failed())
        }
    }
}
