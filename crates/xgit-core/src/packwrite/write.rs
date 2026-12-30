//! Writing the pack file, its index and the notes beside it.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::durability::{Component, Durability};
use crate::interrupt;
use crate::object::ObjectKind;
use crate::odb::ReadError;
use crate::oid::{HashKind, Oid};
use crate::pack::{self, HashFile, Trailer};
use crate::packidx::{Contents, Packed};
use crate::permissions::Sharing;
use crate::progress::Progress as Meter;
use crate::tempfile::random_suffix;
use crate::zlib;
use crate::{Error, Result};

use super::entry::Entry;
use super::{BitmapWrite, PackWrite, index_options};

pub(super) struct Outcome {
    pub written: usize,
    pub deltas: usize,
    pub bytes: usize,
    pub pack_reused: u32,
    pub packs_reused: u32,
}

#[derive(Clone, Copy, Default)]
struct OffsetState {
    current: Option<u64>,
    previous: bool,
}

struct PackWritten {
    oid: Oid,
    offset: u64,
    crc32: u32,
    mtime: u32,
}

pub(super) fn write_pack(
    packer: &mut PackWrite<'_>,
    out: super::Output<'_>,
    stderr: &mut dyn Write,
) -> Result<Outcome> {
    let reuse = packer.reuse.take();
    let options = packer.options;
    if packer.options.non_empty && packer.entries.nr_result == 0 && reuse.is_none() {
        return Ok(Outcome { written: 0, deltas: 0, bytes: 0, pack_reused: 0, packs_reused: 0 });
    }
    super::delta_search::prepare(packer, &mut *stderr)?;
    let order = compute_write_order(packer)?;
    let total = packer.entries.nr_result;
    let reuse_total = reuse.as_ref().map_or(0, |plan| plan.objects as usize);
    let mut writing = match options.progress {
        super::Progress::None => None,
        super::Progress::Normal if options.stdout => None,
        _ => Some(Meter::start(packer.environment, "Writing objects", Some((total + reuse_total) as u64))),
    };
    let mut progressed = 0u64;
    let mut states: Vec<OffsetState> = vec![OffsetState::default(); packer.entries.entries.len()];
    let mut outcome = Outcome {
        written: 0,
        deltas: 0,
        bytes: 0,
        pack_reused: reuse.as_ref().map_or(0, |plan| plan.objects),
        packs_reused: reuse.as_ref().map_or(0, |plan| plan.packs_used),
    };
    let mut next = 0usize;
    let mut last_mtime: Option<SystemTime> = None;
    let mut remaining = total;
    let mut first_pack = true;
    loop {
        let entry_count = packer.entries.entries.len();
        let hash = packer.hash;
        let reused_this = if first_pack {
            reuse.as_ref().map_or(0, |plan| plan.objects as usize)
        } else {
            0
        };
        let (mut buf, written, deltas) = {
            let mut writer = PackWriter {
                packer,
                states: &mut states,
                buf: Vec::new(),
                written: Vec::new(),
                deltas: 0,
                recursing: vec![false; entry_count],
            };
            writer.buf.extend_from_slice(b"PACK");
            writer.buf.extend_from_slice(&2u32.to_be_bytes());
            writer.buf.extend_from_slice(&0u32.to_be_bytes());
            if first_pack && let Some(plan) = &reuse {
                plan.append_to(&mut writer.buf, options, hash)?;
                if reused_this > 0 {
                    progressed += reused_this as u64;
                    if let Some(meter) = writing.as_mut() {
                        meter.update(stderr, progressed);
                    }
                }
            }
            while next < order.len() {
                let at = order[next];
                if writer.packer.entries.entries[at].preferred_base {
                    next += 1;
                    continue;
                }
                match writer.write_one(at)? {
                    Status::Break => break,
                    Status::Skip => next += 1,
                    Status::Written => {
                        next += 1;
                        progressed += 1;
                        if let Some(meter) = writing.as_mut() {
                            meter.update(stderr, progressed);
                        }
                    }
                }
            }
            let written_count = writer.written.len();
            let header_count = written_count + reused_this;
            writer.buf[8..12].copy_from_slice(&(header_count as u32).to_be_bytes());
            (writer.buf, writer.written, writer.deltas)
        };
        first_pack = false;
        let written_count = written.len();
        if packer.write_bitmap_index != BitmapWrite::No && written_count != remaining {
            if packer.write_bitmap_index != BitmapWrite::Quiet {
                packer.warn("disabling bitmap writing, packs are split due to pack.packSizeLimit");
            }
            packer.write_bitmap_index = BitmapWrite::No;
        }
        let mut hasher = hash.hasher();
        hasher.update(&buf);
        let checksum = hasher
            .finish()
            .map_err(|_| Error::fatal("SHA-1 appears to be part of a collision attack"))?;
        buf.extend_from_slice(checksum.as_raw());
        let bytes = buf.len();
        outcome.bytes += bytes;
        if let Some(meter) = writing.as_mut() {
            meter.received(outcome.bytes as u64);
        }
        outcome.written += written_count + reused_this;
        outcome.deltas += deltas;
        if packer.options.stdout {
            out(&buf)?;
        } else {
            last_mtime = Some(publish_pack(
                packer,
                &buf,
                &checksum,
                &written,
                last_mtime,
                out,
            )?);
        }
        for item in &written {
            if let Some(at) = packer.entries.find(&item.oid) {
                states[at].current = None;
                states[at].previous = true;
            }
        }
        remaining = remaining.saturating_sub(written_count);
        if remaining == 0 || written_count == 0 || packer.options.stdout {
            break;
        }
    }
    if let Some(meter) = writing {
        meter.stop(stderr);
    }
    Ok(outcome)
}

