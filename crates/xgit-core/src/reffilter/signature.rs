//! Commit signature checks for `%(signature)` atoms.
//!
//! SSH signatures are verified with `ssh-keygen` as upstream `gpg-interface.c` does.

use std::ffi::{OsStr, OsString};
use std::fs::OpenOptions;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::date::{self, DateMode, DateModeType};
use crate::run_command::{ChildProcess, Stream};
use crate::{Error, Result};

use super::Workspace;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum TrustLevel {
    Undefined,
    Never,
    Fully,
}

impl TrustLevel {
    pub fn name(self) -> &'static str {
        match self {
            Self::Undefined => "undefined",
            Self::Never => "never",
            Self::Fully => "fully",
        }
    }
}

#[derive(Clone, Debug)]
pub struct SignatureCheck {
    pub result: u8,
    pub trust_level: TrustLevel,
    pub output: Vec<u8>,
    pub signer: Option<Vec<u8>>,
    pub key: Option<Vec<u8>>,
    pub fingerprint: Option<Vec<u8>>,
}

impl Default for SignatureCheck {
    fn default() -> Self {
        Self {
            result: b'N',
            trust_level: TrustLevel::Undefined,
            output: Vec::new(),
            signer: None,
            key: None,
            fingerprint: None,
        }
    }
}

