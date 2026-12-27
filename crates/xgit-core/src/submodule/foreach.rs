//! `git submodule foreach`: runs a command in each populated submodule.

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;

use crate::environment::Environment;
use crate::odb::Notices;
use crate::run_command::ChildProcess;
use crate::{Error, Result};

use super::{RepoState, SubRepo};

#[derive(Clone, Debug, Default)]
pub struct ForeachOptions {
    pub quiet: bool,
    pub recursive: bool,
    pub super_prefix: Option<Vec<u8>>,
    pub command: Vec<Vec<u8>>,
}

pub fn module_foreach(
    state: &RepoState<'_>,
    options: &ForeachOptions,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    let modules = state.modules(&[], err)?;
    for module in &modules {
        run_in_submodule(state, &module.path, &module.oid, options, out)?;
    }
    Ok(0)
}

fn os_string(bytes: &[u8]) -> OsString {
    OsString::from(OsStr::from_bytes(bytes))
}

fn run_in_submodule(
    state: &RepoState<'_>,
    path: &[u8],
    ce_oid: &crate::oid::Oid,
    options: &ForeachOptions,
    out: &mut dyn std::io::Write,
) -> Result<()> {
    super::validate_submodule_path(&state.work_tree, path)?;
    let super_prefix = options.super_prefix.as_deref().or(state.super_prefix.as_deref());
    let displaypath = super::display_path(path, Some(&state.prefix), super_prefix);
    let Some(module) = state.submodule_for_path(path)? else {
        return Err(Error::Fatal(super::bytes(&[
            b"No url found for submodule path '",
            &displaypath,
            b"' in .gitmodules",
        ])));
    };
    if !super::is_submodule_populated(&state.work_tree, path) {
        return Ok(());
    }
    let work = state.work_tree.join(OsStr::from_bytes(path));
    let mut environment = super::submodule_env(state.environment);
    let mut arguments: Vec<OsString> = Vec::new();
    if !options.command.is_empty() {
        if options.command.len() == 1 {
            environment.set("name", os_string(&module.name));
            environment.set("sm_path", os_string(path));
            environment.set("displaypath", os_string(&displaypath));
            environment.set("sha1", os_string(ce_oid.to_string().as_bytes()));
            environment.set("toplevel", os_string(state.work_tree.as_os_str().as_bytes()));
            let mut quoted = Vec::new();
            crate::quote::shell(path, &mut quoted);
            let mut script = b"path=".to_vec();
            script.extend_from_slice(&quoted);
            script.extend_from_slice(b"; ");
            script.extend_from_slice(&options.command[0]);
            arguments.push(os_string(&script));
        } else {
            for argument in &options.command {
                arguments.push(os_string(argument));
            }
        }
    }
    if !options.quiet {
        let mut line = b"Entering '".to_vec();
        line.extend_from_slice(&displaypath);
        line.extend_from_slice(b"'\n");
        out.write_all(&line).map_err(|error| Error::fatal(format!("write error: {error}")))?;
    }
    let _ = out.flush();
    if !arguments.is_empty() {
        let owned_env: Environment = environment;
        let notices = Notices::default();
        let command = ChildProcess {
            arguments,
            shell: true,
            environment: Cow::Owned(owned_env),
            directory: Some(&work),
            ..ChildProcess::new(&state.environment, Vec::new())
        };
        let status = command.run(&notices);
        if status != 0 {
            return Err(Error::Fatal(super::bytes(&[
                b"run_command returned non-zero status for ",
                &displaypath,
                b"\n.",
            ])));
        }
    }
    if options.recursive {
        let mut child_super = displaypath.clone();
        child_super.push(b'/');
        let Some(sub) = SubRepo::open(state.environment, &state.work_tree, path, Some(child_super.clone()))? else {
            return Err(Error::Fatal(super::bytes(&[
                b"run_command returned non-zero status while recursing in the nested submodules of ",
                &displaypath,
                b"\n.",
            ])));
        };
        let child = sub.state();
        let child_options = ForeachOptions {
            quiet: options.quiet,
            recursive: true,
            super_prefix: Some(child_super),
            command: options.command.clone(),
        };
        let mut discard = Vec::new();
        module_foreach(&child, &child_options, out, &mut discard).map_err(|_| {
            Error::Fatal(super::bytes(&[
                b"run_command returned non-zero status while recursing in the nested submodules of ",
                &displaypath,
                b"\n.",
            ]))
        })?;
    }
    Ok(())
}
