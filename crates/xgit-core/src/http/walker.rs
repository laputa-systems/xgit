//! Fetching objects over dumb HTTP: walking commits, trees and tags and taking loose objects
//! and packs from the server. Ported from upstream `http-walker.c`, `walker.c` and the dumb
//! half of `remote-curl.c`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Cursor, Read, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::environment::Environment;
use crate::http::client::{Client, Method, Request};
use crate::http::config::Follow;
use crate::index_pack::{self, Checks, Display, Options as IndexOptions, Purpose, Settings as IndexSettings, Source, Thin};
use crate::loose;
use crate::object::ObjectKind;
use crate::odb::{Odb, Tag};
use crate::oid::{HashKind, Oid};
use crate::packidx::{IndexOptions as PackIndexOptions, PackIndex, Version};
use crate::refs::Refs;
use crate::repository::Repository;
use crate::{Error, Result};

struct Walker<'a> {
    environment: &'a Environment,
    config: &'a Config,
    repository: &'a Repository,
    directory: &'a Path,
    client: &'a mut Client,
    base: Vec<u8>,
    hash: HashKind,
    verbose: bool,
    progress: bool,
    odb: Odb,
    grafts: crate::shallow::Grafts,
    complete: HashSet<Oid>,
    alternates: Option<Vec<Vec<u8>>>,
    packs: HashMap<Vec<u8>, Vec<Oid>>,
}

enum Loose {
    Got,
    Missing,
    Failed,
}

fn note(bytes: &[u8]) {
    let _ = std::io::stderr().lock().write_all(bytes);
}

fn error_line(what: &[u8]) {
    note(&[b"error: ".as_slice(), what, b"\n"].concat());
}

fn warning_line(what: &[u8]) {
    note(&[b"warning: ".as_slice(), what, b"\n"].concat());
}

fn error_text(error: &Error) -> Option<&[u8]> {
    match error {
        Error::Fatal(text) => Some(text),
        Error::Failed { message, .. } => Some(message),
        _ => None,
    }
}

fn trim_end_slash(bytes: &[u8]) -> &[u8] {
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == b'/' {
        end -= 1;
    }
    &bytes[..end]
}

/// Upstream `fetch_dumb` after the refs were advertised and the fetch command parsed.
#[allow(clippy::too_many_arguments)]
pub fn fetch(
    environment: &Environment,
    config: &Config,
    repository: &Repository,
    directory: &Path,
    client: &mut Client,
    base: &[u8],
    hash: HashKind,
    verbosity: i32,
    progress: bool,
    targets: &[Oid],
) -> Result<()> {
    let refs = Refs::open(repository)?;
    let local: Vec<Oid> = refs.list(b"refs/")?.into_iter().map(|reference| reference.oid).collect();
    let odb = Odb::open(repository, environment, directory, &refs)?.without_lazy_fetch();
    let grafts = crate::shallow::Grafts::new(repository, environment, directory);
    let mut walker = Walker {
        environment,
        config,
        repository,
        directory,
        client,
        base: base.to_vec(),
        hash,
        verbose: verbosity >= 3,
        progress,
        odb,
        grafts,
        complete: HashSet::new(),
        alternates: None,
        packs: HashMap::new(),
    };
    walker.mark_complete(&local)?;
    walker.walk(targets)
}

