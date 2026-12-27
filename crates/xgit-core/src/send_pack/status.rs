//! Push status output: upstream `transport_print_push_status` and `print_helper_status`.

use std::io::Write;

use crate::Result;

use super::{put, PushReport, Ref, RefStatus};

const SUMMARY_WIDTH: usize = 17;
const ABBREV: usize = 7;

/// ANSI sequences around a rejected status line, from `color.transport`.
#[derive(Clone, Debug, Default)]
pub struct StatusColors {
    /// Escape sequence before a rejected status line.
    pub rejected: Vec<u8>,
    /// Escape sequence after it.
    pub reset: Vec<u8>,
}

/// A non-fast-forward rejection of the current branch.
pub const REJECT_NON_FF_HEAD: u8 = 1 << 0;
/// A non-fast-forward rejection of another ref.
pub const REJECT_NON_FF_OTHER: u8 = 1 << 1;
/// A rejected tag overwrite.
pub const REJECT_ALREADY_EXISTS: u8 = 1 << 2;
/// A rejection whose old value the remote lacks.
pub const REJECT_FETCH_FIRST: u8 = 1 << 3;
/// A rejection of a non-commit update without force.
pub const REJECT_NEEDS_FORCE: u8 = 1 << 4;
/// A rejection because the tracking ref moved since checkout.
pub const REJECT_REF_NEEDS_UPDATE: u8 = 1 << 5;

/// Whether any ref has a status other than up to date or accepted.
pub fn push_had_errors(refs: &[Ref]) -> bool {
    refs.iter().any(|reference| {
        !matches!(reference.status, RefStatus::None | RefStatus::UpToDate | RefStatus::Ok)
    })
}

/// Upstream `transport_print_push_status`'s `reject_reasons`, which decide on the advice.
pub fn reject_reasons(refs: &[Ref], head: Option<&[u8]>) -> u8 {
    let mut reasons = 0u8;
    for reference in refs {
        match reference.status {
            RefStatus::RejectNonFastforward => {
                if head == Some(reference.name.as_slice()) {
                    reasons |= REJECT_NON_FF_HEAD;
                } else {
                    reasons |= REJECT_NON_FF_OTHER;
                }
            }
            RefStatus::RejectAlreadyExists => reasons |= REJECT_ALREADY_EXISTS,
            RefStatus::RejectFetchFirst => reasons |= REJECT_FETCH_FIRST,
            RefStatus::RejectNeedsForce => reasons |= REJECT_NEEDS_FORCE,
            RefStatus::RejectRemoteUpdated => reasons |= REJECT_REF_NEEDS_UPDATE,
            _ => {}
        }
    }
    reasons
}

fn abbrev(oid: &crate::oid::Oid) -> String {
    let text = oid.to_string();
    text[..ABBREV.min(text.len())].to_owned()
}

fn prettify(name: &[u8]) -> &[u8] {
    for prefix in [&b"refs/heads/"[..], b"refs/tags/", b"refs/remotes/"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            return rest;
        }
    }
    name
}

