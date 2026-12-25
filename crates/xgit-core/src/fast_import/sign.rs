//! Signed commits and tags: the `gpgsig` stream commands, verbatim/strip/abort modes,
//! and SSH signature checking and signing through `ssh-keygen`.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{Read as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;

use crate::error::{errno_text, message};
use crate::oid::HashKind;
use crate::run_command::{ChildProcess, Stream};
use crate::{Error, Result, tempfile};

use super::Engine;
use super::options::SignMode;

const BEGINNINGS: [&[u8]; 4] = [
    b"-----BEGIN PGP SIGNATURE-----",
    b"-----BEGIN PGP MESSAGE-----",
    b"-----BEGIN SIGNED MESSAGE-----",
    b"-----BEGIN SSH SIGNATURE-----",
];

#[derive(Clone, Debug, Default)]
pub(crate) struct SignatureData {
    pub(crate) hash_algo: Option<Vec<u8>>,
    pub(crate) data: Vec<u8>,
}

pub(crate) fn parse_signed_buffer(data: &[u8]) -> usize {
    let mut at = 0usize;
    let mut found = data.len();
    for line in data.split_inclusive(|&byte| byte == b'\n') {
        if BEGINNINGS.iter().any(|beginning| line.starts_with(beginning)) {
            found = at;
        }
        at += line.len();
    }
    found
}

pub(crate) fn valid_signature_format(format: &[u8]) -> bool {
    matches!(format, b"openpgp" | b"x509" | b"ssh" | b"unknown")
}

pub(crate) fn add_gpgsig_to_commit(commit: &mut Vec<u8>, header: &[u8], sig: Option<&SignatureData>) {
    let Some(sig) = sig.filter(|sig| sig.hash_algo.is_some()) else { return };
    commit.extend_from_slice(header);
    for (index, line) in sig.data.split(|&byte| byte == b'\n').enumerate() {
        if index > 0 {
            commit.extend_from_slice(b"\n ");
        }
        commit.extend_from_slice(line);
    }
    commit.push(b'\n');
}

pub(crate) fn finalize_commit_buffer(
    commit: &mut Vec<u8>,
    sig_sha1: Option<&SignatureData>,
    sig_sha256: Option<&SignatureData>,
    msg: &[u8],
) {
    add_gpgsig_to_commit(commit, b"gpgsig ", sig_sha1);
    add_gpgsig_to_commit(commit, b"gpgsig-sha256 ", sig_sha256);
    commit.push(b'\n');
    commit.extend_from_slice(msg);
}

/// Upstream `parse_buffer_signed_by_header`: the unsigned payload and the signature texts.
pub(crate) fn parse_buffer_signed_by_header(
    data: &[u8],
    hash: HashKind,
) -> (Vec<u8>, Vec<u8>, bool) {
    let header: &[u8] = if hash == HashKind::Sha1 { b"gpgsig" } else { b"gpgsig-sha256" };
    let mut payload = Vec::new();
    let mut signature = Vec::new();
    let mut saw = false;
    let (mut in_signature, mut other_signature) = (false, false);
    let mut line = data;
    while !line.is_empty() {
        let mut next = match line.iter().position(|&byte| byte == b'\n') {
            Some(end) => end + 1,
            None => line.len(),
        };
        let mut sig: Option<&[u8]> = None;
        if in_signature && line.first() == Some(&b' ') {
            sig = Some(&line[1..next]);
        } else if line.starts_with(header) && line.get(header.len()) == Some(&b' ') {
            sig = Some(&line[header.len() + 1..next]);
            other_signature = false;
        } else if line.starts_with(b"gpgsig") {
            other_signature = true;
        } else if other_signature && line.first() != Some(&b' ') {
            other_signature = false;
        }
        if let Some(sig) = sig {
            signature.extend_from_slice(sig);
            saw = true;
            in_signature = true;
        } else {
            if line.first() == Some(&b'\n') {
                next = line.len();
            }
            if !other_signature {
                payload.extend_from_slice(&line[..next]);
            }
            in_signature = false;
        }
        line = &line[next..];
    }
    (payload, signature, saw)
}

