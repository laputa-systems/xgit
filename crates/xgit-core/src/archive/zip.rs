//! Zip output: upstream `archive-zip.c` policy over rawzip's ZIP/ZIP64 serializer.

use std::fmt;
use std::io::{self, Write as _};

use rawzip::extra_fields::ExtraFieldId;
use rawzip::path::{EntryPath, ZipFilePath};
use rawzip::time::{DosDateTime, UtcDateTime};
use rawzip::{
    CompressionMethod, DataDescriptorOutput, Header, KnownEntry, ZipArchiveWriter,
};
use zlib_rs::{Deflate, DeflateConfig, DeflateFlush, Status};

use crate::date::date_overflows;
use crate::oid::Oid;
use crate::system::to_local_time;
use crate::tree::Mode;
use crate::{Error, Result};

use super::Output;

pub struct ZipArchive<'a> {
    writer: ZipArchiveWriter<OutputSink<'a>>,
    dos: DosDateTime,
    extra_mtime: Option<[u8; 5]>,
    compression_level: i32,
}

impl<'a> ZipArchive<'a> {
    pub fn new(out: Box<dyn Output + 'a>, time: i64, compression_level: i32) -> Result<Self> {
        let dos = dos_datetime(time)?;
        let mut extra_mtime = None;
        if time <= 0x7fff_ffff {
            let mut payload = [0u8; 5];
            payload[0] = 1;
            payload[1..].copy_from_slice(&(time as u32).to_le_bytes());
            extra_mtime = Some(payload);
        }
        Ok(Self {
            writer: ZipArchiveWriter::new(OutputSink { output: out }),
            dos,
            extra_mtime,
            compression_level,
        })
    }

    pub fn write_entry(
        &mut self,
        oid: &Oid,
        path: &[u8],
        mode: Mode,
        buffer: Option<&[u8]>,
        size: u64,
        binary: Option<bool>,
    ) -> Result<()> {
        if !path.iter().all(|&byte| byte < 0x80) && std::str::from_utf8(path).is_err() {
            let mut line = b"warning: path is not valid UTF-8: ".to_vec();
            line.extend_from_slice(path);
            line.push(b'\n');
            let _ = std::io::stderr().lock().write_all(&line);
        }
        if path.len() > 0xffff {
            let text = if path.len() == 1 {
                format!("path too long (1 char, SHA1: {oid}): ")
            } else {
                format!("path too long ({} chars, SHA1: {oid}): ", path.len())
            };
            let mut message = text.into_bytes();
            message.extend_from_slice(path);
            return Err(Error::failed(message));
        }
        let bits = u32::from(mode.bits());
        let kind = bits & 0o170000;
        if kind == 0o040000 || kind == 0o160000 {
            return self.write_dir_like(path);
        }
        if kind != 0o100000 && kind != 0o120000 {
            let text = format!("unsupported file mode: 0{o:o} (SHA1: ", o = bits);
            return Err(Error::failed(
                [text.as_bytes(), oid.to_string().as_bytes(), b")"].concat(),
            ));
        }
        let attr2 = if kind == 0o120000 {
            (bits | 0o777) << 16
        } else if bits & 0o111 != 0 {
            bits << 16
        } else {
            0
        };
        let creator_version = if kind == 0o120000 || bits & 0o111 != 0 { 0x0317 } else { 0 };
        let internal = match binary {
            None => 0u16,
            Some(false) => 1,
            Some(true) => 0,
        };
        let Some(content) = buffer else {
            return Err(Error::unsupported("streaming zip entries"));
        };
        let crc = zlib_rs::crc32::crc32(0, content);
        let mut method = CompressionMethod::STORE;
        if kind == 0o100000 && self.compression_level != 0 && size > 0 {
            method = CompressionMethod::DEFLATE;
        }
        let mut deflated = None;
        let mut compressed_size = if method == CompressionMethod::DEFLATE { 0 } else { size };
        if method == CompressionMethod::DEFLATE {
            match deflate_raw(content, self.compression_level) {
                Some(compressed) if (compressed.len() as u64) < size => {
                    compressed_size = compressed.len() as u64;
                    deflated = Some(compressed);
                }
                _ => {
                    method = CompressionMethod::STORE;
                    compressed_size = size;
                }
            }
        }
        let payload: &[u8] = match &deflated {
            Some(compressed) => compressed,
            None => content,
        };
        let need_zip64 = size > 0xffff_ffff || compressed_size > 0xffff_ffff;
        let version_needed = if need_zip64 { 45 } else { 10 };
        let builder = self
            .writer
            .new_file(entry_path(path))
            .compression_method(method)
            .known_entry(KnownEntry::new(crc, compressed_size, size))
            .dos_datetime(self.dos)
            .auto_extended_timestamp(false)
            .version_made_by(creator_version)
            .version_needed(version_needed)
            .internal_attributes(internal)
            .external_attributes(attr2);
        let builder = match &self.extra_mtime {
            Some(payload) => builder
                .extra_field(
                    ExtraFieldId::EXTENDED_TIMESTAMP,
                    payload,
                    Header::LOCAL | Header::CENTRAL,
                )
                .map_err(zip_error)?,
            None => builder,
        };
        let (mut entry, _config) = builder.start().map_err(zip_error)?;
        if compressed_size > 0 {
            entry.write_all(payload).map_err(output_io_error)?;
        }
        entry
            .finish(DataDescriptorOutput::new(crc, size))
            .map_err(zip_error)?;
        Ok(())
    }

