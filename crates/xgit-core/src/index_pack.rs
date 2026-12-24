//! `git index-pack`: turn a pack into an index, fix thin packs and check their objects.
//!
//! The parser follows upstream `builtin/index-pack.c`: it reads the whole pack, resolves
//! deltas, appends missing thin-pack bases, verifies or writes the v1/v2 index and the
//! reverse index, and applies the strict, fsck and promisor checks before publishing files.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::interrupt::{create_temporary, finish_temporary};
use crate::object::{self, ObjectKind};
use crate::odb::{Odb, ReadError};
use crate::oid::{HashKind, Oid};
use crate::pack::{self, EntryKind};
use crate::permissions::Sharing;
use crate::repository::Repository;
use crate::{zlib, Error, Result};

const IDX_MAGIC: &[u8; 4] = b"\xfftOc";
const RIDX_MAGIC: &[u8; 4] = b"RIDX";

/// Options that the command line has already parsed and validated.
pub struct Options {
    pub stdin: bool,
    pub fix_thin: bool,
    pub verify: bool,
    pub show_stat: bool,
    pub stat_only: bool,
    pub verbose: bool,
    pub progress_title: Option<Vec<u8>>,
    pub show_resolving_progress: bool,
    pub report_end_of_input: bool,
    pub keep_msg: Option<Vec<u8>>,
    pub promisor_msg: Option<Vec<u8>>,
    pub pack_header: Option<(u32, u32)>,
    pub pack: Option<PathBuf>,
    pub output: Option<PathBuf>,
    pub index_version: u32,
    pub off32_limit: u64,
    pub max_input_size: u64,
    pub hash: HashKind,
    pub rev_index: bool,
    pub strict: bool,
    pub do_fsck_object: bool,
    pub check_self_contained_and_connected: bool,
    pub fsck_rules: Vec<Vec<u8>>,
    pub sharing: Sharing,
    pub compression_level: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Severity {
    Ignore,
    Warn,
    Error,
}

struct Rules {
    overrides: HashMap<Vec<u8>, Severity>,
}

impl Rules {
    fn parse(specs: &[Vec<u8>]) -> Result<Self> {
        let mut rules = Self { overrides: HashMap::new() };
        for spec in specs {
            let mut rest = spec.as_slice();
            while !rest.is_empty() {
                let end = rest
                    .iter()
                    .position(|&byte| matches!(byte, b' ' | b',' | b'|'))
                    .unwrap_or(rest.len());
                if end == 0 {
                    rest = &rest[1..];
                    continue;
                }
                let piece = &rest[..end];
                rest = if end < rest.len() { &rest[end + 1..] } else { &[] };
                let Some(equal) = piece.iter().position(|&byte| matches!(byte, b'=' | b':')) else {
                    return Err(Error::fatal(message([
                        &"Missing '=': '" as _,
                        &piece as _,
                        &"'" as _,
                    ])));
                };
                let mut id = piece[..equal].to_ascii_lowercase();
                id.retain(|&byte| byte != b'_');
                let value = &piece[equal + 1..];
                let severity = match value {
                    b"error" => Severity::Error,
                    b"warn" => Severity::Warn,
                    b"ignore" => Severity::Ignore,
                    _ => {
                        return Err(Error::fatal(message([
                            &"Unknown fsck message type: '" as _,
                            &value as _,
                            &"'" as _,
                        ])))
                    }
                };
                if !known_msg_id(&id) {
                    return Err(Error::fatal(message([
                        &"Unhandled message id: " as _,
                        &id as _,
                    ])));
                }
                if matches!(id.as_slice(), b"nulinheader" | b"unterminatedheader")
                    && severity != Severity::Error
                {
                    return Err(Error::fatal(message([
                        &"Cannot demote " as _,
                        &id as _,
                        &" to " as _,
                        &value as _,
                    ])));
                }
                rules.overrides.insert(id, severity);
            }
        }
        Ok(rules)
    }