struct PackWriter<'s, 'p, 'a> {
    packer: &'p mut PackWrite<'a>,
    states: &'s mut Vec<OffsetState>,
    buf: Vec<u8>,
    written: Vec<PackWritten>,
    deltas: usize,
    recursing: Vec<bool>,
}

enum Status {
    Skip,
    Break,
    Written,
}

impl PackWriter<'_, '_, '_> {
    fn write_one(&mut self, at: usize) -> Result<Status> {
        if self.packer.entries.entries[at].preferred_base {
            return Ok(Status::Skip);
        }
        if self.states[at].current.is_some() || self.states[at].previous {
            return Ok(Status::Skip);
        }
        if self.recursing[at] {
            let oid = self.packer.entries.entries[at].oid;
            self.packer.warn(format!("recursive delta detected for object {oid}"));
            let entry = &mut self.packer.entries.entries[at];
            entry.delta_base = None;
            entry.delta_data = None;
            entry.delta_size = None;
            return Ok(Status::Skip);
        }
        self.recursing[at] = true;
        let delta_base = self.packer.entries.entries[at].delta_base;
        if let Some(base) = delta_base
            && !self.packer.entries.entries[base].preferred_base
            && self.states[base].current.is_none()
            && !self.states[base].previous
        {
            let status = self.write_one(base)?;
            match status {
                Status::Break => {
                    self.recursing[at] = false;
                    return Ok(Status::Break);
                }
                Status::Skip | Status::Written => {}
            }
        }
        self.recursing[at] = false;

        let entry = &self.packer.entries.entries[at];
        let oid = entry.oid;
        let kind = entry.kind;
        let delta_base = entry.delta_base;
        let delta_ext = entry.delta_ext;
        let delta_data = entry.delta_data.clone();
        let mtime = entry.cruft_mtime;
        let usable = if delta_ext.is_some() {
            true
        } else if let Some(base) = delta_base {
            if self.packer.options.pack_size_limit == 0 {
                true
            } else if self.states[base].previous {
                false
            } else {
                self.states[base].current.is_some()
            }
        } else {
            false
        };
        let mut entry_bytes = Vec::new();
        let mut used_delta = false;
        if usable {
            let base = delta_base.unwrap_or(at);
            let delta = delta_data
                .ok_or_else(|| Error::fatal("missing delta data for a packed object"))?;
            let base_oid = match delta_ext {
                Some(oid) => oid,
                None => self.packer.entries.entries[base].oid,
            };
            let base_offset = if delta_ext.is_some() { None } else { self.states[base].current };
            let ofs = base_offset.is_some()
                && self.packer.options.allow_ofs_delta;
            let code = if ofs { 6u8 } else { 7u8 };
            entry_bytes.extend_from_slice(&encode_header(code, delta.len() as u64));
            if let Some(base_offset) = base_offset.filter(|_| ofs) {
                let distance = self.buf.len() as u64 - base_offset;
                entry_bytes.extend_from_slice(&encode_offset(distance));
            } else {
                entry_bytes.extend_from_slice(base_oid.as_raw());
            }
            let compressed = compress(&delta, self.packer.options.compression)?;
            entry_bytes.extend_from_slice(&compressed);
            used_delta = true;
        } else {
            let object = match self.packer.odb.read(&oid) {
                Ok(Some(object)) => object,
                Ok(None) => return Err(Error::fatal(format!("unable to read {oid}"))),
                Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                Err(ReadError::Failed(error)) => return Err(error),
            };
            let kind = kind.unwrap_or(object.kind);
            let code = match kind {
                ObjectKind::Commit => 1u8,
                ObjectKind::Tree => 2u8,
                ObjectKind::Blob => 3u8,
                ObjectKind::Tag => 4u8,
            };
            entry_bytes.extend_from_slice(&encode_header(code, object.data.len() as u64));
            let compressed = compress(&object.data, self.packer.options.compression)?;
            entry_bytes.extend_from_slice(&compressed);
        }
        if self.packer.options.pack_size_limit != 0 && !self.written.is_empty() {
            let limit = self.packer.options.pack_size_limit.saturating_sub(self.buf.len() as u64);
            if entry_bytes.len() as u64 + self.packer.hash.raw_len() as u64 >= limit {
                return Ok(Status::Break);
            }
        }
        let offset = self.buf.len() as u64;
        let crc32 = pack::crc32(0, &entry_bytes);
        self.buf.extend_from_slice(&entry_bytes);
        self.states[at].current = Some(offset);
        self.written.push(PackWritten { oid, offset, crc32, mtime });
        if used_delta {
            self.deltas += 1;
        }
        Ok(Status::Written)
    }
}

