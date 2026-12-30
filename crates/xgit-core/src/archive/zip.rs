//! Zip output: upstream `archive-zip.c` policy over rawzip's ZIP/ZIP64 serializer.

use std::fmt;
use std::io::{self, Read as _, Write as _};

use rawzip::extra_fields::ExtraFieldId;
use rawzip::path::EntryPath;
use rawzip::time::DosDateTime;
use rawzip::{
    CompressionMethod, DataDescriptorOutput, Header, KnownEntry, ZipArchiveWriter,
};
use zlib_rs::{Deflate, DeflateConfig, DeflateFlush, Status};

use crate::date::date_overflows;
use crate::odb::ObjectStream;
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
        stream: Option<ObjectStream>,
        size: u64,
        binary: Option<bool>,
    ) -> Result<()> {
        let utf8 = if path.iter().all(|&byte| byte < 0x80) {
            false
        } else if std::str::from_utf8(path).is_ok() {
            true
        } else {
            let mut line = b"warning: path is not valid UTF-8: ".to_vec();
            line.extend_from_slice(path);
            line.push(b'\n');
            let _ = std::io::stderr().lock().write_all(&line);
            false
        };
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
            return self.write_dir_like(path, utf8);
        }
        if kind != 0o100000 && kind != 0o120000 {
            let text = format!("unsupported file mode: 0{o:o} (SHA1: ", o = bits);
            return Err(Error::failed(
                [text.as_bytes(), oid.to_string().as_bytes(), b")"].concat(),
            ));
        }
        let Some(content) = buffer else {
            let Some(stream) = stream else {
                return Err(Error::unsupported("streaming zip entries"));
            };
            return self.write_stream_entry(path, utf8, mode, size, binary, stream);
        };
        let (attr2, creator_version) = mode_attributes(bits, kind);
        let internal = match binary {
            None => 0u16,
            Some(false) => 1,
            Some(true) => 0,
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
            .new_file(EntryPath::verbatim(path))
            .utf8_flag(utf8)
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

    fn write_stream_entry(
        &mut self,
        path: &[u8],
        utf8: bool,
        mode: Mode,
        size: u64,
        binary: Option<bool>,
        mut stream: ObjectStream,
    ) -> Result<()> {
        let bits = u32::from(mode.bits());
        let kind = bits & 0o170000;
        let (attr2, creator_version) = mode_attributes(bits, kind);
        let mut method = CompressionMethod::STORE;
        if kind == 0o100000 && self.compression_level != 0 && size > 0 {
            method = CompressionMethod::DEFLATE;
        }
        let mut prefix = Vec::new();
        let binary = match binary {
            Some(binary) => binary,
            None => {
                let mut sniff = [0u8; 8000];
                let mut filled = 0;
                while filled < sniff.len() {
                    let count = stream.read(&mut sniff[filled..]).map_err(|_| Error::Status(255))?;
                    if count == 0 {
                        break;
                    }
                    filled += count;
                }
                prefix.extend_from_slice(&sniff[..filled]);
                sniff[..filled].contains(&0)
            }
        };
        let internal = if binary { 0u16 } else { 1u16 };
        let version_needed = if size > 0x7fff_ffff { 45 } else { 10 };
        let builder = self
            .writer
            .new_file(EntryPath::verbatim(path))
            .utf8_flag(utf8)
            .compression_method(method)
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
        let mut scratch = vec![0u8; 64 * 1024];
        let mut crc = 0u32;
        let mut deflate = if method == CompressionMethod::DEFLATE {
            Some(Deflate::new_with_config(DeflateConfig {
                level: self.compression_level,
                window_bits: -15,
                ..DeflateConfig::default()
            }))
        } else {
            None
        };
        feed_stream(&mut entry, &mut deflate, &mut scratch, &prefix, &mut crc)?;
        let mut buffer = [0u8; 16 * 1024];
        loop {
            let count = stream.read(&mut buffer).map_err(|_| Error::Status(255))?;
            if count == 0 {
                break;
            }
            feed_stream(&mut entry, &mut deflate, &mut scratch, &buffer[..count], &mut crc)?;
        }
        if let Some(deflate) = deflate.as_mut() {
            finish_stream_deflate(&mut entry, deflate, &mut scratch)?;
        }
        entry
            .finish(DataDescriptorOutput::new(crc, size))
            .map_err(zip_error)?;
        Ok(())
    }

    fn write_dir_like(&mut self, path: &[u8], utf8: bool) -> Result<()> {
        let builder = self
            .writer
            .new_dir(EntryPath::verbatim(path))
            .utf8_flag(utf8)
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

fn dos_datetime(timestamp: i64) -> Result<DosDateTime> {
    if date_overflows(timestamp) {
        return Err(Error::fatal(format!("timestamp too large for this system: {timestamp}")));
    }
    let Some(local) = to_local_time(timestamp) else {
        return Err(Error::fatal(format!("timestamp too large for this system: {timestamp}")));
    };
    let date = local.day + local.month * 32 + (local.year - 1980) * 512;
    let time = local.second / 2 + local.minute * 32 + local.hour * 2048;
    Ok(DosDateTime::from_raw(time as u16, date as u16))
}

fn mode_attributes(bits: u32, kind: u32) -> (u32, u16) {
    let attr2 = if kind == 0o120000 {
        (bits | 0o777) << 16
    } else if bits & 0o111 != 0 {
        bits << 16
    } else {
        0
    };
    let creator_version = if kind == 0o120000 || bits & 0o111 != 0 { 0x0317 } else { 0 };
    (attr2, creator_version)
}

fn feed_stream<W: io::Write>(
    out: &mut W,
    deflate: &mut Option<Deflate>,
    scratch: &mut [u8],
    mut chunk: &[u8],
    crc: &mut u32,
) -> Result<()> {
    if chunk.is_empty() {
        return Ok(());
    }
    *crc = zlib_rs::crc32::crc32(*crc, chunk);
    let Some(deflate) = deflate.as_mut() else {
        out.write_all(chunk).map_err(output_io_error)?;
        return Ok(());
    };
    while !chunk.is_empty() {
        let before_in = deflate.total_in();
        let before_out = deflate.total_out();
        deflate
            .compress(chunk, scratch, DeflateFlush::NoFlush)
            .map_err(|_| Error::fatal("deflate error"))?;
        let consumed = usize::try_from(deflate.total_in() - before_in).unwrap_or(usize::MAX);
        let produced = usize::try_from(deflate.total_out() - before_out).unwrap_or(usize::MAX);
        if produced > 0 {
            out.write_all(&scratch[..produced]).map_err(output_io_error)?;
        }
        chunk = &chunk[consumed.min(chunk.len())..];
        if consumed == 0 && produced == 0 {
            return Err(Error::fatal("deflate error"));
        }
    }
    Ok(())
}

fn finish_stream_deflate<W: io::Write>(
    out: &mut W,
    deflate: &mut Deflate,
    scratch: &mut [u8],
) -> Result<()> {
    for _ in 0..1024 {
        let before_out = deflate.total_out();
        let status = deflate
            .compress(&[], scratch, DeflateFlush::Finish)
            .map_err(|_| Error::fatal("deflate error"))?;
        let produced = usize::try_from(deflate.total_out() - before_out).unwrap_or(usize::MAX);
        if produced > 0 {
            out.write_all(&scratch[..produced]).map_err(output_io_error)?;
        }
        if status == Status::StreamEnd {
            return Ok(());
        }
        if produced == 0 {
            return Err(Error::fatal("deflate error"));
        }
    }
    Err(Error::fatal("deflate error"))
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    use crate::oid::HashKind;

    struct Capture(Rc<RefCell<Vec<u8>>>);

    impl Output for Capture {
        fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
            self.0.borrow_mut().extend_from_slice(bytes);
            Ok(())
        }
    }

    fn open(time: i64, level: i32) -> (ZipArchive<'static>, Rc<RefCell<Vec<u8>>>) {
        let bytes = Rc::new(RefCell::new(Vec::new()));
        let archive = ZipArchive::new(Box::new(Capture(bytes.clone())), time, level).unwrap();
        (archive, bytes)
    }

    fn oid() -> Oid {
        Oid::from_raw(HashKind::Sha1, &[0u8; 20]).unwrap()
    }

    fn le16(bytes: &[u8], at: usize) -> u16 {
        u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap())
    }

    fn le32(bytes: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
    }

    const LATE: i64 = 0x8000_0000;

    #[test]
    fn pre_1980_timestamp_writes_gits_raw_dos_date() {
        let (mut zip, bytes) = open(0, 6);
        zip.write_entry(&oid(), b"f", Mode::FILE, Some(b"hi\n"), None, 3, Some(true)).unwrap();
        zip.finish(None).unwrap();
        let bytes = bytes.borrow();
        assert_eq!(&bytes[0..4], b"PK\x03\x04");
        assert_eq!(le16(&bytes, 4), 10);
        assert_eq!(le16(&bytes, 6), 0);
        assert_eq!(le16(&bytes, 8), 0);
        assert_eq!(le32(&bytes, 18), 3);
        let local = to_local_time(0).unwrap();
        assert!(local.year < 1980);
        let date = (local.day + local.month * 32 + (local.year - 1980) * 512) as u16;
        let time = (local.second / 2 + local.minute * 32 + local.hour * 2048) as u16;
        assert_eq!(le16(&bytes, 10), time);
        assert_eq!(le16(&bytes, 12), date);
        assert_ne!(date, 0x0021);
        assert_eq!(le16(&bytes, 26), 1);
        assert_eq!(le16(&bytes, 28), 9);
        assert_eq!(&bytes[31..40], &[0x55, 0x54, 5, 0, 1, 0, 0, 0, 0]);
        let eocd = bytes.len() - 22;
        assert_eq!(le32(&bytes, eocd), 0x0605_4b50);
        let central = le32(&bytes, eocd + 16) as usize;
        assert_eq!(le32(&bytes, central), 0x0201_4b50);
        assert_eq!(le16(&bytes, central + 12), time);
        assert_eq!(le16(&bytes, central + 14), date);
        assert_eq!(le16(&bytes, central + 30), 9);
    }

    #[test]
    fn utf8_flag_keeps_exact_non_ascii_path_bytes() {
        let path = b"caf\\\xc3\xa9.txt";
        let (mut zip, bytes) = open(LATE, 6);
        zip.write_entry(&oid(), path, Mode::FILE, Some(b"text\n"), None, 5, Some(false)).unwrap();
        zip.finish(None).unwrap();
        let bytes = bytes.borrow();
        assert_eq!(le16(&bytes, 6), 0x0800);
        let name_len = le16(&bytes, 26) as usize;
        assert_eq!(name_len, path.len());
        assert_eq!(&bytes[30..30 + name_len], path);
        let eocd = bytes.len() - 22;
        let central = le32(&bytes, eocd + 16) as usize;
        assert_eq!(le16(&bytes, central + 8), 0x0800);
        let central_name_len = le16(&bytes, central + 28) as usize;
        assert_eq!(&bytes[central + 46..central + 46 + central_name_len], path);
    }

    #[test]
    fn zip64_size_threshold_follows_git_strict_greater_than() {
        let content = b"hello world hello world hello world hello world\n";
        let (mut zip, bytes) = open(LATE, 6);
        zip.write_entry(&oid(), b"boundary", Mode::FILE, Some(content), None, 0xffff_ffff, Some(true))
            .unwrap();
        zip.finish(None).unwrap();
        let bytes = bytes.borrow();
        assert_eq!(le16(&bytes, 4), 10);
        assert_eq!(le16(&bytes, 28), 0);
        let eocd = bytes.len() - 22;
        assert_eq!(le32(&bytes, eocd), 0x0605_4b50);
        assert_ne!(le32(&bytes, eocd - 20), 0x0706_4b50);
        let central = le32(&bytes, eocd + 16) as usize;
        assert_eq!(central, bytes.len() - 22 - le32(&bytes, eocd + 12) as usize);
        assert_eq!(le16(&bytes, central + 6), 10);
        assert_eq!(le32(&bytes, central + 24), 0xffff_ffff);
        assert_eq!(le16(&bytes, central + 30), 0);

        let (mut zip, bytes) = open(LATE, 6);
        zip.write_entry(&oid(), b"over", Mode::FILE, Some(content), None, 0x1_0000_0000, Some(true))
            .unwrap();
        zip.finish(None).unwrap();
        let bytes = bytes.borrow();
        assert_eq!(le16(&bytes, 4), 45);
        let name_len = le16(&bytes, 26) as usize;
        assert_eq!(le16(&bytes, 28), 20);
        let local_extra = 30 + name_len;
        assert_eq!(le16(&bytes, local_extra), 1);
        assert_eq!(le16(&bytes, local_extra + 2), 16);
        assert_eq!(
            u64::from_le_bytes(bytes[local_extra + 4..local_extra + 12].try_into().unwrap()),
            0x1_0000_0000
        );
        let eocd = bytes.len() - 22;
        assert_ne!(le32(&bytes, eocd - 20), 0x0706_4b50);
        let central = le32(&bytes, eocd + 16) as usize;
        assert_eq!(le16(&bytes, central + 6), 45);
        assert_eq!(le32(&bytes, central + 24), 0xffff_ffff);
        assert_eq!(le16(&bytes, central + 30), 12);
        let central_name_len = le16(&bytes, central + 28) as usize;
        let central_extra = central + 46 + central_name_len;
        assert_eq!(le16(&bytes, central_extra), 1);
        assert_eq!(le16(&bytes, central_extra + 2), 8);
        assert_eq!(
            u64::from_le_bytes(bytes[central_extra + 4..central_extra + 12].try_into().unwrap()),
            0x1_0000_0000
        );
    }

    #[test]
    fn zip64_directory_trailer_starts_above_65535_entries() {
        let (mut zip, bytes) = open(LATE, 6);
        for _ in 0..65535 {
            zip.write_entry(&oid(), b"d/", Mode::DIRECTORY, None, None, 0, None).unwrap();
        }
        zip.finish(None).unwrap();
        let bytes = bytes.borrow();
        let eocd = bytes.len() - 22;
        assert_eq!(le32(&bytes, eocd), 0x0605_4b50);
        assert_eq!(le16(&bytes, eocd + 8), 0xffff);
        assert_eq!(le16(&bytes, eocd + 10), 0xffff);
        assert_ne!(le32(&bytes, eocd - 20), 0x0706_4b50);

        let (mut zip, bytes) = open(LATE, 6);
        for _ in 0..65536 {
            zip.write_entry(&oid(), b"d/", Mode::DIRECTORY, None, None, 0, None).unwrap();
        }
        zip.finish(None).unwrap();
        let bytes = bytes.borrow();
        let eocd = bytes.len() - 22;
        assert_eq!(le32(&bytes, eocd), 0x0605_4b50);
        assert_eq!(le16(&bytes, eocd + 8), 0xffff);
        assert_eq!(le16(&bytes, eocd + 10), 0xffff);
        let locator = eocd - 20;
        assert_eq!(le32(&bytes, locator), 0x0706_4b50);
        let record = locator - 56;
        assert_eq!(le32(&bytes, record), 0x0606_4b50);
        assert_eq!(u64::from_le_bytes(bytes[record + 32..record + 40].try_into().unwrap()), 65536);
    }

    #[test]
    fn oversized_paths_and_streaming_entries_fail_closed() {
        let (mut zip, _bytes) = open(LATE, 6);
        let oversized = vec![b'a'; 0x10000];
        let error = zip.write_entry(&oid(), &oversized, Mode::FILE, Some(b""), None, 0, Some(true)).unwrap_err();
        match error {
            Error::Failed { message, status } => {
                assert_eq!(status, 1);
                assert!(message.starts_with(b"path too long (65536 chars, SHA1: "), "{message:?}");
            }
            other => panic!("unexpected error: {other:?}"),
        }

        let (mut zip, _bytes) = open(LATE, 6);
        let error = zip.write_entry(&oid(), b"stream", Mode::FILE, None, None, 0, Some(true)).unwrap_err();
        assert_eq!(error, Error::Unsupported(b"streaming zip entries".to_vec()));
    }

    struct Failing;

    impl Output for Failing {
        fn write_all(&mut self, _bytes: &[u8]) -> Result<()> {
            Err(Error::fatal("archive write failed"))
        }
    }

    #[test]
    fn output_failures_are_preserved_through_rawzip() {
        let mut zip = ZipArchive::new(Box::new(Failing), LATE, 6).unwrap();
        let error = zip.write_entry(&oid(), b"f", Mode::FILE, Some(b"x"), None, 1, Some(true)).unwrap_err();
        assert_eq!(error, Error::Fatal(b"archive write failed".to_vec()));

        let zip = ZipArchive::new(Box::new(Failing), LATE, 6).unwrap();
        let error = zip.finish(None).unwrap_err();
        assert_eq!(error, Error::Fatal(b"archive write failed".to_vec()));
    }
}
