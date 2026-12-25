//! Zip output, ported from upstream `archive-zip.c`.

use std::io::Write as _;

use zlib_rs::{Deflate, DeflateConfig, DeflateFlush, Status};

use crate::date::date_overflows;
use crate::oid::Oid;
use crate::system::to_local_time;
use crate::tree::Mode;
use crate::{Error, Result};

use super::Output;

const ZIP_UTF8: u16 = 1 << 11;
const ZIP_METHOD_STORE: u16 = 0;
const ZIP_METHOD_DEFLATE: u16 = 8;
const ZIP_LOCAL_HEADER_SIZE: usize = 30;
const ZIP_DIR_TRAILER_SIZE: usize = 22;
const ZIP64_EXTRA_SIZE: usize = 20;
const ZIP64_EXTRA_PAYLOAD_SIZE: usize = 16;
const ZIP64_DIR_TRAILER_SIZE: usize = 56;
const ZIP64_DIR_TRAILER_RECORD_SIZE: usize = 44;
const ZIP64_DIR_TRAILER_LOCATOR_SIZE: usize = 20;

pub struct ZipArchive<'a> {
    out: Box<dyn Output + 'a>,
    date: u16,
    time: u16,
    dir: Vec<u8>,
    extra_mtime: Vec<u8>,
    offset: u64,
    entries: u64,
    max_creator_version: u16,
    compression_level: i32,
}

