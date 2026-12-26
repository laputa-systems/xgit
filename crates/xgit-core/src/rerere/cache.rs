//! `MERGE_RR`, `rr-cache` directories and their lock, ported from upstream `rerere.c`.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::lockfile::{Lock, LockOptions};
use crate::oid::{HashKind, Oid};
use crate::repository::Repository;
use crate::rerere::conflict::is_space;
use crate::rerere::report;
use crate::{Error, Result};

pub(crate) const RR_HAS_POSTIMAGE: u8 = 1;
pub(crate) const RR_HAS_PREIMAGE: u8 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RerereId {
    pub hex: Vec<u8>,
    pub variant: i32,
}

pub(crate) struct RerereDir {
    pub status: Vec<u8>,
}

pub(crate) struct RerereDirs {
    pub root: PathBuf,
    pub hash: HashKind,
    pub dirs: BTreeMap<Vec<u8>, RerereDir>,
}

pub(crate) struct Cache {
    pub dirs: RerereDirs,
    pub merge_rr: PathBuf,
    pub autoupdate: bool,
    lock: Option<Lock>,
}

fn variant_text(variant: i32) -> String {
    format!(".{variant}")
}

/// `strtol(text, &end, 10)`: `(value, bytes consumed, overflow)`. Without digits, nothing is
/// consumed even when blanks or a sign were skipped.
pub(crate) fn strtol_decimal(text: &[u8]) -> (i64, usize, bool) {
    let mut at = 0usize;
    while at < text.len() && is_space(text[at]) {
        at += 1;
    }
    let negative = text.get(at) == Some(&b'-');
    if matches!(text.get(at), Some(b'+' | b'-')) {
        at += 1;
    }
    let start = at;
    let mut value = 0i64;
    let mut overflow = false;
    while at < text.len() && text[at].is_ascii_digit() {
        let digit = i64::from(text[at] - b'0');
        match value.checked_mul(10).and_then(|v| {
            if negative { v.checked_sub(digit) } else { v.checked_add(digit) }
        }) {
            Some(next) => value = next,
            None => overflow = true,
        }
        at += 1;
    }
    if at == start {
        return (0, 0, false);
    }
    (value, at, overflow)
}

/// `is_rr_file`: `postimage`, `postimage.N`, and whether its variant number.
fn is_rr_file(name: &[u8], file: &[u8]) -> Option<i32> {
    if name == file {
        return Some(0);
    }
    let rest = name.strip_prefix(file)?;
    if rest.first() != Some(&b'.') {
        return None;
    }
    let suffix = &rest[1..];
    let (value, consumed, overflow) = strtol_decimal(suffix);
    if overflow || consumed != suffix.len() {
        return None;
    }
    i32::try_from(value).ok()
}

fn scan_dir(root: &Path, hex: &[u8]) -> Vec<u8> {
    let mut status = Vec::new();
    let Ok(entries) = fs::read_dir(root.join(OsStr::from_bytes(hex))) else { return status };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.as_bytes();
        for (file, bit) in [(b"postimage" as &[u8], RR_HAS_POSTIMAGE), (b"preimage", RR_HAS_PREIMAGE)] {
            let Some(variant) = is_rr_file(name, file) else { continue };
            if variant < 0 {
                continue;
            }
            let needed = variant as usize + 1;
            if status.len() < needed {
                status.resize(needed, 0);
            }
            status[variant as usize] |= bit;
        }
    }
    status
}

impl RerereDirs {
    pub fn new(root: PathBuf, hash: HashKind) -> Self {
        Self { root, hash, dirs: BTreeMap::new() }
    }

    pub fn ensure(&mut self, hex: &[u8]) -> &mut RerereDir {
        let root = &self.root;
        self.dirs
            .entry(hex.to_vec())
            .or_insert_with(|| RerereDir { status: scan_dir(root, hex) })
    }

    pub fn fit(&mut self, hex: &[u8], variant: i32) {
        if variant < 0 {
            return;
        }
        let dir = self.ensure(hex);
        let needed = variant as usize + 1;
        if dir.status.len() < needed {
            dir.status.resize(needed, 0);
        }
    }

