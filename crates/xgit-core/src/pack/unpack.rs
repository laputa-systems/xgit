//! Reading a pack stream into loose objects, as `git unpack-objects` does.
//!
//! Upstream `builtin/unpack-objects.c`, together with the pack header and delta handling
//! of `packfile.c` and `delta.c`.

use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, Read, Write};
use std::rc::Rc;

use crate::environment::Environment;
use crate::error::errno_text;
use crate::fsck_object::{self, Checker, Options as FsckOptions};
use crate::loose;
use crate::object::{self, ObjectKind};
use crate::odb::{Commit, Odb, ReadError, Tag};
use crate::oid::{HashKind, Hasher, Oid};
use crate::progress::Progress;
use crate::shallow::Grafts;
use crate::tree::{self, Mode};
use crate::{Error, Result};

const BUFFER: usize = 128 * 1024;
const DRY_RUN_BUFFER: u64 = 8192;
const CHUNK: usize = 16 * 1024;

/// One stream to unpack.
#[derive(Debug)]
pub struct UnpackOptions {
    /// Commits that end the history, whose parents need not be there.
    pub grafts: Grafts,
    pub hash: HashKind,
    pub dry_run: bool,
    pub recover: bool,
    pub strict: bool,
    /// The content checks `--strict` applies, with any `--strict=<list>` overrides.
    pub fsck: FsckOptions,
    /// Zero means no limit, as upstream's `max_input_size` does.
    pub max_input_size: Option<u64>,
    /// The header supplied by `--pack_header=`, which is not read from the stream.
    pub start: Vec<u8>,
    pub big_file_threshold: u64,
    /// `GIT_ALLOC_LIMIT`, the most one allocation may ask for.
    pub alloc_limit: Option<u64>,
    pub quiet: bool,
    pub progress_title: &'static str,
}

/// The bytes of a pack stream, as they are used: hashed up to the trailer, and left
/// unread past it.
struct Input<'a> {
    source: &'a mut dyn Read,
    buffer: Vec<u8>,
    start: usize,
    end: usize,
    hash: HashKind,
    hasher: Option<Hasher>,
    consumed: u64,
    limit: Option<u64>,
    failure: Option<Error>,
}

impl<'a> Input<'a> {
    fn new(
        source: &'a mut dyn Read,
        hash: HashKind,
        start: Vec<u8>,
        limit: Option<u64>,
    ) -> Result<Self> {
        if start.len() > BUFFER {
            return Err(Error::fatal(format!("cannot fill {} bytes", start.len())));
        }
        let mut buffer = vec![0; BUFFER];
        let end = start.len();
        buffer[..end].copy_from_slice(&start);
        Ok(Self {
            source,
            buffer,
            start: 0,
            end,
            hash,
            hasher: Some(hash.hasher()),
            consumed: 0,
            limit,
            failure: None,
        })
    }

    fn consumed(&self) -> u64 {
        self.consumed
    }

    fn window(&self) -> &[u8] {
        &self.buffer[self.start..self.end]
    }

    /// The bytes past the pack that were read ahead.
    fn rest(&self) -> &[u8] {
        self.window()
    }

    /// Makes sure at least `least` bytes are available from the current position.
    fn fill(&mut self, least: usize) -> Result<()> {
        if self.window().len() >= least {
            return Ok(());
        }
        if least > BUFFER {
            return Err(Error::fatal(format!("cannot fill {least} bytes")));
        }
        if self.start > 0 {
            let len = self.window().len();
            self.buffer.copy_within(self.start..self.end, 0);
            self.start = 0;
            self.end = len;
        }
        while self.end < least {
            match self.source.read(&mut self.buffer[self.end..]) {
                Ok(0) => return Err(Error::fatal("early EOF")),
                Ok(count) => self.end += count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => {
                    return Err(Error::fatal(format!("read error on input: {}", errno_text(&error))));
                }
            }
        }
        Ok(())
    }

