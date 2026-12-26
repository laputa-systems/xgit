//! The output of `git fetch`: the `From <url>` header and one line per updated ref,
//! in full, compact and porcelain formats.
//!
//! Ported from upstream `builtin/fetch.c` (`display_*`) and `transport.c`
//! (`transport_anonymize_url`, `transport_summary_width`).

use std::io::Write;

use crate::environment::Environment;
use crate::oid::Oid;
use crate::remote::{FetchRef, RefStatus};
use crate::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayFormat {
    Full,
    Compact,
    Porcelain,
}

pub fn prettify_refname(name: &[u8]) -> &[u8] {
    for prefix in [b"refs/heads/" as &[u8], b"refs/tags/", b"refs/remotes/"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            return rest;
        }
    }
    name
}

/// Upstream `utf8_strwidth`: the number of columns text occupies. Only the printable
/// characters of valid UTF-8 count as one column each; a broken sequence counts one per byte.
pub fn strwidth(text: &[u8]) -> usize {
    let mut width = 0;
    let mut at = 0;
    while at < text.len() {
        let byte = text[at];
        let len = if byte < 0x80 {
            1
        } else if byte & 0xE0 == 0xC0 {
            2
        } else if byte & 0xF0 == 0xE0 {
            3
        } else if byte & 0xF8 == 0xF0 {
            4
        } else {
            1
        };
        let end = (at + len).min(text.len());
        if std::str::from_utf8(&text[at..end]).is_ok() {
            at = end;
        } else {
            at += 1;
        }
        width += 1;
    }
    width
}

pub fn term_columns(environment: &Environment) -> usize {
    environment
        .get("COLUMNS")
        .and_then(|text| crate::number::leading_decimal(text.as_encoded_bytes()))
        .and_then(|(columns, _)| usize::try_from(columns).ok())
        .filter(|columns| *columns > 0)
        .or_else(|| {
            rustix::termios::tcgetwinsize(std::io::stdout())
                .ok()
                .map(|size| usize::from(size.ws_col))
                .filter(|columns| *columns > 0)
        })
        .unwrap_or(80)
}

/// Upstream `transport_anonymize_url`.
pub fn anonymize_url(url: &[u8]) -> Vec<u8> {
    let Some(at) = url.iter().position(|&byte| byte == b'@') else { return url.to_vec() };
    if crate::url::url_is_local_not_ssh(url) {
        return url.to_vec();
    }
    let anon_part = &url[at + 1..];
    let Some(scheme_at) = url.windows(3).position(|window| window == b"://") else {
        if !anon_part.contains(&b':') {
            return url.to_vec();
        }
        // Cannot be "me@there:/path/name".
        return anon_part.to_vec();
    };
    for &byte in &url[..scheme_at] {
        if !(byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'.' | b'-')) {
            return url.to_vec();
        }
    }
    if let Some(slash) = url[scheme_at + 3..].iter().position(|&byte| byte == b'/')
        && scheme_at + 3 + slash < at
    {
        return url.to_vec();
    }
    let mut out = url[..scheme_at + 3].to_vec();
    out.extend_from_slice(anon_part);
    out
}

/// Upstream `transport_summary_width`: twice the widest abbreviated id plus three.
pub fn summary_width(refs: &[FetchRef], odb: &crate::odb::Odb) -> usize {
    let mut max = 0usize;
    for reference in refs {
        for oid in [&reference.old_oid, &Oid::null(reference.old_oid.kind())] {
            let width = odb.unique_digits(oid, 7).unwrap_or_else(|_| oid.kind().hex_len());
            if width > max {
                max = width;
            }
        }
    }
    if max == 0 {
        max = 7;
    }
    2 * max + 3
}

fn pad(text: &[u8], width: usize) -> Vec<u8> {
    let mut out = text.to_vec();
    if out.len() < width {
        out.resize(width, b' ');
    }
    out
}

pub struct DisplayState {
    pub format: DisplayFormat,
    pub verbosity: i32,
    pub url: Vec<u8>,
    pub url_len: usize,
    pub shown_url: bool,
    pub refcol_width: usize,
}

fn refcol_width(ref_map: &[FetchRef], compact: bool, verbosity: i32, environment: &Environment) -> usize {
    let mut max = term_columns(environment);
    if compact {
        max = max * 2 / 3;
    }
    let mut width = 10usize;
    for reference in ref_map {
        if reference.status == RefStatus::RejectShallow {
            continue;
        }
        let Some(peer) = &reference.peer_ref else { continue };
        if reference.name == b"HEAD" {
            continue;
        }
        if verbosity <= 0 && peer.old_oid == reference.old_oid {
            continue;
        }
        let rlen = strwidth(prettify_refname(&reference.name));
        let llen = if compact { 0 } else { strwidth(prettify_refname(&peer.name)) };
        let len = 21 + rlen + 4 + llen;
        if len >= max {
            continue;
        }
        if width < rlen {
            width = rlen;
        }
    }
    width
}

impl DisplayState {
    pub fn new(
        format: DisplayFormat,
        verbosity: i32,
        raw_url: Option<&[u8]>,
        ref_map: &[FetchRef],
        environment: &Environment,
    ) -> Self {
        let url = match raw_url {
            Some(url) => anonymize_url(url),
            None => b"foreign".to_vec(),
        };
        let mut i = url.len();
        while i > 0 && url[i - 1] == b'/' {
            i -= 1;
        }
        let mut url_len = i;
        if i > 4 && url[..i].ends_with(b".git") {
            url_len = i - 4;
        }
        let refcol_width = if verbosity < 0 {
            0
        } else if format == DisplayFormat::Porcelain {
            0
        } else {
            refcol_width(ref_map, format == DisplayFormat::Compact, verbosity, environment)
        };
        Self { format, verbosity, url, url_len, shown_url: false, refcol_width }
    }