    fn severity(&self, id: &str, strict: bool) -> Severity {
        let key = normalized_id(id.as_bytes());
        if let Some(severity) = self.overrides.get(&key) {
            return *severity;
        }
        match default_severity(&key, strict) {
            Severity::Ignore if strict && !warning_id(&key) => Severity::Error,
            other => other,
        }
    }
}

fn normalized_id(id: &[u8]) -> Vec<u8> {
    let mut key = id.to_ascii_lowercase();
    key.retain(|&byte| byte != b'_');
    key
}

fn warning_id(id: &[u8]) -> bool {
    matches!(
        id,
        b"badreftabletablename"
            | b"emptyname"
            | b"fullpathname"
            | b"hasdot"
            | b"hasdotdot"
            | b"hasdotgit"
            | b"largepathname"
            | b"nullsha1"
            | b"nulincommit"
            | b"zeropaddedfilemode"
            | b"badfilemode"
            | b"badtagname"
            | b"gitattributessymlink"
            | b"gitignoresymlink"
            | b"gitmodulesparse"
            | b"mailmapsymlink"
            | b"missingtaggerentry"
            | b"refmissingnewline"
            | b"symlinkref"
            | b"symref_target_is_not_a_ref"
            | b"trailingrefcontent"
    )
}

fn default_severity(id: &[u8], strict: bool) -> Severity {
    if matches!(id, b"nulinheader" | b"unterminatedheader") {
        return Severity::Error;
    }
    if warning_id(id) {
        return if strict { Severity::Error } else { Severity::Warn };
    }
    if matches!(id, b"extraheaderentry") {
        return if strict { Severity::Error } else { Severity::Ignore };
    }
    Severity::Error
}

fn known_msg_id(id: &[u8]) -> bool {
    matches!(
        id,
        b"badheadercontinuation"
            | b"baddate"
            | b"baddateoverflow"
            | b"bademail"
            | b"badgpgsig"
            | b"badheadtarget"
            | b"badname"
            | b"badobjectsha1"
            | b"badpackedrefentry"
            | b"badpackedrefheader"
            | b"badparentsha1"
            | b"badreferentname"
            | b"badrefcontent"
            | b"badreffiletype"
            | b"badrefname"
            | b"badrefoid"
            | b"badtimezone"
            | b"badtree"
            | b"badtreesha1"
            | b"badtype"
            | b"duplicateentries"
            | b"gitattributesblob"
            | b"gitattributeslarge"
            | b"gitattributeslinelength"
            | b"gitattributesmissing"
            | b"gitattributes_symlink"
            | b"gitmodulesblob"
            | b"gitmoduleslarge"
            | b"gitmodulesmissing"
            | b"gitmodulesname"
            | b"gitmodulespath"
            | b"gitmodulessymlink"
            | b"gitmodulesupdate"
            | b"gitmodulesurl"
            | b"missingauthor"
            | b"missingcommitter"
            | b"missingemail"
            | b"missingnamebeforeemail"
            | b"missingobject"
            | b"missingspacebeforedate"
            | b"missingspacebeforeemail"
            | b"missingtag"
            | b"missingtagentry"
            | b"missingtree"
            | b"missingtype"
            | b"missingtypeentry"
            | b"multipleauthors"
            | b"packedrefentrynotterminated"
            | b"packedrefunsorted"
            | b"treenotsorted"
            | b"unknowntype"
            | b"zeropaddeddate"
            | b"badreftabletablename"
            | b"emptyname"
            | b"fullpathname"
            | b"hasdot"
            | b"hasdotdot"
            | b"hasdotgit"
            | b"largepathname"
            | b"nullsha1"
            | b"nulincommit"
            | b"zeropaddedfilemode"
            | b"badfilemode"
            | b"badtagname"
            | b"emptypackedrefsfile"
            | b"gitattributessymlink"
            | b"gitignoresymlink"
            | b"gitmodulesparse"
            | b"mailmapsymlink"
            | b"missingtaggerentry"
            | b"refmissingnewline"
            | b"symlinkref"
            | b"symreftargetisnotaref"
            | b"trailingrefcontent"
            | b"extraheaderentry"
            | b"nulinheader"
            | b"unterminatedheader"
    )
}

#[derive(Clone, Copy, Debug)]
enum Basis {
    Full,
    Offset(u64),
    Ref(Oid),
}

struct Item {
    offset: u64,
    end: u64,
    crc: u32,
    size: u64,
    basis: Basis,
    kind: Option<ObjectKind>,
    oid: Option<Oid>,
    data: Vec<u8>,
    depth: u32,
    base_index: Option<usize>,
    resolved: bool,
}

struct BuildOutput {
    bytes: Vec<u8>,
    sorted: Vec<usize>,
}

fn bad_format(offset: u64, detail: &[u8]) -> Error {
    Error::fatal(message([
        &"pack has bad object at offset " as _,
        &offset.to_string() as _,
        &": " as _,
        &detail as &dyn crate::error::AsBytes,
    ]))
}

fn encode_error(error: Error) -> Vec<u8> {
    match error {
        Error::Fatal(text) | Error::Unsupported(text) => text,
        Error::Failed { message, .. } => message,
        Error::Usage { text, .. } => text,
        Error::Status(status) => format!("status {status}").into_bytes(),
        Error::ClosedOutput => b"closed output".to_vec(),
    }
}

fn inflate_data(bytes: &[u8], entry: &pack::Entry, offset: u64) -> Result<(Vec<u8>, u64)> {
    let start = usize::try_from(entry.data).map_err(|_| bad_format(offset, b"offset too large"))?;
    let Some(rest) = bytes.get(start..) else {
        return Err(bad_format(offset, b"early EOF"));
    };
    let mut reader = zlib::Reader::new(rest);
    let mut data = Vec::new();
    let limit = entry.size.saturating_add(1);
    reader
        .by_ref()
        .take(limit)
        .read_to_end(&mut data)
        .map_err(|e| {
            let problem = pack::inflate_error(&e);
            let detail = encode_error(problem);
            bad_format(offset, &[b"inflate: ".as_slice(), &detail].concat())
        })?;
    if data.len() as u64 != entry.size || !reader.finished() {
        return Err(bad_format(offset, b"inflate returned wrong size"));
    }
    let consumed = usize::try_from(reader.consumed()).map_err(|_| bad_format(offset, b"offset too large"))?;
    let end = start.checked_add(consumed).ok_or_else(|| bad_format(offset, b"offset too large"))?;
    if end > bytes.len() {
        return Err(bad_format(offset, b"early EOF"));
    }
    Ok((data, end as u64))
}

fn parse_items(bytes: &[u8], count: u32, hash: HashKind) -> Result<(Vec<Item>, u64)> {
    let mut entries = Vec::with_capacity(usize::try_from(count).unwrap_or(0).min(4096));
    let mut pos = 12_usize;
    for _ in 0..count {
        if pos >= bytes.len() {
            return Err(Error::fatal("early EOF"));
        }
        let offset = pos as u64;
        let parsed = pack::parse_entry(&bytes[pos..], offset, hash)
            .map_err(|e| bad_format(offset, &encode_error(e)))?;
        let (data, end) = inflate_data(bytes, &parsed, offset)?;
        let end_usize = usize::try_from(end).map_err(|_| bad_format(offset, b"offset too large"))?;
        if end_usize > bytes.len() {
            return Err(Error::fatal("early EOF"));
        }
        let crc = crc32(&bytes[pos..end_usize]);
        let item = match parsed.kind {
            EntryKind::Object(kind) => {
                let oid = object::hash_object(hash, kind, &data)?;
                Item {
                    offset,
                    end,
                    crc,
                    size: parsed.size,
                    basis: Basis::Full,
                    kind: Some(kind),
                    oid: Some(oid),
                    data,
                    depth: 0,
                    base_index: None,
                    resolved: true,
                }
            }
            EntryKind::OffsetDelta { base } => Item {
                offset,
                end,
                crc,
                size: parsed.size,
                basis: Basis::Offset(base),
                kind: None,
                oid: None,
                data,
                depth: 0,
                base_index: None,
                resolved: false,
            },
            EntryKind::RefDelta { base } => Item {
                offset,
                end,
                crc,
                size: parsed.size,
                basis: Basis::Ref(base),
                kind: None,
                oid: None,
                data,
                depth: 0,
                base_index: None,
                resolved: false,
            },
        };
        entries.push(item);
        pos = end_usize;
    }
    Ok((entries, pos as u64))
}

fn resolve_available(items: &mut [Item], hash: HashKind) -> Result<usize> {
    let mut total_resolved = 0;
    loop {
        let mut by_offset: HashMap<u64, usize> = HashMap::with_capacity(items.len());
        let mut by_oid: HashMap<Oid, usize> = HashMap::with_capacity(items.len());
        for (index, item) in items.iter().enumerate() {
            by_offset.insert(item.offset, index);
            if item.resolved
                && let Some(oid) = item.oid
            {
                by_oid.entry(oid).or_insert(index);
            }
        }
        let mut changed = false;
        for index in 0..items.len() {
            if items[index].resolved {
                continue;
            }
            let base_index = match items[index].basis {
                Basis::Offset(offset) => by_offset.get(&offset).copied(),
                Basis::Ref(oid) => by_oid.get(&oid).copied(),
                Basis::Full => None,
            };
            let Some(base_index) = base_index else { continue };
            if base_index == index || !items[base_index].resolved {
                continue;
            }
            let Some(base_kind) = items[base_index].kind else { continue };
            let base_data = items[base_index].data.clone();
            let delta = items[index].data.clone();
            let result = pack::apply_delta(&base_data, &delta)
                .map_err(|_| bad_format(items[index].offset, b"failed to apply delta"))?;
            let oid = object::hash_object(hash, base_kind, &result)?;
            let depth = items[base_index].depth.saturating_add(1);
            let item = &mut items[index];
            item.data = result;
            item.kind = Some(base_kind);
            item.oid = Some(oid);
            item.depth = depth;
            item.base_index = Some(base_index);
            item.resolved = true;
            total_resolved += 1;
            changed = true;
        }
        if !changed {
            return Ok(total_resolved);
        }
    }
}

fn read_local_object(odb: &Odb, oid: &Oid) -> Result<Option<crate::odb::Object>> {
    match odb.read(oid) {
        Ok(found) => Ok(found),
        Err(ReadError::Failed(error)) => Err(error),
        Err(ReadError::Corrupt(summary)) => Err(Error::fatal(summary)),
    }
}

fn encode_full_entry(kind: ObjectKind, data: &[u8], level: i32) -> Result<Vec<u8>> {
    let mut size = data.len() as u64;
    let mut byte = (type_code(kind) << 4) | (size as u8 & 0x0f);
    size >>= 4;
    let mut out = Vec::new();
    while size > 0 {
        out.push(byte | 0x80);
        byte = (size as u8) & 0x7f;
        size >>= 7;
    }
    out.push(byte);
    let mut writer = zlib::Writer::new(Vec::new(), level);
    writer
        .write_all(data)
        .map_err(|e| Error::fatal(format!("unable to deflate object: {}", errno_text(&e))))?;
    let compressed = writer
        .finish()
        .map_err(|e| Error::fatal(format!("unable to finish deflate stream: {}", errno_text(&e))))?;
    out.extend_from_slice(&compressed);
    Ok(out)
}

fn type_code(kind: ObjectKind) -> u8 {
    match kind {
        ObjectKind::Commit => 1,
        ObjectKind::Tree => 2,
        ObjectKind::Blob => 3,
        ObjectKind::Tag => 4,
    }
}

#[allow(clippy::too_many_arguments)]
fn append_base(
    body: &mut Vec<u8>,
    entries: &mut Vec<Item>,
    object: crate::odb::Object,
    oid: Oid,
    hash: HashKind,
    level: i32,
) -> Result<()> {
    if object::hash_object(hash, object.kind, &object.data)? != oid {
        return Err(Error::fatal(format!("local object {oid} is corrupt")));
    }
    let encoded = encode_full_entry(object.kind, &object.data, level)?;
    let offset = body.len() as u64;
    let crc = crc32(&encoded);
    body.extend_from_slice(&encoded);
    let end = body.len() as u64;
    entries.push(Item {
        offset,
        end,
        crc,
        size: object.data.len() as u64,
        basis: Basis::Full,
        kind: Some(object.kind),
        oid: Some(oid),
        data: object.data,
        depth: 0,
        base_index: None,
        resolved: true,
    });
    Ok(())
}

fn hash_bytes(hash: HashKind, bytes: &[u8]) -> Result<Oid> {
    let mut hasher = hash.hasher();
    hasher.update(bytes);
    hasher
        .finish()
        .map_err(|_| Error::fatal("SHA-1 appears to be part of a collision attack"))
}

fn parse_pack_header_bytes(bytes: &[u8]) -> Result<(u32, u32)> {
    if bytes.len() < 12 {
        return Err(Error::fatal("early EOF"));
    }
    if &bytes[..4] != b"PACK" {
        return Err(Error::fatal("pack signature mismatch"));
    }
    let version = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if version != 2 && version != 3 {
        return Err(Error::fatal(format!("pack version {version} unsupported")));
    }
    let count = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    Ok((version, count))
}

fn make_pack_header(version: u32, count: u32) -> Vec<u8> {
    let mut header = b"PACK".to_vec();
    header.extend_from_slice(&version.to_be_bytes());
    header.extend_from_slice(&count.to_be_bytes());
    header
}

fn read_input(options: &Options, input: &mut dyn Read) -> Result<Vec<u8>> {
    let mut bytes = if options.stdin {
        let mut bytes = Vec::new();
        if let Some((version, count)) = options.pack_header {
            bytes.extend_from_slice(&make_pack_header(version, count));
        }
        if options.max_input_size > 0 && bytes.len() as u64 > options.max_input_size {
            return Err(max_input_error(options.max_input_size));
        }
        let mut buffer = [0_u8; 65536];
        loop {
            match input.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    bytes.extend_from_slice(&buffer[..read]);
                    if options.max_input_size > 0 && bytes.len() as u64 > options.max_input_size {
                        return Err(max_input_error(options.max_input_size));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    return Err(Error::fatal(format!("read error on input: {}", errno_text(&e))));
                }
            }
        }
        bytes
    } else {
        let Some(path) = &options.pack else { return Err(Error::fatal("no pack file given")) };
        let data = fs::read(path).map_err(|e| Error::io("could not open", path, &e))?;
        if let Some((version, count)) = options.pack_header {
            let mut prefixed = make_pack_header(version, count);
            prefixed.extend_from_slice(&data);
            prefixed
        } else {
            data
        }
    };
    if options.max_input_size > 0 && bytes.len() as u64 > options.max_input_size {
        return Err(max_input_error(options.max_input_size));
    }
    if options.pack_header.is_some() {
        // The prefix was synthesized above; keep the bytes as the complete pack.
        if bytes.len() < 12 {
            return Err(Error::fatal("early EOF"));
        }
    }
    Ok(std::mem::take(&mut bytes))
}

