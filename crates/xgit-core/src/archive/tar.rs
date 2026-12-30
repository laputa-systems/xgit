//! Tar output, ported from upstream `archive-tar.c`.

use std::io::Read as _;

use crate::odb::ObjectStream;
use crate::oid::Oid;
use crate::tree::Mode;
use crate::{Error, Result};

use super::Output;

const RECORDSIZE: usize = 512;
const BLOCKSIZE: usize = RECORDSIZE * 20;
const USTAR_MAX_SIZE: u64 = 0o77777777777;
const USTAR_MAX_MTIME: i64 = 0o77777777777;

const TYPEFLAG_REG: u8 = b'0';
const TYPEFLAG_LNK: u8 = b'2';
const TYPEFLAG_DIR: u8 = b'5';
const TYPEFLAG_GLOBAL_HEADER: u8 = b'g';
const TYPEFLAG_EXT_HEADER: u8 = b'x';

const NAME: std::ops::Range<usize> = 0..100;
const MODE: std::ops::Range<usize> = 100..108;
const SIZE: std::ops::Range<usize> = 124..136;
const MTIME: std::ops::Range<usize> = 136..148;
const CHKSUM: std::ops::Range<usize> = 148..156;
const TYPEFLAG: usize = 156;
const LINKNAME: std::ops::Range<usize> = 157..257;
const MAGIC: std::ops::Range<usize> = 257..263;
const VERSION: std::ops::Range<usize> = 263..265;
const UNAME: std::ops::Range<usize> = 265..297;
const GNAME: std::ops::Range<usize> = 297..329;
const DEVMAJOR: std::ops::Range<usize> = 329..337;
const DEVMINOR: std::ops::Range<usize> = 337..345;
const PREFIX: std::ops::Range<usize> = 345..500;

pub struct TarArchive<'a> {
    out: Box<dyn Output + 'a>,
    block: Vec<u8>,
    offset: usize,
    umask: u16,
    time: i64,
}

impl<'a> TarArchive<'a> {
    pub fn new(
        out: Box<dyn Output + 'a>,
        umask: u16,
        time: i64,
        commit_oid: Option<Oid>,
    ) -> Result<Self> {
        let mut archive = Self {
            out,
            block: vec![0; BLOCKSIZE],
            offset: 0,
            umask,
            time,
        };
        archive.write_global_extended_header(commit_oid)?;
        Ok(archive)
    }

    fn write_block(&mut self) -> Result<()> {
        let block = self.block.clone();
        self.out.write_all(&block)
    }

    fn write_if_needed(&mut self) -> Result<()> {
        if self.offset == BLOCKSIZE {
            self.write_block()?;
            self.offset = 0;
        }
        Ok(())
    }

    fn do_write_blocked(&mut self, mut data: &[u8]) -> Result<()> {
        if self.offset > 0 {
            let chunk = (BLOCKSIZE - self.offset).min(data.len());
            self.block[self.offset..self.offset + chunk].copy_from_slice(&data[..chunk]);
            data = &data[chunk..];
            self.offset += chunk;
            self.write_if_needed()?;
        }
        while data.len() >= BLOCKSIZE {
            let block = &data[..BLOCKSIZE];
            self.out.write_all(block)?;
            data = &data[BLOCKSIZE..];
        }
        if !data.is_empty() {
            self.block[..data.len()].copy_from_slice(data);
            self.offset = data.len();
        }
        Ok(())
    }

    fn finish_record(&mut self) -> Result<()> {
        let tail = self.offset % RECORDSIZE;
        if tail != 0 {
            let pad = RECORDSIZE - tail;
            self.block[self.offset..self.offset + pad].fill(0);
            self.offset += pad;
        }
        self.write_if_needed()
    }

    fn write_blocked(&mut self, data: &[u8]) -> Result<()> {
        self.do_write_blocked(data)?;
        self.finish_record()
    }

    fn write_trailer(&mut self) -> Result<()> {
        let tail = BLOCKSIZE - self.offset;
        self.block[self.offset..self.offset + tail].fill(0);
        self.write_block()?;
        if tail < 2 * RECORDSIZE {
            self.block[..self.offset].fill(0);
            self.write_block()?;
        }
        Ok(())
    }

    fn prepare_header(&self, header: &mut [u8; 512], mode: u32, size: u64) {
        put_octal(&mut header[MODE], u64::from(mode & 0o7777), 7);
        put_octal(&mut header[SIZE], if is_regular(mode) { size } else { 0 }, 11);
        put_octal(&mut header[MTIME], self.time as u64, 11);
        put_octal(&mut header[DEVMAJOR], 0, 7);
        put_octal(&mut header[DEVMINOR], 0, 7);
        header[MAGIC].copy_from_slice(b"ustar\0");
        header[VERSION].copy_from_slice(b"00");
        header[UNAME.start..UNAME.start + 4].copy_from_slice(b"root");
        header[GNAME.start..GNAME.start + 4].copy_from_slice(b"root");
        let mut sum: u32 = header[..CHKSUM.start].iter().map(|&byte| u32::from(byte)).sum();
        sum += (CHKSUM.len() * b' ' as usize) as u32;
        sum += header[CHKSUM.end..512].iter().map(|&byte| u32::from(byte)).sum::<u32>();
        put_octal(&mut header[CHKSUM], u64::from(sum), 7);
    }

