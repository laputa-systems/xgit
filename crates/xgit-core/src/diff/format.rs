//! Output formatting for raw, name-only and name-status diff formats, ported from
//! upstream `diff.c`.

use crate::odb::Odb;
use crate::oid::Oid;
use crate::quote;
use crate::Result;

use super::{
    FilePair, Options, DIFF_FORMAT_NAME_STATUS, MAX_SCORE, STATUS_COPIED, STATUS_RENAMED,
};

pub type Output = Vec<u8>;

pub struct Formatting<'a> {
    pub options: &'a Options,
    pub odb: &'a Odb,
    pub quote_path: bool,
    pub ellipsis: bool,
}

impl<'a> Formatting<'a> {
    pub fn new(options: &'a Options, odb: &'a Odb, quote_path: bool, ellipsis: bool) -> Self {
        Self { options, odb, quote_path, ellipsis }
    }

    /// Upstream `diff_abbrev_oid`.
    pub fn abbrev_oid(&self, oid: &Oid, len: usize) -> Result<Vec<u8>> {
        let full = oid.to_string().into_bytes();
        if len == 0 {
            return Ok(full);
        }
        let digits = self.odb.unique_digits(oid, len)?;
        Ok(full[..digits.min(full.len())].to_vec())
    }

    /// Upstream `diff_aligned_abbrev`, including `GIT_PRINT_SHA1_ELLIPSIS`.
    pub fn aligned_abbrev(&self, oid: &Oid, len: usize) -> Result<Vec<u8>> {
        let hex_len = oid.kind().hex_len();
        if len >= hex_len {
            return Ok(oid.to_string().into_bytes());
        }
        let abbrev = self.abbrev_oid(oid, len)?;
        if !self.ellipsis {
            return Ok(abbrev);
        }
        let abblen = abbrev.len();
        if abblen < hex_len - 3 {
            let mut out = abbrev;
            if len < abblen && abblen <= len + 2 {
                for _ in 0..(len + 3 - abblen) {
                    out.push(b'.');
                }
            } else {
                out.extend_from_slice(b"...");
            }
            Ok(out)
        } else {
            Ok(oid.to_string().into_bytes())
        }
    }

    /// Upstream `write_name_quoted`.
    pub fn name_quoted(&self, name: &[u8], terminator: u8, out: &mut Vec<u8>) {
        if terminator != 0 {
            quote::quote_c_style(name, self.quote_path, out);
            out.push(terminator);
        } else {
            out.extend_from_slice(name);
            out.push(0);
        }
    }

    /// Upstream `diff_flush_raw`.
    pub fn raw(&self, pair: &FilePair, out: &mut Vec<u8>) -> Result<()> {
        let line_termination = self.options.line_termination;
        let inter_name_termination = if line_termination != 0 { b'\t' } else { 0 };
        out.extend_from_slice(&self.options.line_prefix);
        if self.options.output_format & DIFF_FORMAT_NAME_STATUS == 0 {
            out.push(b':');
            out.extend_from_slice(format!("{:06o} ", pair.one.mode).as_bytes());
            out.extend_from_slice(format!("{:06o} ", pair.two.mode).as_bytes());
            out.extend_from_slice(&self.aligned_abbrev(&pair.one.oid, self.options.abbrev)?);
            out.push(b' ');
            out.extend_from_slice(&self.aligned_abbrev(&pair.two.oid, self.options.abbrev)?);
            out.push(b' ');
        }
        if pair.score != 0 {
            out.push(pair.status);
            out.extend_from_slice(format!("{:03}", pair.score * 100 / MAX_SCORE).as_bytes());
            out.push(inter_name_termination);
        } else {
            out.push(pair.status);
            out.push(inter_name_termination);
        }
        if pair.status == STATUS_COPIED || pair.status == STATUS_RENAMED {
            let name_a = &pair.one.path;
            let name_b = &pair.two.path;
            self.name_quoted(name_a, inter_name_termination, out);
            self.name_quoted(name_b, line_termination, out);
        } else {
            let name_a = if pair.one.mode != 0 { &pair.one.path } else { &pair.two.path };
            self.name_quoted(name_a, line_termination, out);
        }
        Ok(())
    }

    /// Upstream `DIFF_FORMAT_NAME` in `flush_one_pair`.
    pub fn name_only(&self, pair: &FilePair, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.options.line_prefix);
        self.name_quoted(&pair.two.path, self.options.line_termination, out);
    }
}

/// Upstream `pprint_rename`.
pub fn pprint_rename(a: &[u8], b: &[u8], quote_path: bool) -> Vec<u8> {
    let mut qa = Vec::new();
    let mut qb = Vec::new();
    quote::quote_c_style(a, quote_path, &mut qa);
    quote::quote_c_style(b, quote_path, &mut qb);
    if qa.starts_with(b"\"") || qb.starts_with(b"\"") {
        let mut out = qa;
        out.extend_from_slice(b" => ");
        out.extend_from_slice(&qb);
        return out;
    }
    let len_a = a.len();
    let len_b = b.len();
    let mut pfx_length = 0usize;
    let mut i = 0usize;
    while i < len_a && i < len_b && a[i] == b[i] {
        if a[i] == b'/' {
            pfx_length = i + 1;
        }
        i += 1;
    }
    let mut sfx_length = 0usize;
    let adjust = usize::from(pfx_length != 0);
    let mut ia = len_a as isize - 1;
    let mut ib = len_b as isize - 1;
    let min_a = pfx_length as isize - adjust as isize;
    let min_b = pfx_length as isize - adjust as isize;
    while ia >= min_a && ib >= min_b && a[ia as usize] == b[ib as usize] {
        if a[ia as usize] == b'/' {
            sfx_length = len_a - ia as usize;
        }
        ia -= 1;
        ib -= 1;
    }
    let a_midlen = len_a.saturating_sub(pfx_length + sfx_length);
    let b_midlen = len_b.saturating_sub(pfx_length + sfx_length);
    let mut out = Vec::new();
    if pfx_length + sfx_length != 0 {
        out.extend_from_slice(&a[..pfx_length]);
        out.push(b'{');
    }
    out.extend_from_slice(&a[pfx_length..pfx_length + a_midlen]);
    out.extend_from_slice(b" => ");
    out.extend_from_slice(&b[pfx_length..pfx_length + b_midlen]);
    if pfx_length + sfx_length != 0 {
        out.push(b'}');
        out.extend_from_slice(&a[len_a - sfx_length..]);
    }
    out
}