fn max_input_error(limit: u64) -> Error {
    Error::fatal(format!(
        "pack exceeds maximum allowed size ({})",
        humanise_bytes(limit)
    ))
}

fn humanise_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} bytes")
    } else if bytes < 1024 * 1024 {
        format!("{:.2} KiB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.2} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GiB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

fn crc32_table() -> [u32; 256] {
    let mut table = [0_u32; 256];
    for (index, entry) in table.iter_mut().enumerate() {
        let mut value = index as u32;
        for _ in 0..8 {
            if value & 1 != 0 {
                value = 0xedb8_8320 ^ (value >> 1);
            } else {
                value >>= 1;
            }
        }
        *entry = value;
    }
    table
}

fn crc32(data: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let table = TABLE.get_or_init(crc32_table);
    let mut crc = 0xffff_ffff_u32;
    for &byte in data {
        let index = ((crc ^ u32::from(byte)) & 0xff) as usize;
        crc = table[index] ^ (crc >> 8);
    }
    !crc
}

fn need_large_offset(offset: u64, limit: u64, anomalies: &[u64]) -> bool {
    (offset >> 31) != 0 || offset > limit || anomalies.binary_search(&offset).is_ok()
}

fn oid_of(item: &Item) -> Oid {
    item.oid.unwrap_or_else(|| Oid::null(HashKind::Sha1))
}

fn build_index(
    hash: HashKind,
    version: u32,
    off32_limit: u64,
    anomalies: &[u64],
    entries: &[Item],
    pack_trailer: Oid,
    strict_duplicates: bool,
) -> Result<BuildOutput> {
    let mut sorted: Vec<usize> = (0..entries.len()).collect();
    sorted.sort_by(|&a, &b| oid_of(&entries[a]).as_raw().cmp(oid_of(&entries[b]).as_raw()));
    if strict_duplicates {
        for pair in sorted.windows(2) {
            let left = oid_of(&entries[pair[0]]);
            let right = oid_of(&entries[pair[1]]);
            if left == right {
                return Err(Error::fatal(format!(
                    "The same object {left} appears twice in the pack"
                )));
            }
        }
    }
    let max_offset = entries.iter().map(|item| item.offset).max().unwrap_or(0);
    let index_version = if need_large_offset(max_offset, off32_limit, anomalies) { 2 } else { version };
    let mut bytes = Vec::new();
    if index_version >= 2 {
        bytes.extend_from_slice(IDX_MAGIC);
        bytes.extend_from_slice(&2_u32.to_be_bytes());
    }
    let mut counts = [0_u32; 256];
    for &index in &sorted {
        let oid = oid_of(&entries[index]);
        counts[usize::from(oid.as_raw()[0])] += 1;
    }
    let mut running = 0_u32;
    for count in &mut counts {
        running = running.saturating_add(*count);
        *count = running;
    }
    for count in counts {
        bytes.extend_from_slice(&count.to_be_bytes());
    }
    for &index in &sorted {
        bytes.extend_from_slice(oid_of(&entries[index]).as_raw());
    }
    if index_version >= 2 {
        for &index in &sorted {
            bytes.extend_from_slice(&entries[index].crc.to_be_bytes());
        }
        let mut large_offsets: Vec<u64> = Vec::new();
        for &index in &sorted {
            let offset = entries[index].offset;
            if need_large_offset(offset, off32_limit, anomalies) {
                let position = u32::try_from(large_offsets.len())
                    .map_err(|_| Error::fatal("too many large offsets in pack index"))?;
                if position & 0x8000_0000 != 0 {
                    return Err(Error::fatal("too many large offsets in pack index"));
                }
                bytes.extend_from_slice(&(0x8000_0000 | position).to_be_bytes());
                large_offsets.push(offset);
            } else {
                let small = u32::try_from(offset)
                    .map_err(|_| Error::fatal("offset too large for pack index"))?;
                bytes.extend_from_slice(&small.to_be_bytes());
            }
        }
        for offset in large_offsets {
            bytes.extend_from_slice(&offset.to_be_bytes());
        }
    } else {
        for &index in &sorted {
            let offset = u32::try_from(entries[index].offset)
                .map_err(|_| Error::fatal("offset too large for version 1 pack index"))?;
            bytes.extend_from_slice(&offset.to_be_bytes());
        }
    }
    bytes.extend_from_slice(pack_trailer.as_raw());
    let checksum = hash_bytes(hash, &bytes)?;
    bytes.extend_from_slice(checksum.as_raw());
    Ok(BuildOutput { bytes, sorted })
}

fn build_rev(hash: HashKind, output: &BuildOutput, entries: &[Item], pack_trailer: Oid) -> Result<Vec<u8>> {
    let mut order: Vec<(u64, u32)> = output
        .sorted
        .iter()
        .enumerate()
        .map(|(position, &index)| {
            let position = u32::try_from(position)
                .map_err(|_| Error::fatal("too many objects for reverse index"))?;
            Ok((entries[index].offset, position))
        })
        .collect::<Result<Vec<_>>>()?;
    order.sort_unstable();
    let mut bytes = Vec::new();
    bytes.extend_from_slice(RIDX_MAGIC);
    bytes.extend_from_slice(&1_u32.to_be_bytes());
    bytes.extend_from_slice(&oid_version(hash).to_be_bytes());
    for (_, position) in order {
        bytes.extend_from_slice(&position.to_be_bytes());
    }
    bytes.extend_from_slice(pack_trailer.as_raw());
    let checksum = hash_bytes(hash, &bytes)?;
    bytes.extend_from_slice(checksum.as_raw());
    Ok(bytes)
}

fn oid_version(hash: HashKind) -> u32 {
    match hash {
        HashKind::Sha1 => 1,
        HashKind::Sha256 => 2,
    }
}

fn read_existing_index(path: &Path, hash: HashKind) -> Result<(u32, Vec<u64>)> {
    let raw = fs::read(path).map_err(|e| Error::io("cannot open", path, &e))?;
    crate::packidx::PackIndex::parse(path, raw.clone(), hash)?;
    let (header, fanout_at) = if raw.starts_with(IDX_MAGIC) {
        if raw.len() < 8 {
            return Err(Error::fatal("index file smaller than expected"));
        }
        let version = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]);
        (version, 8_usize)
    } else {
        (1, 0)
    };
    if header > 2 {
        return Err(Error::fatal(format!("bad index version {header}")));
    }
    let count_at = fanout_at + 255 * 4;
    if raw.len() < count_at + 4 {
        return Err(Error::fatal("index file smaller than expected"));
    }
    let count = u32::from_be_bytes([
        raw[count_at],
        raw[count_at + 1],
        raw[count_at + 2],
        raw[count_at + 3],
    ]) as usize;
    let mut anomalies = Vec::new();
    if header == 2 {
        let raw_len = hash.raw_len();
        let ofs_table = fanout_at + 1024 + count * raw_len + count * 4;
        let idx_end = raw.len().saturating_sub(raw_len * 2);
        for index in 0..count {
            let at = ofs_table + index * 4;
            if at + 4 > idx_end {
                return Err(Error::fatal(format!(
                    "offset beyond end of pack index for {}",
                    path.display()
                )));
            }
            let value = u32::from_be_bytes([raw[at], raw[at + 1], raw[at + 2], raw[at + 3]]);
            if value & 0x8000_0000 != 0 {
                let position = (value & 0x7fff_ffff) as usize;
                let large_at = ofs_table + count * 4 + position * 8;
                if large_at + 8 > idx_end {
                    return Err(Error::fatal(format!(
                        "offset beyond end of pack index for {}",
                        path.display()
                    )));
                }
                let high = u32::from_be_bytes([
                    raw[large_at],
                    raw[large_at + 1],
                    raw[large_at + 2],
                    raw[large_at + 3],
                ]);
                if high != 0 {
                    continue;
                }
                let low = u32::from_be_bytes([
                    raw[large_at + 4],
                    raw[large_at + 5],
                    raw[large_at + 6],
                    raw[large_at + 7],
                ]);
                anomalies.push(u64::from(low));
            }
        }
        anomalies.sort_unstable();
    }
    Ok((header, anomalies))
}