impl Walker<'_> {
    /// Upstream `mark_complete` through `lookup_commit_reference_gently`: history behind what
    /// the repository already has is not asked for again.
    fn mark_complete(&mut self, local: &[Oid]) -> Result<()> {
        for oid in local {
            if oid.is_null() {
                continue;
            }
            let mut current = *oid;
            for _ in 0..100 {
                if !self.odb.exists(&current).map_err(Error::from)? {
                    break;
                }
                let Some(object) = self.odb.read_without_lazy_fetch(&current).map_err(Error::from)? else {
                    break;
                };
                match object.kind {
                    ObjectKind::Tag => {
                        let Some(tag) = Tag::parse(&current, &object.data)? else { break };
                        current = tag.target;
                    }
                    ObjectKind::Commit => {
                        self.complete.insert(current);
                        break;
                    }
                    _ => break,
                }
            }
        }
        Ok(())
    }

    /// Upstream `walker_fetch` and `loop`.
    fn walk(&mut self, targets: &[Oid]) -> Result<()> {
        let mut queue: VecDeque<Oid> = targets.iter().copied().collect();
        let mut seen: HashSet<Oid> = HashSet::new();
        let mut current_commit: Option<Oid> = None;
        let mut count: u64 = 0;
        let mut progress = self
            .progress
            .then(|| crate::progress::Progress::start_delayed(self.environment, b"Fetching objects", None))
            .transpose()?;
        while let Some(oid) = queue.pop_front() {
            if !seen.insert(oid) {
                continue;
            }
            if self.complete.contains(&oid) {
                continue;
            }
            let local = self.odb.exists(&oid).map_err(Error::from)?;
            if !local {
                if !self.fetch_object(&oid)? {
                    if let Some(progress) = progress.take() {
                        progress.stop(&mut std::io::stderr());
                    }
                    let mut text = b"Cannot obtain needed object ".to_vec();
                    text.extend_from_slice(oid.to_string().as_bytes());
                    text.push(b'\n');
                    note(&text);
                    if let Some(commit) = current_commit {
                        let mut text = b"while processing commit ".to_vec();
                        text.extend_from_slice(commit.to_string().as_bytes());
                        text.extend_from_slice(b".\n");
                        note(&text);
                    }
                    return Err(Error::Failed { message: b"fetch failed.".to_vec(), status: 128 });
                }
            }
            let Some(object) = self.odb.read_without_lazy_fetch(&oid).map_err(Error::from)? else {
                return Err(Error::fatal(format!("missing object {oid} after fetching it")));
            };
            match object.kind {
                ObjectKind::Commit => {
                    current_commit = Some(oid);
                    if self.verbose {
                        note(format!("walk {oid}\n").as_bytes());
                    }
                    let mut headers = crate::commit_object::Headers::parse(&oid, &object.data)?;
                    self.grafts.apply(&oid, &mut headers)?;
                    queue.push_back(headers.tree);
                    queue.extend(headers.parents);
                }
                ObjectKind::Tree => {
                    for entry in crate::tree::entries(&object.data, self.hash) {
                        let entry = entry?;
                        if entry.mode != crate::tree::Mode::GITLINK {
                            queue.push_back(entry.oid);
                        }
                    }
                }
                ObjectKind::Tag => {
                    let Some(tag) = Tag::parse(&oid, &object.data)? else {
                        return Err(Error::fatal(format!("invalid tag object {oid}")));
                    };
                    queue.push_back(tag.target);
                }
                ObjectKind::Blob => {}
            }
            count += 1;
            if let Some(progress) = &mut progress {
                progress.update(&mut std::io::stderr(), count);
            }
        }
        if let Some(progress) = progress {
            progress.stop(&mut std::io::stderr());
        }
        Ok(())
    }

    fn request_headers(&self, no_cache: bool) -> Vec<Vec<u8>> {
        let mut headers = self.client.settings.extra_headers.clone();
        if let Some(language) = self.client.accept_language.clone() {
            headers.push(language);
        }
        if no_cache {
            headers.push(b"Pragma: no-cache".to_vec());
        }
        headers
    }

    fn request<'a>(&self, url_bytes: &[u8], no_cache: bool) -> Result<Request<'a>> {
        Ok(Request {
            method: Method::Get,
            url: crate::http::parse_url(url_bytes)?,
            headers: self.request_headers(no_cache),
            body: b"",
            initial: false,
            update_base: false,
            all_capabilities: true,
            probe: false,
            service: None,
            verbosity: if self.verbose { 3 } else { 1 },
        })
    }

    fn get_body(&mut self, target: &[u8], no_cache: bool) -> Result<(u16, Vec<u8>)> {
        let request = self.request(target, no_cache)?;
        let mut body = Vec::new();
        let mut sink = |chunk: &[u8]| -> Result<()> {
            body.extend_from_slice(chunk);
            Ok(())
        };
        let response = self.client.execute(&request, &mut sink)?;
        if body.is_empty() && !response.body.is_empty() {
            body = response.body.clone();
        }
        Ok((response.status, body))
    }

    fn get_file(&mut self, target: &[u8], path: &Path) -> Result<u16> {
        let request = self.request(target, false)?;
        let mut file = std::fs::File::create(path)
            .map_err(|error| Error::io("Unable to open local file", path, &error))?;
        let mut sink = |chunk: &[u8]| -> Result<()> {
            file.write_all(chunk).map_err(|error| Error::io("Unable to write local file", path, &error))
        };
        let response = self.client.execute(&request, &mut sink)?;
        Ok(response.status)
    }

    fn object_url(&self, base: &[u8], oid: &Oid) -> Vec<u8> {
        let hex = oid.to_string();
        let bytes = hex.as_bytes();
        let mut url = crate::url::str_end_url_with_slash(base);
        url.extend_from_slice(b"objects/");
        url.extend_from_slice(&bytes[..2]);
        url.push(b'/');
        url.extend_from_slice(&bytes[2..]);
        url
    }

    /// Upstream `fetch`: the loose object first, then the packs, for the base and its alternates.
    fn fetch_object(&mut self, oid: &Oid) -> Result<bool> {
        let base = self.base.clone();
        if matches!(self.fetch_loose(&base, oid)?, Loose::Got) {
            return Ok(true);
        }
        self.ensure_alternates()?;
        let alternates = self.alternates.clone().unwrap_or_default();
        for base in &alternates {
            if matches!(self.fetch_loose(&base.clone(), oid)?, Loose::Got) {
                return Ok(true);
            }
        }
        if self.try_pack(&base, oid)? {
            return Ok(true);
        }
        for base in &alternates {
            if self.try_pack(&base.clone(), oid)? {
                return Ok(true);
            }
        }
        let shown = String::from_utf8_lossy(trim_end_slash(&self.base)).into_owned();
        let mut text = b"Unable to find ".to_vec();
        text.extend_from_slice(oid.to_string().as_bytes());
        text.extend_from_slice(b" under ");
        text.extend_from_slice(shown.as_bytes());
        error_line(&text);
        Ok(false)
    }

    fn fetch_loose(&mut self, base: &[u8], oid: &Oid) -> Result<Loose> {
        if self.odb.exists(oid).map_err(Error::from)? {
            return Ok(Loose::Got);
        }
        let url = self.object_url(base, oid);
        let (status, body) = match self.get_body(&url, false) {
            Ok(found) => found,
            Err(error) => {
                if let Some(text) = error_text(&error) {
                    error_line(text);
                }
                return Ok(Loose::Failed);
            }
        };
        if status == 404 || status == 410 {
            return Ok(Loose::Missing);
        }
        if status != 200 {
            error_line(
                format!(
                    "unable to access '{}': The requested URL returned error: {status}",
                    String::from_utf8_lossy(&url)
                )
                .as_bytes(),
            );
            return Ok(Loose::Failed);
        }
        let mut reader = crate::zlib::Reader::new(Cursor::new(body.as_slice()));
        let mut raw = Vec::new();
        if reader.read_to_end(&mut raw).is_err() || !reader.finished() {
            error_line(format!("File {} ({}) corrupt", oid, String::from_utf8_lossy(&url)).as_bytes());
            return Ok(Loose::Failed);
        }
        let corrupt = || format!("File {} ({}) corrupt", oid, String::from_utf8_lossy(&url));
        let Some(nul) = raw.iter().position(|&byte| byte == 0) else {
            error_line(corrupt().as_bytes());
            return Ok(Loose::Failed);
        };
        let header = &raw[..nul];
        let Some(space) = header.iter().position(|&byte| byte == b' ') else {
            error_line(corrupt().as_bytes());
            return Ok(Loose::Failed);
        };
        let Some(kind) = ObjectKind::from_name(&header[..space]) else {
            error_line(corrupt().as_bytes());
            return Ok(Loose::Failed);
        };
        let digits = &header[space + 1..];
        if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
            error_line(corrupt().as_bytes());
            return Ok(Loose::Failed);
        }
        let mut size: u64 = 0;
        for &digit in digits {
            size = size.saturating_mul(10).saturating_add(u64::from(digit - b'0'));
        }
        let payload = &raw[nul + 1..];
        if size != payload.len() as u64 {
            error_line(corrupt().as_bytes());
            return Ok(Loose::Failed);
        }
        if crate::object::hash_object(self.hash, kind, payload)? != *oid {
            error_line(format!("File {oid} has bad hash").as_bytes());
            return Ok(Loose::Failed);
        }
        let writer = loose::Writer::open(&self.odb, self.config, self.environment)?;
        let oid_for_error = *oid;
        writer.write(kind, payload, || Error::fatal(format!("unable to write sha1 filename {oid_for_error}")))?;
        if self.verbose {
            note(format!("got {oid}\n").as_bytes());
        }
        Ok(Loose::Got)
    }

    /// Upstream `fetch_alternates`: `objects/info/http-alternates`, then the plain alternates
    /// file when the server has no HTTP list.
    fn ensure_alternates(&mut self) -> Result<()> {
        if self.alternates.is_some() {
            return Ok(());
        }
        let primary = crate::url::str_end_url_with_slash(&self.base);
        let http_url = [primary.as_slice(), b"objects/info/http-alternates"].concat();
        let (status, body) = self.get_body(&http_url, false)?;
        let (http_specific, status, body) = if status == 200 && !body.is_empty() {
            (true, status, body)
        } else {
            let plain_url = [primary.as_slice(), b"objects/info/alternates"].concat();
            let (status, body) = self.get_body(&plain_url, false)?;
            (false, status, body)
        };
        let mut alternates = Vec::new();
        if status == 200 && !body.is_empty() {
            for line in body.split(|&byte| byte == b'\n') {
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                if line.is_empty() {
                    continue;
                }
                let Some(mut target) = resolve_alternate(&self.base, line, http_specific) else { continue };
                if !target.ends_with(b"objects") {
                    warning_line(
                        &[b"ignoring alternate that does not end in 'objects': ".as_slice(), &target].concat(),
                    );
                    continue;
                }
                target.truncate(target.len() - b"objects".len());
                if !self.alternate_allowed(&target) {
                    continue;
                }
                warning_line(&[b"adding alternate object store: ".as_slice(), &target].concat());
                let target = crate::url::str_end_url_with_slash(&target);
                if !alternates.iter().any(|existing| existing == &target) {
                    alternates.push(target);
                }
            }
        }
        self.alternates = Some(alternates);
        Ok(())
    }

    fn alternate_allowed(&self, target: &[u8]) -> bool {
        if self.client.settings.follow != Follow::Always {
            warning_line(&[b"alternate disabled by http.followRedirects: ".as_slice(), target].concat());
            return false;
        }
        let Some(sep) = target.windows(3).position(|window| window == b"://") else {
            warning_line(&[b"ignoring alternate with unknown protocol: ".as_slice(), target].concat());
            return false;
        };
        let scheme = &target[..sep];
        let known = [b"http".as_slice(), b"https", b"ftp", b"ftps"].contains(&scheme);
        if !known {
            warning_line(&[b"ignoring alternate with unknown protocol: ".as_slice(), target].concat());
            return false;
        }
        let kind = String::from_utf8_lossy(scheme).into_owned();
        if !crate::connect::transport_allowed(self.environment, self.config, &kind).unwrap_or(false) {
            warning_line(&[b"ignoring alternate with restricted protocol: ".as_slice(), target].concat());
            return false;
        }
        true
    }

    /// Upstream `http_fetch_pack`: the pack whose index names the object, indexed into the
    /// local object database.
    fn try_pack(&mut self, base: &[u8], oid: &Oid) -> Result<bool> {
        if !self.packs.contains_key(base) {
            let mut found = Vec::new();
            let url = [crate::url::str_end_url_with_slash(base), b"objects/info/packs".to_vec()].concat();
            let (status, body) = self.get_body(&url, true)?;
            if status == 200 {
                let hex_len = self.hash.hex_len();
                for line in body.split(|&byte| byte == b'\n') {
                    let Some(rest) = line.strip_prefix(b"P pack-") else { continue };
                    let Some(hex) = rest.strip_suffix(b".pack") else { continue };
                    if hex.len() != hex_len {
                        continue;
                    }
                    if let Some(pack) = Oid::from_hex(self.hash, hex) {
                        found.push(pack);
                    }
                }
            }
            self.packs.insert(base.to_vec(), found);
        }
        let packs = self.packs.get(base).cloned().unwrap_or_default();
        for pack in packs {
            let base_url = crate::url::str_end_url_with_slash(base);
            let pack_hex = pack.to_string();
            let mut idx_url = base_url.clone();
            idx_url.extend_from_slice(b"objects/pack/pack-");
            idx_url.extend_from_slice(pack_hex.as_bytes());
            idx_url.extend_from_slice(b".idx");
            let objects_dir = self.odb.directory().0.to_path_buf();
            let (idx_name, idx_file) = self.temporary(&objects_dir)?;
            drop(idx_file);
            let status = match self.get_file(&idx_url, Path::new(std::ffi::OsStr::from_bytes(&idx_name))) {
                Ok(status) => status,
                Err(error) => {
                    let _ = std::fs::remove_file(PathBuf::from(std::ffi::OsStr::from_bytes(&idx_name)));
                    return Err(error);
                }
            };
            let idx_path = PathBuf::from(std::ffi::OsStr::from_bytes(&idx_name));
            if status != 200 {
                let _ = std::fs::remove_file(&idx_path);
                error_line(format!("Unable to get pack index {}", String::from_utf8_lossy(&idx_url)).as_bytes());
                continue;
            }
            let index = PackIndex::open(&idx_path, self.hash);
            let contains = match &index {
                Ok(index) => index.find(oid).is_some(),
                Err(error) => {
                    if let Some(text) = error_text(error) {
                        error_line(text);
                    }
                    false
                }
            };
            drop(index);
            let _ = std::fs::remove_file(&idx_path);
            if !contains {
                continue;
            }
            let mut pack_url = base_url;
            pack_url.extend_from_slice(b"objects/pack/pack-");
            pack_url.extend_from_slice(pack_hex.as_bytes());
            pack_url.extend_from_slice(b".pack");
            let (pack_name, pack_file) = self.temporary(&objects_dir)?;
            drop(pack_file);
            let pack_path = PathBuf::from(std::ffi::OsStr::from_bytes(&pack_name));
            if self.verbose {
                note(format!("Getting pack {pack}\n which contains {oid}\n").as_bytes());
            }
            let status = match self.get_file(&pack_url, &pack_path) {
                Ok(status) => status,
                Err(error) => {
                    let _ = std::fs::remove_file(&pack_path);
                    return Err(error);
                }
            };
            if status != 200 {
                let _ = std::fs::remove_file(&pack_path);
                error_line(format!("Unable to get pack file {}", String::from_utf8_lossy(&pack_url)).as_bytes());
                continue;
            }
            let installed = self.install_pack(&pack_path);
            let _ = std::fs::remove_file(&pack_path);
            if installed? {
                self.odb.look_for_new_packs().map_err(Error::from)?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn temporary(&self, objects_dir: &Path) -> Result<(Vec<u8>, std::fs::File)> {
        let prefix = [objects_dir.as_os_str().as_bytes(), b"/tmp_pack_"].concat();
        crate::tempfile::create(&prefix)
            .map_err(|error| Error::fatal(format!("unable to create temporary file: {}", crate::error::errno_text(&error))))
    }

    /// Upstream `finish_http_pack_request`, indexing the downloaded pack in process.
    fn install_pack(&mut self, path: &Path) -> Result<bool> {
        let input = std::fs::File::open(path).map_err(|error| Error::io("cannot open", path, &error))?;
        let mut version = Version::Two;
        for entry in self.config.get_all("pack.indexversion") {
            let number = entry.integer()?;
            version = match number {
                0 | 1 => Version::One,
                2 => Version::Two,
                other => return Err(Error::fatal(format!("bad pack.indexVersion={other}"))),
            };
        }
        let reverse_index = if self.environment.flag("GIT_TEST_NO_WRITE_REV_INDEX", false)? {
            false
        } else {
            self.config.flag("pack.writereverseindex")?.unwrap_or(true)
        };
        let options = IndexOptions {
            source: Source::Stream { input, name: None, thin: Thin::Refuse },
            index: None,
            purpose: Purpose::Write,
            hash: self.hash,
            format: PackIndexOptions { version, ..PackIndexOptions::default() },
            reverse_index,
            checks: Checks::default(),
            keep: None,
            promisor: None,
            start: Vec::new(),
            max_input_size: None,
            display: Display::default(),
        };
        let settings = IndexSettings::from_config(self.config)?;
        let mut discard = |_bytes: &[u8]| -> Result<()> { Ok(()) };
        let mut stderr = std::io::stderr().lock();
        let status = index_pack::run(
            &options,
            &settings,
            Some(self.repository),
            self.environment,
            self.directory,
            &mut discard,
            &mut stderr,
        )?;
        Ok(status == 0)
    }
}

/// Upstream `process_alternates_response`: turns one line of an alternates file into the
/// repository base before `objects`.
fn resolve_alternate(base: &[u8], line: &[u8], http_specific: bool) -> Option<Vec<u8>> {
    let trimmed = trim_end_slash(base);
    if let Some(rest) = line.strip_prefix(b"/") {
        let sep = trimmed.windows(3).position(|window| window == b"://")?;
        let authority = &trimmed[sep + 3..];
        let slash = authority.iter().position(|&byte| byte == b'/').unwrap_or(authority.len());
        let mut target = trimmed[..sep + 3 + slash].to_vec();
        target.push(b'/');
        target.extend_from_slice(rest);
        return Some(target);
    }
    if let Some(mut rest) = line.strip_prefix(b"../") {
        let mut server_len = trimmed.len();
        while let Some(next) = rest.strip_prefix(b"../") {
            rest = next;
            while server_len > 0 && trimmed[server_len - 1] != b'/' {
                server_len -= 1;
            }
            if server_len > 0 {
                server_len -= 1;
            }
        }
        let sep = trimmed.windows(3).position(|window| window == b"://")?;
        if server_len <= sep + 3 {
            return None;
        }
        let mut target = trimmed[..server_len].to_vec();
        target.push(b'/');
        target.extend_from_slice(rest);
        return Some(target);
    }
    if http_specific && line.contains(&b':') && line.contains(&b'/') {
        return Some(line.to_vec());
    }
    None
}
