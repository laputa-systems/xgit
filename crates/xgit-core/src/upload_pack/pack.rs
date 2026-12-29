//! Choosing and writing the pack stream of an upload-pack request. Ported from the pack
//! generation path of upstream `upload-pack.c` and `builtin/pack-objects.c`.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::{self, Read as _, Write as _};
use std::os::unix::ffi::OsStringExt as _;
use std::thread;

use crate::environment::Environment;
use crate::list_objects::FilterOptions;
use crate::packwrite::{self, Progress};
use crate::odb::Notices;
use crate::oid::Oid;
use crate::run_command::{ChildProcess, Stream};
use crate::{Error, Result};

use super::{Service, UploadData};

/// Writes to standard error without its standard-library lock, for the server thread.
fn write_stderr(bytes: &[u8]) {
    if let Some(mut stderr) = crate::system::stderr_file() {
        let _ = stderr.write_all(bytes);
    }
}

struct BuiltPack {
    pack: Vec<u8>,
    exclusion_lines: Vec<Vec<u8>>,
    progress: Vec<u8>,
}

/// Runs the pack generation upstream delegates to `git pack-objects`, through the same
/// pack engine in process, recording the command for the traces.
fn generate_pack(service: &Service, data: &UploadData) -> Result<BuiltPack> {
    let mut options = packwrite::Options::from_config(&service.repository.config, &service.environment)?;
    options.stdout = true;
    options.revs = true;
    options.thin = data.use_thin_pack;
    options.shallow = data.shallow_nr > 0;
    options.allow_ofs_delta = data.use_ofs_delta;
    options.include_tag = data.use_include_tag;
    options.filter = data.filter.clone();
    options.missing = if crate::promisor::has_accepted_remote(&service.repository) {
        packwrite::Missing::AllowPromisor
    } else {
        packwrite::Missing::Error
    };
    options.uri_protocols = data.uri_protocols.clone();
    options.progress = if data.no_progress { Progress::None } else { Progress::Normal };
    let mut stderr = Vec::new();
    options.validate(&mut stderr)?;

    let mut input = Vec::new();
    if options.shallow {
        for oid in &data.registered_shallows {
            input.extend_from_slice(format!("--shallow {oid}\n").as_bytes());
        }
    }
    for oid in &data.want_obj {
        input.extend_from_slice(format!("{oid}\n").as_bytes());
    }
    input.extend_from_slice(b"--not\n");
    for oid in data.have_obj.iter().chain(data.extra_edge.iter()) {
        input.extend_from_slice(format!("{oid}\n").as_bytes());
    }
    input.push(b'\n');

    let mut arguments: Vec<Vec<u8>> = vec![b"pack-objects".to_vec(), b"--revs".to_vec(), b"--stdout".to_vec()];
    if options.thin {
        arguments.push(b"--thin".to_vec());
    }
    if options.shallow {
        arguments.push(b"--shallow".to_vec());
    }
    if options.allow_ofs_delta {
        arguments.push(b"--delta-base-offset".to_vec());
    }
    if options.include_tag {
        arguments.push(b"--include-tag".to_vec());
    }
    for protocol in &options.uri_protocols {
        let mut argument = b"--uri-protocol=".to_vec();
        argument.extend_from_slice(protocol);
        arguments.push(argument);
    }
    arguments.push(if data.no_progress { b"--quiet".to_vec() } else { b"--progress".to_vec() });
    if let Some(filter) = &data.filter {
        let mut argument = b"--filter=".to_vec();
        argument.extend_from_slice(&expanded_filter_spec(filter));
        arguments.push(argument);
    }

    let child = crate::fetch_pack::trace_git_child(&arguments);
    let mut pack = Vec::new();
    let mut exclusion_lines: Vec<Vec<u8>> = Vec::new();
    let outcome = {
        let mut in_pack = false;
        let mut out = |written: &[u8]| -> Result<()> {
            if !in_pack && written.starts_with(b"PACK") {
                in_pack = true;
            }
            if in_pack {
                pack.extend_from_slice(written);
            } else {
                exclusion_lines.extend(
                    written.split(|&byte| byte == b'\n').filter(|line| !line.is_empty()).map(<[u8]>::to_vec),
                );
            }
            Ok(())
        };
        let mut reader: &[u8] = &input;
        packwrite::run_with_input(
            &options,
            &service.repository,
            &service.environment,
            &service.directory,
            &mut reader,
            &mut out,
            &mut stderr,
        )
    };
    let result = match outcome {
        Ok(_) => {
            child.exit(None, 0);
            Ok(())
        }
        Err(error) => {
            child.exit(None, 128);
            Err(error)
        }
    };
    result?;
    Ok(BuiltPack { pack, exclusion_lines, progress: stderr })
}