    /// Counts bytes as used, checks the input limit and hashes them.
    fn advance(&mut self, count: usize) -> Result<()> {
        if count > self.window().len() {
            return Err(Error::fatal("used more bytes than were available"));
        }
        let bytes = &self.buffer[self.start..self.start + count];
        if let Some(hasher) = &mut self.hasher {
            hasher.update(bytes);
        }
        self.start += count;
        let next = i128::from(self.consumed) + count as i128;
        if next > i128::from(i64::MAX) {
            return Err(Error::fatal("pack too large for current definition of off_t"));
        }
        self.consumed = next as u64;
        if let Some(limit) = self.limit
            && self.consumed > limit
        {
            return Err(Error::fatal("pack exceeds maximum allowed size"));
        }
        Ok(())
    }

    fn take_byte(&mut self) -> Result<u8> {
        self.fill(1)?;
        let byte = self.buffer[self.start];
        self.advance(1)?;
        Ok(byte)
    }

    fn take_bytes(&mut self, count: usize) -> Result<Vec<u8>> {
        self.fill(count)?;
        let bytes = self.window()[..count].to_vec();
        self.advance(count)?;
        Ok(bytes)
    }

    fn take_oid(&mut self) -> Result<Oid> {
        let raw = self.take_bytes(self.hash.raw_len())?;
        Oid::from_raw(self.hash, &raw).ok_or_else(|| Error::fatal("early EOF"))
    }

    /// The hash of everything used so far, which is the pack's trailer.
    fn finish_checksum(&mut self) -> Result<Oid> {
        let hasher = self.hasher.take().unwrap_or_else(|| self.hash.hasher());
        hasher
            .finish()
            .map_err(|_| Error::fatal("SHA-1 appears to be part of a collision attack"))
    }

    fn take_failure(&mut self) -> Option<Error> {
        self.failure.take()
    }
}

impl Read for Input<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let bytes = self.fill_buf()?;
        let count = bytes.len().min(out.len());
        out[..count].copy_from_slice(&bytes[..count]);
        self.consume(count);
        Ok(count)
    }
}

impl BufRead for Input<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.failure.is_none()
            && let Err(error) = self.fill(1)
        {
            self.failure = Some(error);
        }
        if self.failure.is_some() {
            return Err(io::Error::other("the input failed"));
        }
        Ok(self.window())
    }

    fn consume(&mut self, count: usize) {
        if let Err(error) = self.advance(count) {
            self.failure.get_or_insert(error);
        }
    }
}

enum Inflated {
    Done,
    Error { code: i32 },
}

struct Slot {
    offset: u64,
    oid: Option<Oid>,
    held: bool,
}

struct PendingDelta {
    nr: usize,
    base_oid: Option<Oid>,
    base_offset: u64,
    delta: Vec<u8>,
}

struct Unpacker<'a> {
    options: &'a UnpackOptions,
    odb: &'a Odb,
    writer: &'a loose::Writer<'a>,
    input: Input<'a>,
    slots: Vec<Slot>,
    deltas: Vec<PendingDelta>,
    held: HashMap<Oid, (ObjectKind, Rc<Vec<u8>>)>,
    written: HashSet<Oid>,
    checker: Checker,
    has_errors: bool,
    progress: Option<Progress>,
    stderr: &'a mut dyn Write,
}

/// Unpacks one pack stream and returns the exit status. Upstream `cmd_unpack_objects`.
///
/// # Errors
///
/// Fails with the fatal errors of upstream, and with `Failed` for the `error()` lines that
/// end an unrecoverable unpack with status 1.
pub fn run<'a>(
    options: &'a UnpackOptions,
    odb: &'a Odb,
    writer: &'a loose::Writer<'a>,
    input: &'a mut dyn Read,
    environment: &Environment,
    out: &mut dyn FnMut(&[u8]) -> Result<()>,
    stderr: &'a mut dyn Write,
) -> Result<u8> {
    let stream = Input::new(input, options.hash, options.start.clone(), options.max_input_size)?;
    let checker = Checker::new(options.fsck.clone(), odb.notices().clone());
    let mut unpacker = Unpacker {
        options,
        odb,
        writer,
        input: stream,
        slots: Vec::new(),
        deltas: Vec::new(),
        held: HashMap::new(),
        written: HashSet::new(),
        checker,
        has_errors: false,
        progress: None,
        stderr,
    };
    let result = unpacker.execute(environment, out);
    let _ = odb.notices().write_to(unpacker.stderr);
    result
}

