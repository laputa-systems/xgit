//! Bundle URIs: downloading and unbundling bundles named by a URI, a bundle list or the
//! protocol v2 `bundle-uri` command. Ported from upstream `bundle-uri.c`.

use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{BufRead as _, BufReader, Write};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};

use crate::bundle::{self, UnbundleOptions, VERIFY_BUNDLE_FSCK, VERIFY_BUNDLE_QUIET};
use crate::config::{self, Config, Scope};
use crate::environment::Environment;
use crate::error::message;
use crate::number::{self, Radix};
use crate::odb::{Notices, Odb};
use crate::refs::{LogPolicy, NewValue, OldValue, RefUpdate, Refs, SymbolicPolicy, Target, UpdateContext};
use crate::repository::Repository;
use crate::run_command::{ChildProcess, Stream};
use crate::{Error, Result};

const MAX_DEPTH: u32 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    All,
    Any,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Heuristic {
    None,
    CreationToken,
}

#[derive(Clone, Debug)]
pub struct BundleInfo {
    pub id: Vec<u8>,
    pub uri: Option<Vec<u8>>,
    pub file: Option<PathBuf>,
    pub unbundled: bool,
    pub creation_token: u64,
}

#[derive(Clone, Debug)]
pub struct BundleList {
    pub version: i64,
    pub mode: Mode,
    pub heuristic: Heuristic,
    pub base_uri: Option<Vec<u8>>,
    pub bundles: Vec<BundleInfo>,
}

impl BundleList {
    pub fn new() -> Self {
        Self { version: 1, mode: Mode::All, heuristic: Heuristic::None, base_uri: None, bundles: Vec::new() }
    }

    fn entry(&mut self, id: &[u8]) -> &mut BundleInfo {
        if let Some(index) = self.bundles.iter().position(|bundle| bundle.id == id) {
            return &mut self.bundles[index];
        }
        self.bundles.push(BundleInfo {
            id: id.to_vec(),
            uri: None,
            file: None,
            unbundled: false,
            creation_token: 0,
        });
        let index = self.bundles.len() - 1;
        &mut self.bundles[index]
    }
}

impl Default for BundleList {
    fn default() -> Self {
        Self::new()
    }
}

struct Context<'a> {
    environment: &'a Environment,
    repository: &'a Repository,
    directory: &'a Path,
    err: &'a mut dyn Write,
    temporary: Vec<PathBuf>,
}

fn write_prefixed(err: &mut dyn Write, prefix: &[u8], text: &[u8]) {
    let _ = err.write_all(prefix);
    let _ = err.write_all(text);
    let _ = err.write_all(b"\n");
}

fn warning(err: &mut dyn Write, text: &[u8]) {
    write_prefixed(err, b"warning: ", text);
}

fn error_line(err: &mut dyn Write, text: &[u8]) {
    write_prefixed(err, b"error: ", text);
}

fn reject() -> Error {
    Error::Failed { message: Vec::new(), status: 1 }
}

fn lowercase(text: &[u8]) -> Vec<u8> {
    text.iter().map(u8::to_ascii_lowercase).collect()
}

fn parse_u64(text: &[u8]) -> Option<u64> {
    let (value, rest) = number::strtoul(text, Radix::Decimal);
    (rest.len() < text.len()).then_some(value)
}

fn strip_file_from_path(uri: &[u8]) -> Vec<u8> {
    match uri.iter().rposition(|&byte| byte == b'/') {
        Some(at) => uri[..=at].to_vec(),
        None => Vec::new(),
    }
}

fn nonbool(err: &mut dyn Write, key: &[u8]) {
    error_line(err, &message([&"missing value for '" as _, &key as _, &"'" as _]));
}

