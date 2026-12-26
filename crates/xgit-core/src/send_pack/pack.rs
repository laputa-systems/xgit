//! Building the pack a push sends by running this implementation's `pack-objects` with the
//! wanted and known objects fed as revisions. Ported from `pack_objects` in upstream
//! `send-pack.c`.

use std::collections::HashSet;
use std::ffi::OsString;
use std::io::{self, Read as _, Write};
use std::path::Path;

use crate::connect::Tunnel;
use crate::environment::Environment;
use crate::odb::{Notices, Odb, ReadError};
use crate::oid::Oid;
use crate::repository::Repository;
use crate::run_command::{ChildProcess, Stream};
use crate::{Error, Result};

use super::{Args, Ref};

fn object_exists(odb: &Odb, oid: &Oid) -> Result<bool> {
    match odb.exists(oid) {
        Ok(exists) => Ok(exists),
        Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
        Err(ReadError::Failed(error)) => Err(error),
    }
}

fn io_failure(action: &str, error: &io::Error) -> Error {
    Error::fatal(format!("{action}: {}", crate::error::errno_text(error)))
}

#[allow(clippy::too_many_arguments)]
pub fn send_pack_data(
    tunnel: &mut Tunnel,
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    odb: &Odb,
    refs: &[Ref],
    extra_have: &[Oid],
    shallow_oids: &[Oid],
    use_thin_pack: bool,
    use_ofs_delta: bool,
    args: &Args,
    _err: &mut dyn Write,
) -> Result<()> {
    let mut input = Vec::new();
    let mut wants = HashSet::new();
    for reference in refs {
        if !reference.new_oid.is_null() && wants.insert(reference.new_oid) {
            input.extend_from_slice(reference.new_oid.to_string().as_bytes());
            input.push(b'\n');
        }
    }
    let mut haves = HashSet::new();
    let mut append_have = |oid: Oid, input: &mut Vec<u8>| -> Result<()> {
        if oid.is_null() || !haves.insert(oid) || !object_exists(odb, &oid)? {
            return Ok(());
        }
        input.push(b'^');
        input.extend_from_slice(oid.to_string().as_bytes());
        input.push(b'\n');
        Ok(())
    };
    for oid in extra_have {
        append_have(*oid, &mut input)?;
    }
    for reference in refs {
        append_have(reference.old_oid, &mut input)?;
    }
    let exe = std::env::current_exe()
        .map_err(|error| Error::fatal(format!("cannot locate xgit: {error}")))?;
    let mut arguments: Vec<OsString> = vec![
        exe.into_os_string(),
        OsString::from("pack-objects"),
        OsString::from("--stdout"),
        OsString::from("--revs"),
    ];
    if use_thin_pack {
        arguments.push(OsString::from("--thin"));
    }
    if use_ofs_delta {
        arguments.push(OsString::from("--delta-base-offset"));
    }
    if !shallow_oids.is_empty() {
        arguments.push(OsString::from("--shallow"));
    }
    if args.progress {
        arguments.push(OsString::from("--progress"));
    } else {
        arguments.push(OsString::from("-q"));
    }
    let mut process = ChildProcess::new(environment, arguments);
    process.directory = Some(directory);
    process.stdin = Stream::Pipe;
    process.stdout = Stream::Pipe;
    process.stderr = Stream::Inherit;
    process.class = Some("pack-objects");
    let notices = Notices::default();
    let mut running = process.start(&notices).map_err(|error| {
        let _ = notices.write_to(&mut io::stderr().lock());
        io_failure("cannot run pack-objects", &error)
    })?;
    let mut child_in = running.stdin.take();
    let mut child_out = running.stdout.take();
    let write_result = std::thread::scope(|scope| -> Result<()> {
        let writer = std::thread::Builder::new().spawn_scoped(scope, move || {
            if let Some(stdin) = &mut child_in {
                let _ = stdin.write_all(&input);
            }
        });
        let mut buffer = vec![0u8; 65536];
        if let Some(stdout) = &mut child_out {
            loop {
                match stdout.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => tunnel
                        .write_all(&buffer[..count])
                        .map_err(|error| io_failure("write failure", &error))?,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(io_failure("read error", &error)),
                }
            }
        }
        let joined = writer.map_err(|error| Error::fatal(format!("pack-objects thread: {error}")));
        joined?.join().map_err(|_| Error::fatal("pack-objects writer failed"))?;
        Ok(())
    });
    let status = running.finish();
    let _ = repository;
    write_result?;
    if status != 0 {
        return Err(Error::fatal("git pack-objects failed"));
    }
    Ok(())
}