fn report_pack_failure(
    out: &mut dyn std::io::Write,
    use_sideband: usize,
    error: &Error,
) -> Result<()> {
    let text = match error {
        Error::Fatal(text) => text.clone(),
        Error::Failed { message, .. } => message.clone(),
        Error::Unsupported(what) => {
            let mut text = b"xgit: unsupported: ".to_vec();
            text.extend_from_slice(what);
            text
        }
        Error::ClosedOutput => return Err(Error::ClosedOutput),
        Error::Usage { .. } | Error::Status(_) => b"pack generation failed".to_vec(),
    };
    let mut line = b"fatal: ".to_vec();
    line.extend_from_slice(&text);
    line.push(b'\n');
    if use_sideband != 0 {
        super::sideband(out, 2, &line, use_sideband)?;
    } else {
        write_stderr(&line);
    }
    write_stderr(b"error: git upload-pack: git-pack-objects died with error.\n");
    let abort = b"aborting due to possible repository corruption on the remote side.";
    if use_sideband != 0 {
        super::sideband(out, 3, abort, use_sideband)?;
        let _ = out.flush();
    } else {
        write_stderr(abort);
    }
    Err(Error::fatal("git upload-pack: aborting due to possible repository corruption on the remote side."))
}

fn expanded_filter_spec(filter: &FilterOptions) -> Vec<u8> {
    crate::list_filter::expand_filter(filter)
}

pub(crate) struct HookSpec<'a> {
    pub environment: &'a Environment,
    pub git_dir: &'a std::path::Path,
    pub hook: &'a [u8],
    pub shallow: bool,
    pub shallow_boundary: &'a BTreeSet<Oid>,
    pub thin: bool,
    pub ofs_delta: bool,
    pub include_tag: bool,
    pub no_progress: bool,
    pub filter_spec: Option<&'a [u8]>,
    pub uri_protocols: &'a [Vec<u8>],
    pub wants: &'a [Oid],
    pub haves: &'a [Oid],
    pub extra_edges: &'a [Oid],
}

fn hook_arguments(spec: &HookSpec<'_>) -> Vec<OsString> {
    let mut arguments = vec![OsString::from_vec(spec.hook.to_vec()), OsString::from("git")];
    if spec.shallow && !spec.shallow_boundary.is_empty() {
        arguments.push(OsString::from("--shallow-file"));
        arguments.push(OsString::new());
    }
    for argument in ["pack-objects", "--revs", "--stdout"] {
        arguments.push(OsString::from(argument));
    }
    if spec.thin {
        arguments.push(OsString::from("--thin"));
    }
    if spec.shallow {
        arguments.push(OsString::from("--shallow"));
    }
    if spec.ofs_delta {
        arguments.push(OsString::from("--delta-base-offset"));
    }
    if spec.include_tag {
        arguments.push(OsString::from("--include-tag"));
    }
    for protocol in spec.uri_protocols {
        let mut argument = b"--uri-protocol=".to_vec();
        argument.extend_from_slice(protocol);
        arguments.push(OsString::from_vec(argument));
    }
    arguments.push(OsString::from(if spec.no_progress { "--quiet" } else { "--progress" }));
    if let Some(filter) = spec.filter_spec {
        let mut argument = b"--filter=".to_vec();
        argument.extend_from_slice(filter);
        arguments.push(OsString::from_vec(argument));
    }
    arguments
}