fn bundle_list_update(
    list: &mut BundleList,
    key: &[u8],
    value: Option<&[u8]>,
    err: &mut dyn Write,
) -> Result<()> {
    let Some(rest) = key.strip_prefix(b"bundle.") else { return Err(reject()) };
    let Some(dot) = rest.iter().rposition(|&byte| byte == b'.') else {
        let subkey = lowercase(rest);
        match subkey.as_slice() {
            b"version" => {
                let Some(value) = value else {
                    nonbool(err, key);
                    return Err(reject());
                };
                let Some(version) = config::parse_integer(value) else { return Err(reject()) };
                if version != 1 {
                    return Err(reject());
                }
                list.version = version;
            }
            b"mode" => {
                let Some(value) = value else {
                    nonbool(err, key);
                    return Err(reject());
                };
                match value {
                    b"all" => list.mode = Mode::All,
                    b"any" => list.mode = Mode::Any,
                    _ => return Err(reject()),
                }
            }
            b"heuristic" => {
                let Some(value) = value else {
                    nonbool(err, key);
                    return Err(reject());
                };
                if value == b"creationToken" {
                    list.heuristic = Heuristic::CreationToken;
                } else if value.is_empty() {
                    list.heuristic = Heuristic::None;
                }
            }
            _ => {}
        }
        return Ok(());
    };
    let id = &rest[..dot];
    let subkey = lowercase(&rest[dot + 1..]);
    list.entry(id);
    match subkey.as_slice() {
        b"uri" => {
            let Some(value) = value else {
                nonbool(err, key);
                return Err(reject());
            };
            if list.entry(id).uri.is_some() {
                return Err(reject());
            }
            let Some(base) = list.base_uri.clone() else { return Err(reject()) };
            let resolved = crate::submodule::relative_url(&base, value, None)?;
            list.entry(id).uri = Some(resolved);
        }
        b"creationtoken" => {
            let Some(value) = value else {
                nonbool(err, key);
                return Err(reject());
            };
            match parse_u64(value) {
                Some(token) => list.entry(id).creation_token = token,
                None => warning(
                    err,
                    &message([&"could not parse bundle list key creationToken with value '" as _, &value as _, &"'" as _]),
                ),
            }
        }
        _ => {}
    }
    Ok(())
}

/// Parses one `key=value` packet line of the `bundle-uri` protocol v2 command.
pub fn parse_line(list: &mut BundleList, line: &[u8], err: &mut dyn Write) -> Result<()> {
    if line.is_empty() {
        error_line(err, b"bundle-uri: got an empty line");
        return Err(reject());
    }
    let Some(equals) = line.iter().position(|&byte| byte == b'=') else {
        error_line(err, b"bundle-uri: line is not of the form 'key=value'");
        return Err(reject());
    };
    if equals == 0 || equals + 1 == line.len() {
        error_line(err, b"bundle-uri: line has empty key or value");
        return Err(reject());
    }
    bundle_list_update(list, &line[..equals], Some(&line[equals + 1..]), err)
}

fn parse_config_format(
    ctx: &mut Context,
    uri: &[u8],
    path: &Path,
    list: &mut BundleList,
) -> Result<u8> {
    if list.base_uri.is_none() {
        list.base_uri = Some(strip_file_from_path(uri));
    }
    let (config, complete) = Config::from_file_checked(ctx.environment, path, Scope::Local)?;
    if !complete {
        return Ok(1);
    }
    for entry in config.entries() {
        if bundle_list_update(list, &entry.key, entry.value.as_deref(), ctx.err).is_err() {
            return Ok(1);
        }
    }
    let mut result = 0;
    for bundle in &list.bundles {
        if bundle.uri.is_none() {
            let id: &[u8] = if bundle.id.is_empty() { b"<unknown>" } else { &bundle.id };
            error_line(
                ctx.err,
                &message([&"bundle list at '" as _, &uri as _, &"': bundle '" as _, &id as _, &"' has no uri" as _]),
            );
            result = 1;
        }
    }
    Ok(result)
}

fn find_temp_filename(ctx: &mut Context) -> Option<PathBuf> {
    let objects = super::files::object_directory(ctx.repository);
    let bundles = objects.join("bundles");
    if std::fs::create_dir_all(&bundles).is_err() {
        warning(ctx.err, b"failed to create temporary file");
        return None;
    }
    let mut prefix = bundles.as_os_str().as_bytes().to_vec();
    prefix.extend_from_slice(b"/tmp_uri_");
    match crate::tempfile::create(&prefix) {
        Ok((name, file)) => {
            drop(file);
            let path = PathBuf::from(OsString::from_vec(name));
            let _ = std::fs::remove_file(&path);
            Some(path)
        }
        Err(_) => {
            warning(ctx.err, b"failed to create temporary file");
            None
        }
    }
}

