//! `git receive-pack`: taking in a push from a client. Ported from upstream
//! `builtin/receive-pack.c` and `odb/transaction.c`.

mod advertise;
mod config;
mod execute;
mod namespace;
mod proc_receive;
mod push_cert;
mod report;
mod run_hooks;
mod shallow;
mod update_worktree;
mod updates;
mod wire;

use std::io::Write;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::config::Config;
use crate::connect::ProtocolVersion;
use crate::date;
use crate::environment::Environment;
use crate::fsck_object;
use crate::index_pack;
use crate::loose;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::pack;
use crate::packidx::{IndexOptions, Version as IndexVersion};
use crate::quarantine::Quarantine;
use crate::refs::Refs;
use crate::repository::Repository;
use crate::shallow::Grafts;
use crate::{Error, Result, trace2};

use config::Settings;
use namespace::Namespace;
use wire::Diagnostics;

#[derive(Clone, Debug, Default)]
pub struct Options {
    pub quiet: bool,
    pub skip_connectivity_check: bool,
    pub stateless_rpc: bool,
    pub advertise_refs: bool,
    pub reject_thin: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReportVersion {
    Unknown,
    V0,
    V2,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ProcReceiveState {
    #[default]
    Unmatched,
    Scheduled,
    Returned,
}

#[derive(Clone, Debug, Default)]
struct PushReport {
    ref_name: Option<Vec<u8>>,
    old_oid: Option<Oid>,
    new_oid: Option<Oid>,
    forced_update: bool,
}

struct Command {
    index: usize,
    old_oid: Oid,
    new_oid: Oid,
    ref_name: Vec<u8>,
    error_string: Option<Vec<u8>>,
    skip_update: bool,
    did_not_exist: bool,
    proc_receive: ProcReceiveState,
    report: Vec<PushReport>,
}

struct Client {
    version: ReportVersion,
    use_sideband: bool,
    use_atomic: bool,
    use_push_options: bool,
    quiet: bool,
}

impl Client {
    fn new() -> Self {
        Self {
            version: ReportVersion::Unknown,
            use_sideband: false,
            use_atomic: false,
            use_push_options: false,
            quiet: false,
        }
    }
}

fn server_protocol_version(environment: &Environment) -> ProtocolVersion {
    let mut version = ProtocolVersion::V0;
    if let Some(protocol) = environment.get("GIT_PROTOCOL") {
        for entry in protocol.as_bytes().split(|&byte| byte == b':') {
            let Some(value) = entry.strip_prefix(b"version=") else { continue };
            let parsed = match value {
                b"0" => Some(ProtocolVersion::V0),
                b"1" => Some(ProtocolVersion::V1),
                b"2" => Some(ProtocolVersion::V2),
                _ => None,
            };
            if let Some(parsed) = parsed
                && parsed > version
            {
                version = parsed;
            }
        }
    }
    version
}

fn alloc_limit(environment: &Environment) -> Result<Option<u64>> {
    let Some(text) = environment.get("GIT_ALLOC_LIMIT") else { return Ok(None) };
    let value = crate::config::parse_integer(text.as_bytes())
        .filter(|value| *value >= 0)
        .ok_or_else(|| Error::fatal("failed to parse GIT_ALLOC_LIMIT"))?;
    Ok((value != 0).then_some(value as u64))
}

fn write_child_error(dest: &mut dyn Write, error: &Error) -> Result<()> {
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
    wire::write_all(dest, &line)
}

fn index_format(config: &Config) -> Result<IndexOptions> {
    let mut format = IndexOptions::default();
    for entry in config.get_all("pack.indexversion") {
        let number = entry.integer()? as u32;
        format.version = match number {
            0 | 1 => IndexVersion::One,
            2 => IndexVersion::Two,
            other => return Err(Error::fatal(format!("bad pack.indexVersion={other}"))),
        };
    }
    Ok(format)
}

fn unpack_pack(
    quarantine: &Quarantine<'_>,
    odb: &Odb,
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    settings: &Settings,
    mut input: std::fs::File,
    quiet: bool,
    use_sideband: bool,
    reject_thin: bool,
    shallow_file: Option<&Path>,
    diag: &mut Diagnostics<'_>,
) -> Result<Option<Vec<u8>>> {
    let hash = repository.format.hash;
    let header = wire::read_twelve(&mut input)?;
    let entries = match wire::parse_pack_header(&header) {
        Ok(entries) => entries,
        Err(message) => return Ok(Some(message.to_vec())),
    };
    let use_unpack = u64::from(entries) < settings.unpack_limit;
    let abnormal: &[u8] = if use_unpack {
        b"unpack-objects abnormal exit"
    } else {
        b"index-pack abnormal exit"
    };
    let fsck = if settings.fsck_enabled() {
        match settings.fsck_options(hash) {
            Ok(options) => Some(options),
            Err(Error::Unsupported(text)) => return Err(Error::Unsupported(text)),
            Err(error) => {
                let mut sink = wire::Sink {
                    out: &mut *diag.out,
                    err: &mut *diag.err,
                    use_sideband,
                };
                write_child_error(&mut sink, &error)?;
                return Ok(Some(abnormal.to_vec()));
            }
        }
    } else {
        None
    };
    let mut sink = wire::Sink { out: &mut *diag.out, err: &mut *diag.err, use_sideband };
    let mut shallow_environment = environment.clone();
    if let Some(path) = shallow_file {
        shallow_environment.set("GIT_SHALLOW_FILE", path.as_os_str());
    }
    if use_unpack {
        let options = pack::unpack::UnpackOptions {
            grafts: Grafts::new(repository, &shallow_environment, directory),
            hash,
            dry_run: false,
            recover: false,
            strict: fsck.is_some(),
            fsck: fsck.unwrap_or_else(|| fsck_object::Options::new(hash, true)),
            max_input_size: settings.max_input_size,
            start: header,
            big_file_threshold: repository.config.big_file_threshold()?,
            alloc_limit: alloc_limit(environment)?,
            quiet,
            progress_title: "Unpacking objects",
        };
        let writer = loose::Writer::open(odb, &repository.config, environment)?;
        let mut discard = |_: &[u8]| Ok(());
        match pack::unpack::run(&options, odb, &writer, &mut input, environment, &mut discard, &mut sink) {
            Ok(0) => Ok(None),
            Ok(_) => Ok(Some(abnormal.to_vec())),
            Err(Error::Unsupported(text)) => Err(Error::Unsupported(text)),
            Err(error) => {
                write_child_error(&mut sink, &error)?;
                Ok(Some(abnormal.to_vec()))
            }
        }
    } else {
        let format = index_format(&repository.config)?;
        let reverse_index = repository.config.flag("pack.writereverseindex")?.unwrap_or(true);
        let reverse_index =
            reverse_index && !environment.flag("GIT_TEST_NO_WRITE_REV_INDEX", false)?;
        let mut reported = Vec::new();
        let mut output = |bytes: &[u8]| -> Result<()> {
            reported.extend_from_slice(bytes);
            Ok(())
        };
        let options = index_pack::Options {
            source: index_pack::Source::Stream {
                input,
                name: None,
                thin: if reject_thin { index_pack::Thin::Refuse } else { index_pack::Thin::Complete },
            },
            index: None,
            purpose: index_pack::Purpose::Write,
            hash,
            format,
            reverse_index,
            checks: index_pack::Checks {
                connectivity: false,
                self_contained: false,
                content: fsck,
            },
            keep: None,
            promisor: None,
            start: header,
            max_input_size: settings.max_input_size,
            display: index_pack::Display {
                verbose: false,
                title: None,
                resolving: use_sideband && !quiet,
                report_end_of_input: use_sideband,
            },
        };
        let index_settings = index_pack::Settings::from_config(&repository.config)?;
        let mut index_environment = quarantine.environment().clone();
        if let Some(path) = shallow_file {
            index_environment.set("GIT_SHALLOW_FILE", path.as_os_str());
        }
        match index_pack::run(
            &options,
            &index_settings,
            Some(repository),
            &index_environment,
            directory,
            &mut output,
            &mut sink,
        ) {
            Ok(0) => {
                let first = reported.split(|&byte| byte == b'\n').next().unwrap_or_default();
                let valid = (first.starts_with(b"pack\t") || first.starts_with(b"keep\t"))
                    && first[5..].iter().all(u8::is_ascii_hexdigit)
                    && !first[5..].is_empty();
                if valid {
                    quarantine.note_pack(&first[5..]);
                    Ok(None)
                } else {
                    Ok(Some(b"index-pack failed to report pack name".to_vec()))
                }
            }
            Ok(_) => Ok(Some(abnormal.to_vec())),
            Err(Error::Unsupported(text)) => Err(Error::Unsupported(text)),
            Err(error) => {
                write_child_error(&mut sink, &error)?;
                Ok(Some(abnormal.to_vec()))
            }
        }
    }
}

pub fn run(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    mut input: std::fs::File,
    out: &mut dyn Write,
    err: &mut dyn Write,
    options: &Options,
) -> Result<()> {
    let namespace = Namespace::from_environment(environment)?;
    let settings = Settings::read(&repository.config, environment)?;
    for warning in &settings.warnings {
        let line = wire::concat(&[b"warning: ", warning, b"\n"]);
        wire::write_all(err, &line)?;
    }
    let protocol = server_protocol_version(environment);
    trace2::data_integer("transfer", None, "negotiated-version", i64::from(protocol.number()));
    if protocol == ProtocolVersion::V1 && (options.advertise_refs || !options.stateless_rpc) {
        wire::packet(out, b"version 1\n")?;
    }
    let refs = Refs::open(repository)?;
    let odb = Odb::open(repository, environment, directory, &refs)?;
    let hash = repository.format.hash;
    let service_dir = directory.as_os_str().as_bytes().to_vec();
    let issued_nonce = match &settings.cert_nonce_seed {
        Some(seed) => Some(push_cert::prepare_nonce(hash, &service_dir, date::current_time(), seed)?),
        None => None,
    };
    let session_id = if settings.advertise_sid {
        let mut copy = environment.clone();
        Some(trace2::session_id(&mut copy))
    } else {
        None
    };
    if options.advertise_refs || !options.stateless_rpc {
        advertise::write_head_info(
            repository,
            &odb,
            &refs,
            &repository.config,
            environment,
            directory,
            hash,
            &settings,
            &namespace,
            issued_nonce.as_deref(),
            session_id.as_deref(),
            out,
            err,
        )?;
        out.flush().map_err(wire::write_failure)?;
    }
    if options.advertise_refs {
        return Ok(());
    }
    let mut client = Client::new();
    if options.quiet {
        client.quiet = true;
    }
    let (mut commands, shallow, pushed_cert) =
        wire::read_head_info(&mut input, hash, &settings, &mut client)?;
    if commands.is_empty() {
        return Ok(());
    }
    let push_options = if client.use_push_options {
        wire::read_push_options(&mut input)?
    } else {
        Vec::new()
    };
    let mut certificate = if pushed_cert.is_empty() {
        None
    } else {
        Some(push_cert::Certificate::new(
            pushed_cert,
            settings.cert_nonce_seed.clone(),
            issued_nonce,
            hash,
            service_dir,
            options.stateless_rpc,
            settings.cert_nonce_slop_limit,
        ))
    };
    if let Some(certificate) = certificate.as_mut() {
        push_cert::check_push_options(certificate, &push_options, &mut commands);
    }
    let mut diag = Diagnostics { out, err, use_sideband: client.use_sideband };
    let delete_only = commands.iter().all(|command| command.new_oid.is_null());
    let mut shallow_state =
        shallow::ShallowState::prepare(repository, environment, directory, hash, &odb, &shallow, &settings)?;
    if !delete_only && shallow_state.has_client_shallows() {
        shallow_state.setup_temporary(repository)?;
    }
    let mut unpack_status: Option<Vec<u8>> = None;
    let mut quarantine: Option<Quarantine<'_>> = None;
    if !delete_only {
        match Quarantine::create(&odb, repository, environment) {
            Ok(created) => {
                let status = unpack_pack(
                    &created,
                    &odb,
                    repository,
                    environment,
                    directory,
                    &settings,
                    input,
                    client.quiet,
                    client.use_sideband,
                    options.reject_thin,
                    shallow_state.temporary_path(),
                    &mut diag,
                )?;
                unpack_status = status;
                quarantine = Some(created);
            }
            Err(Error::Fatal(text)) if text == b"failed to start object transaction" => {
                let _ = odb.notices().write_to(&mut *diag.err);
                unpack_status = Some(b"unable to start object transaction".to_vec());
            }
            Err(error) => return Err(error),
        }
        shallow_state.update_after_unpack(repository, environment, &refs, &odb, &mut commands)?;
    }
    let unpacker_error = unpack_status.is_some();
    let effective_environment = shallow_state.effective_environment(environment);
    execute::execute_commands(
        repository,
        &effective_environment,
        directory,
        &repository.config,
        &settings,
        &namespace,
        &refs,
        &odb,
        &mut commands,
        &client,
        &push_options,
        options.skip_connectivity_check,
        unpacker_error,
        &mut shallow_state,
        quarantine.as_mut(),
        certificate.as_mut(),
        &mut diag,
    )?;
    if let Some(quarantine) = quarantine.as_ref() {
        quarantine.finalize();
    }
    if client.version != ReportVersion::Unknown {
        report::report(
            repository,
            &repository.config,
            directory,
            environment,
            &mut commands,
            unpack_status.as_deref(),
            client.version,
            &mut diag,
        )?;
    }
    execute::post_hooks(
        repository,
        &effective_environment,
        directory,
        &repository.config,
        &odb,
        &commands,
        &push_options,
        certificate.as_mut(),
        &mut diag,
    )?;
    if settings.auto_gc {
        let _ = crate::maintenance::run_auto_maintenance(repository, environment, directory, true, true)?;
    }
    if client.use_sideband {
        wire::flush(&mut *diag.out)?;
        diag.out.flush().map_err(wire::write_failure)?;
    }
    Ok(())
}
