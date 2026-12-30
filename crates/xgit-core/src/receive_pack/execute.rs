//! Executing the commands of a push: connectivity, hidden refs, the pre-receive hook, object
//! migration and the ref updates. Ported from `execute_commands`, `set_connectivity_errors`
//! and `run_receive_hook` of upstream `builtin/receive-pack.c`.

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt as _;
use std::path::Path;

use crate::config::Config;
use crate::environment::Environment;
use crate::fetch::connectivity::{self, ConnectivityCheckMode};
use crate::list_objects::{self, TraversalSink};
use crate::object::ObjectKind;
use crate::odb::{Odb, ReadError};
use crate::oid::Oid;
use crate::quarantine::Quarantine;
use crate::refs::Refs;
use crate::repository::Repository;
use crate::revwalk::{RevCommit, Revision, RevOptions, UNINTERESTING};
use crate::{Error, Result};

use super::advertise::ref_is_hidden;
use super::config::Settings;
use super::namespace::Namespace;
use super::push_cert;
use super::run_hooks;
use super::updates::{self, State};
use super::wire::{self, Diagnostics, Sink};
use super::{Client, Command};

struct NullSink<'a> {
    odb: &'a Odb,
}

impl TraversalSink for NullSink<'_> {
    fn show_commit(&mut self, _commit: &RevCommit) -> Result<()> {
        Ok(())
    }

    fn show_object(&mut self, oid: Oid, kind: ObjectKind, _path: &[u8]) -> Result<()> {
        match self.odb.info(&oid) {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(Error::Fatal(
                format!("missing {} object '{oid}'", kind.name()).into_bytes(),
            )),
            Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => Err(error),
        }
    }

    fn show_edge(&mut self, _oid: Oid) -> Result<()> {
        Ok(())
    }

    fn trace_skip_tree(&mut self, _path: &[u8]) -> Result<()> {
        Ok(())
    }
}

fn traversal_error(diagnostics: &mut dyn std::io::Write, error: &Error) -> Result<()> {
    let line = match error {
        Error::Unsupported(text) => return Err(Error::Unsupported(text.clone())),
        Error::Fatal(text) => wire::concat(&[b"fatal: ", text, b"\n"]),
        Error::Failed { message, .. } => {
            let mut line = message.clone();
            if !line.ends_with(b"\n") {
                line.push(b'\n');
            }
            line
        }
        Error::Usage { text, .. } => wire::concat(&[b"fatal: ", text, b"\n"]),
        Error::Status(status) => format!("fatal: status {status}\n").into_bytes(),
        Error::ClosedOutput => b"fatal: closed output\n".to_vec(),
    };
    wire::write_all(diagnostics, &line)
}

pub(super) fn connectivity(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    config: &Config,
    refs: &Refs,
    odb: &Odb,
    starts: &[Oid],
    exclude_hidden: bool,
    diagnostics: &mut dyn std::io::Write,
) -> Result<bool> {
    if starts.is_empty() {
        return Ok(true);
    }
    for oid in starts {
        if !odb.exists(oid).map_err(Error::from)? {
            let line = wire::concat(&[b"fatal: bad object ", oid.to_string().as_bytes(), b"\n"]);
            wire::write_all(diagnostics, &line)?;
            return Ok(false);
        }
    }
    let (mode, _) = connectivity::configured_mode(repository, false);
    let attempt = (|| -> Result<bool> {
        let mut revision = Revision::new(odb, repository, environment, directory, refs, config);
        {
            let options: &mut RevOptions = revision.options_mut();
            options.tag_objects = true;
            options.tree_objects = true;
            options.blob_objects = true;
            options.exclude_promisor_objects = odb.has_promisor_remote();
        }
        if exclude_hidden {
            revision.add_exclude_hidden(b"receive")?;
        }
        revision.add_all_refs(UNINTERESTING)?;
        revision.add_alternate_refs(UNINTERESTING)?;
        for oid in starts {
            let text = oid.to_string().into_bytes();
            let _ = revision.add_revision_arg(&text, 0)?;
        }
        revision.prepare()?;
        if mode != ConnectivityCheckMode::Full
            && let Some(connected) =
                connectivity::verify_incremental_revision(repository, odb, &mut revision, mode)?
        {
            if !connected {
                let _ = odb.notices().write_to(diagnostics);
            }
            return Ok(connected);
        }
        let mut sink = NullSink { odb };
        let _ = list_objects::traverse_commit_list_filtered(&mut revision, &mut sink, false)?;
        Ok(true)
    })();
    match attempt {
        Ok(connected) => Ok(connected),
        Err(error) => {
            traversal_error(diagnostics, &error)?;
            Ok(false)
        }
    }
}