impl<'a> ZipArchive<'a> {
    pub fn new(out: Box<dyn Output + 'a>, time: i64, compression_level: i32) -> Result<Self> {
        let (date, time_of_day) = dos_time(time)?;
        let mut extra_mtime = Vec::new();
        if time <= 0x7fff_ffff {
            add_le(&mut extra_mtime, 2, 0x5455);
            add_le(&mut extra_mtime, 2, 5);
            add_le(&mut extra_mtime, 1, 1);
            add_le(&mut extra_mtime, 4, time as u64);
        }
        Ok(Self {
            out,
            date,
            time: time_of_day,
            dir: Vec::new(),
            extra_mtime,
            offset: 0,
            entries: 0,
            max_creator_version: 0,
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
        let mut flags: u16 = 0;
        if !path.iter().all(|&byte| byte < 0x80) {
            if std::str::from_utf8(path).is_ok() {
                flags |= ZIP_UTF8;
            } else {
                let mut line = b"warning: path is not valid UTF-8: ".to_vec();
                line.extend_from_slice(path);
                line.push(b'\n');
                let _ = std::io::stderr().lock().write_all(&line);
            }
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
        let offset = self.offset;
        let mut header_extra_size = self.extra_mtime.len();
        let mut need_zip64_extra = false;
        let mut creator_version: u16 = 0;
        let mut version_needed: u16 = 10;
        let bits = u32::from(mode.bits());
        let kind = bits & 0o170000;
        let mut method = ZIP_METHOD_STORE;
        let attr2: u32;
        let mut crc: u32 = 0;
        let mut compressed_size: u64;
        let data: Option<&[u8]>;
        let is_binary = binary;
        if kind == 0o040000 || kind == 0o160000 {
            attr2 = 16;
            data = None;
            compressed_size = 0;
        } else if kind == 0o100000 || kind == 0o120000 {
            attr2 = if kind == 0o120000 {
                (bits | 0o777) << 16
            } else if bits & 0o111 != 0 {
                bits << 16
            } else {
                0
            };
            if kind == 0o120000 || bits & 0o111 != 0 {
                creator_version = 0x0317;
            }
            if kind == 0o100000 && self.compression_level != 0 && size > 0 {
                method = ZIP_METHOD_DEFLATE;
            }
            let Some(content) = buffer else {
                return Err(Error::unsupported("streaming zip entries"));
            };
            crc = zlib_rs::crc32::crc32(crc, content);
            data = Some(content);
            compressed_size = if method == ZIP_METHOD_STORE { size } else { 0 };
        } else {
            let text = format!("unsupported file mode: 0{o:o} (SHA1: ", o = bits);
            return Err(Error::failed(
                [text.as_bytes(), oid.to_string().as_bytes(), b")"].concat(),
            ));
        }
        if creator_version > self.max_creator_version {
            self.max_creator_version = creator_version;
        }
        let mut deflated: Option<Vec<u8>> = None;
        if let Some(content) = data
            && method == ZIP_METHOD_DEFLATE
        {
            match deflate_raw(content, self.compression_level) {
                Some(compressed) if (compressed.len() as u64) < size => {
                    compressed_size = compressed.len() as u64;
                    deflated = Some(compressed);
                }
                _ => {
                    method = ZIP_METHOD_STORE;
                    compressed_size = size;
                }
            }
        }
        let output: Option<&[u8]> = match (&deflated, data) {
            (Some(compressed), _) => Some(compressed.as_slice()),
            (None, content) => content,
        };
        if size > 0xffff_ffff || compressed_size > 0xffff_ffff {
            need_zip64_extra = true;
        }
        if need_zip64_extra {
            version_needed = 45;
        }
        let mut local = Vec::with_capacity(ZIP_LOCAL_HEADER_SIZE);
        add_le(&mut local, 4, 0x0403_4b50);
        add_le(&mut local, 2, u64::from(version_needed));
        add_le(&mut local, 2, u64::from(flags));
        add_le(&mut local, 2, u64::from(method));
        add_le(&mut local, 2, u64::from(self.time));
        add_le(&mut local, 2, u64::from(self.date));
        if need_zip64_extra {
            add_le(&mut local, 4, u64::from(crc));
            add_le(&mut local, 4, 0xffff_ffff);
            add_le(&mut local, 4, 0xffff_ffff);
            header_extra_size += ZIP64_EXTRA_SIZE;
        } else {
            add_le(&mut local, 4, u64::from(crc));
            add_le(&mut local, 4, compressed_size);
            add_le(&mut local, 4, size);
        }
        add_le(&mut local, 2, path.len() as u64);
        add_le(&mut local, 2, header_extra_size as u64);
        self.out.write_all(&local)?;
        self.out.write_all(path)?;
        self.out.write_all(&self.extra_mtime)?;
        let mut written = local.len() as u64 + path.len() as u64 + self.extra_mtime.len() as u64;
        if need_zip64_extra {
            let mut extra = Vec::with_capacity(ZIP64_EXTRA_SIZE);
            add_le(&mut extra, 2, 1);
            add_le(&mut extra, 2, ZIP64_EXTRA_PAYLOAD_SIZE as u64);
            add_le(&mut extra, 8, size);
            add_le(&mut extra, 8, compressed_size);
            self.out.write_all(&extra)?;
            written += extra.len() as u64;
        }
        self.offset += written;
        if compressed_size > 0 {
            let content = output.unwrap_or_default();
            let used = usize::try_from(compressed_size).unwrap_or(content.len()).min(content.len());
            self.out.write_all(&content[..used])?;
            self.offset += compressed_size;
        }
        if compressed_size > 0xffff_ffff || size > 0xffff_ffff || offset > 0xffff_ffff {
            let mut payload = 0usize;
            if compressed_size >= 0xffff_ffff {
                payload += 8;
            }
            if size >= 0xffff_ffff {
                payload += 8;
            }
            if offset >= 0xffff_ffff {
                payload += 8;
            }
            let dir_extra_size = self.extra_mtime.len() + 4 + payload;
            self.push_dir_entry(
                creator_version,
                version_needed,
                flags,
                method,
                crc,
                compressed_size,
                size,
                path,
                dir_extra_size,
                payload,
                is_binary,
                attr2,
                offset,
            );
        } else {
            let dir_extra_size = self.extra_mtime.len();
            self.push_dir_entry(
                creator_version,
                version_needed,
                flags,
                method,
                crc,
                compressed_size,
                size,
                path,
                dir_extra_size,
                0,
                is_binary,
                attr2,
                offset,
            );
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments, reason = "mirrors the fields of upstream's central directory entry")]
    fn push_dir_entry(
        &mut self,
        creator_version: u16,
        version_needed: u16,
        flags: u16,
        method: u16,
        crc: u32,
        compressed_size: u64,
        size: u64,
        path: &[u8],
        dir_extra_size: usize,
        zip64_payload: usize,
        is_binary: Option<bool>,
        attr2: u32,
        offset: u64,
    ) {
        let internal = match is_binary {
            None => 0u64,
            Some(false) => 1,
            Some(true) => 0,
        };
        add_le(&mut self.dir, 4, 0x0201_4b50);
        add_le(&mut self.dir, 2, u64::from(creator_version));
        add_le(&mut self.dir, 2, u64::from(version_needed));
        add_le(&mut self.dir, 2, u64::from(flags));
        add_le(&mut self.dir, 2, u64::from(method));
        add_le(&mut self.dir, 2, u64::from(self.time));
        add_le(&mut self.dir, 2, u64::from(self.date));
        add_le(&mut self.dir, 4, u64::from(crc));
        add_le(&mut self.dir, 4, clamp32(compressed_size));
        add_le(&mut self.dir, 4, clamp32(size));
        add_le(&mut self.dir, 2, path.len() as u64);
        add_le(&mut self.dir, 2, dir_extra_size as u64);
        add_le(&mut self.dir, 2, 0);
        add_le(&mut self.dir, 2, 0);
        add_le(&mut self.dir, 2, internal);
        add_le(&mut self.dir, 4, u64::from(attr2));
        add_le(&mut self.dir, 4, clamp32(offset));
        self.dir.extend_from_slice(path);
        self.dir.extend_from_slice(&self.extra_mtime);
        if zip64_payload > 0 {
            add_le(&mut self.dir, 2, 1);
            add_le(&mut self.dir, 2, zip64_payload as u64);
            if size >= 0xffff_ffff {
                add_le(&mut self.dir, 8, size);
            }
            if compressed_size >= 0xffff_ffff {
                add_le(&mut self.dir, 8, compressed_size);
            }
            if offset >= 0xffff_ffff {
                add_le(&mut self.dir, 8, offset);
            }
        }
        self.entries += 1;
    }

    fn write_zip64_trailer(&mut self, dir_len: u64) -> Result<()> {
        let mut trailer = Vec::with_capacity(ZIP64_DIR_TRAILER_SIZE);
        add_le(&mut trailer, 4, 0x0606_4b50);
        add_le(&mut trailer, 8, ZIP64_DIR_TRAILER_RECORD_SIZE as u64);
        add_le(&mut trailer, 2, u64::from(self.max_creator_version));
        add_le(&mut trailer, 2, 45);
        add_le(&mut trailer, 4, 0);
        add_le(&mut trailer, 4, 0);
        add_le(&mut trailer, 8, self.entries);
        add_le(&mut trailer, 8, self.entries);
        add_le(&mut trailer, 8, dir_len);
        add_le(&mut trailer, 8, self.offset);
        let mut locator = Vec::with_capacity(ZIP64_DIR_TRAILER_LOCATOR_SIZE);
        add_le(&mut locator, 4, 0x0706_4b50);
        add_le(&mut locator, 4, 0);
        add_le(&mut locator, 8, self.offset + dir_len);
        add_le(&mut locator, 4, 1);
        self.out.write_all(&trailer)?;
        self.out.write_all(&locator)
    }

    pub fn finish(mut self, commit_oid: Option<Oid>) -> Result<()> {
        let mut clamped = false;
        let entries = clamp16(self.entries, &mut clamped);
        let offset = clamp32_clamped(self.offset, &mut clamped);
        let mut trailer = Vec::with_capacity(ZIP_DIR_TRAILER_SIZE);
        add_le(&mut trailer, 4, 0x0605_4b50);
        add_le(&mut trailer, 2, 0);
        add_le(&mut trailer, 2, 0);
        add_le(&mut trailer, 2, u64::from(entries));
        add_le(&mut trailer, 2, u64::from(entries));
        add_le(&mut trailer, 4, self.dir.len() as u64);
        add_le(&mut trailer, 4, u64::from(offset));
        add_le(
            &mut trailer,
            2,
            u64::from(commit_oid.map_or(0, |oid| oid.kind().hex_len() as u16)),
        );
        let dir = std::mem::take(&mut self.dir);
        let dir_len = dir.len() as u64;
        self.out.write_all(&dir)?;
        if clamped {
            self.write_zip64_trailer(dir_len)?;
        }
        self.out.write_all(&trailer)?;
        if let Some(oid) = commit_oid {
            self.out.write_all(oid.to_string().as_bytes())?;
        }
        self.out.finish()
    }
}

fn add_le(out: &mut Vec<u8>, size: usize, value: u64) {
    for index in 0..size {
        out.push(((value >> (8 * index)) & 0xff) as u8);
    }
}

fn clamp32(value: u64) -> u64 {
    value.min(0xffff_ffff)
}

fn clamp32_clamped(value: u64, clamped: &mut bool) -> u32 {
    if value <= 0xffff_ffff {
        value as u32
    } else {
        *clamped = true;
        0xffff_ffff
    }
}

fn clamp16(value: u64, clamped: &mut bool) -> u16 {
    if value <= 0xffff {
        value as u16
    } else {
        *clamped = true;
        0xffff
    }
}

fn dos_time(timestamp: i64) -> Result<(u16, u16)> {
    if date_overflows(timestamp) {
        return Err(Error::fatal(format!("timestamp too large for this system: {timestamp}")));
    }
    let Some(local) = to_local_time(timestamp) else {
        return Err(Error::fatal(format!("timestamp too large for this system: {timestamp}")));
    };
    let date = local.day + local.month * 32 + (local.year - 1980) * 512;
    let time = local.second / 2 + local.minute * 32 + local.hour * 2048;
    Ok((date as u16, time as u16))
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

    #[test]
    fn little_endian_fields_and_clamps_follow_the_zip_layout() {
        let mut bytes = Vec::new();
        add_le(&mut bytes, 2, 0x1234);
        add_le(&mut bytes, 4, 0x89abcdef);
        add_le(&mut bytes, 8, 0x0123456789abcdef);
        assert_eq!(bytes[..2], [0x34, 0x12]);
        assert_eq!(bytes[2..6], [0xef, 0xcd, 0xab, 0x89]);
        assert_eq!(bytes[6..14], [0xef, 0xcd, 0xab, 0x89, 0x67, 0x45, 0x23, 0x01]);
        assert_eq!(clamp32(0x1_0000_0000), 0xffff_ffff);
        assert_eq!(clamp32(12), 12);
        let mut clamped = false;
        assert_eq!(clamp16(0x2_0000, &mut clamped), 0xffff);
        assert!(clamped);
    }
}