pub fn transport_anonymize_url(url: &[u8]) -> Vec<u8> {
    if crate::url::url_is_local_not_ssh(url) {
        return url.to_vec();
    }
    let Some(at) = url.iter().position(|&byte| byte == b'@') else { return url.to_vec() };
    let after = &url[at + 1..];
    match url.windows(3).position(|window| window == b"://") {
        Some(end) => {
            let valid = url[..end]
                .iter()
                .all(|&byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'.' | b'-'));
            if !valid {
                return url.to_vec();
            }
            if let Some(slash) = url[end + 3..].iter().position(|&byte| byte == b'/')
                && end + 3 + slash < at
            {
                return url.to_vec();
            }
            let mut out = url[..end + 3].to_vec();
            out.extend_from_slice(after);
            out
        }
        None => {
            if !after.contains(&b':') {
                return url.to_vec();
            }
            after.to_vec()
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn print_ref_status(
    flag: u8,
    summary: &[u8],
    to: &Ref,
    from: Option<&Ref>,
    msg: Option<&[u8]>,
    report: Option<&PushReport>,
    porcelain: bool,
    colors: &StatusColors,
    out: &mut dyn Write,
) -> Result<()> {
    let to_name = report.and_then(|report| report.ref_name.as_deref()).unwrap_or(&to.name);
    if porcelain {
        let mut line = Vec::new();
        line.push(flag);
        line.push(b'\t');
        if let Some(from) = from {
            line.extend_from_slice(&from.name);
            line.push(b':');
        } else {
            line.push(b':');
        }
        line.extend_from_slice(to_name);
        line.push(b'\t');
        line.extend_from_slice(summary);
        if let Some(msg) = msg {
            line.extend_from_slice(b" (");
            line.extend_from_slice(msg);
            line.push(b')');
        }
        line.push(b'\n');
        return put(out, &line);
    }
    let failed = !matches!(to.status, RefStatus::None | RefStatus::UpToDate | RefStatus::Ok);
    let mut line = vec![b' '];
    if failed {
        line.extend_from_slice(&colors.rejected);
    }
    line.push(flag);
    line.push(b' ');
    line.extend_from_slice(summary);
    if summary.len() < SUMMARY_WIDTH {
        line.extend(std::iter::repeat_n(b' ', SUMMARY_WIDTH - summary.len()));
    }
    if failed {
        line.extend_from_slice(&colors.reset);
    }
    line.push(b' ');
    if let Some(from) = from {
        line.extend_from_slice(prettify(&from.name));
        line.extend_from_slice(b" -> ");
        line.extend_from_slice(prettify(to_name));
    } else {
        line.extend_from_slice(prettify(to_name));
    }
    if let Some(msg) = msg {
        line.extend_from_slice(b" (");
        line.extend_from_slice(msg);
        line.push(b')');
    }
    line.push(b'\n');
    put(out, &line)
}

fn print_ok_ref_status(
    reference: &Ref,
    report: Option<&PushReport>,
    porcelain: bool,
    colors: &StatusColors,
    out: &mut dyn Write,
) -> Result<()> {
    let old_oid = report.and_then(|report| report.old_oid).unwrap_or(reference.old_oid);
    let new_oid = report.and_then(|report| report.new_oid).unwrap_or(reference.new_oid);
    let ref_name = report.and_then(|report| report.ref_name.as_deref()).unwrap_or(&reference.name);
    let forced = reference.forced_update || report.is_some_and(|report| report.forced_update);
    if reference.deletion {
        return print_ref_status(b'-', b"[deleted]", reference, None, None, report, porcelain, colors, out);
    }
    if old_oid.is_null() {
        let summary: &[u8] = if ref_name.starts_with(b"refs/tags/") {
            b"[new tag]"
        } else if ref_name.starts_with(b"refs/heads/") {
            b"[new branch]"
        } else {
            b"[new reference]"
        };
        return print_ref_status(
            b'*',
            summary,
            reference,
            reference.peer_ref.as_deref(),
            None,
            report,
            porcelain,
            colors,
            out,
        );
    }
    let mut quickref = abbrev(&old_oid).into_bytes();
    let (flag, msg): (u8, Option<&[u8]>) = if forced {
        quickref.extend_from_slice(b"...");
        (b'+', Some(b"forced update"))
    } else {
        quickref.extend_from_slice(b"..");
        (b' ', None)
    };
    quickref.extend_from_slice(abbrev(&new_oid).as_bytes());
    print_ref_status(flag, &quickref, reference, reference.peer_ref.as_deref(), msg, report, porcelain, colors, out)
}

fn print_one_report(
    reference: &Ref,
    dest: &[u8],
    count: usize,
    report: Option<&PushReport>,
    porcelain: bool,
    colors: &StatusColors,
    out: &mut dyn Write,
) -> Result<()> {
    if count == 0 {
        let mut line = b"To ".to_vec();
        line.extend_from_slice(&transport_anonymize_url(dest));
        line.push(b'\n');
        put(out, &line)?;
    }
    let from: Option<&Ref> = reference.peer_ref.as_deref();
    match reference.status {
        RefStatus::None => print_ref_status(b'X', b"[no match]", reference, None, None, report, porcelain, colors, out),
        RefStatus::RejectNoDelete => print_ref_status(
            b'!',
            b"[rejected]",
            reference,
            None,
            Some(b"remote does not support deleting refs"),
            report,
            porcelain,
            colors,
            out,
        ),
        RefStatus::UpToDate => print_ref_status(
            b'=',
            b"[up to date]",
            reference,
            from,
            None,
            report,
            porcelain,
            colors,
            out,
        ),
        RefStatus::RejectNonFastforward => print_ref_status(
            b'!',
            b"[rejected]",
            reference,
            from,
            Some(b"non-fast-forward"),
            report,
            porcelain,
            colors,
            out,
        ),
        RefStatus::RejectAlreadyExists => print_ref_status(
            b'!',
            b"[rejected]",
            reference,
            from,
            Some(b"already exists"),
            report,
            porcelain,
            colors,
            out,
        ),
        RefStatus::RejectFetchFirst => print_ref_status(
            b'!',
            b"[rejected]",
            reference,
            from,
            Some(b"fetch first"),
            report,
            porcelain,
            colors,
            out,
        ),
        RefStatus::RejectNeedsForce => print_ref_status(
            b'!',
            b"[rejected]",
            reference,
            from,
            Some(b"needs force"),
            report,
            porcelain,
            colors,
            out,
        ),
        RefStatus::RejectStale => print_ref_status(
            b'!',
            b"[rejected]",
            reference,
            from,
            Some(b"stale info"),
            report,
            porcelain,
            colors,
            out,
        ),
        RefStatus::RejectRemoteUpdated => print_ref_status(
            b'!',
            b"[rejected]",
            reference,
            from,
            Some(b"remote ref updated since checkout"),
            report,
            porcelain,
            colors,
            out,
        ),
        RefStatus::RejectShallow => print_ref_status(
            b'!',
            b"[rejected]",
            reference,
            from,
            Some(b"new shallow roots not allowed"),
            report,
            porcelain,
            colors,
            out,
        ),
        RefStatus::RemoteReject => print_ref_status(
            b'!',
            b"[remote rejected]",
            reference,
            if reference.deletion { None } else { from },
            reference.remote_status.as_deref(),
            report,
            porcelain,
            colors,
            out,
        ),
        RefStatus::ExpectingReport => print_ref_status(
            b'!',
            b"[remote failure]",
            reference,
            if reference.deletion { None } else { from },
            Some(b"remote failed to report status"),
            report,
            porcelain,
            colors,
            out,
        ),
        RefStatus::AtomicPushFailed => print_ref_status(
            b'!',
            b"[rejected]",
            reference,
            from,
            Some(b"atomic push failed"),
            report,
            porcelain,
            colors,
            out,
        ),
        RefStatus::Ok => print_ok_ref_status(reference, report, porcelain, colors, out),
    }
}

fn print_one_status(
    reference: &Ref,
    dest: &[u8],
    count: usize,
    porcelain: bool,
    colors: &StatusColors,
    out: &mut dyn Write,
) -> Result<usize> {
    if reference.report.is_empty() {
        print_one_report(reference, dest, count, None, porcelain, colors, out)?;
        return Ok(1);
    }
    for (index, report) in reference.report.iter().enumerate() {
        print_one_report(reference, dest, count + index, Some(report), porcelain, colors, out)?;
    }
    Ok(reference.report.len())
}

/// Upstream `transport_print_push_status`.
/// Writes the `To` line and every ref status, and reports nothing when no ref matches.
pub fn print_push_status(
    dest: &[u8],
    refs: &[Ref],
    verbose: bool,
    porcelain: bool,
    colors: &StatusColors,
    out: &mut dyn Write,
) -> Result<()> {
    let mut count = 0usize;
    if verbose {
        for reference in refs {
            if reference.status == RefStatus::UpToDate {
                count += print_one_status(reference, dest, count, porcelain, colors, out)?;
            }
        }
    }
    for reference in refs {
        if reference.status == RefStatus::Ok {
            count += print_one_status(reference, dest, count, porcelain, colors, out)?;
        }
    }
    for reference in refs {
        if !matches!(reference.status, RefStatus::None | RefStatus::UpToDate | RefStatus::Ok) {
            count += print_one_status(reference, dest, count, porcelain, colors, out)?;
        }
    }
    Ok(())
}

/// Upstream `transport_refs_pushed`.
pub fn refs_pushed(refs: &[Ref]) -> bool {
    refs.iter()
        .any(|reference| !matches!(reference.status, RefStatus::None | RefStatus::UpToDate))
}

/// Upstream `print_helper_status`.
pub fn print_helper_status(refs: &[Ref], out: &mut dyn Write) -> Result<()> {
    for reference in refs {
        let (res, mut msg): (&[u8], Option<&[u8]>) = match reference.status {
            RefStatus::None => (b"error", Some(b"no match")),
            RefStatus::Ok => (b"ok", None),
            RefStatus::UpToDate => (b"ok", Some(b"up to date")),
            RefStatus::RejectNonFastforward => (b"error", Some(b"non-fast forward")),
            RefStatus::RejectFetchFirst => (b"error", Some(b"fetch first")),
            RefStatus::RejectNeedsForce => (b"error", Some(b"needs force")),
            RefStatus::RejectStale => (b"error", Some(b"stale info")),
            RefStatus::RejectRemoteUpdated => (b"error", Some(b"remote ref updated since checkout")),
            RefStatus::RejectAlreadyExists => (b"error", Some(b"already exists")),
            RefStatus::RejectNoDelete | RefStatus::RemoteReject => (b"error", None),
            RefStatus::ExpectingReport => (b"error", Some(b"expecting report")),
            _ => continue,
        };
        let mut buf = res.to_vec();
        buf.push(b' ');
        buf.extend_from_slice(&reference.name);
        if let Some(remote) = &reference.remote_status {
            msg = Some(remote.as_slice());
        }
        if let Some(msg) = msg {
            buf.push(b' ');
            crate::quote::quote_c_style(msg, false, &mut buf);
        }
        buf.push(b'\n');
        if reference.status == RefStatus::Ok {
            for (index, report) in reference.report.iter().enumerate() {
                if index > 0 {
                    buf.extend_from_slice(b"ok ");
                    buf.extend_from_slice(&reference.name);
                    buf.push(b'\n');
                }
                if let Some(name) = &report.ref_name {
                    buf.extend_from_slice(b"option refname ");
                    buf.extend_from_slice(name);
                    buf.push(b'\n');
                }
                if let Some(oid) = report.old_oid {
                    buf.extend_from_slice(format!("option old-oid {oid}\n").as_bytes());
                }
                if let Some(oid) = report.new_oid {
                    buf.extend_from_slice(format!("option new-oid {oid}\n").as_bytes());
                }
                if report.forced_update {
                    buf.extend_from_slice(b"option forced-update\n");
                }
            }
        }
        put(out, &buf)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oid::{HashKind, Oid};

    #[test]
    fn urls_lose_only_the_user() {
        assert_eq!(transport_anonymize_url(b"ssh://user@host/repo"), b"ssh://host/repo");
        assert_eq!(transport_anonymize_url(b"user@host:repo"), b"host:repo");
        assert_eq!(transport_anonymize_url(b"./local"), b"./local");
        assert_eq!(transport_anonymize_url(b"http://host/path/user@x"), b"http://host/path/user@x");
    }

    #[test]
    fn new_branch_status_lines_look_like_push() {
        let hash = HashKind::Sha1;
        let oid = Oid::from_hex(hash, b"0123456789abcdef0123456789abcdef01234567").unwrap();
        let mut local = Ref::fresh(hash, b"refs/heads/main".to_vec());
        local.new_oid = oid;
        let mut remote = Ref::fresh(hash, b"refs/heads/main".to_vec());
        remote.peer_ref = Some(Box::new(local));
        remote.new_oid = oid;
        remote.status = RefStatus::Ok;
        let mut out = Vec::new();
        print_push_status(b"./remote", std::slice::from_ref(&remote), false, false, &StatusColors::default(), &mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "To ./remote\n * [new branch]      main -> main\n");
    }
}