fn compress(data: &[u8], level: i32) -> Result<Vec<u8>> {
    let mut writer = zlib::Writer::new(Vec::new(), level);
    writer
        .write_all(data)
        .map_err(|error| Error::fatal(format!("deflate failed: {error}")))?;
    writer.finish().map_err(|error| Error::fatal(format!("deflate failed: {error}")))
}

pub(super) fn encode_header(code: u8, size: u64) -> Vec<u8> {
    let mut header = Vec::new();
    let mut byte = code << 4 | (size & 15) as u8;
    let mut rest = size >> 4;
    while rest > 0 {
        header.push(byte | 0x80);
        byte = (rest & 0x7f) as u8;
        rest >>= 7;
    }
    header.push(byte);
    header
}

pub(super) fn encode_offset(mut ofs: u64) -> Vec<u8> {
    let mut out = vec![(ofs & 127) as u8];
    loop {
        ofs >>= 7;
        if ofs == 0 {
            break;
        }
        ofs -= 1;
        out.push((128 | (ofs & 127)) as u8);
    }
    out.reverse();
    out
}

fn compute_write_order(packer: &PackWrite<'_>) -> Result<Vec<usize>> {
    let entries = &packer.entries.entries;
    let count = entries.len();
    let mut tagged = vec![false; count];
    if let Ok(refs) = packer.refs.list_all(b"refs/tags/") {
        for reference in refs {
            let Ok(reference) = reference else { continue };
            if let Some(at) = packer.entries.find(&reference.oid) {
                tagged[at] = true;
            }
            if let Ok(Some(peeled)) = packer.refs.peel(&reference, packer.odb)
                && let Some(at) = packer.entries.find(&peeled)
            {
                tagged[at] = true;
            }
        }
    }
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); count];
    for (at, entry) in entries.iter().enumerate() {
        if let Some(base) = entry.delta_base
            && base < count
        {
            children[base].push(at);
        }
    }
    let layers = packer.pack_layers();
    let max_layers = if layers.is_some() { 2 } else { 1 };
    let mut order = Vec::with_capacity(count);
    let mut filled = vec![false; count];
    let layer_matches = |at: usize, write_layer: usize| -> bool {
        layers.as_ref().is_none_or(|layers| usize::from(layers.get(at).copied().unwrap_or(1)) == write_layer)
    };
    fn add(
        at: usize,
        order: &mut Vec<usize>,
        filled: &mut [bool],
        entries: &[Entry],
        write_layer: usize,
        layer_matches: &impl Fn(usize, usize) -> bool,
    ) {
        if entries[at].preferred_base || filled[at] || !layer_matches(at, write_layer) {
            return;
        }
        filled[at] = true;
        order.push(at);
    }
    fn family(
        at: usize,
        order: &mut Vec<usize>,
        filled: &mut [bool],
        entries: &[Entry],
        children: &[Vec<usize>],
        write_layer: usize,
        layer_matches: &impl Fn(usize, usize) -> bool,
    ) {
        let mut root = at;
        while let Some(base) = entries[root].delta_base {
            root = base;
        }
        fn visit(
            at: usize,
            order: &mut Vec<usize>,
            filled: &mut [bool],
            entries: &[Entry],
            children: &[Vec<usize>],
            write_layer: usize,
            layer_matches: &impl Fn(usize, usize) -> bool,
        ) {
            add(at, order, filled, entries, write_layer, layer_matches);
            for &child in &children[at] {
                visit(child, order, filled, entries, children, write_layer, layer_matches);
            }
        }
        visit(root, order, filled, entries, children, write_layer, layer_matches);
    }
    for write_layer in 0..max_layers {
        if !tagged.iter().any(|&value| value) {
            for at in 0..count {
                add(at, &mut order, &mut filled, entries, write_layer, &layer_matches);
            }
            continue;
        }
        let mut first = 0usize;
        while first < count && !tagged[first] {
            add(first, &mut order, &mut filled, entries, write_layer, &layer_matches);
            first += 1;
        }
        for (at, &is_tagged) in tagged.iter().enumerate().skip(first) {
            if is_tagged {
                add(at, &mut order, &mut filled, entries, write_layer, &layer_matches);
            }
        }
        for (at, entry) in entries.iter().enumerate().skip(first) {
            if matches!(entry.kind, Some(ObjectKind::Commit | ObjectKind::Tag)) {
                add(at, &mut order, &mut filled, entries, write_layer, &layer_matches);
            }
        }
        for (at, entry) in entries.iter().enumerate().skip(first) {
            if entry.kind == Some(ObjectKind::Tree) {
                add(at, &mut order, &mut filled, entries, write_layer, &layer_matches);
            }
        }
        for at in first..count {
            if !filled[at] && layer_matches(at, write_layer) {
                family(
                    at,
                    &mut order,
                    &mut filled,
                    entries,
                    &children,
                    write_layer,
                    &layer_matches,
                );
            }
        }
    }
    Ok(order)
}