fn parse_signed_by_header(buffer: &[u8], sha256: bool) -> Option<(Vec<u8>, Vec<u8>)> {
    let header: &[u8] = if sha256 { b"gpgsig-sha256" } else { b"gpgsig" };
    let mut payload = Vec::new();
    let mut signature = Vec::new();
    let mut in_signature = false;
    let mut other_signature = false;
    let mut saw_signature = false;
    let mut line_start = 0usize;
    while line_start < buffer.len() {
        let line_end = buffer[line_start..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(buffer.len(), |offset| line_start + offset + 1);
        let line = &buffer[line_start..line_end];
        let mut sig: Option<usize> = None;
        if in_signature && line.first() == Some(&b' ') {
            sig = Some(1);
        } else if let Some(rest) = line.strip_prefix(header)
            && rest.first() == Some(&b' ')
        {
            sig = Some(header.len() + 1);
            other_signature = false;
        } else if line.starts_with(b"gpgsig") {
            other_signature = true;
        } else if other_signature && line.first() != Some(&b' ') {
            other_signature = false;
        }
        if let Some(start) = sig {
            signature.extend_from_slice(&line[start..]);
            saw_signature = true;
            in_signature = true;
        } else {
            if line.first() == Some(&b'\n') {
                payload.extend_from_slice(&buffer[line_start..]);
                line_start = buffer.len();
                in_signature = false;
                continue;
            }
            if !other_signature {
                payload.extend_from_slice(line);
            }
            in_signature = false;
        }
        line_start = line_end;
    }
    saw_signature.then_some((payload, signature))
}

fn temp_signature_file(workspace: &Workspace, signature: &[u8]) -> Option<PathBuf> {
    use std::io::Write as _;
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let directory = workspace.directory;
    for _ in 0..100 {
        let number = COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!(".git_vtag_tmp{}_{number}", std::process::id());
        let path = directory.join(name);
        // Exclusive creation refuses existing paths and symlinks in the destination directory.
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                if file.write_all(signature).is_ok() {
                    return Some(path);
                }
                let _ = std::fs::remove_file(&path);
                return None;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

fn run_keygen(workspace: &Workspace, args: &[OsString], input: &[u8]) -> Option<(i32, Vec<u8>)> {
    let mut command = ChildProcess::new(workspace.environment, args.to_vec());
    command.stdin = Stream::Pipe;
    command.stdout = Stream::Pipe;
    command.stderr = Stream::Null;
    let notices = crate::odb::Notices::default();
    let mut running = command.start(&notices).ok()?;
    let exchange = running.exchange(input);
    let status = running.finish();
    Some((status, exchange.output))
}

fn parse_ssh_output(sigc: &mut SignatureCheck) {
    sigc.result = b'B';
    sigc.trust_level = TrustLevel::Never;
    let line_end = sigc.output.iter().position(|&byte| byte == b'\n').unwrap_or(sigc.output.len());
    let line = &sigc.output[..line_end];
    let rest = if let Some(rest) = line.strip_prefix(b"Good \"git\" signature for ") {
        rest
    } else if line.starts_with(b"Good \"git\" signature with ") {
        sigc.result = b'G';
        sigc.trust_level = TrustLevel::Undefined;
        line
    } else {
        return;
    };
    if line.starts_with(b"Good \"git\" signature for ") {
        let principal = rest;
        let mut line = rest;
        while let Some(at) = find_subslice(line, b" with ") {
            line = &line[at + 1..];
        }
        if line.as_ptr() != principal.as_ptr() {
            let end = rest.len().saturating_sub(line.len() + 1);
            sigc.result = b'G';
            sigc.trust_level = TrustLevel::Fully;
            sigc.signer = Some(rest[..end].to_vec());
        }
    }
    if let Some(at) = find_subslice(line, b"key ") {
        let key = line[at + 4..].to_vec();
        sigc.fingerprint = Some(key.clone());
        sigc.key = Some(key);
    } else {
        sigc.result = b'B';
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|window| window == needle)
}

pub fn check_commit_signature(workspace: &Workspace, content: &[u8]) -> Result<SignatureCheck> {
    let mut sigc = SignatureCheck::default();
    let sha256 = workspace.hash() == crate::oid::HashKind::Sha256;
    let Some((payload, signature)) = parse_signed_by_header(content, sha256) else {
        return Ok(sigc);
    };
    if signature.starts_with(b"-----BEGIN SSH SIGNATURE-----") {
    } else if signature.starts_with(b"-----BEGIN ") {
        return Err(Error::unsupported("OpenPGP and X.509 signature verification"));
    } else {
        return Ok(sigc);
    }
    let allowed = workspace
        .repository
        .config
        .get("gpg.ssh.allowedsignersfile")
        .and_then(|entry| entry.value.as_ref())
        .map(|value| PathBuf::from(OsStr::from_bytes(value)));
    let Some(allowed) = allowed else {
        workspace.diagnostic(
            b"error: gpg.ssh.allowedSignersFile needs to be configured and exist for ssh signature verification"
                .to_vec(),
        );
        return Ok(sigc);
    };
    let Some(temp) = temp_signature_file(workspace, &signature) else { return Ok(sigc) };
    let _ = verify_ssh(workspace, &allowed, &temp, &payload, &mut sigc);
    let _ = std::fs::remove_file(&temp);
    Ok(sigc)
}

fn payload_timestamp(payload: &[u8]) -> Option<i64> {
    for key in [b"committer ".as_slice()] {
        let mut at = 0usize;
        while at < payload.len() {
            let end = payload[at..].iter().position(|&byte| byte == b'\n').map_or(payload.len(), |o| at + o);
            let line = &payload[at..end];
            if let Some(rest) = line.strip_prefix(key) {
                if let Some(close) = rest.iter().position(|&byte| byte == b'>') {
                    let after = &rest[close + 1..];
                    let digits = after.iter().skip_while(|&&b| b == b' ').take_while(|b| b.is_ascii_digit()).count();
                    let start = after.iter().position(|&b| b.is_ascii_digit()).unwrap_or(after.len());
                    if digits > 0
                        && let Ok(text) = std::str::from_utf8(&after[start..start + digits])
                        && let Ok(value) = text.parse::<i64>()
                    {
                        return Some(value);
                    }
                }
                return None;
            }
            at = end + 1;
        }
    }
    None
}

fn verify_time_args(workspace: &Workspace, payload: &[u8]) -> Vec<OsString> {
    let Some(timestamp) = payload_timestamp(payload) else { return Vec::new() };
    let mode = DateMode {
        kind: DateModeType::Strftime,
        local: true,
        strftime_format: Some(b"%Y%m%d%H%M%S".to_vec()),
    };
    let now = date::now(workspace.environment);
    match date::show_date(timestamp, 0, &mode, now) {
        Ok(text) => {
            let mut arg = b"-Overify-time=".to_vec();
            arg.extend_from_slice(&text);
            vec![OsString::from(std::ffi::OsStr::from_bytes(&arg))]
        }
        Err(_) => Vec::new(),
    }
}

fn verify_ssh(
    workspace: &Workspace,
    allowed: &Path,
    temp: &Path,
    payload: &[u8],
    sigc: &mut SignatureCheck,
) -> bool {
    let verify_args = verify_time_args(workspace, payload);
    let mut args: Vec<OsString> = vec!["ssh-keygen".into(), "-Y".into(), "find-principals".into(), "-f".into(), allowed.as_os_str().to_os_string(), "-s".into(), temp.as_os_str().to_os_string()];
    args.extend(verify_args.iter().cloned());
    let Some((status, principals)) = run_keygen(workspace, &args, b"") else {
        return false;
    };
    let mut output = principals;
    let mut success = false;
    if status == 0 && !output.is_empty() {
        let principals: Vec<Vec<u8>> = output
            .split(|&byte| byte == b'\n')
            .map(|line| line.strip_suffix(b"\r").unwrap_or(line).to_vec())
            .filter(|line| !line.is_empty())
            .collect();
        for principal in principals {
            let mut verify: Vec<OsString> = vec![
                "ssh-keygen".into(),
                "-Y".into(),
                "verify".into(),
                "-n".into(),
                "git".into(),
                "-f".into(),
                allowed.as_os_str().to_os_string(),
                "-I".into(),
                OsString::from_vec(principal),
                "-s".into(),
                temp.as_os_str().to_os_string(),
            ];
            verify.extend(verify_args.iter().cloned());
            if let Some((status, verify_out)) = run_keygen(workspace, &verify, payload) {
                output = verify_out;
                if status == 0 && output.starts_with(b"Good") {
                    success = true;
                    break;
                }
            }
        }
    } else {
        let mut args: Vec<OsString> = vec![
            "ssh-keygen".into(),
            "-Y".into(),
            "check-novalidate".into(),
            "-n".into(),
            "git".into(),
            "-s".into(),
            temp.as_os_str().to_os_string(),
        ];
        args.extend(verify_args.iter().cloned());
        if let Some((_, verify_out)) = run_keygen(workspace, &args, payload) {
            output = verify_out;
        }
    }
    sigc.output = output;
    parse_ssh_output(sigc);
    success
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_keygen_good_signature_text_parses() {
        let mut sigc = SignatureCheck {
            output: b"Good \"git\" signature for principal with number 1 with ED25519 key SHA256:abc\n"
                .to_vec(),
            ..SignatureCheck::default()
        };
        parse_ssh_output(&mut sigc);
        assert_eq!(sigc.result, b'G');
        assert_eq!(sigc.trust_level, TrustLevel::Fully);
        assert_eq!(sigc.signer.as_deref(), Some(&b"principal with number 1"[..]));
        assert_eq!(sigc.key.as_deref(), Some(&b"SHA256:abc"[..]));
        assert_eq!(sigc.fingerprint.as_deref(), Some(&b"SHA256:abc"[..]));
    }

    #[test]
    fn ssh_keygen_unknown_key_text_parses() {
        let mut sigc = SignatureCheck {
            output: b"Good \"git\" signature with RSA key SHA256:def\n".to_vec(),
            ..SignatureCheck::default()
        };
        parse_ssh_output(&mut sigc);
        assert_eq!(sigc.result, b'G');
        assert_eq!(sigc.trust_level, TrustLevel::Undefined);
        assert_eq!(sigc.signer, None);
        assert_eq!(sigc.key.as_deref(), Some(&b"SHA256:def"[..]));
    }
}