fn hook_stdin(commands: &[&Command]) -> Vec<u8> {
    let mut text = Vec::new();
    let mut push = |old: Oid, new: Oid, name: &[u8]| {
        text.extend_from_slice(old.to_string().as_bytes());
        text.push(b' ');
        text.extend_from_slice(new.to_string().as_bytes());
        text.push(b' ');
        text.extend_from_slice(name);
        text.push(b'\n');
    };
    for command in commands {
        if command.report.is_empty() {
            push(command.old_oid, command.new_oid, &command.ref_name);
            continue;
        }
        for report in &command.report {
            let old = report.old_oid.unwrap_or(command.old_oid);
            let new = report.new_oid.unwrap_or(command.new_oid);
            let name = report.ref_name.as_deref().unwrap_or(&command.ref_name);
            push(old, new, name);
        }
    }
    text
}

pub(super) fn execute_commands(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    config: &Config,
    settings: &Settings,
    namespace: &Namespace,
    refs: &Refs,
    odb: &Odb,
    commands: &mut [Command],
    client: &Client,
    push_options: &[Vec<u8>],
    skip_connectivity_check: bool,
    unpacker_error: bool,
    shallow: &mut super::shallow::ShallowState,
    quarantine: Option<&mut Quarantine<'_>>,
    mut certificate: Option<&mut push_cert::Certificate>,
    diag: &mut Diagnostics<'_>,
) -> Result<()> {
    if unpacker_error {
        for command in commands.iter_mut() {
            command.error_string = Some(b"unpacker error".to_vec());
        }
        return Ok(());
    }
    if !skip_connectivity_check {
        let starts: Vec<Oid> = commands
            .iter()
            .filter(|command| {
                !command.new_oid.is_null() && !command.skip_update && !shallow.pending(command)
            })
            .map(|command| command.new_oid)
            .collect();
        if !starts.is_empty() {
            let connected = {
                let mut sink = Sink {
                    out: &mut *diag.out,
                    err: &mut *diag.err,
                    use_sideband: diag.use_sideband,
                };
                connectivity(
                    repository, environment, directory, config, refs, odb, &starts, true, &mut sink,
                )?
            };
            if !connected {
                for command in commands.iter_mut() {
                    let start = command.new_oid;
                    if start.is_null() || shallow.pending(command) {
                        continue;
                    }
                    let connected = connectivity(
                        repository,
                        environment,
                        directory,
                        config,
                        refs,
                        odb,
                        &[start],
                        false,
                        &mut *diag.err,
                    )?;
                    if !connected {
                        command.error_string = Some(b"missing necessary objects".to_vec());
                    }
                }
            }
        }
    }
    for command in commands.iter_mut() {
        if command.error_string.is_some() {
            continue;
        }
        let name = command.ref_name.as_slice();
        let full = namespace.store(name);
        if ref_is_hidden(Some(name), &full, &settings.hidden_refs) {
            command.error_string = Some(if command.new_oid.is_null() {
                b"deny deleting a hidden ref".to_vec()
            } else {
                b"deny updating a hidden ref".to_vec()
            });
        }
    }
    let mut run_proc_receive = false;
    if !settings.proc_receive_refs.is_empty() {
        for command in commands.iter_mut() {
            if command.error_string.is_some() || command.skip_update {
                continue;
            }
            if settings
                .proc_receive_refs
                .iter()
                .any(|pattern| pattern.matches(&command.old_oid, &command.new_oid, &command.ref_name))
            {
                command.proc_receive = super::ProcReceiveState::Scheduled;
                run_proc_receive = true;
            }
        }
    }
    let hook_base = match quarantine.as_deref() {
        Some(quarantine) => quarantine.environment().clone(),
        None => environment.clone(),
    };
    let mut pre_environment = run_hooks::with_push_options(&hook_base, push_options);
    if let Some(certificate) = certificate.as_deref_mut()
        && run_hooks::hook_exists(repository, config, directory, "pre-receive", &hook_base)?
    {
        certificate.prepare(config, environment, odb, &mut *diag.err)?;
        certificate.apply_env(&mut pre_environment);
    }
    let all: Vec<&Command> = commands.iter().collect();
    let pre_stdin = hook_stdin(&all);
    let hook = run_hooks::run_hook(
        repository,
        config,
        directory,
        "pre-receive",
        &[],
        Some(&pre_stdin),
        &pre_environment,
        diag,
    )?;
    if hook.status != 0 {
        for command in commands.iter_mut() {
            if command.error_string.is_none() {
                command.error_string = Some(b"pre-receive hook declined".to_vec());
            }
        }
        return Ok(());
    }
    if commands.iter().all(|command| command.error_string.is_some()) {
        return Ok(());
    }
    if let Some(quarantine) = quarantine {
        match quarantine.commit() {
            Ok(()) => {
                odb.look_for_new_packs().map_err(Error::from)?;
                let _ = odb.notices().write_to(&mut *diag.err);
            }
            Err(Error::Unsupported(text)) => return Err(Error::Unsupported(text)),
            Err(_) => {
                let _ = odb.notices().write_to(&mut *diag.err);
                for command in commands.iter_mut() {
                    if command.error_string.is_none() {
                        command.error_string =
                            Some(b"unable to migrate objects to permanent storage".to_vec());
                    }
                }
                return Ok(());
            }
        }
    }
    updates::check_aliased_updates(refs, odb, namespace, commands, diag)?;
    let head_name = updates::head_name(refs)?;
    if run_proc_receive {
        let succeeded = super::proc_receive::run(
            repository,
            environment,
            directory,
            config,
            commands,
            push_options,
            client,
            diag,
        )?;
        if !succeeded {
            for command in commands.iter_mut() {
                if command.error_string.is_none()
                    && command.proc_receive != super::ProcReceiveState::Returned
                    && (command.proc_receive != super::ProcReceiveState::Unmatched
                        || client.use_atomic)
                {
                    command.error_string = Some(b"fail to run proc-receive hook".to_vec());
                }
            }
        }
    }
    let worktrees = updates::worktrees(repository, config)?;
    let state = State {
        repository,
        environment,
        directory,
        config,
        settings,
        namespace,
        refs,
        odb,
        worktrees: &worktrees,
        head_name: head_name.as_deref(),
    };
    if client.use_atomic {
        updates::execute_atomic(&state, commands, shallow, diag)?;
    } else {
        updates::execute_non_atomic(&state, commands, shallow, diag)?;
    }
    Ok(())
}