/// Upstream `add_header_signature`.
pub(crate) fn add_header_signature(data: &mut Vec<u8>, signature: &[u8], hash: HashKind) {
    let header: &[u8] = if hash == HashKind::Sha1 { b"gpgsig" } else { b"gpgsig-sha256" };
    let inspos = data.windows(2).position(|pair| pair == b"\n\n").map_or(data.len(), |at| at + 1);
    let sig = match signature.iter().position(|&byte| byte == 0) {
        Some(end) => &signature[..end],
        None => signature,
    };
    let mut block = Vec::new();
    let mut copypos = 0usize;
    let mut first = true;
    while copypos < sig.len() {
        let rest = &sig[copypos..];
        let end = rest.iter().position(|&byte| byte == b'\n');
        let len = end.map_or(rest.len(), |end| end + 1);
        if first {
            block.extend_from_slice(header);
            first = false;
        }
        block.push(b' ');
        block.extend_from_slice(&rest[..len]);
        copypos += len;
    }
    let mut result = Vec::with_capacity(data.len() + block.len());
    result.extend_from_slice(&data[..inspos]);
    result.extend_from_slice(&block);
    result.extend_from_slice(&data[inspos..]);
    *data = result;
}

struct TempFile {
    path: PathBuf,
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        let mut sig = self.path.clone().into_os_string();
        sig.push(".sig");
        let _ = fs::remove_file(PathBuf::from(sig));
    }
}