fn derive_filename(pack_name: &Path, strip: &str, suffix: &str) -> Result<PathBuf> {
    let raw = pack_name.as_os_str().as_bytes();
    let Some(prefix) = raw.strip_suffix(strip.as_bytes()) else {
        let mut text = b"packfile name '".to_vec();
        text.extend_from_slice(raw);
        text.extend_from_slice(format!("' does not end with '.{strip}'").as_bytes());
        return Err(Error::Fatal(text));
    };
    if prefix.is_empty() || prefix[prefix.len() - 1] != b'.' {
        let mut text = b"packfile name '".to_vec();
        text.extend_from_slice(raw);
        text.extend_from_slice(format!("' does not end with '.{strip}'").as_bytes());
        return Err(Error::Fatal(text));
    }
    let mut name = prefix.to_vec();
    name.extend_from_slice(suffix.as_bytes());
    Ok(PathBuf::from(OsString::from_vec(name)))
}

fn objects_directory(repository: Option<&Repository>, environment: &Environment, directory: &Path) -> Option<PathBuf> {
    if let Some(path) = environment.get("GIT_OBJECT_DIRECTORY").filter(|path| !path.is_empty()) {
        let path = PathBuf::from(path);
        return Some(if path.is_absolute() { path } else { directory.join(path) });
    }
    repository.map(|repo| repo.common_dir.join("objects"))
}

fn parent_or_current(path: &Path) -> &Path {
    path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."))
}

fn write_atomic(path: &Path, bytes: &[u8], mode: u32, exclusive: bool, sharing: Sharing) -> Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let parent = parent_or_current(path);
    loop {
        let sequence = COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        let name = format!(".tmp_index_pack_{}_{}", std::process::id(), sequence);
        let temporary = parent.join(name);
        let open = || {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode)
                .open(&temporary)
        };
        match create_temporary(&temporary, open) {
            Ok(mut file) => {
                if let Err(e) = file.write_all(bytes) {
                    let _ = finish_temporary(&temporary, || fs::remove_file(&temporary));
                    return Err(Error::io("unable to write temporary file", &temporary, &e));
                }
                drop(file);
                let finished = if exclusive {
                    finish_temporary(&temporary, || {
                        fs::hard_link(&temporary, path)?;
                        match fs::remove_file(&temporary) {
                            Ok(()) => Ok(()),
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                            Err(e) => Err(e),
                        }
                    })
                } else {
                    finish_temporary(&temporary, || fs::rename(&temporary, path))
                };
                match finished {
                    Ok(()) => {}
                    Err(e) => {
                        let _ = finish_temporary(&temporary, || fs::remove_file(&temporary));
                        return Err(Error::io("unable to write", path, &e));
                    }
                }
                let _ = sharing.apply(path);
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(Error::io("unable to create temporary file", &temporary, &e)),
        }
    }
}