    pub fn path(&self, id: &RerereId, file: Option<&[u8]>) -> PathBuf {
        let mut directory = self.root.join(OsStr::from_bytes(&id.hex));
        let Some(file) = file else { return directory };
        let mut name = file.to_vec();
        if id.variant > 0 {
            name.extend_from_slice(variant_text(id.variant).as_bytes());
        }
        directory.push(OsStr::from_bytes(&name));
        directory
    }

    pub fn is_cache_dirname(&self, name: &[u8]) -> bool {
        name.len() == self.hash.hex_len() && Oid::from_hex(self.hash, name).is_some()
    }
}

impl Cache {
    pub fn setup(
        repository: &Repository,
        autoupdate_flag: Option<bool>,
        readonly: bool,
        nowait: bool,
    ) -> Result<Option<Self>> {
        let root = repository.common_dir.join("rr-cache");
        let configured = match repository.config.get("rerere.enabled") {
            Some(entry) => Some(entry.flag()?),
            None => None,
        };
        match configured {
            Some(false) => return Ok(None),
            Some(true) => {
                if !root.is_dir() && fs::create_dir_all(&root).is_err() {
                    let parts = [b"could not create directory '".as_slice(), root.as_os_str().as_bytes(), b"'"];
                    return Err(Error::Fatal(parts.concat()));
                }
            }
            None => {
                if !root.is_dir() {
                    return Ok(None);
                }
            }
        }
        let mut autoupdate = repository.config.flag("rerere.autoupdate")?.unwrap_or(false);
        if let Some(flag) = autoupdate_flag {
            autoupdate = flag;
        }
        let lock_timeout = repository
            .config
            .get("rerere.locktimeout")
            .map(|entry| entry.small_integer())
            .transpose()?
            .unwrap_or(1000);
        if readonly && nowait {
            return Err(Error::fatal("BUG: RERERE_NOWAIT does not apply with RERERE_READONLY"));
        }
        let merge_rr = repository.git_dir.join("MERGE_RR");
        let lock = if readonly {
            None
        } else {
            let timeout = if nowait {
                Duration::ZERO
            } else {
                Duration::from_millis(lock_timeout.max(0) as u64)
            };
            let options = LockOptions { timeout: Some(timeout), ..LockOptions::default() };
            if nowait {
                match Lock::try_acquire(&merge_rr, options) {
                    Ok(lock) => Some(lock),
                    Err(_) => return Ok(None),
                }
            } else {
                Some(Lock::acquire(&merge_rr, options)?)
            }
        };
        Ok(Some(Self {
            dirs: RerereDirs::new(root, repository.format.hash),
            merge_rr,
            autoupdate,
            lock,
        }))
    }

    pub fn path(&self, id: &RerereId, file: Option<&[u8]>) -> PathBuf {
        self.dirs.path(id, file)
    }

    pub fn has_resolution(&self, id: &RerereId) -> bool {
        if id.variant < 0 {
            return false;
        }
        let Some(dir) = self.dirs.dirs.get(&id.hex) else { return false };
        let both = RR_HAS_POSTIMAGE | RR_HAS_PREIMAGE;
        dir.status.get(id.variant as usize).copied().unwrap_or(0) == both
    }

    pub fn assign_variant(&mut self, id: &mut RerereId) {
        let variant = if id.variant >= 0 {
            id.variant
        } else {
            let status = &self.dirs.ensure(&id.hex).status;
            let free = status.iter().position(|&bits| bits == 0);
            free.unwrap_or(status.len()) as i32
        };
        self.dirs.fit(&id.hex, variant);
        id.variant = variant;
    }

    pub fn remove_variant(&mut self, id: &RerereId, err: &mut dyn Write) {
        for file in [b"postimage" as &[u8], b"preimage"] {
            let path = self.path(id, Some(file));
            let display = path.as_os_str().as_bytes().to_vec();
            report::unlink_or_warn(&path, &display, err);
        }
        if id.variant >= 0
            && let Some(dir) = self.dirs.dirs.get_mut(&id.hex)
            && let Some(slot) = dir.status.get_mut(id.variant as usize)
        {
            *slot = 0;
        }
    }

