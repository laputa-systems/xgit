//! Opening a config file in the user's editor.

use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};

use xgit_core::config::Config;
use xgit_core::environment::Environment;
use xgit_core::error::{errno_text, message};
use xgit_core::ident::{IdentFlags, IdentSettings, Role, fmt_ident, report_failure, split_ident_line};
use xgit_core::{Error, Result, editor};

use super::location::{File, Location, Purpose};
use crate::context::Context;

/// The status of a command whose upstream returns -1.
const FAILED: u8 = 255;

pub fn edit(context: &Context<'_>, location: &Location) -> Result<u8> {
    let File { path, name } = location.file(Purpose::Edit)?;
    let config = location.effective_config(&context.environment)?;
    if location.is_global() {
        create_with_hints(&context.environment, &config, &path, &name)?;
    }
    let failed = |message: Vec<u8>| Error::Failed { message, status: FAILED };
    let Some(command) = editor::command(&context.environment, &config)? else {
        return Err(failed(b"Terminal is dumb, but EDITOR unset".to_vec()));
    };
    if command == b":" {
        return Ok(0);
    }
    let status = launch(&context.environment, &command, &resolved(&path)?).map_err(|error| {
        failed(message([
            &"cannot run " as _,
            &command as _,
            &": " as _,
            &errno_text(&error) as _,
            &"\nerror: unable to start editor '" as _,
            &command as _,
            &"'" as _,
        ]))
    })?;
    if !status.success() {
        return Err(failed(message([&"there was a problem with the editor '" as _, &command as _, &"'" as _])));
    }
    Ok(0)
}

/// Starts the user's file with a commented identity unless it exists.
fn create_with_hints(environment: &Environment, config: &Config, path: &Path, name: &Path) -> Result<()> {
    let mut file = match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::AlreadyExists => return Ok(()),
        Err(error) => {
            let reason = errno_text(&error);
            let what = "cannot create configuration file ";
            return Err(Error::Fatal(message([&what as _, &name as _, &": " as _, &reason as _])));
        }
    };
    let settings = IdentSettings::from_config(config)?;
    let identity = fmt_ident(environment, &settings, None, None, Role::Author, None, IdentFlags::NONE.no_date())
        .map_err(report_failure)?;
    let (user, email) = split_ident_line(&identity).map_or((&b""[..], &b""[..]), |split| (split.name, split.mail));
    let text = message([
        &"# This is Git's per-user configuration file.\n[user]\n" as _,
        &"# Please adapt and uncomment the following lines:\n#\tname = " as _,
        &user as _,
        &"\n#\temail = " as _,
        &email as _,
        &"\n" as _,
    ]);
    // The file is only a convenience: upstream does not check the write either.
    let _ = file.write_all(&text);
    Ok(())
}

/// The path without symlinks; the file itself need not exist. Upstream `strbuf_realpath`.
fn resolved(path: &Path) -> Result<PathBuf> {
    if let Ok(path) = fs::canonicalize(path) {
        return Ok(path);
    }
    let mut resolved = PathBuf::new();
    for component in path.parent().unwrap_or(Path::new("/")) {
        resolved.push(component);
        resolved = fs::canonicalize(&resolved).map_err(|error| Error::io("Invalid path", &resolved, &error))?;
    }
    Ok(resolved.join(path.file_name().unwrap_or_default()))
}

/// Runs the editor through the shell when its command needs one. Upstream
/// `prepare_shell_cmd`.
fn launch(environment: &Environment, editor: &[u8], path: &Path) -> std::io::Result<std::process::ExitStatus> {
    let needs_shell = editor.iter().any(|byte| b"|&;<>()$`\\\"' \t\n*?[#~=%".contains(byte));
    let name = OsStr::from_bytes(editor);
    if !needs_shell {
        return environment.command(name).arg(path).status();
    }
    let script = OsString::from_vec([editor, b" \"$@\""].concat());
    environment.command("/bin/sh").arg("-c").arg(script).arg(name).arg(path).status()
}
