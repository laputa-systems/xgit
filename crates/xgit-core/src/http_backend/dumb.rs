//! The dumb HTTP endpoints of `http-backend.c`: `info/refs`, `HEAD`, `objects/info/packs`
//! and the static object files.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::Read;
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;
use std::time::UNIX_EPOCH;

use crate::commit_object::Headers as CommitHeaders;
use crate::environment::Environment;
use crate::error::errno_text;
use crate::object::ObjectKind;
use crate::odb::{Odb, ReadError, Tag};
use crate::oid::Oid;
use crate::refs::{Refs, Resolution, Target};
use crate::repository::Repository;
use crate::upload_pack::Namespace;
use crate::{Error, Result};

use super::{Headers, Settings, forbidden, not_found, write_out};

fn select_getanyfile(
    settings: &Settings,
    headers: &mut Headers,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<bool> {
    if settings.getanyfile {
        return Ok(true);
    }
    forbidden(headers, out, err, b"Unsupported service: getanyfile")?;
    Ok(false)
}

fn send_strbuf(
    headers: &mut Headers,
    out: &mut dyn std::io::Write,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    headers.integer("Content-Length", body.len() as u64);
    headers.string("Content-Type", content_type.as_bytes());
    headers.end(out)?;
    write_out(out, body)
}

fn open_odb<'a>(repository: &'a Repository, environment: &'a Environment, refs: &Refs) -> Result<Odb> {
    Odb::open(repository, environment, &repository.git_dir, refs)
}

struct ParsedObject {
    kind: ObjectKind,
    tag_target: Option<Oid>,
}

/// Upstream `parse_object`: reads and validates one object, skipping what cannot be parsed.
fn parse_object(odb: &Odb, oid: &Oid) -> Result<Option<ParsedObject>> {
    let object = match odb.read_verified(oid) {
        Ok(Some(object)) => object,
        Ok(None) | Err(ReadError::Corrupt(_)) => return Ok(None),
        Err(ReadError::Failed(error)) => return Err(error),
    };
    match object.kind {
        ObjectKind::Commit => match CommitHeaders::parse(oid, &object.data) {
            Ok(_) => Ok(Some(ParsedObject { kind: ObjectKind::Commit, tag_target: None })),
            Err(Error::Fatal(text)) => {
                odb.notices().error(text);
                Ok(None)
            }
            Err(error) => Err(error),
        },
        ObjectKind::Tag => match Tag::parse(oid, &object.data) {
            Ok(Some(tag)) => Ok(Some(ParsedObject { kind: ObjectKind::Tag, tag_target: Some(tag.target) })),
            Ok(None) => Ok(None),
            Err(Error::Fatal(text)) => {
                odb.notices().error(text);
                Ok(None)
            }
            Err(error) => Err(error),
        },
        ObjectKind::Blob | ObjectKind::Tree => {
            Ok(Some(ParsedObject { kind: object.kind, tag_target: None }))
        }
    }
}

fn deref_tag(odb: &Odb, start: ParsedObject, warn_name: &[u8]) -> Result<Option<Oid>> {
    let mut current = start;
    let mut seen = HashSet::new();
    loop {
        let Some(target) = current.tag_target else { return Ok(None) };
        if !seen.insert(target) {
            return Ok(None);
        }
        match parse_object(odb, &target)? {
            Some(parsed) if parsed.kind == ObjectKind::Tag => current = parsed,
            Some(_) => return Ok(Some(target)),
            None => {
                if !odb.has_promisor_remote() {
                    odb.notices().error(crate::error::message([
                        &"missing object referenced by '" as _,
                        &warn_name as _,
                        &"'" as _,
                    ]));
                }
                return Ok(None);
            }
        }
    }
}

fn append_ref_line(buffer: &mut Vec<u8>, oid: &Oid, name: &[u8], peeled: bool) {
    buffer.extend_from_slice(oid.to_string().as_bytes());
    buffer.push(b'\t');
    buffer.extend_from_slice(name);
    if peeled {
        buffer.extend_from_slice(b"^{}");
    }
    buffer.push(b'\n');
}

pub(super) fn get_info_refs_dumb(
    repository: &Repository,
    environment: &Environment,
    settings: &Settings,
    headers: &mut Headers,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    if !select_getanyfile(settings, headers, out, err)? {
        return Ok(());
    }
    let namespace = Namespace::read(environment)?;
    let refs = Refs::open(repository)?;
    let odb = open_odb(repository, environment, &refs)?;
    let mut buffer = Vec::new();
    for reference in refs.list(&namespace.list_prefix())? {
        let Some(object) = parse_object(&odb, &reference.oid)? else { continue };
        let name = namespace.strip(&reference.name).to_vec();
        append_ref_line(&mut buffer, &reference.oid, &name, false);
        if object.kind == ObjectKind::Tag
            && let Some(peeled) = deref_tag(&odb, object, &reference.name)?
        {
            append_ref_line(&mut buffer, &peeled, &name, true);
        }
    }
    let _ = odb.notices().write_to(err);
    send_strbuf(headers, out, "text/plain", &buffer)
}

