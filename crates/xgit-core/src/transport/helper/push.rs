//! `push` and `export` of a generic remote helper, ported from upstream `transport-helper.c`.

use std::ffi::OsStr;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use super::Helper;
use crate::environment::Environment;
use crate::error::message;
use crate::odb::Odb;
use crate::oid::{HashKind, Oid};
use crate::refs::{LogPolicy, NewValue, RefUpdate, Refs, Resolution, SymbolicPolicy, Target, UpdateContext};
use crate::repository::Repository;
use crate::send_pack::{PushReport, Ref, RefStatus};
use crate::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PushCert {
    Always,
    IfAsked,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct PushOptions {
    pub force_all: bool,
    pub mirror: bool,
    pub atomic: bool,
    pub dry_run: bool,
    pub push_cert: Option<PushCert>,
    pub push_options: Vec<Vec<u8>>,
}

fn die_helper(name: &[u8], what: &[u8]) -> Error {
    Error::fatal(message([
        &"helper " as _,
        &name as _,
        &" does not support " as _,
        &what as _,
    ]))
}

fn find_ref_index(refs: &[Ref], name: &[u8]) -> Option<usize> {
    refs.iter().position(|reference| reference.name == name)
}

fn parse_oid_prefix(hash: HashKind, value: &[u8]) -> Option<Oid> {
    let len = hash.hex_len();
    if value.len() < len {
        return None;
    }
    Oid::from_hex(hash, &value[..len])
}

impl Helper {
    /// Upstream `push_refs`.
    pub(crate) fn push_refs(
        &mut self,
        repository: &Repository,
        environment: &Environment,
        directory: &Path,
        refs: &mut [Ref],
        options: &PushOptions,
    ) -> Result<i32> {
        if refs.is_empty() {
            let _ = std::io::stderr().lock().write_all(
                b"No refs in common and none specified; doing nothing.\nPerhaps you should specify a branch.\n",
            );
            return Ok(0);
        }
        if self.push {
            return self.push_refs_with_push(repository, environment, directory, refs, options);
        }
        if self.export {
            return self.push_refs_with_export(repository, environment, directory, refs, options);
        }
        Ok(-1)
    }

    /// Upstream `set_common_push_options`.
    fn set_common_push_options(&mut self, options: &PushOptions) -> Result<()> {
        if options.dry_run {
            if !self.set_option(b"dry-run", b"true")? {
                return Err(die_helper(&self.name, b"dry-run"));
            }
        } else if let Some(cert) = options.push_cert {
            match cert {
                PushCert::Always => {
                    if !self.set_option(b"push-cert", b"true")? {
                        return Err(die_helper(&self.name, b"--signed"));
                    }
                }
                PushCert::IfAsked => {
                    if !self.set_option(b"push-cert", b"if-asked")? {
                        return Err(die_helper(&self.name, b"--signed=if-asked"));
                    }
                }
            }
        }
        if options.atomic && !self.set_option(b"atomic", b"true")? {
            return Err(die_helper(&self.name, b"--atomic"));
        }
        for option in &options.push_options {
            if !self.set_option(b"push-option", option)? {
                return Err(die_helper(&self.name, b"'push-option'"));
            }
        }
        Ok(())
    }

    /// Upstream `push_refs_with_push`.
    fn push_refs_with_push(
        &mut self,
        repository: &Repository,
        environment: &Environment,
        directory: &Path,
        refs: &mut [Ref],
        options: &PushOptions,
    ) -> Result<i32> {
        let mut commands = Vec::new();
        let mut cas_options: Vec<Vec<u8>> = Vec::new();
        for reference in refs.iter_mut() {
            if reference.peer_ref.is_none() && !options.mirror {
                continue;
            }
            match reference.status {
                RefStatus::RejectNonFastforward
                | RefStatus::RejectStale
                | RefStatus::RejectAlreadyExists
                | RefStatus::RejectRemoteUpdated => {
                    if options.atomic {
                        crate::send_pack::reject_atomic_push(refs, options.mirror);
                        return Ok(0);
                    }
                    continue;
                }
                RefStatus::UpToDate => continue,
                _ => {}
            }
            if options.force_all {
                reference.force = true;
            }
            commands.extend_from_slice(b"push ");
            if !reference.deletion {
                if reference.force {
                    commands.push(b'+');
                }
                if let Some(peer) = &reference.peer_ref {
                    commands.extend_from_slice(&peer.name);
                } else {
                    commands.extend_from_slice(reference.new_oid.to_string().as_bytes());
                }
            }
            commands.push(b':');
            commands.extend_from_slice(&reference.name);
            commands.push(b'\n');
            if reference.expect_old_sha1 {
                let mut cas = reference.name.clone();
                cas.push(b':');
                cas.extend_from_slice(reference.old_oid_expect.to_string().as_bytes());
                cas_options.push(cas);
            }
        }
        if commands.is_empty() {
            return Ok(0);
        }
        for cas in &cas_options {
            let _ = self.set_option(b"cas", cas)?;
        }
        self.set_common_push_options(options)?;
        commands.push(b'\n');
        self.send_block(&commands)?;
        self.push_update_refs_status(repository, environment, directory, refs, options)
    }

    fn send_block(&mut self, block: &[u8]) -> Result<()> {
        if self.debug {
            let mut shown = b"Debug: Remote helper: -> ".to_vec();
            shown.extend_from_slice(block);
            let _ = std::io::stderr().lock().write_all(&shown);
        }
        let process = self.process.as_mut().ok_or_else(|| Error::fatal("BUG: remote helper not spawned"))?;
        process.write_bytes(block)
    }

    /// Upstream `push_refs_with_export`.
    fn push_refs_with_export(
        &mut self,
        repository: &Repository,
        environment: &Environment,
        directory: &Path,
        refs: &mut [Ref],
        options: &PushOptions,
    ) -> Result<i32> {
        if self.rs.is_empty() {
            return Err(Error::fatal("remote-helper doesn't support push; refspec needed"));
        }
        self.set_common_push_options(options)?;
        if options.force_all && !self.set_option(b"force", b"true")? {
            let mut line = b"warning: helper ".to_vec();
            line.extend_from_slice(&self.name);
            line.extend_from_slice(b" does not support '--force'\n");
            let _ = std::io::stderr().lock().write_all(&line);
        }
        self.write_line(b"export")?;
        let mut arguments: Vec<Vec<u8>> = Vec::new();
        let mut refspecs: Vec<Vec<u8>> = Vec::new();
        let refs_handle = Refs::open(repository)?;
        for reference in refs.iter_mut() {
            let private = self.rs.apply(&reference.name)?;
            if let Some(private) = private
                && let Resolution::Found { oid, .. } = refs_handle.resolve(&private)?
            {
                let mut unreachable = Vec::with_capacity(private.len() + 1);
                unreachable.push(b'^');
                unreachable.extend_from_slice(&private);
                arguments.push(unreachable);
                reference.old_oid = oid;
            }
            if let Some(peer) = &reference.peer_ref {
                if peer.name != reference.name {
                    let mut spec = Vec::new();
                    if !reference.deletion {
                        let symbolic = matches!(refs_handle.read(&peer.name)?, Some(Target::Symbolic(_)));
                        let source = if symbolic {
                            match refs_handle.resolve(&peer.name)? {
                                Resolution::Found { name, .. } => name,
                                _ => peer.name.clone(),
                            }
                        } else {
                            peer.name.clone()
                        };
                        spec.extend_from_slice(&source);
                        spec.push(b':');
                        spec.extend_from_slice(&reference.name);
                    } else {
                        spec.push(b':');
                        spec.extend_from_slice(&reference.name);
                    }
                    refspecs.push(spec);
                }
                if !reference.deletion {
                    arguments.push(peer.name.clone());
                }
            }
        }

        let mut export_options = crate::fast_export::Options::default();
        export_options.use_done_feature = true;
        export_options.signed_tag_mode = if self.signed_tags {
            crate::fast_export::SignMode::Verbatim
        } else {
            crate::fast_export::SignMode::WarnStrip
        };
        export_options.export_marks = self.export_marks.as_ref().map(|marks| {
            let mut path = marks.clone();
            path.extend_from_slice(b".tmp");
            path
        });
        export_options.import_marks = self.import_marks.clone();
        export_options.refspecs = refspecs;

        let odb = Odb::open(repository, environment, directory, &refs_handle)?;
        let mut stderr = std::io::stderr().lock();
        let outcome = {
            let aborted = self.aborted();
            let process = self.process.as_mut().ok_or(aborted)?;
            let context = crate::fast_export::FastExportContext {
                environment,
                repository,
                refs: &refs_handle,
                odb: &odb,
                directory,
                output: process,
                error_output: &mut stderr,
            };
            crate::fast_export::run(context, export_options, &arguments)
        };
        drop(stderr);
        let failed = match outcome {
            Ok(0) => false,
            Ok(_) => true,
            Err(error) => {
                super::render_to_stderr(&error);
                true
            }
        };
        if failed {
            return Err(Error::fatal("error while running fast-export"));
        }
        if self.push_update_refs_status(repository, environment, directory, refs, options)? != 0 {
            return Ok(1);
        }
        if let Some(marks) = &self.export_marks {
            let mut temporary = marks.clone();
            temporary.extend_from_slice(b".tmp");
            if let Err(error) = std::fs::rename(
                Path::new(OsStr::from_bytes(&temporary)),
                Path::new(OsStr::from_bytes(marks)),
            ) {
                let mut line = b"warning: could not rename '".to_vec();
                line.extend_from_slice(&temporary);
                line.extend_from_slice(b"' to '");
                line.extend_from_slice(marks);
                line.extend_from_slice(b"': ");
                line.extend_from_slice(crate::error::errno_text(&error).as_bytes());
                line.push(b'\n');
                let _ = std::io::stderr().lock().write_all(&line);
            }
        }
        Ok(0)
    }

    /// Upstream `push_update_ref_status`: one `ok` or `error` line.
    #[allow(clippy::too_many_arguments)]
    fn push_update_ref_status(
        refs: &mut [Ref],
        line: &[u8],
        hash: HashKind,
        hint: &mut Option<usize>,
        report_index: &mut Option<usize>,
        new_report: &mut bool,
    ) -> Result<()> {
        if line.starts_with(b"option ") {
            let Some(position) = *hint else {
                return Err(Error::fatal("'option' without a matching 'ok/error' directive"));
            };
            if report_index.is_none() && !*new_report {
                return Err(Error::fatal("'option' without a matching 'ok/error' directive"));
            }
            if *new_report {
                let index = refs[position].report.len();
                refs[position].report.push(PushReport::default());
                *report_index = Some(index);
                *new_report = false;
            }
            let Some(index) = *report_index else {
                return Err(Error::fatal("'option' without a matching 'ok/error' directive"));
            };
            if let Some(report) = refs[position].report.get_mut(index) {
                let rest = &line[7..];
                let (key, value) = match rest.iter().position(|&byte| byte == b' ') {
                    Some(at) => (&rest[..at], Some(&rest[at + 1..])),
                    None => (rest, None),
                };
                match key {
                    b"refname" => report.ref_name = value.map(<[u8]>::to_vec),
                    b"old-oid" => {
                        if let Some(oid) = value.and_then(|value| parse_oid_prefix(hash, value)) {
                            report.old_oid = Some(oid);
                        }
                    }
                    b"new-oid" => {
                        if let Some(oid) = value.and_then(|value| parse_oid_prefix(hash, value)) {
                            report.new_oid = Some(oid);
                        }
                    }
                    b"forced-update" => report.forced_update = true,
                    _ => {}
                }
            }
            return Ok(());
        }
        *report_index = None;
        *new_report = false;
        let (mut status, rest) = if let Some(rest) = line.strip_prefix(b"ok ") {
            (RefStatus::Ok, rest)
        } else if let Some(rest) = line.strip_prefix(b"error ") {
            (RefStatus::RemoteReject, rest)
        } else {
            return Err(Error::fatal(message([
                &"expected ok/error, helper said '" as _,
                &line as _,
                &"'" as _,
            ])));
        };
        let (refname, raw_message) = match rest.iter().position(|&byte| byte == b' ') {
            Some(at) => (&rest[..at], Some(&rest[at + 1..])),
            None => (rest, None),
        };
        let mut forced = false;
        let mut message: Option<Vec<u8>> = None;
        if let Some(raw) = raw_message {
            let unquoted = crate::quote::unquote_c_style(raw)
                .map(|(text, _)| text)
                .unwrap_or_else(|| raw.to_vec());
            match unquoted.as_slice() {
                b"no match" => status = RefStatus::None,
                b"up to date" => status = RefStatus::UpToDate,
                b"non-fast forward" => status = RefStatus::RejectNonFastforward,
                b"already exists" => status = RefStatus::RejectAlreadyExists,
                b"fetch first" => status = RefStatus::RejectFetchFirst,
                b"needs force" => status = RefStatus::RejectNeedsForce,
                b"stale info" => status = RefStatus::RejectStale,
                b"remote ref updated since checkout" => status = RefStatus::RejectRemoteUpdated,
                b"forced update" => forced = true,
                b"expecting report" => status = RefStatus::ExpectingReport,
                other => message = Some(other.to_vec()),
            }
        }
        let Some(position) = find_ref_index(refs, refname) else {
            *hint = None;
            let mut line = b"warning: helper reported unexpected status of ".to_vec();
            line.extend_from_slice(refname);
            line.push(b'\n');
            let _ = std::io::stderr().lock().write_all(&line);
            return Ok(());
        };
        *hint = Some(position);
        if refs[position].status != RefStatus::None && status == RefStatus::None {
            return Ok(());
        }
        if status == RefStatus::Ok {
            *new_report = true;
        }
        refs[position].status = status;
        refs[position].forced_update |= forced;
        refs[position].remote_status = message;
        Ok(())
    }

    /// Upstream `push_update_refs_status`: reads every status line, then updates private refs.
    fn push_update_refs_status(
        &mut self,
        repository: &Repository,
        environment: &Environment,
        directory: &Path,
        refs: &mut [Ref],
        options: &PushOptions,
    ) -> Result<i32> {
        let hash = repository.format.hash;
        let mut hint = None;
        let mut report_index = None;
        let mut new_report = false;
        loop {
            let Some(line) = self.read_line()? else { return Ok(1) };
            if line.is_empty() {
                break;
            }
            Self::push_update_ref_status(
                refs,
                &line,
                hash,
                &mut hint,
                &mut report_index,
                &mut new_report,
            )?;
        }
        if options.dry_run || self.rs.is_empty() || self.no_private_update {
            return Ok(0);
        }
        let refs_handle = Refs::open(repository)?;
        let odb = Odb::open(repository, environment, directory, &refs_handle)?;
        let context = UpdateContext { repository, environment, odb: &odb };
        let mut updates: Vec<RefUpdate> = Vec::new();
        for reference in refs.iter() {
            if reference.status != RefStatus::Ok {
                continue;
            }
            if reference.report.is_empty() {
                let Some(private) = self.rs.apply(&reference.name)? else { continue };
                updates.push(RefUpdate {
                    name: private,
                    new: Some(NewValue::Oid(reference.new_oid)),
                    old: None,
                    symbolic: SymbolicPolicy::Follow,
                    log: LogPolicy::Configured,
                    message: b"update by helper".to_vec(),
                });
            } else {
                for report in &reference.report {
                    let source = report.ref_name.as_deref().unwrap_or(&reference.name);
                    let Some(private) = self.rs.apply(source)? else { continue };
                    updates.push(RefUpdate {
                        name: private,
                        new: Some(NewValue::Oid(report.new_oid.unwrap_or(reference.new_oid))),
                        old: None,
                        symbolic: SymbolicPolicy::Follow,
                        log: LogPolicy::Configured,
                        message: b"update by helper".to_vec(),
                    });
                }
            }
        }
        if !updates.is_empty()
            && let Err(error) = refs_handle.update(updates, &context)
        {
            super::render_to_stderr(&error);
        }
        Ok(0)
    }
}