fn download_https_uri_to_file(ctx: &mut Context, file: &Path, uri: &[u8]) -> Result<bool> {
    let file_bytes = file.as_os_str().as_bytes();
    if uri.iter().any(|&byte| byte == b' ' || byte == b'\n') {
        error_line(ctx.err, &message([&"bundle-uri: URI is malformed: '" as _, &file_bytes as _, &"'" as _]));
        return Ok(false);
    }
    if file_bytes.contains(&b'\n') {
        error_line(ctx.err, &message([&"bundle-uri: filename is malformed: '" as _, &file_bytes as _, &"'" as _]));
        return Ok(false);
    }
    let mut child_environment = ctx.environment.clone();
    let mut path = Vec::new();
    if let Some(exec) = child_environment.get("GIT_EXEC_PATH") {
        path.extend_from_slice(exec.as_bytes());
        path.push(b':');
    }
    if let Some(existing) = child_environment.get("PATH") {
        path.extend_from_slice(existing.as_bytes());
    }
    if !path.is_empty() {
        child_environment.set("PATH", OsStr::from_bytes(&path));
    }
    let arguments = vec![OsString::from("git-remote-https"), OsString::from_vec(uri.to_vec())];
    let mut process = ChildProcess::new(&child_environment, arguments);
    process.stdin = Stream::Pipe;
    process.stdout = Stream::Pipe;
    process.stderr = Stream::Null;
    let notices = Notices::default();
    let mut running = match process.start(&notices) {
        Ok(running) => running,
        Err(_) => {
            let _ = notices.write_to(&mut *ctx.err);
            return Ok(false);
        }
    };
    let mut input = running.stdin.take();
    let output = running.stdout.take();
    let mut ok = false;
    let mut held = None;
    if let (Some(stdin), Some(stdout)) = (input.as_mut(), output) {
        let mut reader = BufReader::new(stdout);
        if stdin.write_all(b"capabilities\n").and_then(|()| stdin.flush()).is_ok() {
            let mut found_get = false;
            let mut line = Vec::new();
            loop {
                line.clear();
                let count = reader.read_until(b'\n', &mut line).unwrap_or(0);
                if count == 0 {
                    break;
                }
                while matches!(line.last().copied(), Some(b'\n' | b'\r')) {
                    line.pop();
                }
                if line.is_empty() {
                    break;
                }
                if line == b"get" {
                    found_get = true;
                }
            }
            if found_get {
                let mut command = b"get ".to_vec();
                command.extend_from_slice(uri);
                command.push(b' ');
                command.extend_from_slice(file_bytes);
                command.extend_from_slice(b"\n\n");
                ok = stdin.write_all(&command).and_then(|()| stdin.flush()).is_ok();
            } else {
                error_line(ctx.err, b"insufficient capabilities");
            }
        }
        held = Some(reader);
    }
    drop(input);
    let status = running.finish();
    drop(held);
    let _ = notices.write_to(&mut *ctx.err);
    Ok(ok && status == 0)
}

fn copy_uri_to_file(ctx: &mut Context, file: &Path, uri: &[u8]) -> Result<bool> {
    if uri.starts_with(b"https:") || uri.starts_with(b"http:") {
        return download_https_uri_to_file(ctx, file, uri);
    }
    let source = uri.strip_prefix(b"file://").unwrap_or(uri);
    if source.is_empty() {
        return Ok(false);
    }
    let Ok(mut input) = File::open(Path::new(OsStr::from_bytes(source))) else { return Ok(false) };
    let Ok(mut output) = OpenOptions::new().write(true).create(true).truncate(true).open(file) else {
        return Ok(false);
    };
    Ok(std::io::copy(&mut input, &mut output).is_ok())
}

fn fetch_fsck_objects(repository: &Repository) -> Result<bool> {
    if let Some(entry) = repository.config.get("fetch.fsckobjects") {
        return entry.flag();
    }
    if let Some(entry) = repository.config.get("transfer.fsckobjects") {
        return entry.flag();
    }
    Ok(false)
}