impl Engine<'_> {
    fn make_temp(&self, prefix: &str, contents: &[u8]) -> Result<(TempFile, PathBuf)> {
        let prefix = self.repository.git_dir.join(prefix);
        let bytes = [prefix.as_os_str().as_bytes(), b""].concat();
        let (name, mut file) = tempfile::create(&bytes)
            .map_err(|error| Error::fatal(format!("could not create temporary file: {}", errno_text(&error))))?;
        let path = PathBuf::from(OsStr::from_bytes(&name));
        let guard = TempFile { path: path.clone() };
        file.write_all(contents)
            .map_err(|error| Error::fatal(format!("failed writing temporary file: {}", errno_text(&error))))?;
        drop(file);
        Ok((guard, path))
    }

    fn run_ssh_keygen(
        &self,
        args: Vec<OsString>,
        input: Option<&[u8]>,
    ) -> Result<(i32, Vec<u8>, Vec<u8>)> {
        let mut child = ChildProcess::new(self.environment, args);
        child.stdin = if input.is_some() { Stream::Pipe } else { Stream::Null };
        child.stdout = Stream::Pipe;
        child.stderr = Stream::Pipe;
        let mut running = child
            .start(self.odb.notices())
            .map_err(|error| Error::fatal(format!("cannot run ssh-keygen: {error}")))?;
        let exchange = running.exchange(input.unwrap_or_default());
        let mut stderr = Vec::new();
        if let Some(mut pipe) = running.stderr.take() {
            let _ = pipe.read_to_end(&mut stderr);
        }
        let status = running.finish();
        Ok((status, exchange.output, stderr))
    }

    fn ssh_program(&self) -> OsString {
        match self.repository.config.string("gpg.ssh.program") {
            Ok(Some(program)) => OsString::from(OsStr::from_bytes(program)),
            _ => OsString::from("ssh-keygen"),
        }
    }

    fn verify_ssh_signature(&mut self, payload: &[u8], signature: &[u8]) -> Result<bool> {
        let allowed = match self.repository.config.string("gpg.ssh.allowedsignersfile")? {
            Some(path) => OsString::from(OsStr::from_bytes(path)),
            None => {
                self.print_error(b"gpg.ssh.allowedSignersFile needs to be configured and exist for ssh signature verification")?;
                return Ok(false);
            }
        };
        let (_guard, sig_path) = self.make_temp("fast_import_vsig_", signature)?;
        let program = self.ssh_program();
        let args = vec![
            program.clone(),
            OsString::from("-Y"),
            OsString::from("find-principals"),
            OsString::from("-f"),
            allowed.clone(),
            OsString::from("-s"),
            sig_path.clone().into_os_string(),
        ];
        let (status, principals, _) = self.run_ssh_keygen(args, None)?;
        if status == 0 && !principals.is_empty() {
            for line in principals.split(|&byte| byte == b'\n') {
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                if line.is_empty() {
                    continue;
                }
                let principal = OsString::from(OsStr::from_bytes(line));
                let args = vec![
                    program.clone(),
                    OsString::from("-Y"),
                    OsString::from("verify"),
                    OsString::from("-n"),
                    OsString::from("git"),
                    OsString::from("-f"),
                    allowed.clone(),
                    OsString::from("-I"),
                    principal,
                    OsString::from("-s"),
                    sig_path.clone().into_os_string(),
                ];
                let (status, stdout, _) = self.run_ssh_keygen(args, Some(payload))?;
                if status == 0 && stdout.starts_with(b"Good") {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn ssh_sign(&mut self, payload: &[u8], keyid: Option<&[u8]>) -> Result<Vec<u8>> {
        let format = self.repository.config.string("gpg.format")?.unwrap_or(b"openpgp");
        if format != b"ssh" {
            return Err(Error::unsupported("signing with gpg.format other than ssh"));
        }
        let key: Vec<u8> = match keyid.filter(|key| !key.is_empty()) {
            Some(key) => key.to_vec(),
            None => match self.repository.config.string("user.signingkey")? {
                Some(key) if !key.is_empty() => key.to_vec(),
                _ => return Err(Error::fatal("either user.signingkey or gpg.ssh.defaultKeyCommand needs to be configured")),
            },
        };
        let literal_key = key.strip_prefix(b"key::").or_else(|| key.starts_with(b"ssh-").then_some(&key[..]));
        let mut key_guard = None;
        let key_arg = if let Some(literal) = literal_key {
            let (guard, path) = self.make_temp("fast_import_key_", literal)?;
            key_guard = Some(guard);
            path.into_os_string()
        } else {
            OsString::from(OsStr::from_bytes(&key))
        };
        let (_buffer_guard, buffer_path) = self.make_temp("fast_import_sbuf_", payload)?;
        let mut args = vec![
            self.ssh_program(),
            OsString::from("-Y"),
            OsString::from("sign"),
            OsString::from("-n"),
            OsString::from("git"),
            OsString::from("-f"),
            key_arg,
        ];
        if literal_key.is_some() {
            args.push(OsString::from("-U"));
        }
        args.push(buffer_path.clone().into_os_string());
        let (status, _, stderr) = self.run_ssh_keygen(args, None)?;
        drop(key_guard);
        if status != 0 {
            let text = message([&"ssh-keygen failed: " as _, &stderr as _]);
            self.print_error(text.strip_suffix(b"\n").unwrap_or(&text))?;
            return Err(Error::failed("failed to sign with ssh-keygen"));
        }
        let mut sig_path = buffer_path.into_os_string();
        sig_path.push(".sig");
        let sig_path = PathBuf::from(sig_path);
        let bytes = fs::read(&sig_path).map_err(|error| Error::fatal(format!("failed reading ssh signing data buffer: {error}")))?;
        let _ = fs::remove_file(&sig_path);
        Ok(bytes)
    }

    pub(super) fn check_signature(&mut self, payload: &[u8], signature: &[u8]) -> Result<bool> {
        let format = if signature.starts_with(b"-----BEGIN SSH SIGNATURE-----") {
            b"ssh".as_slice()
        } else if signature.starts_with(b"-----BEGIN PGP SIGNATURE-----")
            || signature.starts_with(b"-----BEGIN PGP MESSAGE-----")
        {
            b"openpgp".as_slice()
        } else if signature.starts_with(b"-----BEGIN SIGNED MESSAGE-----") {
            b"x509".as_slice()
        } else {
            return Err(Error::fatal("bad/incompatible signature"));
        };
        match format {
            b"ssh" => self.verify_ssh_signature(payload, signature),
            other => Err(Error::unsupported(format!(
                "verifying a {} signature",
                String::from_utf8_lossy(other)
            ))),
        }
    }

    pub(super) fn parse_one_signature(&mut self, v: &[u8]) -> Result<SignatureData> {
        let Some(space) = v.iter().position(|&byte| byte == b' ') else {
            return Err(Error::fatal(message([
                &"expected gpgsig format: 'gpgsig <hash-algo> <signature-format>', got 'gpgsig " as _,
                &v as _,
                &"'" as _,
            ])));
        };
        let hash_algo = v[..space].to_vec();
        let sig_format = v[space + 1..].to_vec();
        if hash_algo != b"sha1" && hash_algo != b"sha256" {
            return Err(Error::fatal(message([
                &"unknown git hash algorithm in gpgsig: '" as _,
                &hash_algo as _,
                &"'" as _,
            ])));
        }
        if !valid_signature_format(&sig_format) {
            return Err(Error::fatal(message([
                &"invalid signature format in gpgsig: '" as _,
                &sig_format as _,
                &"'" as _,
            ])));
        }
        if sig_format == b"unknown" {
            self.warning(b"'unknown' signature format in gpgsig")?;
        }
        self.read_next_command()?;
        let mut data = Vec::new();
        self.parse_data(0, &mut data)?;
        Ok(SignatureData { hash_algo: Some(hash_algo), data })
    }

    pub(super) fn discard_one_signature(&mut self) -> Result<()> {
        self.read_next_command()?;
        let mut data = Vec::new();
        self.parse_data(0, &mut data)?;
        Ok(())
    }

    pub(super) fn store_signature(
        &mut self,
        stored: &mut SignatureData,
        new_sig: SignatureData,
        hash_type: &[u8],
    ) -> Result<()> {
        if stored.hash_algo.is_some() {
            self.warning(&message([
                &"multiple " as _,
                &hash_type as _,
                &" signatures found, ignoring additional signature" as _,
            ]))?;
        } else {
            *stored = new_sig;
        }
        Ok(())
    }

    fn warn_invalid_commit_signature(&mut self, msg: &[u8], mode: &SignMode) -> Result<()> {
        let verb = match mode {
            SignMode::SignIfInvalid(_) => "replacing invalid signature for commit",
            _ => "stripping invalid signature for commit",
        };
        let subject = commit_subject(msg);
        let head = format!("{verb} '");
        let mut text = Vec::new();
        if subject.len() > 100 {
            text.extend_from_slice(head.as_bytes());
            text.extend_from_slice(&subject[..100]);
            text.extend_from_slice(b"...'\n  allegedly by unknown");
        } else if !subject.is_empty() {
            text.extend_from_slice(head.as_bytes());
            text.extend_from_slice(&subject);
            text.extend_from_slice(b"'\n  allegedly by unknown");
        } else {
            text.extend_from_slice(format!("{verb}\n  allegedly by unknown").as_bytes());
        }
        self.warning(&text)
    }

    pub(super) fn handle_commit_signature_if_invalid(
        &mut self,
        headers: &mut Vec<u8>,
        sig_sha1: &SignatureData,
        sig_sha256: &SignatureData,
        msg: &[u8],
        mode: SignMode,
    ) -> Result<()> {
        let mut tmp = headers.clone();
        finalize_commit_buffer(&mut tmp, Some(sig_sha1), Some(sig_sha256), msg);
        let (payload, signature, saw) = parse_buffer_signed_by_header(&tmp, self.hash);
        let good = if saw { self.check_signature(&payload, &signature)? } else { false };
        if good {
            *headers = tmp;
            return Ok(());
        }
        match mode {
            SignMode::AbortIfInvalid => Err(Error::fatal("aborting due to invalid signature")),
            SignMode::SignIfInvalid(key) => {
                self.warn_invalid_commit_signature(msg, &SignMode::SignIfInvalid(None))?;
                let signature = self.ssh_sign(&payload, key.as_deref())?;
                add_header_signature(headers, &signature, self.hash);
                finalize_commit_buffer(headers, None, None, msg);
                Ok(())
            }
            _ => {
                self.warn_invalid_commit_signature(msg, &SignMode::StripIfInvalid)?;
                finalize_commit_buffer(headers, None, None, msg);
                Ok(())
            }
        }
    }

    pub(super) fn handle_tag_signature(&mut self, headers: &[u8], msg: &mut Vec<u8>, name: &[u8]) -> Result<()> {
        let sig_offset = parse_signed_buffer(msg);
        if sig_offset >= msg.len() {
            return Ok(());
        }
        let mode = self.options.signed_tag_mode.clone();
        match mode {
            SignMode::WarnVerbatim => {
                self.warning(&message([
                    &"importing a tag signature verbatim for tag '" as _,
                    &name as _,
                    &"'" as _,
                ]))?;
            }
            SignMode::Verbatim => {}
            SignMode::WarnStrip => {
                self.warning(&message([
                    &"stripping a tag signature for tag '" as _,
                    &name as _,
                    &"'" as _,
                ]))?;
                msg.truncate(sig_offset);
            }
            SignMode::Strip => msg.truncate(sig_offset),
            SignMode::Abort => {
                return Err(Error::fatal("encountered signed tag; use --signed-tags=<mode> to handle it"));
            }
            SignMode::AbortIfInvalid | SignMode::SignIfInvalid(_) | SignMode::StripIfInvalid => {
                let mut payload = headers.to_vec();
                payload.push(b'\n');
                payload.extend_from_slice(&msg[..sig_offset]);
                let signature = msg[sig_offset..].to_vec();
                let good = self.check_signature(&payload, &signature)?;
                if good {
                    return Ok(());
                }
                match mode {
                    SignMode::AbortIfInvalid => return Err(Error::fatal("aborting due to invalid signature")),
                    SignMode::SignIfInvalid(key) => {
                        msg.truncate(sig_offset);
                        let signature = self.ssh_sign(&payload, key.as_deref())?;
                        msg.extend_from_slice(&signature);
                    }
                    _ => msg.truncate(sig_offset),
                }
            }
        }
        Ok(())
    }
}

fn commit_subject(msg: &[u8]) -> Vec<u8> {
    let Some(at) = msg.windows(2).position(|pair| pair == b"\n\n") else { return Vec::new() };
    let mut rest = &msg[at + 2..];
    while let Some(stripped) = rest.strip_prefix(b"\n") {
        rest = stripped;
    }
    let end = rest.iter().position(|&byte| byte == b'\n').unwrap_or(rest.len());
    rest[..end].to_vec()
}

