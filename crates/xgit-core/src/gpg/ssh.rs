//! SSH signature checking and signing through `ssh-keygen`.
//!
//! Ported from upstream `gpg-interface.c`.

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt as _;

use crate::date::{self, DateMode, DateModeType};
use crate::environment::Environment;
use crate::odb::Notices;
use crate::stripspace;

use super::parse::SignatureCheck;
use super::process::{capture, contains, find, strip_cr_before_lf, write_temp};
use super::signing::{expand_setting_path, is_literal_ssh_key};
use super::{Format, Settings, TrustLevel};

/// Upstream `verify_ssh_signed_buffer`. Returns zero only when verification succeeded.
pub(crate) fn verify(
    sigc: &mut SignatureCheck,
    signature: &[u8],
    settings: &Settings,
    environment: &Environment,
    notices: &Notices,
) -> i32 {
    let Some(allowed) = settings.ssh_allowed_signers() else {
        notices.error(
            "gpg.ssh.allowedSignersFile needs to be configured and exist for ssh signature verification",
        );
        return -1;
    };
    let Some(sig_file) = write_temp(
        environment,
        b".git_vtag_tmp",
        signature,
        "failed writing detached signature to",
        notices,
    ) else {
        return -1;
    };
    let mut verify_time = Vec::new();
    if sigc.payload_timestamp != 0 {
        let mode = DateMode {
            kind: DateModeType::Strftime,
            local: true,
            strftime_format: Some(b"%Y%m%d%H%M%S".to_vec()),
        };
        if let Ok(text) = date::show_date(sigc.payload_timestamp, 0, &mode, 0) {
            verify_time.extend_from_slice(b"-Overify-time=");
            verify_time.extend_from_slice(&text);
        }
    }
    let program = settings.program_argument(Format::Ssh);
    let principals = capture(
        environment,
        [
            vec![
                program.clone(),
                "-Y".into(),
                "find-principals".into(),
                "-f".into(),
                allowed.as_os_str().to_os_string(),
                "-s".into(),
                sig_file.argument(),
            ],
            (!verify_time.is_empty()).then(|| OsString::from_vec(verify_time.clone())).into_iter().collect(),
        ]
        .concat(),
        None,
        notices,
    );
    if principals.status != 0 && contains(&principals.stderr, b"usage:") {
        notices.error(
            "ssh-keygen -Y find-principals/verify is needed for ssh signature verification (available in openssh version 8.2p1+)",
        );
        return principals.status;
    }
    let payload = sigc.payload.clone().unwrap_or_default();
    let (mut keygen_out, mut keygen_err, mut ret);
    if principals.status != 0 || principals.stdout.is_empty() {
        let checked = capture(
            environment,
            [
                vec![
                    program,
                    "-Y".into(),
                    "check-novalidate".into(),
                    "-n".into(),
                    "git".into(),
                    "-s".into(),
                    sig_file.argument(),
                ],
                (!verify_time.is_empty()).then(|| OsString::from_vec(verify_time.clone())).into_iter().collect(),
            ]
            .concat(),
            Some(&payload),
            notices,
        );
        keygen_out = checked.stdout;
        keygen_err = checked.stderr;
        ret = -1;
    } else {
        keygen_out = Vec::new();
        keygen_err = Vec::new();
        ret = -1;
        let mut at = 0usize;
        while at < principals.stdout.len() {
            let rest = &principals.stdout[at..];
            let mut end = rest.iter().position(|&byte| byte == b'\n').unwrap_or(rest.len());
            let has_newline = end < rest.len();
            if has_newline && end > 0 && rest[end - 1] == b'\r' {
                end -= 1;
            }
            at += if has_newline { end + 1 + usize::from(rest.get(end) == Some(&b'\r')) } else { rest.len() };
            let principal = &rest[..end];
            if principal.is_empty() {
                continue;
            }
            keygen_out.clear();
            keygen_err.clear();
            let mut args = vec![
                settings.program_argument(Format::Ssh),
                "-Y".into(),
                "verify".into(),
                "-n".into(),
                "git".into(),
                "-f".into(),
                allowed.as_os_str().to_os_string(),
                "-I".into(),
                OsString::from_vec(principal.to_vec()),
                "-s".into(),
                sig_file.argument(),
            ];
            if !verify_time.is_empty() {
                args.push(OsString::from_vec(verify_time.clone()));
            }
            if let Some(revocation) = settings.ssh_revocation_file() {
                if revocation.exists() {
                    args.push("-r".into());
                    args.push(revocation.as_os_str().to_os_string());
                } else {
                    let mut text = b"ssh signing revocation file configured but not found: ".to_vec();
                    text.extend_from_slice(revocation.as_os_str().as_encoded_bytes());
                    notices.warning(text);
                }
            }
            let checked = capture(environment, args, Some(&payload), notices);
            keygen_out = checked.stdout;
            keygen_err = checked.stderr;
            ret = checked.status;
            if ret == 0 && !keygen_out.starts_with(b"Good") {
                ret = 1;
            }
            if ret == 0 {
                break;
            }
        }
    }
    let mut output = stripspace::strip(&keygen_out, None);
    let err = stripspace::strip(&keygen_err, None);
    output.extend_from_slice(&principals.stderr);
    output.extend_from_slice(&err);
    sigc.gpg_status = Some(output.clone());
    sigc.output = Some(output);
    parse_ssh_output(sigc);
    ret
}