    fn write_extended_header(&mut self, oid: &Oid, buffer: &[u8]) -> Result<()> {
        let mut header = [0u8; 512];
        header[TYPEFLAG] = TYPEFLAG_EXT_HEADER;
        let name = format!("{oid}.paxheader");
        header[NAME.start..NAME.start + name.len()].copy_from_slice(name.as_bytes());
        self.prepare_header(&mut header, 0o100666, buffer.len() as u64);
        self.write_blocked(&header)?;
        self.write_blocked(buffer)
    }

    fn write_global_extended_header(&mut self, commit_oid: Option<Oid>) -> Result<()> {
        let mut ext = Vec::new();
        if let Some(oid) = commit_oid {
            append_ext_header(&mut ext, b"comment", oid.to_string().as_bytes());
        }
        if self.time > USTAR_MAX_MTIME {
            append_ext_header_uint(&mut ext, b"mtime", self.time as u64);
            self.time = USTAR_MAX_MTIME;
        }
        if ext.is_empty() {
            return Ok(());
        }
        let mut header = [0u8; 512];
        header[TYPEFLAG] = TYPEFLAG_GLOBAL_HEADER;
        let name = b"pax_global_header";
        header[NAME.start..NAME.start + name.len()].copy_from_slice(name);
        self.prepare_header(&mut header, 0o100666, ext.len() as u64);
        self.write_blocked(&header)?;
        self.write_blocked(&ext)
    }

    pub fn write_entry(
        &mut self,
        oid: &Oid,
        path: &[u8],
        mode: Mode,
        buffer: Option<&[u8]>,
        stream: Option<ObjectStream>,
        size: u64,
    ) -> Result<()> {
        let mut header = [0u8; 512];
        let mut ext_header = Vec::new();
        let bits = u32::from(mode.bits());
        let umask = u32::from(self.umask);
        let transformed = match bits & 0o170000 {
            0o040000 | 0o160000 => {
                header[TYPEFLAG] = TYPEFLAG_DIR;
                (bits | 0o777) & !umask
            }
            0o120000 => {
                header[TYPEFLAG] = TYPEFLAG_LNK;
                bits | 0o777
            }
            0o100000 => {
                header[TYPEFLAG] = TYPEFLAG_REG;
                (bits | if bits & 0o100 != 0 { 0o777 } else { 0o666 }) & !umask
            }
            _ => {
                let text = format!("unsupported file mode: 0{o:o} (SHA1: ", o = bits);
                return Err(Error::failed(
                    [text.as_bytes(), oid.to_string().as_bytes(), b")"].concat(),
                ));
            }
        };
        if path.len() > NAME.len() {
            let plen = get_path_prefix(path, PREFIX.len());
            let rest = path.len() - plen - 1;
            if plen > 0 && rest <= NAME.len() {
                header[PREFIX.start..PREFIX.start + plen].copy_from_slice(&path[..plen]);
                header[NAME.start..NAME.start + rest].copy_from_slice(&path[plen + 1..]);
            } else {
                let name = format!("{oid}.data");
                header[NAME.start..NAME.start + name.len()].copy_from_slice(name.as_bytes());
                append_ext_header(&mut ext_header, b"path", path);
            }
        } else {
            header[NAME.start..NAME.start + path.len()].copy_from_slice(path);
        }
        if bits & 0o170000 == 0o120000 {
            let link = buffer.unwrap_or_default();
            if size as usize > LINKNAME.len() {
                let name = format!("see {oid}.paxheader");
                header[LINKNAME.start..LINKNAME.start + name.len()].copy_from_slice(name.as_bytes());
                append_ext_header(&mut ext_header, b"linkpath", link);
            } else {
                header[LINKNAME.start..LINKNAME.start + size as usize].copy_from_slice(link);
            }
        }
        let mut size_in_header = size;
        if bits & 0o170000 == 0o100000 && size > USTAR_MAX_SIZE {
            size_in_header = 0;
            append_ext_header_uint(&mut ext_header, b"size", size);
        }
        self.prepare_header(&mut header, transformed, size_in_header);
        if !ext_header.is_empty() {
            self.write_extended_header(oid, &ext_header)?;
        }
        self.write_blocked(&header)?;
        if bits & 0o170000 == 0o100000 && size > 0 {
            match (buffer, stream) {
                (Some(data), _) => self.write_blocked(data)?,
                (None, Some(stream)) => self.stream_blocked(stream)?,
                (None, None) => {
                    return Err(Error::Failed {
                        message: format!("cannot stream blob {oid}").into_bytes(),
                        status: 255,
                    });
                }
            }
        }
        Ok(())
    }

    fn stream_blocked(&mut self, mut stream: ObjectStream) -> Result<()> {
        let mut buffer = [0u8; BLOCKSIZE];
        loop {
            match stream.read(&mut buffer) {
                Ok(0) => {
                    self.finish_record()?;
                    return Ok(());
                }
                Ok(count) => self.do_write_blocked(&buffer[..count])?,
                Err(_) => return Err(Error::Status(255)),
            }
        }
    }

