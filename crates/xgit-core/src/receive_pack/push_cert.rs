//! Push certificates: nonce signatures, certificate verification and the variables hooks read.
//! Ported from `prepare_push_cert_nonce`, `check_nonce`, `check_cert_push_options` and
//! `prepare_push_cert_sha1` of upstream `builtin/receive-pack.c`.

use std::ffi::OsString;
use std::io::Write;
use std::os::unix::ffi::OsStringExt as _;

use crate::config::Config;
use crate::environment::Environment;
use crate::gpg::{self, PayloadType, SignatureCheck};
use crate::loose;
use crate::object::ObjectKind;
use crate::odb::{Notices, Odb};
use crate::oid::{HashKind, Oid};
use crate::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NonceStatus {
    Unsolicited,
    Bad,
    Missing,
    Ok,
    Slop,
}

impl NonceStatus {
    fn name(self) -> &'static str {
        match self {
            Self::Unsolicited => "UNSOLICITED",
            Self::Bad => "BAD",
            Self::Missing => "MISSING",
            Self::Ok => "OK",
            Self::Slop => "SLOP",
        }
    }
}

const HMAC_BLOCK: usize = 64;

fn hmac_hash(hash: HashKind, key: &[u8], text: &[u8]) -> Result<Vec<u8>> {
    let mut block = [0u8; HMAC_BLOCK];
    if key.len() > HMAC_BLOCK {
        let mut hasher = hash.hasher();
        hasher.update(key);
        let digest = hasher.finish().map_err(|_| Error::fatal("hash collision"))?;
        block[..digest.as_raw().len()].copy_from_slice(digest.as_raw());
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner_pad = [0u8; HMAC_BLOCK];
    let mut outer_pad = [0u8; HMAC_BLOCK];
    for index in 0..HMAC_BLOCK {
        inner_pad[index] = block[index] ^ 0x36;
        outer_pad[index] = block[index] ^ 0x5c;
    }
    let mut inner = hash.hasher();
    inner.update(&inner_pad);
    inner.update(text);
    let inner = inner.finish().map_err(|_| Error::fatal("hash collision"))?;
    let mut outer = hash.hasher();
    outer.update(&outer_pad);
    outer.update(inner.as_raw());
    let outer = outer.finish().map_err(|_| Error::fatal("hash collision"))?;
    Ok(outer.as_raw().to_vec())
}

/// `<seconds>-<hmac of path and seconds>` as upstream `prepare_push_cert_nonce` makes it.
pub(super) fn prepare_nonce(
    hash: HashKind,
    service_dir: &[u8],
    stamp: i64,
    seed: &[u8],
) -> Result<Vec<u8>> {
    let mut text = service_dir.to_vec();
    text.push(b':');
    text.extend_from_slice(stamp.to_string().as_bytes());
    let digest = hmac_hash(hash, seed, &text)?;
    let mut nonce = stamp.to_string().into_bytes();
    nonce.push(b'-');
    for byte in digest {
        nonce.extend_from_slice(format!("{byte:02x}").as_bytes());
    }
    Ok(nonce)
}

fn constant_memequal(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut difference = 0u8;
    for index in 0..a.len() {
        difference |= a[index] ^ b[index];
    }
    difference == 0
}

fn leading_number(text: &[u8]) -> Option<i64> {
    let end = text.iter().position(|byte| !byte.is_ascii_digit()).unwrap_or(text.len());
    if end == 0 {
        return None;
    }
    std::str::from_utf8(&text[..end]).ok()?.parse::<i64>().ok()
}

/// Whether the push options recorded in the certificate are the ones the client sent beside it.
fn check_cert_push_options(push_cert: &[u8], push_options: &[Vec<u8>]) -> bool {
    if push_cert.is_empty() {
        return true;
    }
    let mut rest = push_cert;
    let mut seen = 0usize;
    while let Some(option) = crate::commit::find_commit_header(rest, b"push-option") {
        let offset = option.as_ptr() as usize - rest.as_ptr() as usize;
        let length = option.len();
        seen += 1;
        if seen > push_options.len() || push_options[seen - 1].as_slice() != option {
            return false;
        }
        let next = offset + length + 1;
        if next >= rest.len() {
            break;
        }
        rest = &rest[next..];
    }
    seen == push_options.len()
}

struct Prepared {
    oid: Option<Oid>,
    signer: Vec<u8>,
    key: Vec<u8>,
    status: u8,
    nonce_status: NonceStatus,
    nonce_slop: i64,
}

/// A certificate received with a push, its nonce check and the environment of the hooks.
pub(super) struct Certificate {
    content: Vec<u8>,
    seed: Option<Vec<u8>>,
    nonce: Option<Vec<u8>>,
    hash: HashKind,
    service_dir: Vec<u8>,
    stateless_rpc: bool,
    nonce_slop_limit: u64,
    nonce_slop: i64,
    prepared: Option<Prepared>,
}

impl Certificate {
    pub(super) fn new(
        content: Vec<u8>,
        seed: Option<Vec<u8>>,
        nonce: Option<Vec<u8>>,
        hash: HashKind,
        service_dir: Vec<u8>,
        stateless_rpc: bool,
        nonce_slop_limit: u64,
    ) -> Self {
        Self {
            content,
            seed,
            nonce,
            hash,
            service_dir,
            stateless_rpc,
            nonce_slop_limit,
            nonce_slop: 0,
            prepared: None,
        }
    }

    /// Stores the certificate as a blob, checks its signature and nonce once, as upstream
    /// `prepare_push_cert_sha1` does when a receive hook runs.
    pub(super) fn prepare(
        &mut self,
        config: &Config,
        environment: &Environment,
        odb: &Odb,
        err: &mut dyn Write,
    ) -> Result<()> {
        if self.prepared.is_some() {
            return Ok(());
        }
        let oid = loose::Writer::open(odb, config, environment)
            .and_then(|writer| {
                writer.write(ObjectKind::Blob, &self.content, || {
                    Error::fatal("unable to write push certificate")
                })
            })
            .ok();
        let beginning_of_signature = gpg::parse_signed_buffer(&self.content);
        let payload = self.content[..beginning_of_signature].to_vec();
        let signature = &self.content[beginning_of_signature..];
        let mut check = SignatureCheck {
            payload: Some(payload.clone()),
            payload_type: PayloadType::PushCert,
            result: b'N',
            ..SignatureCheck::default()
        };
        let settings = gpg::Settings::from_config(config, environment)?;
        let notices = Notices::default();
        let _ = gpg::check_signature(&mut check, signature, &settings, environment, &notices)?;
        let _ = notices.write_to(&mut *err);
        let nonce_status = self.check_nonce(&payload)?;
        self.prepared = Some(Prepared {
            oid,
            signer: check.signer.clone().unwrap_or_default(),
            key: check.key.clone().unwrap_or_default(),
            status: check.result,
            nonce_status,
            nonce_slop: self.nonce_slop,
        });
        Ok(())
    }

    /// The verdict of the certificate's nonce line against the one this server gave out.
    fn check_nonce(&mut self, payload: &[u8]) -> Result<NonceStatus> {
        let Some(nonce) = crate::commit::find_commit_header(payload, b"nonce").map(<[u8]>::to_vec)
        else {
            return Ok(NonceStatus::Missing);
        };
        let Some(ours) = self.nonce.as_ref() else {
            return Ok(NonceStatus::Unsolicited);
        };
        if ours == &nonce {
            return Ok(NonceStatus::Ok);
        }
        if !self.stateless_rpc {
            return Ok(NonceStatus::Bad);
        }
        if nonce.first().is_none_or(|byte| *byte <= b'0' || *byte > b'9') {
            return Ok(NonceStatus::Bad);
        }
        let Some(stamp) = leading_number(&nonce) else {
            return Ok(NonceStatus::Bad);
        };
        let digits = nonce.iter().position(|byte| !byte.is_ascii_digit()).unwrap_or(nonce.len());
        if nonce.get(digits) != Some(&b'-') {
            return Ok(NonceStatus::Bad);
        }
        let Some(seed) = self.seed.as_deref() else {
            return Ok(NonceStatus::Bad);
        };
        let expect = prepare_nonce(self.hash, &self.service_dir, stamp, seed)?;
        if !constant_memequal(&expect, &nonce) {
            return Ok(NonceStatus::Bad);
        }
        let Some(ostamp) = leading_number(ours) else {
            return Ok(NonceStatus::Bad);
        };
        self.nonce_slop = ostamp - stamp;
        if self.nonce_slop_limit != 0
            && self.nonce_slop.unsigned_abs() <= self.nonce_slop_limit
        {
            self.nonce = Some(nonce);
            Ok(NonceStatus::Ok)
        } else {
            Ok(NonceStatus::Slop)
        }
    }

    /// Adds the `GIT_PUSH_CERT_*` variables to a hook's environment.
    pub(super) fn apply_env(&self, environment: &mut Environment) {
        let Some(prepared) = &self.prepared else { return };
        let Some(oid) = prepared.oid else { return };
        environment.set("GIT_PUSH_CERT", oid.to_string());
        environment.set("GIT_PUSH_CERT_SIGNER", OsString::from_vec(prepared.signer.clone()));
        environment.set("GIT_PUSH_CERT_KEY", OsString::from_vec(prepared.key.clone()));
        environment.set("GIT_PUSH_CERT_STATUS", (prepared.status as char).to_string());
        if let Some(nonce) = &self.nonce {
            environment.set("GIT_PUSH_CERT_NONCE", OsString::from_vec(nonce.clone()));
            environment.set("GIT_PUSH_CERT_NONCE_STATUS", prepared.nonce_status.name());
            if prepared.nonce_status == NonceStatus::Slop {
                environment.set("GIT_PUSH_CERT_NONCE_SLOP", prepared.nonce_slop.to_string());
            }
        }
    }
}

/// Marks every command with `inconsistent push options` unless the certificate agrees with the
/// push options sent separately. Upstream `check_cert_push_options`.
pub(super) fn check_push_options(
    certificate: &mut Certificate,
    push_options: &[Vec<u8>],
    commands: &mut [super::Command],
) {
    if check_cert_push_options(&certificate.content, push_options) {
        return;
    }
    for command in commands {
        command.error_string = Some(b"inconsistent push options".to_vec());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(nonce: &[u8]) -> Vec<u8> {
        let mut text = b"certificate version 0.1\nnonce ".to_vec();
        text.extend_from_slice(nonce);
        text.extend_from_slice(b"\n\n");
        text
    }

    fn make_certificate(issued_stamp: i64, slop: u64) -> Certificate {
        let seed = b"sekrit".to_vec();
        let issued = prepare_nonce(HashKind::Sha1, b"repo", issued_stamp, &seed).unwrap();
        Certificate::new(
            Vec::new(),
            Some(seed),
            Some(issued),
            HashKind::Sha1,
            b"repo".to_vec(),
            true,
            slop,
        )
    }

    #[test]
    fn nonce_status_follows_the_server_and_the_slop_limit() {
        let mut certificate = make_certificate(100, 30);
        let ours = prepare_nonce(HashKind::Sha1, b"repo", 100, b"sekrit").unwrap();
        assert_eq!(certificate.check_nonce(&payload(&ours)).unwrap(), NonceStatus::Ok);
        assert_eq!(
            certificate.check_nonce(b"certificate version 0.1\n\n").unwrap(),
            NonceStatus::Missing
        );
        assert_eq!(certificate.check_nonce(&payload(b"100-00")).unwrap(), NonceStatus::Bad);

        let mut certificate = make_certificate(101, 30);
        let earlier = prepare_nonce(HashKind::Sha1, b"repo", 100, b"sekrit").unwrap();
        assert_eq!(certificate.check_nonce(&payload(&earlier)).unwrap(), NonceStatus::Ok);
        assert_eq!(certificate.nonce.as_deref(), Some(earlier.as_slice()));

        let mut certificate = make_certificate(101, 0);
        assert_eq!(certificate.check_nonce(&payload(&earlier)).unwrap(), NonceStatus::Slop);

        let mut certificate = Certificate::new(
            Vec::new(),
            None,
            None,
            HashKind::Sha1,
            b"repo".to_vec(),
            true,
            0,
        );
        assert_eq!(
            certificate.check_nonce(&payload(&earlier)).unwrap(),
            NonceStatus::Unsolicited
        );
    }

    #[test]
    fn certificate_push_options_must_match_the_ones_sent() {
        assert!(check_cert_push_options(b"", &[]));
        let cert = b"certificate version 0.1\npush-option foo\npush-option bar\n\ncommands";
        assert!(check_cert_push_options(cert, &[b"foo".to_vec(), b"bar".to_vec()]));
        assert!(!check_cert_push_options(cert, &[b"foo".to_vec()]));
        assert!(!check_cert_push_options(cert, &[b"foo".to_vec(), b"baz".to_vec()]));
    }
}