fn publish_pack(
    packer: &PackWrite<'_>,
    bytes: &[u8],
    checksum: &Oid,
    written: &[PackWritten],
    last_mtime: Option<SystemTime>,
    out: super::Output<'_>,
) -> Result<SystemTime> {
    let base = packer.options.base_name.as_ref().ok_or_else(|| Error::fatal("no pack base name"))?;
    let hex = checksum.to_string();
    let final_path = |extension: &str| -> PathBuf {
        let mut name = base.clone();
        name.push(b'-');
        name.extend_from_slice(hex.as_bytes());
        name.push(b'.');
        name.extend_from_slice(extension.as_bytes());
        PathBuf::from(OsString::from_vec(name))
    };
    let pack_path = final_path("pack");
    let idx_path = final_path("idx");
    let durability = Durability::from_config(&packer.repository.config, packer.environment, packer.odb.notices())?;
    let sharing = Sharing::from_config(&packer.repository.config)?;
    let (pack_tmp, mut pack_file) = create_temp(&pack_path, "pack")?;
    pack_file
        .write_all(bytes)
        .map_err(|error| Error::io("write error on", &pack_tmp, &error))?;
    durability
        .sync(Component::Pack, &pack_file)
        .map_err(|error| Error::io("fsync error on", &pack_tmp, &error))?;
    let now = SystemTime::now();
    let mtime = match last_mtime {
        None => now,
        Some(previous) => previous
            .checked_sub(Duration::from_secs(1))
            .unwrap_or(now),
    };
    let _ = pack_file.set_modified(mtime);
    drop(pack_file);

    let mut temps: Vec<(PathBuf, PathBuf)> = Vec::new();
    temps.push((pack_tmp.clone(), pack_path.clone()));
    if packer.options.cruft {
        let mut sorted: Vec<&PackWritten> = written.iter().collect();
        sorted.sort_by(|a, b| a.oid.as_raw().cmp(b.oid.as_raw()));
        let mut content = Vec::new();
        content.extend_from_slice(&(0x4d54_4d45u32).to_be_bytes());
        content.extend_from_slice(&1u32.to_be_bytes());
        let hash_id: u32 = match packer.hash {
            HashKind::Sha1 => 1,
            HashKind::Sha256 => 2,
        };
        content.extend_from_slice(&hash_id.to_be_bytes());
        for item in sorted {
            content.extend_from_slice(&item.mtime.to_be_bytes());
        }
        content.extend_from_slice(checksum.as_raw());
        let mut hasher = packer.hash.hasher();
        hasher.update(&content);
        let note_check = hasher
            .finish()
            .map_err(|_| Error::fatal("SHA-1 appears to be part of a collision attack"))?;
        content.extend_from_slice(note_check.as_raw());
        let path = final_path("mtimes");
        let temp = write_metadata(&path, &content, durability, sharing)?;
        temps.push((temp, path));
    }
    let packed: Vec<Packed> = written
        .iter()
        .map(|item| Packed { oid: item.oid, offset: item.offset, crc32: item.crc32 })
        .collect();
    let contents = Contents::new(packed, *checksum)?;
    let format = index_options(packer.options);
    if packer.options.write_reverse_index {
        let path = final_path("rev");
        let temp = write_hash_metadata(&path, packer.hash, durability, sharing, |file| {
            contents.write_reverse(file)
        })?;
        temps.push((temp, path));
    }
    let idx_path_final = idx_path.clone();
    let idx_tmp = write_hash_metadata(&idx_path_final, packer.hash, durability, sharing, |file| {
        contents.write_index(file, &format)
    })?;
    temps.push((idx_tmp, idx_path_final));
    if packer.write_bitmap_index != BitmapWrite::No {
        let path = final_path("bitmap");
        let temp = write_bitmap(packer, checksum, written, &path, durability, sharing)?;
        temps.push((temp, path));
    }
    let (pack_temp, pack_final) = temps.remove(0);
    publish_one(&pack_temp, &pack_final, sharing)?;
    for (temp, final_name) in temps {
        publish_one(&temp, &final_name, sharing)?;
    }
    let mut line = hex.into_bytes();
    line.push(b'\n');
    out(&line)?;
    Ok(mtime)
}