    pub fn finish(mut self) -> Result<()> {
        self.write_trailer()?;
        self.out.finish()
    }
}

fn is_regular(mode: u32) -> bool {
    mode & 0o170000 == 0o100000
}

fn put_octal(field: &mut [u8], value: u64, width: usize) {
    let text = format!("{value:0width$o}");
    let bytes = text.as_bytes();
    let used = bytes.len().min(width);
    field[..used].copy_from_slice(&bytes[..used]);
    field[used..].fill(b'0');
    field[width] = 0;
}

fn get_path_prefix(path: &[u8], maxlen: usize) -> usize {
    let mut i = path.len();
    if i > 1 && path[i - 1] == b'/' {
        i -= 1;
    }
    if i > maxlen {
        i = maxlen;
    }
    if i == 0 {
        return 0;
    }
    loop {
        i -= 1;
        if i == 0 || path[i] == b'/' {
            break;
        }
    }
    i
}

fn append_ext_header(out: &mut Vec<u8>, keyword: &[u8], value: &[u8]) {
    let mut len = 1 + 1 + keyword.len() + 1 + value.len() + 1;
    let mut tmp = 1;
    while len / 10 >= tmp {
        len += 1;
        tmp *= 10;
    }
    out.extend_from_slice(len.to_string().as_bytes());
    out.push(b' ');
    out.extend_from_slice(keyword);
    out.push(b'=');
    out.extend_from_slice(value);
    out.push(b'\n');
}

fn append_ext_header_uint(out: &mut Vec<u8>, keyword: &[u8], value: u64) {
    append_ext_header(out, keyword, value.to_string().as_bytes());
}

/// The internal gzip filter behind `tar.tgz` and `tar.tar.gz`. Upstream `tgz_deflate`.
pub struct GzipOutput<'a> {
    sink: Box<dyn Output + 'a>,
    deflate: zlib_rs::Deflate,
    scratch: Vec<u8>,
}

impl<'a> GzipOutput<'a> {
    pub fn new(sink: Box<dyn Output + 'a>, level: i32) -> Result<Self> {
        let config = zlib_rs::DeflateConfig {
            level,
            window_bits: 15 + 16,
            ..zlib_rs::DeflateConfig::default()
        };
        Ok(Self { sink, deflate: zlib_rs::Deflate::new_with_config(config), scratch: vec![0; 16384] })
    }

    fn step(&mut self, input: &[u8], flush: zlib_rs::DeflateFlush) -> Result<zlib_rs::Status> {
        let before_in = self.deflate.total_in();
        let before_out = self.deflate.total_out();
        let status = self
            .deflate
            .compress(input, &mut self.scratch, flush)
            .map_err(|_| Error::fatal("deflate error"))?;
        let produced = (self.deflate.total_out() - before_out) as usize;
        if produced > 0 {
            self.sink.write_all(&self.scratch[..produced])?;
        }
        let consumed = (self.deflate.total_in() - before_in) as usize;
        let _ = consumed;
        Ok(status)
    }
}

impl Output for GzipOutput<'_> {
    fn write_all(&mut self, mut data: &[u8]) -> Result<()> {
        while !data.is_empty() {
            let before_in = self.deflate.total_in();
            let before_out = self.deflate.total_out();
            let status = self.step(data, zlib_rs::DeflateFlush::NoFlush)?;
            let consumed = (self.deflate.total_in() - before_in) as usize;
            let produced = self.deflate.total_out() - before_out;
            data = &data[consumed.min(data.len())..];
            if status != zlib_rs::Status::Ok && status != zlib_rs::Status::BufError {
                return Err(Error::fatal("deflate error"));
            }
            if consumed == 0 && produced == 0 {
                return Err(Error::fatal("deflate error"));
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        for _ in 0..1024 {
            let before_out = self.deflate.total_out();
            let status = self.step(&[], zlib_rs::DeflateFlush::Finish)?;
            if status == zlib_rs::Status::StreamEnd {
                return self.sink.finish();
            }
            if self.deflate.total_out() == before_out {
                return Err(Error::fatal("deflate error"));
            }
        }
        Err(Error::fatal("deflate error"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pax_records_include_their_own_length() {
        let mut out = Vec::new();
        append_ext_header(&mut out, b"comment", b"abc");
        assert_eq!(out, b"15 comment=abc\n");
        out.clear();
        append_ext_header_uint(&mut out, b"mtime", 68719476737);
        assert_eq!(out, b"21 mtime=68719476737\n");
    }

    #[test]
    fn long_paths_split_at_a_directory_within_the_prefix_field() {
        assert_eq!(get_path_prefix(b"a/b/c", 155), 3);
        assert_eq!(get_path_prefix(b"a/b/c", 2), 1);
        assert_eq!(get_path_prefix(b"abcdef", 2), 0);
        assert_eq!(get_path_prefix(b"a/dir/", 155), 1);
    }
}
