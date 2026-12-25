//! Parsing of marks, modes, paths, data payloads and identities in the fast-import grammar.

use crate::date;
use crate::error::message;
use crate::number::{Radix, strtoul};
use crate::oid::Oid;
use crate::quote;
use crate::{Error, Result};

use super::Engine;
use super::options::Whenspec;

pub(crate) enum DataResult {
    Stored,
    Streamed(u64),
}

impl Engine<'_> {
    pub(super) fn command_error(&self, parts: &[&[u8]]) -> Error {
        let mut all: Vec<&[u8]> = parts.to_vec();
        all.push(&self.command_buf);
        Error::fatal(all.concat())
    }

    pub(super) fn parse_mark_ref_part<'p>(&self, p: &'p [u8]) -> Result<(u64, &'p [u8])> {
        if p.first() != Some(&b':') {
            return Err(Error::fatal("not a mark"));
        }
        let (mark, rest) = strtoul(&p[1..], Radix::Decimal);
        if rest.len() == p.len() - 1 {
            return Err(self.command_error(&[b"no value after ':' in mark: "]));
        }
        Ok((mark, rest))
    }

    pub(super) fn parse_mark_ref_eol(&self, p: &[u8]) -> Result<u64> {
        let (mark, rest) = self.parse_mark_ref_part(p)?;
        if !rest.is_empty() {
            return Err(self.command_error(&[b"garbage after mark: "]));
        }
        Ok(mark)
    }

    pub(super) fn parse_mark_ref_space<'p>(&self, p: &'p [u8]) -> Result<(u64, &'p [u8])> {
        let (mark, rest) = self.parse_mark_ref_part(p)?;
        let Some(after) = rest.strip_prefix(b" ") else {
            return Err(self.command_error(&[b"missing space after mark: "]));
        };
        Ok((mark, after))
    }

    pub(super) fn parse_mode_prefix(p: &[u8]) -> Option<(u16, usize)> {
        if p.is_empty() || p[0] == b' ' {
            return None;
        }
        let mut value: u32 = 0;
        let mut at = 0usize;
        loop {
            let &byte = p.get(at)?;
            if byte == b' ' {
                break;
            }
            if !(b'0'..=b'7').contains(&byte) {
                return None;
            }
            value = (value << 3) | u32::from(byte - b'0');
            value &= 0x1_ffff;
            at += 1;
        }
        Some((value as u16, at + 1))
    }

    pub(super) fn parse_path_into(
        &self,
        p: &[u8],
        is_last: bool,
        field: &str,
    ) -> Result<(Vec<u8>, usize)> {
        if p.first() == Some(&b'"') {
            let Some((path, consumed)) = quote::unquote_c_style(p) else {
                return Err(self.command_error(&[format!("invalid {field}: ").as_bytes()]));
            };
            if path.contains(&0) {
                return Err(self.command_error(&[format!("NUL in {field}: ").as_bytes()]));
            }
            Ok((path, consumed))
        } else {
            let end = if is_last { p.len() } else { p.iter().position(|&b| b == b' ').unwrap_or(p.len()) };
            Ok((p[..end].to_vec(), end))
        }
    }

    pub(super) fn parse_path_eol(&self, p: &[u8], field: &str) -> Result<Vec<u8>> {
        let (path, end) = self.parse_path_into(p, true, field)?;
        if end != p.len() {
            return Err(self.command_error(&[format!("garbage after {field}: ").as_bytes()]));
        }
        Ok(path)
    }

    pub(super) fn parse_path_space(&self, p: &[u8], field: &str) -> Result<(Vec<u8>, usize)> {
        let (path, end) = self.parse_path_into(p, false, field)?;
        if p.get(end) != Some(&b' ') {
            return Err(self.command_error(&[format!("missing space after {field}: ").as_bytes()]));
        }
        Ok((path, end + 1))
    }

    pub(super) fn parse_data(&mut self, limit: u64, out: &mut Vec<u8>) -> Result<DataResult> {
        out.clear();
        let Some(data) = self.command_buf.strip_prefix(b"data ").map(|rest| rest.to_vec()) else {
            return Err(self.command_error(&[b"expected 'data n' command, found: "]));
        };
        if let Some(term) = data.strip_prefix(b"<<") {
            loop {
                let Some(line) = self.input.line()? else {
                    return Err(Error::fatal(message([
                        &"EOF in data (terminator '" as _,
                        &term as _,
                        &"' not found)" as _,
                    ])));
                };
                if line == term {
                    self.command_buf = term.to_vec();
                    break;
                }
                out.extend_from_slice(&line);
                out.push(b'\n');
            }
            self.input.skip_optional_lf()?;
            return Ok(DataResult::Stored);
        }
        let (len, _) = strtoul(&data, Radix::Decimal);
        if limit != 0 && limit < len {
            return Ok(DataResult::Streamed(len));
        }
        let length = usize::try_from(len).map_err(|_| Error::fatal("data is too large to use in this context"))?;
        let mut remaining = len;
        let mut read = Vec::with_capacity(length);
        while remaining > 0 {
            let Some(byte) = self.input.byte_public()? else {
                return Err(Error::fatal(format!("EOF in data ({remaining} bytes remaining)")));
            };
            read.push(byte);
            remaining -= 1;
        }
        *out = read;
        self.input.skip_optional_lf()?;
        Ok(DataResult::Stored)
    }

    pub(super) fn parse_ident(&self, buf: &[u8]) -> Result<Vec<u8>> {
        let work: Vec<u8> = if buf.first() == Some(&b'<') {
            let mut shifted = vec![b' '];
            shifted.extend_from_slice(buf);
            shifted
        } else {
            buf.to_vec()
        };
        let ltgt = work.iter().position(|&byte| byte == b'<' || byte == b'>').unwrap_or(work.len());
        if work.get(ltgt) != Some(&b'<') {
            return Err(Error::fatal(message([&"missing < in ident string: " as _, &buf as _])));
        }
        if ltgt != 0 && work[ltgt - 1] != b' ' {
            return Err(Error::fatal(message([&"missing space before < in ident string: " as _, &buf as _])));
        }
        let rest = &work[ltgt + 1..];
        let end = rest.iter().position(|&byte| byte == b'<' || byte == b'>').unwrap_or(rest.len());
        if rest.get(end) != Some(&b'>') {
            return Err(Error::fatal(message([&"missing > in ident string: " as _, &buf as _])));
        }
        let after = ltgt + 1 + end + 1;
        if work.get(after) != Some(&b' ') {
            return Err(Error::fatal(message([&"missing space after > in ident string: " as _, &buf as _])));
        }
        let name_end = after + 1;
        let mut ident = work[..name_end].to_vec();
        let date_part = &work[name_end..];
        match self.options.whenspec {
            Whenspec::Raw => {
                self.validate_raw_date(date_part, &mut ident, true, buf)?;
            }
            Whenspec::RawPermissive => {
                self.validate_raw_date(date_part, &mut ident, false, buf)?;
            }
            Whenspec::Rfc2822 => match date::parse_date(date_part) {
                Some(parsed) => ident.extend_from_slice(&parsed),
                None => {
                    return Err(Error::fatal(message([
                        &"invalid rfc2822 date \"" as _,
                        &date_part as _,
                        &"\" in ident: " as _,
                        &buf as _,
                    ])));
                }
            },
            Whenspec::Now => {
                if date_part != b"now" {
                    return Err(Error::fatal(message([&"date in ident must be 'now': " as _, &buf as _])));
                }
                let stamp = date::datestamp(date::now(self.environment));
                ident.extend_from_slice(&stamp);
            }
        }
        Ok(ident)
    }

    fn validate_raw_date(&self, src: &[u8], ident: &mut Vec<u8>, strict: bool, full: &[u8]) -> Result<()> {
        let invalid = || {
            Error::fatal(message([
                &"invalid raw date \"" as _,
                &src as _,
                &"\" in ident: " as _,
                &full as _,
            ]))
        };
        let (_, rest) = strtoul(src, Radix::Decimal);
        if rest.len() == src.len() || rest.first() != Some(&b' ') {
            return Err(invalid());
        }
        let after_space = &rest[1..];
        if !matches!(after_space.first(), Some(b'-' | b'+')) {
            return Err(invalid());
        }
        let (tz, tail) = strtoul(&after_space[1..], Radix::Decimal);
        if tail.len() == after_space.len() - 1 || !tail.is_empty() || (strict && tz > 1400) {
            return Err(invalid());
        }
        ident.extend_from_slice(src);
        Ok(())
    }

    /// Upstream `parse_mapped_oid_hex`: an id in either hash, rewritten by submodule marks.
    pub(super) fn parse_mapped_oid_hex<'p>(&self, p: &'p [u8]) -> Option<(Oid, &'p [u8])> {
        let run = p.iter().take_while(|byte| byte.is_ascii_hexdigit()).count().min(64);
        let (kind, len) = if run >= 64 {
            (crate::oid::HashKind::Sha256, 64)
        } else if run >= 40 {
            (crate::oid::HashKind::Sha1, 40)
        } else {
            return None;
        };
        let oid = Oid::from_hex(kind, &p[..len])?;
        let rest = &p[len..];
        if let Some(mapped) = self.sub_oid_map.get(&oid) {
            return Some((*mapped, rest));
        }
        if oid.kind() == self.hash {
            Some((oid, rest))
        } else {
            None
        }
    }
}

pub(crate) fn full_hex_oid(kind: crate::oid::HashKind, text: &[u8]) -> Option<Oid> {
    if text.len() == kind.hex_len() && text.iter().all(u8::is_ascii_hexdigit) {
        Oid::from_hex(kind, text)
    } else {
        None
    }
}