/// Reads what `ssh-keygen` said into the result fields. Upstream `parse_ssh_output`.
pub(crate) fn parse_ssh_output(sigc: &mut SignatureCheck) {
    sigc.result = b'B';
    sigc.trust_level = TrustLevel::Never;
    let output = sigc.output.as_deref().unwrap_or_default();
    let line_end = output.iter().position(|&byte| byte == b'\n').unwrap_or(output.len());
    let line = &output[..line_end];
    let rest;
    if let Some(after) = line.strip_prefix(b"Good \"git\" signature for ") {
        let mut at = after;
        let mut found = false;
        while let Some(position) = find(at, b" with ") {
            at = &at[position + 1..];
            found = true;
        }
        if !found {
            return;
        }
        sigc.result = b'G';
        sigc.trust_level = TrustLevel::Fully;
        let end = after.len() - at.len() - 1;
        sigc.signer = Some(after[..end].to_vec());
        rest = at;
    } else if let Some(after) = line.strip_prefix(b"Good \"git\" signature with ") {
        sigc.result = b'G';
        sigc.trust_level = TrustLevel::Undefined;
        rest = after;
    } else {
        return;
    }
    if let Some(at) = find(rest, b"key ") {
        let fingerprint = rest[at + 4..].to_vec();
        sigc.fingerprint = Some(fingerprint.clone());
        sigc.key = Some(fingerprint);
    } else {
        sigc.result = b'B';
    }
}

/// Upstream `sign_buffer_ssh`; appends the signature to `signature`.
pub(crate) fn sign(
    buffer: &[u8],
    signature: &mut Vec<u8>,
    settings: &Settings,
    environment: &Environment,
    signing_key: &[u8],
    notices: &Notices,
) -> bool {
    if signing_key.is_empty() {
        notices.error("user.signingKey needs to be set for ssh signing");
        return false;
    }
    let literal = is_literal_ssh_key(signing_key);
    let _key_file;
    let key_argument = match literal {
        Some(literal_key) => {
            let Some(temp) = write_temp(
                environment,
                b".git_signing_key_tmp",
                literal_key,
                "failed writing ssh signing key to",
                notices,
            ) else {
                return false;
            };
            let argument = temp.argument();
            _key_file = Some(temp);
            argument
        }
        None => {
            _key_file = None;
            match expand_setting_path(environment, signing_key) {
                Ok(Some(path)) => path.into_os_string(),
                Ok(None) => OsString::new(),
                Err(error) => {
                    if let crate::Error::Fatal(text) = error {
                        notices.error(text);
                    }
                    return false;
                }
            }
        }
    };
    let Some(buffer_file) = write_temp(
        environment,
        b".git_signing_buffer_tmp",
        buffer,
        "failed writing ssh signing key buffer to",
        notices,
    ) else {
        return false;
    };
    let mut args = vec![
        settings.program_argument(Format::Ssh),
        "-Y".into(),
        "sign".into(),
        "-n".into(),
        "git".into(),
        "-f".into(),
        key_argument,
    ];
    if literal.is_some() {
        args.push("-U".into());
    }
    args.push(buffer_file.argument());
    let result = capture(environment, args, None, notices);
    if result.status != 0 {
        if contains(&result.stderr, b"usage:") {
            notices.error(
                "ssh-keygen -Y sign is needed for ssh signing (available in openssh version 8.2p1+)",
            );
        }
        notices.error(result.stderr);
        return false;
    }
    let bottom = signature.len();
    let mut sig_path = buffer_file.path().as_os_str().to_os_string();
    sig_path.push(".sig");
    match std::fs::read(&sig_path) {
        Ok(data) => {
            signature.extend_from_slice(&data);
            strip_cr_before_lf(signature, bottom);
            let _ = std::fs::remove_file(&sig_path);
            true
        }
        Err(error) => {
            let mut message = b"failed reading ssh signing data buffer from '".to_vec();
            message.extend_from_slice(sig_path.as_os_str().as_encoded_bytes());
            message.extend_from_slice(b"': ");
            message.extend_from_slice(crate::error::errno_text(&error).as_bytes());
            notices.error(message);
            let _ = std::fs::remove_file(&sig_path);
            false
        }
    }
}