    fn print_remote_to_local(&self, remote: &[u8], local: &[u8]) -> Vec<u8> {
        let mut out = pad(remote, self.refcol_width);
        out.extend_from_slice(b" -> ");
        out.extend_from_slice(local);
        out
    }

    fn print_compact(&self, remote: &[u8], local: &[u8]) -> Vec<u8> {
        if remote == local {
            let mut out = pad(remote, self.refcol_width);
            out.extend_from_slice(b" -> *");
            return out;
        }
        let mut r = remote.to_vec();
        let mut l = local.to_vec();
        if !find_and_replace(&mut r, local, b"*") {
            let _ = find_and_replace(&mut l, remote, b"*");
        }
        self.print_remote_to_local(&r, &l)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn display_ref_update(
        &mut self,
        code: u8,
        summary: &[u8],
        error: Option<&[u8]>,
        remote: &[u8],
        local: &[u8],
        old_oid: &Oid,
        new_oid: &Oid,
        summary_width: usize,
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> Result<()> {
        if self.verbosity < 0 {
            return Ok(());
        }
        let mut line = Vec::new();
        match self.format {
            DisplayFormat::Full | DisplayFormat::Compact => {
                if !self.shown_url {
                    line.extend_from_slice(b"From ");
                    line.extend_from_slice(&self.url[..self.url_len]);
                    line.push(b'\n');
                    self.shown_url = true;
                }
                let width = summary_width + summary.len() - strwidth(summary);
                line.extend_from_slice(b" ");
                line.push(code);
                line.push(b' ');
                line.extend_from_slice(&pad(summary, width));
                line.push(b' ');
                let remote = prettify_refname(remote);
                let local = prettify_refname(local);
                if self.format == DisplayFormat::Compact {
                    line.extend_from_slice(&self.print_compact(remote, local));
                } else {
                    line.extend_from_slice(&self.print_remote_to_local(remote, local));
                }
                if let Some(error) = error {
                    line.extend_from_slice(b"  (");
                    line.extend_from_slice(error);
                    line.push(b')');
                }
                line.push(b'\n');
                err.write_all(&line).map_err(|e| crate::Error::fatal(format!("write error: {e}")))?;
            }
            DisplayFormat::Porcelain => {
                line.push(code);
                line.push(b' ');
                line.extend_from_slice(old_oid.to_string().as_bytes());
                line.push(b' ');
                line.extend_from_slice(new_oid.to_string().as_bytes());
                line.push(b' ');
                line.extend_from_slice(local);
                line.push(b'\n');
                out.write_all(&line).map_err(|e| crate::Error::fatal(format!("write error: {e}")))?;
            }
        }
        Ok(())
    }
}

fn find_and_replace(haystack: &mut Vec<u8>, needle: &[u8], placeholder: &[u8]) -> bool {
    let nlen = needle.len();
    let position = if haystack.len() >= nlen && haystack.ends_with(needle) {
        Some(haystack.len() - nlen)
    } else if nlen == 0 {
        None
    } else {
        haystack.windows(nlen).position(|window| window == needle)
    };
    let Some(p) = position else { return false };
    if p > 0 && haystack[p - 1] != b'/' {
        return false;
    }
    let plen = haystack.len() - p;
    if plen > nlen && haystack[p + nlen] != b'/' {
        return false;
    }
    haystack.splice(p..p + nlen, placeholder.iter().copied());
    true
}

/// Upstream `struct ref_update_display_info`: one line held back until the transaction
/// has been committed, when a refused update is known.
#[derive(Clone, Debug)]
pub struct DisplayInfo {
    pub failed: bool,
    pub success_code: u8,
    pub fail_code: u8,
    pub summary: Vec<u8>,
    pub success_detail: Option<Vec<u8>>,
    pub fail_detail: Option<Vec<u8>>,
    pub refname: Vec<u8>,
    pub remote: Vec<u8>,
    pub old_oid: Oid,
    pub new_oid: Oid,
}

impl DisplayInfo {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        success_code: u8,
        fail_code: u8,
        summary: &[u8],
        success_detail: Option<&[u8]>,
        fail_detail: Option<&[u8]>,
        refname: &[u8],
        remote: &[u8],
        old_oid: Oid,
        new_oid: Oid,
    ) -> Self {
        Self {
            failed: false,
            success_code,
            fail_code,
            summary: summary.to_vec(),
            success_detail: success_detail.map(<[u8]>::to_vec),
            fail_detail: fail_detail.map(<[u8]>::to_vec),
            refname: refname.to_vec(),
            remote: remote.to_vec(),
            old_oid,
            new_oid,
        }
    }

    pub fn display(
        &self,
        state: &mut DisplayState,
        summary_width: usize,
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> Result<()> {
        state.display_ref_update(
            if self.failed { self.fail_code } else { self.success_code },
            &self.summary,
            if self.failed { self.fail_detail.as_deref() } else { self.success_detail.as_deref() },
            &self.remote,
            &self.refname,
            &self.old_oid,
            &self.new_oid,
            summary_width,
            out,
            err,
        )
    }
}

pub fn write_error(error: std::io::Error) -> Error {
    Error::fatal(format!("write error: {}", crate::error::errno_text(&error)))
}