fn hook_revision_input(spec: &HookSpec<'_>) -> Vec<u8> {
    let mut input = Vec::new();
    if spec.shallow {
        for oid in spec.shallow_boundary {
            input.extend_from_slice(format!("--shallow {oid}\n").as_bytes());
        }
    }
    for oid in spec.wants {
        input.extend_from_slice(format!("{oid}\n").as_bytes());
    }
    input.extend_from_slice(b"--not\n");
    for oid in spec.haves {
        input.extend_from_slice(format!("{oid}\n").as_bytes());
    }
    for oid in spec.extra_edges {
        input.extend_from_slice(format!("{oid}\n").as_bytes());
    }
    input.push(b'\n');
    input
}

fn send_hook_progress(out: &mut dyn std::io::Write, use_sideband: usize, progress: &[u8]) -> Result<()> {
    if progress.is_empty() {
        return Ok(());
    }
    if use_sideband != 0 {
        super::sideband(out, 2, progress, use_sideband)
    } else {
        write_stderr(progress);
        Ok(())
    }
}

pub(crate) fn create_hook_pack_spec(spec: &HookSpec<'_>, use_sideband: usize, out: &mut dyn std::io::Write) -> Result<()> {
    let arguments = hook_arguments(spec);
    let mut process = ChildProcess::new(spec.environment, arguments);
    process.shell = true;
    process.directory = Some(spec.git_dir);
    process.stdin = Stream::Pipe;
    process.stdout = Stream::Pipe;
    process.stderr = Stream::Pipe;
    process.clean_on_exit = true;
    process.class = Some("pack-objects");
    let notices = Notices::default();
    let mut running = process.start(&notices).map_err(|_| {
        if let Some(mut stderr) = crate::system::stderr_file() {
            let _ = notices.write_to(&mut stderr);
        }
        Error::fatal("git upload-pack: unable to generate pack")
    })?;
    let input = hook_revision_input(spec);
    let mut stdin = running.stdin.take();
    let mut stdout = running.stdout.take();
    let mut stderr = running.stderr.take();
    let feed = move || -> io::Result<()> {
        let Some(stdin) = stdin.as_mut() else { return Ok(()) };
        match stdin.write_all(&input) {
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
            result => result,
        }
    };
    let read_progress = move || -> io::Result<Vec<u8>> {
        let mut progress = Vec::new();
        if let Some(stderr) = stderr.as_mut() {
            stderr.read_to_end(&mut progress)?;
        }
        Ok(progress)
    };
    let (feed, progress, pack) = thread::scope(|scope| {
        let writer = thread::Builder::new().spawn_scoped(scope, feed);
        let progress = thread::Builder::new().spawn_scoped(scope, read_progress);
        let mut pack = Vec::new();
        let read = match stdout.as_mut() {
            Some(stdout) => stdout.read_to_end(&mut pack).map(|_| ()),
            None => Ok(()),
        };
        let feed = match writer {
            Ok(handle) => handle.join().unwrap_or_else(|_| Err(io::Error::other("the child writer thread failed"))),
            Err(_) => Err(io::Error::other("the child writer thread failed")),
        };
        let progress = match progress {
            Ok(handle) => handle.join().unwrap_or_else(|_| Err(io::Error::other("the child reader thread failed"))),
            Err(_) => Err(io::Error::other("the child reader thread failed")),
        };
        (feed, progress, read.map(|()| pack))
    });
    let status = running.finish();
    let progress = progress.map_err(|error| Error::fatal(format!("read error: {}", crate::error::errno_text(&error))))?;
    if status != 0 || pack.is_err() || feed.is_err() {
        send_hook_progress(out, use_sideband, &progress)?;
        if let Some(mut stderr) = crate::system::stderr_file() {
            let _ = notices.write_to(&mut stderr);
        }
        write_stderr(b"error: git upload-pack: git-pack-objects died with error.\n");
        let abort = b"aborting due to possible repository corruption on the remote side.";
        if use_sideband != 0 {
            super::sideband(out, 3, abort, use_sideband)?;
            super::flush_output(out)?;
        } else {
            write_stderr(abort);
        }
        return Err(Error::fatal("git upload-pack: aborting due to possible repository corruption on the remote side."));
    }
    let pack = pack.map_err(|error| Error::fatal(format!("read error: {}", crate::error::errno_text(&error))))?;
    feed.map_err(|error| Error::fatal(format!("write error: {}", crate::error::errno_text(&error))))?;
    send_hook_progress(out, use_sideband, &progress)?;
    if use_sideband != 0 {
        let start = if spec.uri_protocols.is_empty() || pack.starts_with(b"PACK") {
            0
        } else {
            pack.windows(5).position(|window| window == b"\nPACK").map_or(pack.len(), |at| at + 1)
        };
        if !spec.uri_protocols.is_empty() {
            let prefix = &pack[..start];
            let lines: Vec<&[u8]> = prefix.split(|&byte| byte == b'\n').filter(|line| !line.is_empty()).collect();
            if !lines.is_empty() {
                super::sideband(out, 1, b"packfile-uris\n", use_sideband)?;
                for line in lines {
                    let mut with_newline = line.to_vec();
                    with_newline.push(b'\n');
                    super::sideband(out, 1, &with_newline, use_sideband)?;
                }
                super::delim(out)?;
            }
            super::sideband(out, 1, b"packfile\n", use_sideband)?;
        }
        super::sideband(out, 1, &pack[start..], use_sideband)?;
        super::flush(out)?;
    } else {
        out.write_all(&pack).map_err(|error| {
            if error.kind() == io::ErrorKind::BrokenPipe {
                Error::ClosedOutput
            } else {
                Error::fatal(format!("write failure: {}", crate::error::errno_text(&error)))
            }
        })?;
    }
    Ok(())
}