impl Unpacker<'_> {
    fn execute(
        &mut self,
        environment: &Environment,
        out: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<u8> {
        let count = self.read_header(environment)?;
        for nr in 0..count as usize {
            self.unpack_one(nr)?;
            if let Some(progress) = &mut self.progress {
                progress.received(self.input.consumed());
                progress.update(self.stderr, nr as u64 + 1);
            }
        }
        if let Some(progress) = self.progress.take() {
            progress.stop(self.stderr);
        }
        if !self.deltas.is_empty() {
            return Err(Error::fatal("unresolved deltas left after unpacking"));
        }
        let checksum = self.input.finish_checksum()?;
        if self.options.strict {
            self.write_rest()?;
            self.fsck_finish()?;
        }
        let rawsz = self.options.hash.raw_len();
        self.input.fill(rawsz)?;
        let trailer = {
            let window = self.input.window();
            Oid::from_raw(self.options.hash, &window[..rawsz])
                .ok_or_else(|| Error::fatal("final sha1 did not match"))?
        };
        if trailer != checksum {
            return Err(Error::fatal("final sha1 did not match"));
        }
        self.input.advance(rawsz)?;
        out(self.input.rest())?;
        Ok(u8::from(self.has_errors))
    }

    fn read_header(&mut self, environment: &Environment) -> Result<u32> {
        self.input.fill(12)?;
        let header = self.input.window()[..12].to_vec();
        if !header.starts_with(b"PACK") {
            return Err(Error::fatal("bad pack file"));
        }
        let field = |at: usize| u32::from_be_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]]);
        let version = field(4);
        if !matches!(version, 2 | 3) {
            return Err(Error::fatal(format!("unknown pack file version {version}")));
        }
        let count = field(8);
        self.input.advance(12)?;
        if !self.options.quiet {
            self.progress = Some(Progress::start(
                environment,
                self.options.progress_title,
                Some(u64::from(count)),
            ));
        }
        Ok(count)
    }

    /// Upstream `xmallocz` under `GIT_ALLOC_LIMIT`, checking the allocation itself rather
    /// than asking the allocator for a declared size.
    fn check_alloc(&self, size: u64) -> Result<()> {
        let amount = size
            .checked_add(1)
            .ok_or_else(|| Error::fatal("Data too large to fit into virtual memory space."))?;
        if let Some(limit) = self.options.alloc_limit
            && amount > limit
        {
            return Err(Error::fatal(format!(
                "attempting to allocate {amount} over limit {limit}"
            )));
        }
        Ok(())
    }

    fn flush_notices(&mut self) -> Result<()> {
        self.odb
            .notices()
            .write_to(self.stderr)
            .map_err(|error| Error::fatal(format!("write error: {}", errno_text(&error))))
    }

    fn report_error(&mut self, text: &[u8]) -> Result<()> {
        self.flush_notices()?;
        let mut write = || -> io::Result<()> {
            self.stderr.write_all(b"error: ")?;
            self.stderr.write_all(text)?;
            self.stderr.write_all(b"\n")?;
            self.stderr.flush()
        };
        write().map_err(|error| Error::fatal(format!("write error: {}", errno_text(&error))))
    }

    fn inflate_loop(&mut self, size: u64, collect: bool, data: &mut Vec<u8>) -> Result<Inflated> {
        let mut reader = crate::zlib::Reader::new(&mut self.input);
        let mut chunk = vec![0u8; CHUNK];
        let mut total = 0_u64;
        let outcome = loop {
            if reader.finished() {
                break Ok(if total == size {
                    Inflated::Done
                } else {
                    Inflated::Error { code: 1 }
                });
            }
            let remaining = size.saturating_sub(total);
            let room = usize::try_from(remaining.min(CHUNK as u64)).unwrap_or(CHUNK);
            let before = reader.consumed();
            match reader.read(&mut chunk[..room]) {
                Ok(0) => {
                    if reader.finished() {
                        break Ok(if total == size {
                            Inflated::Done
                        } else {
                            Inflated::Error { code: 1 }
                        });
                    }
                    if reader.consumed() == before {
                        break Ok(Inflated::Error { code: -5 });
                    }
                }
                Ok(count) => {
                    total += count as u64;
                    if collect {
                        data.extend_from_slice(&chunk[..count]);
                    }
                }
                Err(error) => break Ok(Inflated::Error { code: code_of(&error) }),
            }
        };
        let input = reader.into_inner();
        if let Some(failure) = input.take_failure() {
            return Err(failure);
        }
        outcome
    }

    fn get_data(&mut self, size: u64) -> Result<Option<Vec<u8>>> {
        let bufsize = if self.options.dry_run && size > DRY_RUN_BUFFER {
            DRY_RUN_BUFFER
        } else {
            size
        };
        self.check_alloc(bufsize)?;
        let mut data = Vec::new();
        let collect = !self.options.dry_run;
        let inflated = self.inflate_loop(size, collect, &mut data)?;
        match inflated {
            Inflated::Done => Ok(collect.then_some(data)),
            Inflated::Error { code } => {
                let text = format!("inflate returned {code}");
                if !self.options.recover {
                    return Err(Error::failed(text));
                }
                self.report_error(text.as_bytes())?;
                self.has_errors = true;
                Ok(None)
            }
        }
    }

    fn unpack_one(&mut self, nr: usize) -> Result<()> {
        let offset = self.input.consumed();
        self.slots.push(Slot { offset, oid: None, held: false });
        let first = self.input.take_byte()?;
        let type_code = (first >> 4) & 7;
        let mut size = u64::from(first & 15);
        let (mut byte, mut shift) = (first, 4);
        while byte & 0x80 != 0 {
            if shift > u64::BITS - 7 {
                return Err(Error::fatal("object size too large for this platform"));
            }
            byte = self.input.take_byte()?;
            size = size.wrapping_add(u64::from(byte & 0x7f) << shift);
            shift += 7;
        }
        let kind = match type_code {
            1 => Some(ObjectKind::Commit),
            2 => Some(ObjectKind::Tree),
            3 => Some(ObjectKind::Blob),
            4 => Some(ObjectKind::Tag),
            _ => None,
        };
        if let Some(kind) = kind {
            if kind == ObjectKind::Blob
                && !self.options.dry_run
                && size > self.options.big_file_threshold
            {
                return self.stream_blob(size, nr);
            }
            if let Some(buf) = self.get_data(size)? {
                self.write_object(nr, kind, buf)?;
            }
            return Ok(());
        }
        match type_code {
            6 | 7 => self.unpack_delta_entry(type_code, size, nr),
            other => {
                let text = format!("bad object type {other}");
                if !self.options.recover {
                    return Err(Error::failed(text));
                }
                self.report_error(text.as_bytes())?;
                self.has_errors = true;
                Ok(())
            }
        }
    }

    fn stream_blob(&mut self, size: u64, nr: usize) -> Result<()> {
        let mut data = Vec::new();
        match self.inflate_loop(size, true, &mut data)? {
            Inflated::Done => {}
            Inflated::Error { code } => {
                return Err(Error::fatal(format!("inflate returned ({code})")));
            }
        }
        let oid = self
            .writer
            .write(ObjectKind::Blob, &data, || Error::fatal("failed to write object in stream"))?;
        self.slots[nr].oid = Some(oid);
        if self.options.strict {
            self.written.insert(oid);
        }
        self.flush_notices()
    }
}