fn write_bitmap(
    packer: &PackWrite<'_>,
    checksum: &Oid,
    written: &[PackWritten],
    path: &Path,
    durability: Durability,
    sharing: Sharing,
) -> Result<PathBuf> {
    let mut order: Vec<usize> = (0..written.len()).collect();
    order.sort_by(|&a, &b| written[a].oid.as_raw().cmp(written[b].oid.as_raw()));
    let mut pack_order = vec![0u32; written.len()];
    for (lex_pos, &rank) in order.iter().enumerate() {
        pack_order[rank] = lex_pos as u32;
    }
    let entries: Vec<(Oid, u32, u64)> =
        order.iter().map(|&rank| (written[rank].oid, 0, written[rank].offset)).collect();
    let hash_cache = packer.repository.config.flag("pack.writebitmaphashcache")?.unwrap_or(true);
    let lookup_table = packer.repository.config.flag("pack.writebitmaplookuptable")?.unwrap_or(false);
    let input = crate::bitmap::BitmapInput {
        repository: packer.repository,
        environment: packer.environment,
        directory: packer.directory,
        hash: packer.hash,
        notices: packer.odb.notices(),
        target: path.to_path_buf(),
        checksum: *checksum,
        entries,
        pack_order,
        base_objects: 0,
        base: None,
        refs_snapshot: None,
        commits: Some(packer.bitmap_commits.clone()),
        hash_cache,
        lookup_table,
    };
    let bytes = crate::bitmap::bitmap_bytes(&input)?;
    write_metadata(path, &bytes, durability, sharing)
}