fn create_hook_pack(service: &Service, data: &UploadData, out: &mut dyn std::io::Write) -> Result<()> {
    let Some(hook) = service.policy.pack_objects_hook.as_deref() else {
        return Err(Error::fatal("uploadpack.packObjectsHook is not configured"));
    };
    let filter_spec = data.filter.as_ref().map(expanded_filter_spec);
    let spec = HookSpec {
        environment: &service.environment,
        git_dir: &service.repository.git_dir,
        hook,
        shallow: data.shallow_nr > 0,
        shallow_boundary: &data.registered_shallows,
        thin: data.use_thin_pack,
        ofs_delta: data.use_ofs_delta,
        include_tag: data.use_include_tag,
        no_progress: data.no_progress,
        filter_spec: filter_spec.as_deref(),
        uri_protocols: &data.uri_protocols,
        wants: &data.want_obj,
        haves: &data.have_obj,
        extra_edges: &data.extra_edge,
    };
    create_hook_pack_spec(&spec, data.use_sideband, out)
}

pub(crate) fn create_pack_file(service: &Service, data: &UploadData, out: &mut dyn std::io::Write) -> Result<()> {
    if service.policy.pack_objects_hook.is_some() {
        return create_hook_pack(service, data, out);
    }
    let use_sideband = data.use_sideband;
    let built = match generate_pack(service, data) {
        Ok(pack) => pack,
        Err(error @ (Error::Fatal(_) | Error::Failed { .. })) => {
            return report_pack_failure(out, use_sideband, &error);
        }
        Err(error) => return Err(error),
    };
    if !built.progress.is_empty() {
        if use_sideband != 0 {
            super::sideband(out, 2, &built.progress, use_sideband)?;
        } else {
            write_stderr(&built.progress);
        }
    }
    if use_sideband != 0 {
        if !data.uri_protocols.is_empty() {
            if !built.exclusion_lines.is_empty() {
                super::sideband(out, 1, b"packfile-uris\n", use_sideband)?;
                for line in &built.exclusion_lines {
                    let mut with_newline = line.clone();
                    with_newline.push(b'\n');
                    super::sideband(out, 1, &with_newline, use_sideband)?;
                }
                super::delim(out)?;
            }
            super::sideband(out, 1, b"packfile\n", use_sideband)?;
        }
        super::sideband(out, 1, &built.pack, use_sideband)?;
        super::flush(out)?;
    } else {
        out.write_all(&built.pack).map_err(|error| {
            if error.kind() == std::io::ErrorKind::BrokenPipe {
                Error::ClosedOutput
            } else {
                Error::fatal(format!("write failure: {}", crate::error::errno_text(&error)))
            }
        })?;
    }
    Ok(())
}