pub(super) fn get_head(
    repository: &Repository,
    environment: &Environment,
    settings: &Settings,
    headers: &mut Headers,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    if !select_getanyfile(settings, headers, out, err)? {
        return Ok(());
    }
    let namespace = Namespace::read(environment)?;
    let refs = Refs::open(repository)?;
    let full = namespace.full(b"HEAD");
    let mut buffer = Vec::new();
    if let Resolution::Found { name: resolved, oid } = refs.resolve(&full)? {
        let symbolic = matches!(refs.read(&full)?, Some(Target::Symbolic(_)));
        if symbolic {
            if namespace.prefix().is_empty() || resolved.starts_with(namespace.prefix()) {
                let target = namespace.strip(&resolved);
                buffer.extend_from_slice(b"ref: ");
                buffer.extend_from_slice(target);
                buffer.push(b'\n');
            }
        } else {
            buffer.extend_from_slice(oid.to_string().as_bytes());
            buffer.push(b'\n');
        }
    }
    send_strbuf(headers, out, "text/plain", &buffer)
}

pub(super) fn get_info_packs(
    repository: &Repository,
    environment: &Environment,
    settings: &Settings,
    headers: &mut Headers,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    if !select_getanyfile(settings, headers, out, err)? {
        return Ok(());
    }
    let refs = Refs::open(repository)?;
    let odb = open_odb(repository, environment, &refs)?;
    let (packs, _) = odb.packs(false).map_err(Error::from)?;
    let mut buffer = Vec::new();
    for pack in &packs {
        let Some(name) = pack.path.file_name() else { continue };
        buffer.extend_from_slice(b"P ");
        buffer.extend_from_slice(name.as_bytes());
        buffer.push(b'\n');
    }
    buffer.push(b'\n');
    let _ = odb.notices().write_to(err);
    headers.nocache();
    send_strbuf(headers, out, "text/plain; charset=utf-8", &buffer)
}

fn cannot(action: &str, name: &[u8], error: &std::io::Error) -> Error {
    let mut text = action.as_bytes().to_vec();
    text.extend_from_slice(b" '");
    text.extend_from_slice(name);
    text.extend_from_slice(b"': ");
    text.extend_from_slice(errno_text(error).as_bytes());
    Error::Fatal(text)
}

/// Where `repo_git_path` resolves a request name: inside the object directory for `objects/...`,
/// with the name shown as upstream prints it, relative to the repository.
fn local_path(
    repository: &Repository,
    environment: &Environment,
    name: &[u8],
) -> Result<(PathBuf, Vec<u8>)> {
    let Some(rest) = name
        .strip_prefix(b"objects")
        .filter(|rest| rest.is_empty() || rest[0] == b'/')
    else {
        return Ok((repository.common_dir.join(OsStr::from_bytes(name)), name.to_vec()));
    };
    let rest = rest.strip_prefix(b"/").unwrap_or(rest);
    let refs = Refs::open(repository)?;
    let odb = open_odb(repository, environment, &refs)?;
    let (objects, display) = odb.directory();
    let display = display.as_os_str().as_bytes();
    let display = display.strip_prefix(b"./").unwrap_or(display);
    let mut shown = display.to_vec();
    if !rest.is_empty() {
        shown.push(b'/');
        shown.extend_from_slice(rest);
    }
    Ok((objects.join(OsStr::from_bytes(rest)), shown))
}

fn send_local_file(
    repository: &Repository,
    environment: &Environment,
    name: &[u8],
    content_type: &str,
    headers: &mut Headers,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    let (path, shown) = local_path(repository, environment, name)?;
    let mut file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(error) => {
            let mut text = b"Cannot open '".to_vec();
            text.extend_from_slice(&shown);
            text.extend_from_slice(b"': ");
            text.extend_from_slice(errno_text(&error).as_bytes());
            return not_found(headers, out, err, &text);
        }
    };
    let metadata = file.metadata().map_err(|error| cannot("Cannot stat", &shown, &error))?;
    headers.integer("Content-Length", metadata.len());
    headers.string("Content-Type", content_type.as_bytes());
    let modified = metadata.modified().ok().map(|time| match time.duration_since(UNIX_EPOCH) {
        Ok(elapsed) => elapsed.as_secs() as i64,
        Err(error) => -(error.duration().as_secs() as i64),
    });
    headers.date("Last-Modified", modified.unwrap_or(0))?;
    headers.end(out)?;
    let mut buffer = [0u8; 8192];
    loop {
        let amount = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(amount) => amount,
            Err(error) => return Err(cannot("Cannot read", &shown, &error)),
        };
        write_out(out, &buffer[..amount])?;
    }
    Ok(())
}

pub(super) fn get_text_file(
    repository: &Repository,
    environment: &Environment,
    settings: &Settings,
    name: &[u8],
    headers: &mut Headers,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    if !select_getanyfile(settings, headers, out, err)? {
        return Ok(());
    }
    headers.nocache();
    send_local_file(repository, environment, name, "text/plain", headers, out, err)
}

pub(super) fn get_local_object(
    repository: &Repository,
    environment: &Environment,
    settings: &Settings,
    name: &[u8],
    content_type: &str,
    headers: &mut Headers,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    if !select_getanyfile(settings, headers, out, err)? {
        return Ok(());
    }
    headers.cache_forever()?;
    send_local_file(repository, environment, name, content_type, headers, out, err)
}