    pub fn unlink_rr_item(&mut self, id: &RerereId, err: &mut dyn Write) {
        let path = self.path(id, Some(b"thisimage"));
        let display = path.as_os_str().as_bytes().to_vec();
        report::unlink_or_warn(&path, &display, err);
        self.remove_variant(id, err);
        if id.variant >= 0
            && let Some(dir) = self.dirs.dirs.get_mut(&id.hex)
            && let Some(slot) = dir.status.get_mut(id.variant as usize)
        {
            *slot = 0;
        }
    }

    pub fn new_id(&mut self, oid: &Oid) -> RerereId {
        let hex = oid.to_string().into_bytes();
        self.dirs.ensure(&hex);
        RerereId { hex, variant: -1 }
    }

    pub fn read_rr(&mut self, err: &mut dyn Write) -> Result<BTreeMap<Vec<u8>, RerereId>> {
        let mut rr = BTreeMap::new();
        let data = match fs::read(&self.merge_rr) {
            Ok(data) => data,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(rr),
            Err(error) => {
                let display = self.merge_rr.as_os_str().as_bytes().to_vec();
                report::warning_errno(err, &[b"unable to access '", &display, b"'"], &error);
                return Ok(rr);
            }
        };
        let hex_len = self.dirs.hash.hex_len();
        let mut at = 0usize;
        while at < data.len() {
            let end = data[at..].iter().position(|&byte| byte == 0).map_or(data.len(), |off| at + off + 1);
            let record = &data[at..end];
            at = end;
            if record.len() < hex_len + 2 || Oid::from_hex(self.dirs.hash, &record[..hex_len]).is_none() {
                return Err(Error::fatal("corrupt MERGE_RR"));
            }
            let body = if record.last() == Some(&0) { &record[..record.len() - 1] } else { record };
            let (variant, path_start) = if body.get(hex_len) == Some(&b'.') {
                let (value, consumed, overflow) = strtol_decimal(&body[hex_len + 1..]);
                if overflow {
                    return Err(Error::fatal("corrupt MERGE_RR"));
                }
                let after = hex_len + 1 + consumed;
                if body.get(after) != Some(&b'\t') {
                    return Err(Error::fatal("corrupt MERGE_RR"));
                }
                (value as i32, after + 1)
            } else {
                if body.get(hex_len) != Some(&b'\t') {
                    return Err(Error::fatal("corrupt MERGE_RR"));
                }
                (0, hex_len + 1)
            };
            if path_start > body.len() {
                return Err(Error::fatal("corrupt MERGE_RR"));
            }
            let hex = body[..hex_len].to_vec();
            let path = body[path_start..].to_vec();
            self.dirs.ensure(&hex);
            self.dirs.fit(&hex, variant);
            rr.insert(path, RerereId { hex, variant });
        }
        Ok(rr)
    }

    pub fn write_rr(&mut self, rr: &BTreeMap<Vec<u8>, Option<RerereId>>) -> Result<()> {
        let mut out = Vec::new();
        for (path, id) in rr {
            let Some(id) = id else { continue };
            if id.variant < 0 {
                return Err(Error::fatal("corrupt MERGE_RR"));
            }
            out.extend_from_slice(&id.hex);
            if id.variant > 0 {
                out.extend_from_slice(format!(".{}", id.variant).as_bytes());
            }
            out.push(b'\t');
            out.extend_from_slice(path);
            out.push(0);
        }
        let Some(mut lock) = self.lock.take() else {
            return Err(Error::fatal("unable to write rerere record"));
        };
        if lock.write_all(&out).is_err() {
            return Err(Error::fatal("unable to write rerere record"));
        }
        lock.commit().map_err(|_| Error::fatal("unable to write rerere record"))?;
        Ok(())
    }
}