fn unbundle_from_file(ctx: &mut Context, file: &Path) -> Result<bool> {
    let (header, input) = match bundle::read_bundle_header(file) {
        Ok(value) => value,
        Err(Error::Failed { message, .. }) => {
            error_line(ctx.err, &message);
            return Ok(false);
        }
        Err(Error::Fatal(text)) => {
            error_line(ctx.err, &text);
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    let mut flags = VERIFY_BUNDLE_QUIET;
    if fetch_fsck_objects(ctx.repository)? {
        flags |= VERIFY_BUNDLE_FSCK;
    }
    let options = UnbundleOptions { flags, fsck_msg_types: None };
    let mut sink = |_: &[u8]| -> Result<()> { Ok(()) };
    let status = match bundle::unbundle(
        ctx.repository,
        ctx.environment,
        ctx.directory,
        &header,
        input,
        &[],
        &options,
        &mut sink,
        ctx.err,
    ) {
        Ok(status) => status,
        Err(Error::Failed { message, .. }) => {
            error_line(ctx.err, &message);
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    if status != 0 {
        return Ok(false);
    }
    let refs = Refs::open(ctx.repository)?;
    let odb = Odb::open(ctx.repository, ctx.environment, ctx.directory, &refs)?;
    let update_context = UpdateContext { repository: ctx.repository, environment: ctx.environment, odb: &odb };
    for (oid, name) in &header.references {
        let Some(rest) = name.strip_prefix(b"refs/") else { continue };
        let mut bundle_ref = b"refs/bundles/".to_vec();
        bundle_ref.extend_from_slice(rest);
        let old = match refs.read(&bundle_ref)? {
            Some(Target::Oid(old)) => Some(OldValue::Oid(old)),
            _ => None,
        };
        let update = RefUpdate {
            name: bundle_ref,
            new: Some(NewValue::Oid(*oid)),
            old,
            symbolic: SymbolicPolicy::Follow,
            log: LogPolicy::Configured,
            message: b"fetched bundle".to_vec(),
        };
        if let Err(error) = refs.update(vec![update], &update_context) {
            let text = match error {
                Error::Fatal(text) | Error::Unsupported(text) => text,
                Error::Failed { message, .. } => message,
                other => return Err(other),
            };
            error_line(ctx.err, &text);
        }
    }
    Ok(true)
}

fn fetch_bundle_uri_internal(
    ctx: &mut Context,
    bundle: &mut BundleInfo,
    depth: u32,
    list: &mut BundleList,
) -> Result<u8> {
    if depth >= MAX_DEPTH {
        let limit = MAX_DEPTH.to_string();
        warning(
            ctx.err,
            &message([&"exceeded bundle URI recursion limit (" as _, &limit.as_bytes() as _, &")" as _]),
        );
        return Ok(1);
    }
    let Some(uri) = bundle.uri.clone() else {
        let id: &[u8] = if bundle.id.is_empty() { b"<unknown>" } else { &bundle.id };
        error_line(ctx.err, &message([&"bundle '" as _, &id as _, &"' has no uri" as _]));
        return Ok(1);
    };
    if bundle.file.is_none() {
        let Some(path) = find_temp_filename(ctx) else { return Ok(1) };
        ctx.temporary.push(path.clone());
        bundle.file = Some(path);
    }
    let Some(file) = bundle.file.clone() else { return Ok(1) };
    if !copy_uri_to_file(ctx, &file, &uri)? {
        warning(ctx.err, &message([&"failed to download bundle from URI '" as _, &uri as _, &"'" as _]));
        let _ = std::fs::remove_file(&file);
        return Ok(1);
    }
    if !bundle::is_bundle(&file, true) {
        let mut local = BundleList::new();
        let mut result = parse_config_format(ctx, &uri, &file, &mut local)?;
        if result == 0 {
            if local.heuristic == Heuristic::CreationToken {
                result = fetch_bundles_by_token(ctx, &mut local)?;
                list.heuristic = Heuristic::CreationToken;
            } else {
                result = download_bundle_list(ctx, &local, list, depth)?;
            }
        }
        if result != 0 {
            warning(
                ctx.err,
                &message([&"file at URI '" as _, &uri as _, &"' is not a bundle or bundle list" as _]),
            );
            let _ = std::fs::remove_file(&file);
        }
        return Ok(result);
    }
    list.bundles.push(BundleInfo {
        id: bundle.id.clone(),
        uri: None,
        file: Some(file),
        unbundled: false,
        creation_token: 0,
    });
    Ok(0)
}

fn download_bundle_list(
    ctx: &mut Context,
    local: &BundleList,
    global: &mut BundleList,
    depth: u32,
) -> Result<u8> {
    let mode = local.mode;
    let mut count = 0u32;
    for source in &local.bundles {
        if mode == Mode::Any && count > 0 {
            continue;
        }
        let mut bundle = source.clone();
        let result = fetch_bundle_uri_internal(ctx, &mut bundle, depth + 2, global)?;
        if result == 0 {
            count += 1;
        }
    }
    Ok(0)
}

fn fetch_bundles_by_token(ctx: &mut Context, list: &mut BundleList) -> Result<u8> {
    let mut order: Vec<usize> = (0..list.bundles.len()).collect();
    order.sort_by(|&left, &right| {
        list.bundles[right].creation_token.cmp(&list.bundles[left].creation_token)
    });
    if order.is_empty() {
        return Ok(0);
    }
    let mut max_creation_token = 0u64;
    if let Some(entry) = ctx.repository.config.get("fetch.bundlecreationtoken") {
        max_creation_token = entry.value.as_deref().and_then(parse_u64).unwrap_or(0);
        if list.bundles[order[0]].creation_token <= max_creation_token {
            return Ok(0);
        }
    }
    let mut cur: i64 = 0;
    let mut move_direction: i64 = 0;
    let mut new_max_creation_token = 0u64;
    while cur >= 0 && (cur as usize) < order.len() {
        let index = order[cur as usize];
        let token = list.bundles[index].creation_token;
        if token <= max_creation_token {
            break;
        }
        if list.bundles[index].file.is_none() {
            let mut bundle = list.bundles[index].clone();
            let result = fetch_bundle_uri_internal(ctx, &mut bundle, 1, list)?;
            let failure = result != 0;
            list.bundles[index] = bundle;
            if failure {
                list.bundles[index].unbundled = true;
                move_direction = 1;
                cur += move_direction;
                continue;
            }
            if let Some(file) = list.bundles[index].file.clone()
                && !bundle::is_bundle(&file, true)
            {
                let uri = list.bundles[index].uri.clone().unwrap_or_default();
                warning(
                    ctx.err,
                    &message([&"file downloaded from '" as _, &uri as _, &"' is not a bundle" as _]),
                );
                break;
            }
        }
        if list.bundles[index].file.is_some() && !list.bundles[index].unbundled {
            let Some(file) = list.bundles[index].file.clone() else { break };
            if !unbundle_from_file(ctx, &file)? {
                move_direction = 1;
            } else {
                move_direction = -1;
                list.bundles[index].unbundled = true;
                if token > new_max_creation_token {
                    new_max_creation_token = token;
                }
            }
        }
        cur += move_direction;
    }
    if cur < 0 {
        let value = new_max_creation_token.to_string();
        if super::setup::set_config_gently(
            ctx.environment,
            ctx.repository,
            b"fetch.bundlecreationtoken",
            value.as_bytes(),
        )
        .is_err()
        {
            warning(ctx.err, b"failed to store maximum creation token");
        }
    }
    Ok(u8::from(cur >= 0))
}

fn unbundle_all_bundles(ctx: &mut Context, list: &mut BundleList) -> Result<u8> {
    loop {
        let mut progressed = false;
        for bundle in list.bundles.iter_mut() {
            if bundle.file.is_none() || bundle.unbundled {
                continue;
            }
            let Some(file) = bundle.file.clone() else { continue };
            if unbundle_from_file(ctx, &file)? {
                bundle.unbundled = true;
                progressed = true;
                break;
            }
        }
        if !progressed {
            break;
        }
    }
    Ok(0)
}

fn cleanup(ctx: &mut Context) {
    for path in ctx.temporary.drain(..) {
        let _ = std::fs::remove_file(path);
    }
}

/// Fetches and unbundles what `uri` names: a bundle, or a bundle list in config format.
/// Returns nonzero when nothing could be used, after printing the reason.
pub fn fetch_bundle_uri(
    environment: &Environment,
    repository: &Repository,
    directory: &Path,
    uri: &[u8],
    has_heuristic: &mut bool,
    err: &mut dyn Write,
) -> Result<u8> {
    let mut ctx = Context { environment, repository, directory, err, temporary: Vec::new() };
    let outcome = (|| -> Result<u8> {
        let mut list = BundleList::new();
        if uri.is_empty() {
            *has_heuristic = false;
            return Ok(0);
        }
        let mut root = BundleInfo {
            id: Vec::new(),
            uri: Some(uri.to_vec()),
            file: None,
            unbundled: false,
            creation_token: 0,
        };
        let mut result = fetch_bundle_uri_internal(&mut ctx, &mut root, 0, &mut list)?;
        if result == 0 {
            result = unbundle_all_bundles(&mut ctx, &mut list)?;
        }
        *has_heuristic = list.heuristic != Heuristic::None;
        Ok(u8::from(result != 0))
    })();
    cleanup(&mut ctx);
    outcome
}

/// Fetches and unbundles the bundles of a list already advertised by a server.
pub fn fetch_bundle_list(
    environment: &Environment,
    repository: &Repository,
    directory: &Path,
    list: &mut BundleList,
    err: &mut dyn Write,
) -> Result<u8> {
    let mut ctx = Context { environment, repository, directory, err, temporary: Vec::new() };
    let outcome = (|| -> Result<u8> {
        if list.heuristic == Heuristic::CreationToken {
            return fetch_bundles_by_token(&mut ctx, list);
        }
        let mut global = BundleList::new();
        download_bundle_list(&mut ctx, list, &mut global, 0)?;
        let result = if list.heuristic == Heuristic::CreationToken {
            fetch_bundles_by_token(&mut ctx, list)?
        } else {
            unbundle_all_bundles(&mut ctx, &mut global)?
        };
        Ok(result)
    })();
    cleanup(&mut ctx);
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(list: &mut BundleList, line: &[u8]) -> Result<()> {
        let mut err = Vec::new();
        parse_line(list, line, &mut err)
    }

    #[test]
    fn protocol_lines_update_a_list() {
        let mut list = BundleList::new();
        list.base_uri = Some(b"https://example.com/repo.git".to_vec());
        parse(&mut list, b"bundle.version=1").unwrap();
        parse(&mut list, b"bundle.mode=any").unwrap();
        parse(&mut list, b"bundle.heuristic=creationToken").unwrap();
        parse(&mut list, b"bundle.one.uri=bundles/one.bundle").unwrap();
        parse(&mut list, b"bundle.one.creationToken=7").unwrap();
        parse(&mut list, b"bundle.unknown.hint=ignored").unwrap();
        assert_eq!(list.mode, Mode::Any);
        assert_eq!(list.heuristic, Heuristic::CreationToken);
        assert_eq!(list.bundles.len(), 2);
        assert_eq!(
            list.bundles[0].uri.as_deref(),
            Some(&b"https://example.com/repo.git/bundles/one.bundle"[..])
        );
        assert_eq!(list.bundles[0].creation_token, 7);
        assert_eq!(list.bundles[1].id, b"unknown");
        assert_eq!(list.bundles[1].uri, None);
    }

    #[test]
    fn malformed_protocol_lines_are_refused() {
        let mut list = BundleList::new();
        list.base_uri = Some(b"https://example.com/".to_vec());
        assert!(parse(&mut list, b"").is_err());
        assert!(parse(&mut list, b"noequals").is_err());
        assert!(parse(&mut list, b"=value").is_err());
        assert!(parse(&mut list, b"key=").is_err());
        assert!(parse(&mut list, b"bundle.version=2").is_err());
        assert!(parse(&mut list, b"bundle.mode=some").is_err());
        assert!(parse(&mut list, b"bundle.one.uri=a").is_ok());
        assert!(parse(&mut list, b"bundle.one.uri=b").is_err());
        assert!(parse(&mut list, b"bundle.two.uri").is_err());
    }

    #[test]
    fn file_paths_drop_the_last_component() {
        assert_eq!(strip_file_from_path(b"file:///a/b/list"), b"file:///a/b/");
        assert_eq!(strip_file_from_path(b"https://host"), b"https://");
        assert_eq!(strip_file_from_path(b"no-slash"), Vec::<u8>::new());
    }
}