pub(super) fn post_hooks(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    config: &Config,
    odb: &Odb,
    commands: &[Command],
    push_options: &[Vec<u8>],
    mut certificate: Option<&mut push_cert::Certificate>,
    diag: &mut Diagnostics<'_>,
) -> Result<()> {
    let valid: Vec<&Command> = commands
        .iter()
        .filter(|command| command.error_string.is_none() && !command.did_not_exist)
        .collect();
    if valid.is_empty() {
        return Ok(());
    }
    let mut post_environment = run_hooks::with_push_options(environment, push_options);
    if let Some(certificate) = certificate.as_deref_mut()
        && run_hooks::hook_exists(repository, config, directory, "post-receive", environment)?
    {
        certificate.prepare(config, environment, odb, &mut *diag.err)?;
        certificate.apply_env(&mut post_environment);
    }
    let stdin = hook_stdin(&valid);
    let _ = run_hooks::run_hook(
        repository,
        config,
        directory,
        "post-receive",
        &[],
        Some(&stdin),
        &post_environment,
        diag,
    )?;
    let arguments: Vec<OsString> = valid
        .iter()
        .map(|command| OsString::from_vec(command.ref_name.clone()))
        .collect();
    let _ = run_hooks::run_hook(
        repository,
        config,
        directory,
        "post-update",
        &arguments,
        None,
        environment,
        diag,
    )?;
    Ok(())
}