fn code_of(error: &io::Error) -> i32 {
    match error.kind() {
        io::ErrorKind::InvalidData => -3,
        io::ErrorKind::UnexpectedEof => -5,
        _ => -3,
    }
}

impl Unpacker<'_> {
    fn unpack_delta_entry(&mut self, type_code: u8, delta_size: u64, nr: usize) -> Result<()> {
        let base_oid: Oid;
        let delta_data: Vec<u8>;
        if type_code == 7 {
            let oid = self.input.take_oid()?;
            let Some(data) = self.get_data(delta_size)? else { return Ok(()) };
            let exists = match self.odb.info(&oid) {
                Ok(Some(_)) => true,
                Ok(None) => false,
                Err(ReadError::Failed(error)) => return Err(error),
                Err(ReadError::Corrupt(summary)) => return Err(Error::Fatal(summary)),
            };
            if !exists {
                return match self.resolve_against_held(nr, &oid, data)? {
                    Some(data) => {
                        self.slots[nr].oid = None;
                        self.deltas.push(PendingDelta {
                            nr,
                            base_oid: Some(oid),
                            base_offset: 0,
                            delta: data,
                        });
                        Ok(())
                    }
                    None => Ok(()),
                };
            }
            base_oid = oid;
            delta_data = data;
        } else {
            let mut byte = self.input.take_byte()?;
            let mut distance = u64::from(byte & 127);
            while byte & 128 != 0 {
                distance = distance.wrapping_add(1);
                if distance == 0 || (distance >> (u64::BITS - 7)) != 0 {
                    return Err(Error::fatal("offset value overflow for delta base object"));
                }
                byte = self.input.take_byte()?;
                distance = (distance << 7) + u64::from(byte & 127);
            }
            let here = self.slots[nr].offset;
            if distance == 0 || distance >= here {
                return Err(Error::fatal("offset value out of bound for delta base object"));
            }
            let base_offset = here - distance;
            let Some(data) = self.get_data(delta_size)? else { return Ok(()) };
            let mut found = None;
            let (mut lo, mut hi) = (0_usize, nr);
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let at = self.slots[mid].offset;
                if base_offset < at {
                    hi = mid;
                } else if base_offset > at {
                    lo = mid + 1;
                } else {
                    found = self.slots[mid].oid;
                    break;
                }
            }
            let Some(oid) = found else {
                self.slots[nr].oid = None;
                self.deltas.push(PendingDelta {
                    nr,
                    base_oid: None,
                    base_offset,
                    delta: data,
                });
                return Ok(());
            };
            base_oid = oid;
            delta_data = data;
        }
        if let Some(delta) = self.resolve_against_held(nr, &base_oid, delta_data)? {
            let base = match self.odb.read(&base_oid) {
                Ok(Some(base)) => base,
                Ok(None) => {
                    let text = format!("failed to read delta-pack base object {base_oid}");
                    if !self.options.recover {
                        return Err(Error::failed(text));
                    }
                    self.report_error(text.as_bytes())?;
                    self.has_errors = true;
                    return Ok(());
                }
                Err(ReadError::Failed(error)) => return Err(error),
                Err(ReadError::Corrupt(summary)) => return Err(Error::Fatal(summary)),
            };
            self.resolve_delta(nr, base.kind, &base.data, delta)?;
        }
        Ok(())
    }

    /// Resolves a delta against an object that `--strict` holds in memory. Returns the delta
    /// back when no held object is its base.
    fn resolve_against_held(
        &mut self,
        nr: usize,
        base_oid: &Oid,
        delta: Vec<u8>,
    ) -> Result<Option<Vec<u8>>> {
        let Some((kind, base)) = self.held.get(base_oid).cloned() else {
            return Ok(Some(delta));
        };
        self.resolve_delta(nr, kind, &base, delta)?;
        Ok(None)
    }

    fn resolve_delta(
        &mut self,
        nr: usize,
        kind: ObjectKind,
        base: &[u8],
        delta: Vec<u8>,
    ) -> Result<()> {
        if let Some((_, result_size)) = super::delta_sizes(&delta) {
            self.check_alloc(result_size)?;
        }
        match super::patch(base, &delta) {
            Ok(result) => self.write_object(nr, kind, result),
            Err(problem) => {
                if let Some(detail) = problem.detail() {
                    self.report_error(detail.as_bytes())?;
                }
                Err(Error::fatal("failed to apply delta"))
            }
        }
    }

    fn write_object(&mut self, nr: usize, kind: ObjectKind, data: Vec<u8>) -> Result<()> {
        if !self.options.strict {
            let oid = self.writer.write(kind, &data, || Error::fatal("failed to write object"))?;
            self.slots[nr].oid = Some(oid);
            self.flush_notices()?;
            return self.added_object(nr, kind, &data);
        }
        if kind == ObjectKind::Blob {
            let oid = self.writer.write(kind, &data, || Error::fatal("failed to write object"))?;
            self.slots[nr].oid = Some(oid);
            self.written.insert(oid);
            self.flush_notices()?;
            return self.added_object(nr, kind, &data);
        }
        let oid = object::hash_object(self.options.hash, kind, &data)?;
        self.slots[nr].oid = Some(oid);
        self.added_object(nr, kind, &data)?;
        match kind {
            ObjectKind::Commit => {
                if let Err(problem) = Commit::parse(&oid, &data) {
                    if let Error::Fatal(text) = problem {
                        self.report_error(&text)?;
                    }
                    return Err(Error::fatal("invalid commit"));
                }
            }
            ObjectKind::Tag => {
                let parsed = Tag::parse(&oid, &data);
                if let Err(Error::Fatal(text)) = &parsed {
                    self.report_error(text)?;
                }
                if !matches!(parsed, Ok(Some(_))) {
                    return Err(Error::fatal("invalid tag"));
                }
            }
            ObjectKind::Tree | ObjectKind::Blob => {}
        }
        self.held.insert(oid, (kind, Rc::new(data)));
        self.slots[nr].held = true;
        Ok(())
    }

    fn added_object(&mut self, nr: usize, kind: ObjectKind, data: &[u8]) -> Result<()> {
        let oid = self.slots[nr].oid;
        let offset = self.slots[nr].offset;
        let mut index = self.deltas.len();
        while index > 0 {
            index -= 1;
            let info = &self.deltas[index];
            let matches = info.base_oid.is_some_and(|base| Some(base) == oid)
                || (info.base_offset != 0 && info.base_offset == offset);
            if !matches {
                continue;
            }
            let pending = self.deltas.remove(index);
            self.resolve_delta(pending.nr, kind, data, pending.delta)?;
            index = self.deltas.len();
        }
        Ok(())
    }

    fn write_rest(&mut self) -> Result<()> {
        let count = self.slots.len();
        for index in 0..count {
            if !self.slots[index].held {
                continue;
            }
            let Some(oid) = self.slots[index].oid else { continue };
            if self.written.contains(&oid) {
                continue;
            }
            let Some((kind, data)) = self.held.get(&oid).cloned() else { continue };
            self.check_and_write_held(&oid, kind, data, &oid)?;
        }
        Ok(())
    }

    fn fsck_finish(&mut self) -> Result<()> {
        let odb = self.odb;
        let notices = odb.notices().clone();
        let mut read = |oid: &Oid| match odb.read(oid) {
            Ok(Some(object)) => Ok(Some(object)),
            Ok(None) | Err(ReadError::Corrupt(_)) => Ok(None),
            Err(ReadError::Failed(error)) => Err(error),
        };
        let failed = self
            .checker
            .finish(&mut read, &mut |problem| fsck_object::record(&notices, problem))?;
        self.flush_notices()?;
        if failed {
            return Err(Error::fatal("fsck error in pack objects"));
        }
        Ok(())
    }

    fn check_and_write_held(
        &mut self,
        oid: &Oid,
        kind: ObjectKind,
        data: Rc<Vec<u8>>,
        root: &Oid,
    ) -> Result<()> {
        let notices = self.odb.notices().clone();
        let failed = self.checker.check(oid, kind, Some(data.as_slice()), &mut |problem| {
            fsck_object::record(&notices, problem)
        })?;
        self.flush_notices()?;
        if failed {
            return Err(Error::fatal("fsck error in packed object"));
        }
        self.walk_held(oid, kind, &data, root)?;
        self.writer
            .write(kind, data.as_slice(), || Error::fatal(format!("failed to write object {oid}")))?;
        self.written.insert(*oid);
        self.flush_notices()
    }

    fn walk_held(&mut self, oid: &Oid, kind: ObjectKind, data: &[u8], root: &Oid) -> Result<()> {
        match kind {
            ObjectKind::Blob => Ok(()),
            ObjectKind::Tree => {
                for (index, entry) in tree::entries(data, self.options.hash).enumerate() {
                    let entry = match entry {
                        Ok(entry) => entry,
                        Err(_) if index > 0 => break,
                        Err(_) => {
                            return Err(Error::fatal(format!("Error on reachable objects of {root}")));
                        }
                    };
                    let mode = entry.mode;
                    if mode == Mode::GITLINK {
                        continue;
                    } else if mode == Mode::DIRECTORY {
                        self.walk_reference(
                            &entry.oid,
                            Some(ObjectKind::Tree),
                            Some(ObjectKind::Tree),
                            root,
                        )?;
                    } else if mode == Mode::FILE
                        || mode == Mode::EXECUTABLE
                        || mode == Mode::SYMLINK
                    {
                        self.walk_reference(
                            &entry.oid,
                            Some(ObjectKind::Blob),
                            Some(ObjectKind::Blob),
                            root,
                        )?;
                    } else {
                        return Err(Error::fatal(format!("Error on reachable objects of {root}")));
                    }
                }
                Ok(())
            }
            ObjectKind::Commit => {
                let mut headers = Commit::parse(oid, data)
                    .map_err(|_| Error::fatal(format!("Error on reachable objects of {root}")))?;
                self.options.grafts.apply(oid, &mut headers)?;
                self.walk_reference(&headers.tree, Some(ObjectKind::Tree), Some(ObjectKind::Tree), root)?;
                for parent in headers.parents {
                    self.walk_reference(
                        &parent,
                        Some(ObjectKind::Commit),
                        Some(ObjectKind::Commit),
                        root,
                    )?;
                }
                Ok(())
            }
            ObjectKind::Tag => {
                let tag = Tag::parse(oid, data)
                    .ok()
                    .flatten()
                    .ok_or_else(|| Error::fatal(format!("Error on reachable objects of {root}")))?;
                self.walk_reference(&tag.target, None, Some(tag.kind), root)
            }
        }
    }

    fn walk_reference(
        &mut self,
        oid: &Oid,
        held_expected: Option<ObjectKind>,
        odb_expected: Option<ObjectKind>,
        root: &Oid,
    ) -> Result<()> {
        if self.written.contains(oid) {
            return Ok(());
        }
        if let Some((kind, data)) = self.held.get(oid).cloned() {
            if let Some(expected) = held_expected
                && kind != expected
            {
                return Err(Error::fatal(format!("Error on reachable objects of {root}")));
            }
            return self.check_and_write_held(oid, kind, data, root);
        }
        let info = match self.odb.info(oid) {
            Ok(Some(info)) => info,
            Ok(None) => return Err(Error::fatal("object of unexpected type")),
            Err(ReadError::Failed(error)) => return Err(error),
            Err(ReadError::Corrupt(summary)) => return Err(Error::Fatal(summary)),
        };
        if let Some(expected) = odb_expected
            && info.kind != expected
        {
            return Err(Error::fatal("object of unexpected type"));
        }
        self.written.insert(*oid);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::odb::tests::Fixture;
    use crate::pack::tests::{Packed, append, body, seal};

    fn options(hash: HashKind) -> UnpackOptions {
        UnpackOptions {
            grafts: Grafts::default(),
            hash,
            dry_run: false,
            recover: false,
            strict: false,
            fsck: FsckOptions::new(hash, true),
            max_input_size: None,
            start: Vec::new(),
            big_file_threshold: 512 * 1024 * 1024,
            alloc_limit: None,
            quiet: true,
            progress_title: "Unpacking objects",
        }
    }

    #[test]
    fn input_hashes_used_bytes_and_leaves_read_ahead() {
        let mut source = b"cdef".as_slice();
        let mut input = Input::new(&mut source, HashKind::Sha1, b"ab".to_vec(), None).unwrap();
        assert_eq!(input.take_bytes(2).unwrap(), b"ab");
        assert_eq!(input.take_byte().unwrap(), b'c');
        assert_eq!(input.rest(), b"def");
        let expected = {
            let mut hasher = HashKind::Sha1.hasher();
            hasher.update(b"abc");
            hasher.finish().unwrap()
        };
        assert_eq!(input.finish_checksum().unwrap(), expected);
    }

    #[test]
    fn unpack_writes_plain_and_delta_objects() {
        let hash = HashKind::Sha1;
        let fixture = Fixture::new("unpack-plain-delta", hash);
        let base = b"hello".as_slice();
        let delta = append(base, b"!");
        let (pack, _) = seal(
            body(&[Packed::Plain(ObjectKind::Blob, base), Packed::Offset(0, delta)]).0,
            hash,
        );
        let odb = fixture.odb();
        let writer = loose::Writer::open(&odb, &fixture.repository.config, &fixture.environment).unwrap();
        let mut source = pack.as_slice();
        let mut out = Vec::new();
        let mut stderr = Vec::new();
        let status = run(
            &options(hash),
            &odb,
            &writer,
            &mut source,
            &fixture.environment,
            &mut |bytes| {
                out.extend_from_slice(bytes);
                Ok(())
            },
            &mut stderr,
        )
        .unwrap();
        assert_eq!(status, 0);
        assert!(out.is_empty());
        let expected_objects: [&[u8]; 2] = [base, b"hello!"];
        for expected in expected_objects {
            let oid = object::hash_object(hash, ObjectKind::Blob, expected).unwrap();
            let found = odb.read_verified(&oid).unwrap().unwrap();
            assert_eq!((found.kind, found.data), (ObjectKind::Blob, expected.to_vec()));
        }
    }

    #[test]
    fn pack_header_option_supplies_the_first_bytes() {
        let hash = HashKind::Sha1;
        let (pack, _) = seal(body(&[Packed::Plain(ObjectKind::Blob, b"data")]).0, hash);
        let fixture = Fixture::new("unpack-pack-header", hash);
        let odb = fixture.odb();
        let writer = loose::Writer::open(&odb, &fixture.repository.config, &fixture.environment).unwrap();
        let mut options = options(hash);
        options.start = pack[..12].to_vec();
        let mut source = &pack[12..];
        let mut stderr = Vec::new();
        let status = run(
            &options,
            &odb,
            &writer,
            &mut source,
            &fixture.environment,
            &mut |_| Ok(()),
            &mut stderr,
        )
        .unwrap();
        assert_eq!(status, 0);
        let oid = object::hash_object(hash, ObjectKind::Blob, b"data").unwrap();
        assert_eq!(odb.read_verified(&oid).unwrap().unwrap().data, b"data");
    }
}