fn create_special_file(path: &Path, msg: &[u8], sharing: Sharing) -> Result<bool> {
    match OpenOptions::new().write(true).create_new(true).mode(0o666).open(path) {
        Ok(mut file) => {
            if !msg.is_empty() {
                file.write_all(msg)
                    .map_err(|e| Error::io("unable to write", path, &e))?;
                file.write_all(b"\n")
                    .map_err(|e| Error::io("unable to write", path, &e))?;
            }
            let _ = sharing.apply(path);
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(Error::io("unable to write", path, &e)),
    }
}

fn collision_check(odb: &Odb, item: &Item) -> Result<()> {
    let Some(oid) = item.oid else { return Ok(()) };
    let Some(kind) = item.kind else { return Ok(()) };
    match odb.exists(&oid) {
        Ok(false) => Ok(()),
        Ok(true) => match read_local_object(odb, &oid) {
            Ok(Some(existing)) => {
                if existing.kind != kind || existing.data != item.data {
                    Err(Error::fatal(format!("SHA1 COLLISION FOUND WITH {oid} !")))
                } else {
                    Ok(())
                }
            }
            Ok(None) => Ok(()),
            Err(error) => Err(error),
        },
        Err(ReadError::Corrupt(_)) => Ok(()),
        Err(ReadError::Failed(error)) => Err(error),
    }
}

fn report_fsck(stream: &mut dyn Write, severity: Severity, oid: &Oid, id: Option<&[u8]>, text: &[u8]) -> Result<bool> {
    let prefix: &[u8] = match severity {
        Severity::Ignore => return Ok(false),
        Severity::Warn => b"warning: object ",
        Severity::Error => b"error: object ",
    };
    let mut line = prefix.to_vec();
    line.extend_from_slice(oid.to_string().as_bytes());
    line.extend_from_slice(b": ");
    if let Some(id) = id {
        line.extend_from_slice(id);
        line.extend_from_slice(b": ");
    }
    line.extend_from_slice(text);
    line.push(b'\n');
    stream
        .write_all(&line)
        .map_err(|e| Error::fatal(format!("write error: {}", errno_text(&e))))?;
    Ok(severity == Severity::Error)
}

fn check_content(
    item: &Item,
    hash: HashKind,
    rules: &Rules,
    strict: bool,
    diagnostics: &mut dyn Write,
) -> Result<bool> {
    let Some(oid) = item.oid else { return Ok(false) };
    let Some(kind) = item.kind else { return Ok(false) };
    let mut had_error = false;
    for line in object::format_check(hash, kind, &item.data) {
        let rest = line.strip_prefix(b"object fails fsck: ");
        if let Some(rest) = rest {
            let Some(colon) = rest.iter().position(|&byte| byte == b':') else {
                had_error |= report_fsck(diagnostics, Severity::Error, &oid, None, &line)?;
                continue;
            };
            let id = &rest[..colon];
            let text = rest[colon + 1..].trim_ascii_start();
            let severity = rules.severity(&String::from_utf8_lossy(id), strict);
            had_error |= report_fsck(diagnostics, severity, &oid, Some(id), text)?;
        } else {
            had_error |= report_fsck(diagnostics, Severity::Error, &oid, None, &line)?;
        }
    }
    Ok(had_error)
}

fn parse_object_links(
    item: &Item,
    hash: HashKind,
) -> Result<Vec<(Oid, ObjectKind)>> {
    let Some(kind) = item.kind else { return Ok(Vec::new()) };
    let Some(oid) = item.oid else { return Ok(Vec::new()) };
    let mut links = Vec::new();
    match kind {
        ObjectKind::Blob => {}
        ObjectKind::Tree => {
            for entry in crate::tree::entries(&item.data, hash) {
                let entry = entry?;
                if entry.mode.bits() & 0o170_000 == 0o160_000 {
                    continue;
                }
                links.push((entry.oid, entry.mode.object_kind()));
            }
        }
        ObjectKind::Commit => {
            let commit = crate::odb::Commit::parse(&oid, &item.data)?;
            links.push((commit.tree, ObjectKind::Tree));
            for parent in commit.parents {
                links.push((parent, ObjectKind::Commit));
            }
        }
        ObjectKind::Tag => {
            let tag = crate::odb::Tag::parse(&oid, &item.data)?;
            links.push((tag.target, tag.kind));
        }
    }
    Ok(links)
}

struct DotfileLinks {
    gitmodules: Vec<Oid>,
    gitattributes: Vec<Oid>,
    checks: Vec<(Vec<u8>, Oid)>,
}

fn tree_dotfile_links(item: &Item, hash: HashKind) -> Result<DotfileLinks> {
    let mut links = DotfileLinks { gitmodules: Vec::new(), gitattributes: Vec::new(), checks: Vec::new() };
    if item.kind != Some(ObjectKind::Tree) {
        return Ok(links);
    }
    for entry in crate::tree::entries(&item.data, hash) {
        let entry = entry?;
        if entry.name == b".gitmodules" {
            if entry.mode.is_symlink() {
                links.checks.push((b"gitmodulesSymlink".to_vec(), entry.oid));
            } else {
                links.gitmodules.push(entry.oid);
            }
        } else if entry.name == b".gitattributes" {
            if entry.mode.is_symlink() {
                links.checks.push((b"gitattributesSymlink".to_vec(), entry.oid));
            } else {
                links.gitattributes.push(entry.oid);
            }
        } else if entry.name == b".gitignore" && entry.mode.is_symlink() {
            links.checks.push((b"gitignoreSymlink".to_vec(), entry.oid));
        } else if entry.name == b".mailmap" && entry.mode.is_symlink() {
            links.checks.push((b"mailmapSymlink".to_vec(), entry.oid));
        }
    }
    Ok(links)
}

fn check_submodule_name(name: &[u8]) -> bool {
    if name.is_empty() {
        return false;
    }
    let issep = |byte: u8| byte == b'/' || byte == b'\\';
    if name.starts_with(b"..") && (name.len() == 2 || issep(name[2])) {
        return false;
    }
    for index in 0..name.len() {
        if issep(name[index]) {
            let rest = &name[index + 1..];
            if rest.starts_with(b"..") && (rest.len() == 2 || issep(rest[2])) {
                return false;
            }
        }
    }
    true
}

fn trim_ascii(bytes: &[u8]) -> &[u8] {
    bytes.trim_ascii()
}

fn check_gitmodules_blob(
    oid: Oid,
    data: &[u8],
    rules: &Rules,
    strict: bool,
    diagnostics: &mut dyn Write,
) -> Result<bool> {
    let mut had_error = false;
    for line in data.split(|&byte| byte == b'\n') {
        let line = trim_ascii(line);
        if line.is_empty() || line[0] == b'#' || line[0] == b';' {
            continue;
        }
        if line[0] == b'[' {
            if !line.ends_with(b"]") {
                let severity = rules.severity("gitmodulesParse", strict);
                had_error |= report_fsck(diagnostics, severity, &oid, Some(b"gitmodulesParse"), b"could not parse gitmodules blob")?;
                continue;
            }
            let inner = &line[1..line.len() - 1];
            let lowered: Vec<u8> = inner.to_ascii_lowercase();
            if let Some(rest) = lowered.strip_prefix(b"submodule") {
                let prefix_len = inner.len() - rest.len();
                let after = trim_ascii(&inner[prefix_len..]);
                if after.starts_with(b"\"") {
                    let Some(end_quote) = after[1..].iter().position(|&byte| byte == b'"') else {
                        let severity = rules.severity("gitmodulesParse", strict);
                        had_error |= report_fsck(diagnostics, severity, &oid, Some(b"gitmodulesParse"), b"could not parse gitmodules blob")?;
                        continue;
                    };
                    let name = &after[1..1 + end_quote];
                    if !check_submodule_name(name) {
                        let severity = rules.severity("gitmodulesName", strict);
                        had_error |= report_fsck(
                            diagnostics,
                            severity,
                            &oid,
                            Some(b"gitmodulesName"),
                            &[b"disallowed submodule name: ".as_slice(), name].concat(),
                        )?;
                    }
                }
            }
            continue;
        }
        let Some(equal) = line.iter().position(|&byte| byte == b'=') else {
            continue;
        };
        let key = trim_ascii(&line[..equal]).to_ascii_lowercase();
        let value = trim_ascii(&line[equal + 1..]);
        if key == b"path" && value.starts_with(b"-") {
            let severity = rules.severity("gitmodulesPath", strict);
            had_error |= report_fsck(
                diagnostics,
                severity,
                &oid,
                Some(b"gitmodulesPath"),
                &[b"disallowed submodule path: ".as_slice(), value].concat(),
            )?;
        } else if key == b"update" && value.starts_with(b"!") {
            let severity = rules.severity("gitmodulesUpdate", strict);
            had_error |= report_fsck(
                diagnostics,
                severity,
                &oid,
                Some(b"gitmodulesUpdate"),
                &[b"disallowed submodule update setting: ".as_slice(), value].concat(),
            )?;
        } else if key == b"url" && value.starts_with(b"-") {
            let severity = rules.severity("gitmodulesUrl", strict);
            had_error |= report_fsck(
                diagnostics,
                severity,
                &oid,
                Some(b"gitmodulesUrl"),
                &[b"disallowed submodule url: ".as_slice(), value].concat(),
            )?;
        }
    }
    Ok(had_error)
}

#[allow(clippy::too_many_arguments)]
fn run_queued_checks(
    items: &[Item],
    gitmodules: &HashSet<Oid>,
    gitattributes: &HashSet<Oid>,
    rules: &Rules,
    strict: bool,
    repository: Option<&Repository>,
    odb: Option<&Odb>,
    diagnostics: &mut dyn Write,
    extra_stdout: &mut Vec<u8>,
) -> Result<bool> {
    if (!gitmodules.is_empty() || !gitattributes.is_empty()) && odb.is_none() {
        return Err(Error::fatal("cannot perform queued object checks outside of a repository"));
    }
    let _ = repository;
    let by_oid: HashMap<Oid, &Item> = items.iter().filter_map(|item| item.oid.map(|oid| (oid, item))).collect();
    let mut had_error = false;
    let mut local_checks: Vec<(Vec<u8>, Oid)> = Vec::new();
    for item in items {
        let hash = item.oid.map(|oid| oid.kind()).unwrap_or(HashKind::Sha1);
        let mut links = tree_dotfile_links(item, hash)?;
        local_checks.append(&mut links.checks);
    }
    for (id, oid) in local_checks {
        let id_text = String::from_utf8_lossy(&id).into_owned();
        let severity = rules.severity(&id_text, strict);
        let text = match id_text.as_str() {
            "gitmodulesSymlink" => b".gitmodules is a symbolic link".to_vec(),
            "gitattributesSymlink" => b".gitattributes is a symlink".to_vec(),
            "gitignoreSymlink" => b".gitignore is a symlink".to_vec(),
            "mailmapSymlink" => b".mailmap is a symlink".to_vec(),
            _ => continue,
        };
        had_error |= report_fsck(diagnostics, severity, &oid, Some(id.as_slice()), &text)?;
    }
    let mut all_oids: HashSet<Oid> = HashSet::new();
    all_oids.extend(gitmodules.iter().copied());
    all_oids.extend(gitattributes.iter().copied());
    for oid in all_oids {
        let object: Option<(Option<ObjectKind>, Vec<u8>)> = if let Some(item) = by_oid.get(&oid) {
            Some((item.kind, item.data.clone()))
        } else if let Some(odb) = odb {
            match read_local_object(odb, &oid) {
                Ok(Some(object)) => Some((Some(object.kind), object.data)),
                Ok(None) => None,
                Err(_) => None,
            }
        } else {
            None
        };
        if gitmodules.contains(&oid) {
            match &object {
                None => {
                    let severity = rules.severity("gitmodulesMissing", strict);
                    if severity != Severity::Ignore {
                        extra_stdout.extend_from_slice(oid.to_string().as_bytes());
                        extra_stdout.push(b'\n');
                    }
                }
                Some((Some(ObjectKind::Blob), data)) => {
                    had_error |= check_gitmodules_blob(oid, data, rules, strict, diagnostics)?;
                }
                Some((kind, _)) => {
                    let severity = rules.severity("gitmodulesBlob", strict);
                    let name = (*kind).map(|k| k.name().as_bytes()).unwrap_or(b"unknown");
                    had_error |= report_fsck(
                        diagnostics,
                        severity,
                        &oid,
                        Some(b"gitmodulesBlob"),
                        &[b"non-blob found at .gitmodules (found ".as_slice(), name, b")"].concat(),
                    )?;
                }
            }
        }
        if gitattributes.contains(&oid) {
            match &object {
                None => {
                    let severity = rules.severity("gitattributesMissing", strict);
                    had_error |= report_fsck(
                        diagnostics,
                        severity,
                        &oid,
                        Some(b"gitattributesMissing"),
                        b"unable to read .gitattributes blob",
                    )?;
                }
                Some((Some(ObjectKind::Blob), data)) => {
                    let mut line_len = 0_usize;
                    for &byte in data {
                        if byte == b'\n' {
                            if line_len >= 2048 {
                                let severity = rules.severity("gitattributesLineLength", strict);
                                had_error |= report_fsck(
                                    diagnostics,
                                    severity,
                                    &oid,
                                    Some(b"gitattributesLineLength"),
                                    b".gitattributes has too long lines to parse",
                                )?;
                                break;
                            }
                            line_len = 0;
                        } else {
                            line_len += 1;
                        }
                    }
                }
                Some((kind, _)) => {
                    let severity = rules.severity("gitattributesBlob", strict);
                    let name = (*kind).map(|k| k.name().as_bytes()).unwrap_or(b"unknown");
                    had_error |= report_fsck(
                        diagnostics,
                        severity,
                        &oid,
                        Some(b"gitattributesBlob"),
                        &[b"non-blob found at .gitattributes (found ".as_slice(), name, b")"].concat(),
                    )?;
                }
            }
        }
    }
    Ok(had_error)
}

fn repack_local_links(
    outgoing: &HashSet<Oid>,
    pack_oids: &HashMap<Oid, ()>,
    odb: &Odb,
    objects_dir: &Path,
    options: &Options,
) -> Result<()> {
    if outgoing.is_empty() {
        return Ok(());
    }
    let mut selected: Vec<(Oid, crate::odb::Object)> = Vec::new();
    for oid in outgoing {
        if pack_oids.contains_key(oid) {
            continue;
        }
        match read_local_object(odb, oid) {
            Ok(Some(object)) => selected.push((*oid, object)),
            Ok(None) => continue,
            Err(_) => continue,
        }
    }
    if selected.is_empty() {
        return Ok(());
    }
    let compress = 1;
    let mut pack_bytes = make_pack_header(2, u32::try_from(selected.len()).map_err(|_| Error::fatal("too many objects for promisor repack"))?);
    let mut new_items: Vec<Item> = Vec::with_capacity(selected.len());
    for (oid, object) in selected {
        let encoded = encode_full_entry(object.kind, &object.data, compress)?;
        let offset = pack_bytes.len() as u64;
        let crc = crc32(&encoded);
        pack_bytes.extend_from_slice(&encoded);
        let end = pack_bytes.len() as u64;
        new_items.push(Item {
            offset,
            end,
            crc,
            size: object.data.len() as u64,
            basis: Basis::Full,
            kind: Some(object.kind),
            oid: Some(oid),
            data: object.data,
            depth: 0,
            base_index: None,
            resolved: true,
        });
    }
    let trailer = hash_bytes(options.hash, &pack_bytes)?;
    pack_bytes.extend_from_slice(trailer.as_raw());
    let built = build_index(
        options.hash,
        options.index_version,
        options.off32_limit.clamp(0, 0x7fff_ffff),
        &[],
        &new_items,
        trailer,
        false,
    )?;
    let pack_dir = objects_dir.join("pack");
    fs::create_dir_all(&pack_dir).map_err(|e| Error::io("cannot create", &pack_dir, &e))?;
    let pack_path = pack_dir.join(format!("pack-{trailer}.pack"));
    let index_path = pack_dir.join(format!("pack-{trailer}.idx"));
    let rev_path = pack_dir.join(format!("pack-{trailer}.rev"));
    let promisor_path = pack_dir.join(format!("pack-{trailer}.promisor"));
    write_atomic(&pack_path, &pack_bytes, 0o444, false, options.sharing)?;
    if options.rev_index {
        let rev = build_rev(options.hash, &built, &new_items, trailer)?;
        write_atomic(&rev_path, &rev, 0o444, false, options.sharing)?;
    }
    write_atomic(&index_path, &built.bytes, 0o444, false, options.sharing)?;
    let _ = create_special_file(&promisor_path, b"", options.sharing)?;
    Ok(())
}

pub fn run(
    options: &Options,
    repository: Option<&Repository>,
    environment: &Environment,
    directory: &Path,
    input: &mut dyn Read,
    diagnostics: &mut dyn Write,
) -> Result<(u8, Vec<u8>)> {
    let rules = Rules::parse(&options.fsck_rules)?;
    let mut report = b"pack".to_vec();
    let mut output = Vec::new();
    let mut extra_stdout = Vec::new();
    let pack_name = options.pack.clone();
    let index_name = if let Some(output_path) = &options.output {
        Some(output_path.clone())
    } else if let Some(path) = &pack_name {
        Some(derive_filename(path, "pack", "idx")?)
    } else {
        None
    };
    let rev_index_name = if options.rev_index {
        index_name.as_ref().map(|path| derive_filename(path, "idx", "rev")).transpose()?
    } else {
        None
    };
    if options.verify && index_name.is_none() {
        return Err(Error::fatal("--verify requires a pack index file"));
    }
    if options.fix_thin && !options.stdin {
        return Err(Error::fatal("the option '--fix-thin' requires '--stdin'"));
    }
    if options.promisor_msg.is_some() && pack_name.is_some() {
        return Err(Error::fatal("--promisor cannot be used with a pack name"));
    }
    if options.stdin && repository.is_none() {
        return Err(Error::fatal("--stdin requires a git repository"));
    }
    if options.stdin && options.pack_header.is_some() {
        // The header was synthesized by the reader.
    }
    if options.stdin && let Some(path) = &pack_name
        && path.exists()
    {
        let mut text = b"cannot create '".to_vec();
        text.extend_from_slice(path.as_os_str().as_bytes());
        text.extend_from_slice(b"': File exists");
        return Err(Error::Fatal(text));
    }

    let odb = if let Some(repo) = repository {
        let refs = crate::refs::Refs::open(repo)?;
        Some(Odb::open(repo, environment, directory, &refs)?.without_replacements())
    } else {
        None
    };

    let bytes = read_input(options, input)?;
    let (_version, count) = parse_pack_header_bytes(&bytes)?;
    let (mut items, entries_end) = parse_items(&bytes, count, options.hash)?;
    let entries_end_usize = usize::try_from(entries_end).map_err(|_| Error::fatal("early EOF"))?;
    let initial_delta_count = items.iter().filter(|item| !matches!(item.basis, Basis::Full)).count();

    if options.verbose {
        let title = options
            .progress_title
            .clone()
            .unwrap_or_else(|| if options.stdin { b"Receiving objects".to_vec() } else { b"Indexing objects".to_vec() });
        let count = items.len();
        diagnostics
            .write_all(&title)
            .map_err(|e| Error::fatal(format!("write error: {}", errno_text(&e))))?;
        diagnostics
            .write_all(format!(": 100% ({count}/{count}), done.\n").as_bytes())
            .map_err(|e| Error::fatal(format!("write error: {}", errno_text(&e))))?;
    }

    // Locate and verify the pack trailer before resolving deltas.
    let raw_len = options.hash.raw_len();
    let trailer_start = entries_end_usize.checked_add(raw_len).ok_or_else(|| Error::fatal("early EOF"))?;
    if trailer_start > bytes.len() {
        return Err(Error::fatal("early EOF"));
    }
    let computed = hash_bytes(options.hash, &bytes[..entries_end_usize])?;
    let Some(trailer_oid) = Oid::from_raw(options.hash, &bytes[entries_end_usize..trailer_start]) else {
        return Err(Error::fatal("early EOF"));
    };
    if computed != trailer_oid {
        return Err(Error::fatal("pack is corrupted (SHA1 mismatch)"));
    }
    let extra_input = if options.stdin {
        bytes[trailer_start..].to_vec()
    } else {
        if trailer_start != bytes.len() {
            return Err(Error::fatal("pack has junk at the end"));
        }
        Vec::new()
    };

    if options.report_end_of_input {
        diagnostics
            .write_all(b"\0")
            .map_err(|e| Error::fatal(format!("write error: {}", errno_text(&e))))?;
    }

    resolve_available(&mut items, options.hash)?;
    let original_len = items.len();
    let mut body: Option<Vec<u8>> = None;
    if items.iter().any(|item| !item.resolved) && options.fix_thin {
        let Some(odb_ref) = odb.as_ref() else {
            return Err(Error::fatal("--stdin requires a git repository"));
        };
        let mut index = 0;
        while index < original_len {
            if !items[index].resolved
                && let Basis::Ref(base_oid) = items[index].basis
                && let Some(object) = read_local_object(odb_ref, &base_oid)?
            {
                let body_bytes = body.get_or_insert_with(|| bytes[..entries_end_usize].to_vec());
                append_base(body_bytes, &mut items, object, base_oid, options.hash, options.compression_level)?;
                resolve_available(&mut items, options.hash)?;
            }
            index += 1;
        }
    }
    let unresolved = items.iter().filter(|item| !item.resolved).count();
    if unresolved > 0 {
        return Err(Error::fatal(format!("pack has {unresolved} unresolved delta(s)")));
    }
    let (pack_trailer, final_pack): (Oid, Cow<'_, [u8]>) = match body {
        Some(mut body_bytes) => {
            let count = u32::try_from(items.len())
                .map_err(|_| Error::fatal("too many objects in pack"))?;
            body_bytes[8..12].copy_from_slice(&count.to_be_bytes());
            let trailer = hash_bytes(options.hash, &body_bytes)?;
            body_bytes.extend_from_slice(trailer.as_raw());
            (trailer, Cow::Owned(body_bytes))
        }
        None => (trailer_oid, Cow::Borrowed(bytes.as_slice())),
    };

    if options.verbose || options.show_resolving_progress {
        diagnostics
            .write_all(format!("Resolving deltas: 100% ({initial_delta_count}/{initial_delta_count}), done.\n").as_bytes())
            .map_err(|e| Error::fatal(format!("write error: {}", errno_text(&e))))?;
    }

    let mut pack_links: HashMap<Oid, ()> = HashMap::with_capacity(items.len());
    for item in &items {
        if let Some(oid) = item.oid {
            pack_links.insert(oid, ());
        }
    }
    let mut outgoing_links: HashSet<Oid> = HashSet::new();
    let mut gitmodules: HashSet<Oid> = HashSet::new();
    let mut gitattributes: HashSet<Oid> = HashSet::new();
    let mut linked: HashMap<Oid, ObjectKind> = HashMap::new();
    let mut had_fsck_error = false;

    for item in &items {
        if let Some(odb_ref) = odb.as_ref() {
            collision_check(odb_ref, item)?;
        }
        let mut item_fsck_error = false;
        if options.do_fsck_object {
            item_fsck_error = check_content(item, options.hash, &rules, options.strict, diagnostics)?;
            had_fsck_error |= item_fsck_error;
            if !item_fsck_error
                && let Ok(found) = tree_dotfile_links(item, options.hash)
            {
                gitmodules.extend(found.gitmodules);
                gitattributes.extend(found.gitattributes);
            }
        }
        if options.strict && !item_fsck_error {
            for (oid, kind) in parse_object_links(item, options.hash)? {
                linked.entry(oid).or_insert(kind);
            }
        }
        if options.promisor_msg.is_some() {
            let kind = item.kind;
            let Some(oid) = item.oid else { continue };
            match kind {
                Some(ObjectKind::Tree) => {
                    for entry in crate::tree::entries(&item.data, options.hash) {
                        let entry = entry?;
                        if entry.mode.is_directory() {
                            outgoing_links.insert(entry.oid);
                        }
                    }
                }
                Some(ObjectKind::Commit) => {
                    let commit = crate::odb::Commit::parse(&oid, &item.data)?;
                    outgoing_links.insert(commit.tree);
                    outgoing_links.extend(commit.parents);
                }
                Some(ObjectKind::Tag) => {
                    let tag = crate::odb::Tag::parse(&oid, &item.data)?;
                    outgoing_links.insert(tag.target);
                }
                _ => {}
            }
        }
    }
    if had_fsck_error {
        return Err(Error::fatal("fsck error in packed object"));
    }

    let mut foreign_nr = 0_u64;
    if options.strict {
        if let Some(odb_ref) = odb.as_ref() {
            for (oid, expected) in &linked {
                if pack_links.contains_key(oid) {
                    continue;
                }
                let info = match odb_ref.info(oid) {
                    Ok(Some(info)) => info,
                    Ok(None) => {
                        return Err(Error::fatal(format!("did not receive expected object {oid}")));
                    }
                    Err(ReadError::Corrupt(_)) => {
                        return Err(Error::fatal(format!("did not receive expected object {oid}")));
                    }
                    Err(ReadError::Failed(error)) => return Err(error),
                };
                if info.kind != *expected {
                    return Err(Error::fatal(format!(
                        "object {oid}: expected type {}, found {}",
                        expected.name(),
                        info.kind.name()
                    )));
                }
                foreign_nr += 1;
            }
        } else {
            for oid in linked.keys() {
                if !pack_links.contains_key(oid) {
                    return Err(Error::fatal(format!("did not receive expected object {oid}")));
                }
            }
        }
    }

    if options.show_stat {
        let baseobjects = items.len() as u64 - items.iter().filter(|item| item.base_index.is_some()).count() as u64;
        let pack_end = items.iter().map(|item| item.end).max().unwrap_or(0);
        let mut histogram: HashMap<u32, u64> = HashMap::new();
        for item in &items {
            if let Some(base) = item.base_index {
                let _ = base;
                *histogram.entry(item.depth).or_insert(0) += 1;
                if !options.stat_only {
                    let oid = item.oid.unwrap_or_else(|| Oid::null(options.hash));
                    let kind = item.kind.map(|k| k.name()).unwrap_or("blob");
                    let next_offset = items
                        .iter()
                        .filter(|other| other.offset > item.offset)
                        .map(|other| other.offset)
                        .min()
                        .unwrap_or(pack_end);
                    let length = next_offset.saturating_sub(item.offset);
                    let base_oid = item.base_index.and_then(|base| items[base].oid).unwrap_or_else(|| Oid::null(options.hash));
                    let line = format!(
                        "{oid} {kind:<6} {} {} {} {} {base_oid}\n",
                        item.size, length, item.offset, item.depth
                    );
                    output.extend_from_slice(line.as_bytes());
                }
            } else if !options.stat_only {
                let oid = item.oid.unwrap_or_else(|| Oid::null(options.hash));
                let kind = item.kind.map(|k| k.name()).unwrap_or("blob");
                let next_offset = items
                    .iter()
                    .filter(|other| other.offset > item.offset)
                    .map(|other| other.offset)
                    .min()
                    .unwrap_or(pack_end);
                let length = next_offset.saturating_sub(item.offset);
                let line = format!("{oid} {kind:<6} {} {} {}\n", item.size, length, item.offset);
                output.extend_from_slice(line.as_bytes());
            }
        }
        if baseobjects > 0 {
            output.extend_from_slice(format!("non delta: {baseobjects} objects\n").as_bytes());
        }
        let mut depths: Vec<u32> = histogram.keys().copied().collect();
        depths.sort_unstable();
        for &depth in &depths {
            output.extend_from_slice(
                format!("chain length = {depth}: {} objects\n", histogram[&depth]).as_bytes(),
            );
        }
    }

    let mut effective_version = options.index_version;
    let effective_limit = options.off32_limit;
    let mut anomalies: Vec<u64> = Vec::new();
    if options.verify {
        let Some(last_index_name) = index_name.clone() else {
            return Err(Error::fatal("--verify requires a pack index file"));
        };
        let (existing_version, existing_anomalies) = read_existing_index(&last_index_name, options.hash)?;
        effective_version = existing_version;
        anomalies = existing_anomalies;
    }
    let strict_duplicates = options.verify || options.strict;
    let built = build_index(
        options.hash,
        effective_version,
        effective_limit,
        &anomalies,
        &items,
        pack_trailer,
        strict_duplicates,
    )?;
    let rev_bytes = if options.rev_index {
        Some(build_rev(options.hash, &built, &items, pack_trailer)?)
    } else {
        None
    };

    if options.verify {
        let Some(index_path) = &index_name else { return Err(Error::fatal("--verify requires a pack index file")) };
        let existing = fs::read(index_path).map_err(|e| {
            let mut text = b"cannot open existing pack idx file for '".to_vec();
            text.extend_from_slice(index_path.as_os_str().as_bytes());
            text.extend_from_slice(b"'");
            let _ = e;
            Error::Fatal(text)
        })?;
        if existing != built.bytes {
            let mut text = b"sha1 file '".to_vec();
            text.extend_from_slice(index_path.as_os_str().as_bytes());
            text.extend_from_slice(b"' validation error");
            return Err(Error::Fatal(text));
        }
        if let Some(rev) = &rev_bytes {
            let Some(rev_path) = &rev_index_name else { return Err(Error::fatal("--verify requires a rev index")) };
            let existing_rev = fs::read(rev_path).map_err(|e| {
                let mut text = b"cannot open existing pack rev file for '".to_vec();
                text.extend_from_slice(rev_path.as_os_str().as_bytes());
                text.extend_from_slice(b"'");
                let _ = e;
                Error::Fatal(text)
            })?;
            if existing_rev != *rev {
                let mut text = b"sha1 file '".to_vec();
                text.extend_from_slice(rev_path.as_os_str().as_bytes());
                text.extend_from_slice(b"' validation error");
                return Err(Error::Fatal(text));
            }
        }
    } else {
        let objects_dir = objects_directory(repository, environment, directory);
        let pack_dir = if let Some(dir) = &objects_dir {
            dir.join("pack")
        } else if let Some(path) = &pack_name {
            parent_or_current(path).to_owned()
        } else {
            PathBuf::from(".")
        };
        if options.stdin
            && pack_name.is_none()
            && let Some(dir) = &objects_dir
        {
            let pack_dir = dir.join("pack");
            fs::create_dir_all(&pack_dir).map_err(|e| Error::io("cannot create", &pack_dir, &e))?;
        }
        if options.keep_msg.is_some() {
            let keep_path = if let Some(path) = &pack_name {
                derive_filename(path, "pack", "keep")?
            } else {
                let dir = objects_dir.as_ref().map(|dir| dir.join("pack")).unwrap_or_else(|| pack_dir.clone());
                fs::create_dir_all(&dir).map_err(|e| Error::io("cannot create", &dir, &e))?;
                dir.join(format!("pack-{pack_trailer}.keep"))
            };
            if let Some(msg) = &options.keep_msg
                && create_special_file(&keep_path, msg, options.sharing)?
            {
                report = b"keep".to_vec();
            }
        }
        if let Some(promisor_msg) = &options.promisor_msg {
            let dir = objects_dir.as_ref().map(|dir| dir.join("pack")).unwrap_or_else(|| pack_dir.clone());
            fs::create_dir_all(&dir).map_err(|e| Error::io("cannot create", &dir, &e))?;
            let path = dir.join(format!("pack-{pack_trailer}.promisor"));
            let _ = create_special_file(&path, promisor_msg, options.sharing)?;
        }
        if options.stdin {
            let path = if let Some(path) = &pack_name {
                path.clone()
            } else {
                let dir = objects_dir.as_ref().map(|dir| dir.join("pack")).unwrap_or_else(|| pack_dir.clone());
                fs::create_dir_all(&dir).map_err(|e| Error::io("cannot create", &dir, &e))?;
                dir.join(format!("pack-{pack_trailer}.pack"))
            };
            if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
                fs::create_dir_all(parent).map_err(|e| Error::io("cannot create", parent, &e))?;
            }
            if pack_name.is_some() {
                write_atomic(&path, &final_pack, 0o444, true, options.sharing)?;
            } else if path.exists() {
                let same = fs::read(&path).map(|existing| existing == final_pack.as_ref()).unwrap_or(false);
                if !same {
                    write_atomic(&path, &final_pack, 0o444, false, options.sharing)?;
                }
            } else {
                write_atomic(&path, &final_pack, 0o444, false, options.sharing)?;
            }
        }
        if let Some(rev) = &rev_bytes {
            let path = if let Some(path) = &rev_index_name {
                path.clone()
            } else {
                let dir = objects_dir.as_ref().map(|dir| dir.join("pack")).unwrap_or_else(|| pack_dir.clone());
                fs::create_dir_all(&dir).map_err(|e| Error::io("cannot create", &dir, &e))?;
                dir.join(format!("pack-{pack_trailer}.rev"))
            };
            write_atomic(&path, rev, 0o444, false, options.sharing)?;
        }
        let index_path = if let Some(path) = &index_name {
            path.clone()
        } else {
            let dir = objects_dir.as_ref().map(|dir| dir.join("pack")).unwrap_or_else(|| pack_dir.clone());
            fs::create_dir_all(&dir).map_err(|e| Error::io("cannot create", &dir, &e))?;
            dir.join(format!("pack-{pack_trailer}.idx"))
        };
        write_atomic(&index_path, &built.bytes, 0o444, false, options.sharing)?;
        if options.stdin {
            output.extend_from_slice(&report);
            output.push(b'\t');
        }
        output.extend_from_slice(pack_trailer.to_string().as_bytes());
        output.push(b'\n');
        if options.stdin {
            output.extend_from_slice(&extra_input);
        }
    }

    let queued_error = if options.do_fsck_object {
        run_queued_checks(
            &items,
            &gitmodules,
            &gitattributes,
            &rules,
            options.strict,
            repository,
            odb.as_ref(),
            diagnostics,
            &mut extra_stdout,
        )?
    } else {
        false
    };
    if queued_error {
        return Err(Error::fatal("fsck error in pack objects"));
    }
    output.extend_from_slice(&extra_stdout);

    if options.promisor_msg.is_some()
        && let (Some(odb_ref), Some(dir)) = (odb.as_ref(), objects_directory(repository, environment, directory))
    {
        repack_local_links(&outgoing_links, &pack_links, odb_ref, &dir, options)?;
    }

    let status = if options.check_self_contained_and_connected && foreign_nr != 0 { 1 } else { 0 };
    Ok((status, output))
}

