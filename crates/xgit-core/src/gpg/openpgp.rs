//! OpenPGP and X.509 signature checking and signing through `gpg` and `gpgsm`.
//!
//! Ported from upstream `gpg-interface.c`.

use crate::environment::Environment;
use crate::odb::Notices;

use super::parse::SignatureCheck;
use super::process::{capture, contains, has_status_line, strip_cr_before_lf, write_temp};
use super::{Format, Settings, TrustLevel};

const EXCLUSIVE: u32 = 1 << 0;
const KEYID: u32 = 1 << 1;
const UID: u32 = 1 << 2;
const FINGERPRINT: u32 = 1 << 3;
const TRUST_LEVEL: u32 = 1 << 4;
const STD_SIG: u32 = EXCLUSIVE | KEYID | UID;

struct StatusEntry {
    result: u8,
    prefix: &'static [u8],
    flags: u32,
}

const STATUSES: [StatusEntry; 8] = [
    StatusEntry { result: b'G', prefix: b"GOODSIG ", flags: STD_SIG },
    StatusEntry { result: b'B', prefix: b"BADSIG ", flags: STD_SIG },
    StatusEntry { result: b'E', prefix: b"ERRSIG ", flags: EXCLUSIVE | KEYID },
    StatusEntry { result: b'X', prefix: b"EXPSIG ", flags: STD_SIG },
    StatusEntry { result: b'Y', prefix: b"EXPKEYSIG ", flags: STD_SIG },
    StatusEntry { result: b'R', prefix: b"REVKEYSIG ", flags: STD_SIG },
    StatusEntry { result: 0, prefix: b"VALIDSIG ", flags: FINGERPRINT },
    StatusEntry { result: 0, prefix: b"TRUST_", flags: TRUST_LEVEL },
];

/// Upstream `verify_gpg_signed_buffer`. Returns zero only when verification succeeded.
pub(crate) fn verify(
    sigc: &mut SignatureCheck,
    format: Format,
    signature: &[u8],
    settings: &Settings,
    environment: &Environment,
    notices: &Notices,
) -> i32 {
    let Some(sig_file) = write_temp(
        environment,
        b".git_vtag_tmp",
        signature,
        "failed writing detached signature to",
        notices,
    ) else {
        return -1;
    };
    let mut args = vec![settings.program_argument(format)];
    if format == Format::OpenPgp {
        args.push("--keyid-format=long".into());
    }
    args.extend([
        "--status-fd=1".into(),
        "--verify".into(),
        sig_file.argument(),
        "-".into(),
    ]);
    let payload = sigc.payload.clone().unwrap_or_default();
    let out = capture(environment, args, Some(&payload), notices);
    let mut ret = out.status;
    if !contains(&out.stdout, b"\n[GNUPG:] GOODSIG ")
        && !contains(&out.stdout, b"\n[GNUPG:] EXPKEYSIG ")
    {
        ret |= 1;
    }
    sigc.output = Some(out.stderr);
    sigc.gpg_status = Some(out.stdout);
    let Some(status) = sigc.gpg_status.clone() else { return ret };
    parse_gpg_output(sigc, &status);
    ret
}

fn parse_gpg_output(sigc: &mut SignatureCheck, status: &[u8]) {
    let mut seen_exclusive_status = 0u32;
    for raw in status.split(|&byte| byte == b'\n') {
        let Some(line) = raw.strip_prefix(b"[GNUPG:] ") else { continue };
        for entry in &STATUSES {
            let Some(rest) = line.strip_prefix(entry.prefix) else { continue };
            if entry.flags & EXCLUSIVE != 0 {
                if seen_exclusive_status > 0 {
                    fail_status(sigc);
                    return;
                }
                seen_exclusive_status += 1;
            }
            if entry.result != 0 {
                sigc.result = entry.result;
            }
            let mut line = rest;
            if entry.flags & KEYID != 0 {
                let space = line.iter().position(|&byte| byte == b' ');
                let key = match space {
                    Some(at) => &line[..at],
                    None => line,
                };
                sigc.key = Some(key.to_vec());
                if let Some(at) = space
                    && entry.flags & UID != 0
                {
                    line = &line[at + 1..];
                    sigc.signer = Some(line.to_vec());
                }
            }
            if entry.flags & TRUST_LEVEL != 0 {
                let end = line
                    .iter()
                    .position(|&byte| byte == b' ' || byte == b'\n')
                    .unwrap_or(line.len());
                match TrustLevel::from_status(&line[..end]) {
                    Some(level) => sigc.trust_level = level,
                    None => {
                        fail_status(sigc);
                        return;
                    }
                }
            }
            if entry.flags & FINGERPRINT != 0 {
                let end = line.len();
                let mut next = line.iter().position(|&byte| byte == b' ');
                let fingerprint = match next {
                    Some(at) => &line[..at],
                    None => line,
                };
                sigc.fingerprint = Some(fingerprint.to_vec());
                let mut position = 0usize;
                let mut remaining = 9;
                while remaining > 0 {
                    let Some(at) = next else { break };
                    if at >= end {
                        break;
                    }
                    position = at + 1;
                    next = line[position..].iter().position(|&byte| byte == b' ').map(|at| position + at);
                    remaining -= 1;
                }
                if remaining == 0 {
                    sigc.primary_key_fingerprint = Some(line[position..end].to_vec());
                } else {
                    sigc.primary_key_fingerprint = None;
                }
            }
            break;
        }
    }
}

fn fail_status(sigc: &mut SignatureCheck) {
    sigc.result = b'E';
    sigc.primary_key_fingerprint = None;
    sigc.fingerprint = None;
    sigc.signer = None;
    sigc.key = None;
}

/// Upstream `sign_buffer_gpg`; appends the signature to `signature`.
pub(crate) fn sign(
    buffer: &[u8],
    signature: &mut Vec<u8>,
    settings: &Settings,
    environment: &Environment,
    signing_key: &[u8],
    notices: &Notices,
) -> bool {
    let args = vec![
        settings.program_argument(settings.format()),
        "--status-fd=2".into(),
        "-bsau".into(),
        std::os::unix::ffi::OsStringExt::from_vec(signing_key.to_vec()),
    ];
    let out = capture(environment, args, Some(buffer), notices);
    let mut ret = out.status;
    if !has_status_line(&out.stderr, b"[GNUPG:] SIG_CREATED ") {
        ret |= 1;
    }
    if ret != 0 {
        let mut message = b"gpg failed to sign the data:\n".to_vec();
        if out.stderr.is_empty() {
            message.extend_from_slice(b"(no gpg output)");
        } else {
            message.extend_from_slice(&out.stderr);
        }
        notices.error(message);
        return false;
    }
    let bottom = signature.len();
    signature.extend_from_slice(&out.stdout);
    strip_cr_before_lf(signature, bottom);
    true
}