    fn write_dir_like(&mut self, path: &[u8]) -> Result<()> {
        let builder = self
            .writer
            .new_dir(entry_path(path))
            .dos_datetime(self.dos)
            .auto_extended_timestamp(false)
            .version_made_by(0)
            .version_needed(10)
            .internal_attributes(0)
            .external_attributes(16);
        let builder = match &self.extra_mtime {
            Some(payload) => builder
                .extra_field(
                    ExtraFieldId::EXTENDED_TIMESTAMP,
                    payload,
                    Header::LOCAL | Header::CENTRAL,
                )
                .map_err(zip_error)?,
            None => builder,
        };
        builder.create().map_err(zip_error)?;
        Ok(())
    }

    pub fn finish(mut self, commit_oid: Option<Oid>) -> Result<()> {
        if let Some(oid) = commit_oid {
            self.writer.set_comment(oid.to_string().into_bytes());
        }
        let mut sink = self.writer.finish().map_err(zip_error)?;
        sink.output.finish()
    }
}

struct OutputSink<'a> {
    output: Box<dyn Output + 'a>,
}

impl io::Write for OutputSink<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self.output.write_all(bytes) {
            Ok(()) => Ok(bytes.len()),
            Err(error) => Err(io::Error::other(OutputFailure(error))),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct OutputFailure(Error);

impl fmt::Debug for OutputFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("archive output failed")
    }
}

impl fmt::Display for OutputFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("archive output failed")
    }
}

impl std::error::Error for OutputFailure {}

fn output_failure(error: &io::Error) -> Option<Error> {
    error.get_ref()?.downcast_ref::<OutputFailure>().map(|failure| failure.0.clone())
}

fn output_io_error(error: io::Error) -> Error {
    output_failure(&error).unwrap_or_else(|| Error::fatal(format!("zip archive: {error}")))
}

fn zip_error(error: rawzip::Error) -> Error {
    if let rawzip::ErrorKind::IO(io_error) = error.kind()
        && let Some(error) = output_failure(io_error)
    {
        return error;
    }
    Error::fatal(format!("zip archive: {error}"))
}

fn entry_path(path: &[u8]) -> EntryPath<'_> {
    if path.iter().all(|&byte| byte < 0x80) {
        return EntryPath::verbatim(path);
    }
    let Ok(text) = std::str::from_utf8(path) else {
        return EntryPath::verbatim(path);
    };
    let normalized = ZipFilePath::from_str(text);
    if normalized.as_str().as_bytes() == path {
        EntryPath::from(normalized)
    } else {
        EntryPath::verbatim(path)
    }
}

fn dos_datetime(timestamp: i64) -> Result<DosDateTime> {
    if date_overflows(timestamp) {
        return Err(Error::fatal(format!("timestamp too large for this system: {timestamp}")));
    }
    let Some(local) = to_local_time(timestamp) else {
        return Err(Error::fatal(format!("timestamp too large for this system: {timestamp}")));
    };
    let month = local.month as u8;
    let day = local.day as u8;
    let hour = local.hour as u8;
    let minute = local.minute as u8;
    let second = local.second as u8;
    let year = u16::try_from(local.year).ok();
    if let Some(dos) = year.and_then(|year| {
        DosDateTime::from_components(year, month, day, hour, minute, second)
    }) {
        return Ok(dos);
    }
    let clamped = local.year.clamp(1980, 2107) as u16;
    let utc = UtcDateTime::from_components(clamped, month, day, hour, minute, second, 0)
        .ok_or_else(|| Error::fatal(format!("timestamp too large for this system: {timestamp}")))?;
    Ok(DosDateTime::from(&utc))
}

fn deflate_raw(data: &[u8], level: i32) -> Option<Vec<u8>> {
    let config = DeflateConfig { level, window_bits: -15, ..DeflateConfig::default() };
    let mut deflate = Deflate::new_with_config(config);
    let mut out = vec![0u8; zlib_rs::compress_bound(data.len()).max(64)];
    let mut input = data;
    for _ in 0..1024 {
        let produced = deflate.total_out() as usize;
        let status = deflate.compress(input, &mut out[produced..], DeflateFlush::Finish).ok()?;
        input = &data[(deflate.total_in() as usize).min(data.len())..];
        if status == Status::StreamEnd {
            out.truncate(deflate.total_out() as usize);
            return Some(out);
        }
    }
    None
}
