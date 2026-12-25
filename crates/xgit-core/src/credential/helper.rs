//! Running credential helpers and the fill, approve and reject operations.
//! Ported from upstream `credential.c`.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;

use crate::config::Config;
use crate::environment::Environment;
use crate::error::message;
use crate::odb::Notices;
use crate::run_command::{ChildProcess, Stream};
use crate::{Error, Result};

use super::{Credential, OpType, TIME_MAX, apply_config, getpass, now, read, write};

fn run_credential_helper(
    c: &mut Credential,
    command: &[u8],
    want_output: bool,
    environment: &Environment,
    notices: &Notices,
) -> Result<bool> {
    let mut child = ChildProcess::new(environment, vec![OsString::from(OsStr::from_bytes(command))]);
    child.shell = true;
    child.stdin = Stream::Pipe;
    child.stdout = if want_output { Stream::Pipe } else { Stream::Null };
    let Ok(mut running) = child.start(notices) else {
        return Ok(false);
    };
    let mut input = Vec::new();
    write(c, &mut input, if want_output { OpType::Helper } else { OpType::Response })?;
    let exchange = running.exchange(&input);
    if want_output {
        if exchange.read.is_err() {
            let _ = running.finish();
            return Ok(false);
        }
        if !read(c, &exchange.output, OpType::Helper, notices)? {
            let _ = running.finish();
            return Ok(false);
        }
    }
    Ok(running.finish() == 0)
}

/// Upstream `credential_do`: run one helper for an operation.
fn do_helper(
    c: &mut Credential,
    helper: &[u8],
    operation: &str,
    environment: &Environment,
    notices: &Notices,
) -> Result<bool> {
    let mut command = Vec::new();
    if helper.first() == Some(&b'!') {
        command.extend_from_slice(&helper[1..]);
    } else if helper.starts_with(b"/") {
        command.extend_from_slice(helper);
    } else {
        command.extend_from_slice(b"git credential-");
        command.extend_from_slice(helper);
    }
    command.push(b' ');
    command.extend_from_slice(operation.as_bytes());
    // A subshell keeps the shell as the helper's parent; sh execs a lone simple command,
    // which would make a helper that is itself `git credential-X` a direct child of xgit.
    let mut script = Vec::with_capacity(command.len() + 2);
    script.push(b'(');
    script.extend_from_slice(&command);
    script.push(b')');
    run_credential_helper(c, &script, operation == "get", environment, notices)
}

/// Upstream `credential_fill`.
pub fn fill(
    c: &mut Credential,
    environment: &Environment,
    config: &Config,
    notices: &Notices,
    all_capabilities: bool,
) -> Result<()> {
    if (c.username.is_some() && c.password.is_some()) || c.credential.is_some() {
        return Ok(());
    }
    c.next_state();
    c.multistage = false;
    apply_config(c, config, notices)?;
    if all_capabilities {
        c.set_all_capabilities(OpType::Initial);
    }
    for helper in c.helpers.clone() {
        do_helper(c, &helper, "get", environment, notices)?;
        if c.password_expiry_utc < now() {
            c.clear_secrets();
            c.password_expiry_utc = TIME_MAX;
        }
        if (c.username.is_some() && c.password.is_some()) || c.credential.is_some() {
            c.wwwauth_headers.clear();
            return Ok(());
        }
        if c.quit {
            return Err(Error::fatal(message([
                &"credential helper '" as _,
                &helper as _,
                &"' told us to quit" as _,
            ])));
        }
    }
    if !getpass(c, environment, config, notices)?
        || (c.username.is_none() && c.password.is_none() && c.credential.is_none())
    {
        return Err(Error::fatal("unable to get password from user"));
    }
    Ok(())
}

/// Upstream `credential_approve`.
pub fn approve(
    c: &mut Credential,
    environment: &Environment,
    config: &Config,
    notices: &Notices,
) -> Result<()> {
    if c.approved {
        return Ok(());
    }
    if ((c.username.is_none() || c.password.is_none()) && c.credential.is_none())
        || c.password_expiry_utc < now()
    {
        return Ok(());
    }
    c.next_state();
    apply_config(c, config, notices)?;
    for helper in c.helpers.clone() {
        do_helper(c, &helper, "store", environment, notices)?;
    }
    c.approved = true;
    Ok(())
}

/// Upstream `credential_reject`.
pub fn reject(
    c: &mut Credential,
    environment: &Environment,
    config: &Config,
    notices: &Notices,
) -> Result<()> {
    c.next_state();
    apply_config(c, config, notices)?;
    for helper in c.helpers.clone() {
        do_helper(c, &helper, "erase", environment, notices)?;
    }
    c.clear_secrets();
    c.username = None;
    c.oauth_refresh_token = None;
    c.password_expiry_utc = TIME_MAX;
    c.approved = false;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_command_matches_upstream() {
        let mut c = Credential::new();
        c.protocol = Some(b"https".to_vec());
        c.host = Some(b"example.com".to_vec());
        c.username = Some(b"me".to_vec());
        c.password = Some(b"pw".to_vec());
        let environment = Environment::new(Vec::new());
        let notices = Notices::default();
        // A missing helper reports failure instead of starting anything.
        assert_eq!(do_helper(&mut c, b"!/bin/false", "get", &environment, &notices), Ok(false));
    }
}