fn create_temp(final_path: &Path, tag: &str) -> Result<(PathBuf, File)> {
    let parent = final_path.parent().filter(|path| !path.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let mut name = parent.as_os_str().as_bytes().to_vec();
    if !name.ends_with(b"/") {
        name.push(b'/');
    }
    name.extend_from_slice(format!(".tmp_{tag}_{}", random_suffix()).as_bytes());
    let path = PathBuf::from(OsString::from_vec(name));
    let mut options = OpenOptions::new();
    options.write(true).read(true).create_new(true).mode(0o600);
    let file = interrupt::create_temporary(&path, || options.open(&path))
        .map_err(|error| Error::io("unable to create", &path, &error))?;
    Ok((path, file))
}

fn publish_one(temp: &Path, final_path: &Path, sharing: Sharing) -> Result<()> {
    sharing
        .apply(temp)
        .map_err(|error| Error::io("unable to chmod", temp, &error))?;
    let temp = temp.to_owned();
    let final_path = final_path.to_owned();
    interrupt::finish_temporary(&temp, || fs::rename(&temp, &final_path))
        .map_err(|error| Error::io("unable to create", &final_path, &error))
}

fn write_metadata(path: &Path, bytes: &[u8], durability: Durability, sharing: Sharing) -> Result<PathBuf> {
    let (temp, mut file) = create_temp(path, "metadata")?;
    file.write_all(bytes)
        .map_err(|error| Error::io("write error on", &temp, &error))?;
    durability
        .sync(Component::PackMetadata, &file)
        .map_err(|error| Error::io("fsync error on", &temp, &error))?;
    drop(file);
    sharing
        .apply(&temp)
        .map_err(|error| Error::io("unable to chmod", &temp, &error))?;
    Ok(temp)
}

fn write_hash_metadata(
    path: &Path,
    hash: HashKind,
    durability: Durability,
    sharing: Sharing,
    put: impl FnOnce(&mut HashFile) -> Result<()>,
) -> Result<PathBuf> {
    let (temp, file) = create_temp(path, "index")?;
    let mut hashed = HashFile::write(file, &temp, hash);
    put(&mut hashed)?;
    let (_, file) = hashed.finish(Trailer::Append)?;
    if let Some(file) = file {
        durability
            .sync(Component::PackMetadata, &file)
            .map_err(|error| Error::io("fsync error on", &temp, &error))?;
    }
    sharing
        .apply(&temp)
        .map_err(|error| Error::io("unable to chmod", &temp, &error))?;
    Ok(temp)
}
