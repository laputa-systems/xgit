//! Rustls client configuration using the graviola crypto provider.

use std::io::{BufReader, Read as _};
use std::path::Path;
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{
    ClientConfig, DistinguishedName, DigitallySignedStruct, Error as TlsError, RootCertStore, SignatureScheme,
    SupportedProtocolVersion, DEFAULT_VERSIONS, version,
};
use sha2::{Digest as _, Sha256};

use crate::http::config::{PinnedPubKey, Settings};
use crate::{Error, Result};

const TLS12_ONLY: &[&SupportedProtocolVersion] = &[&version::TLS12];
const TLS13_ONLY: &[&SupportedProtocolVersion] = &[&version::TLS13];
const MAX_PIN_FILE_SIZE: u64 = 1024 * 1024;

#[derive(Debug)]
struct NoVerification {
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for NoVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

#[derive(Debug)]
struct PinnedVerifier {
    inner: Arc<dyn ServerCertVerifier>,
    hashes: Vec<[u8; 32]>,
}

impl PinnedVerifier {
    fn check_pin(&self, cert: &CertificateDer<'_>) -> std::result::Result<(), TlsError> {
        let spki = certificate_spki(cert.as_ref())
            .map_err(|reason| TlsError::General(format!("pinned public key check failed: {reason}")))?;
        let digest = Sha256::digest(spki);
        let mut hash = [0u8; 32];
        hash.copy_from_slice(&digest);
        if self.hashes.iter().any(|pin| *pin == hash) {
            Ok(())
        } else {
            Err(TlsError::General("public key does not match pinned public key".to_owned()))
        }
    }
}

impl ServerCertVerifier for PinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, TlsError> {
        self.check_pin(end_entity)?;
        self.inner.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }

    fn requires_raw_public_keys(&self) -> bool {
        self.inner.requires_raw_public_keys()
    }

    fn root_hint_subjects(&self) -> Option<&[DistinguishedName]> {
        self.inner.root_hint_subjects()
    }
}

struct DerElement<'a> {
    full: &'a [u8],
    tag: u8,
    content: &'a [u8],
}

fn der_element(input: &[u8]) -> std::result::Result<(DerElement<'_>, &[u8]), &'static str> {
    let Some((&tag, rest)) = input.split_first() else {
        return Err("truncated DER element");
    };
    if tag == 0 || tag & 0x1f == 0x1f {
        return Err("unsupported DER tag");
    }
    let Some((&first_length, after_length)) = rest.split_first() else {
        return Err("truncated DER length");
    };
    let (length, body) = if first_length & 0x80 == 0 {
        (usize::from(first_length), after_length)
    } else {
        let count = usize::from(first_length & 0x7f);
        if count == 0 || count > 4 || after_length.len() < count {
            return Err("invalid DER length");
        }
        if after_length[0] == 0 {
            return Err("non-minimal DER length");
        }
        let mut length = 0usize;
        for &byte in &after_length[..count] {
            length = (length << 8) | usize::from(byte);
        }
        if length < 0x80 {
            return Err("non-minimal DER length");
        }
        (length, &after_length[count..])
    };
    if length > body.len() {
        return Err("truncated DER value");
    }
    let header = input.len() - body.len();
    let full = &input[..header + length];
    let content = &body[..length];
    let tail = &body[length..];
    Ok((DerElement { full, tag, content }, tail))
}

fn validate_spki_content(content: &[u8]) -> std::result::Result<(), &'static str> {
    let (algorithm, rest) = der_element(content)?;
    if algorithm.tag != 0x30 {
        return Err("invalid public key algorithm");
    }
    let (key, tail) = der_element(rest)?;
    if key.tag != 0x03 || key.content.is_empty() {
        return Err("invalid public key bit string");
    }
    if !tail.is_empty() {
        return Err("trailing data in public key");
    }
    Ok(())
}

fn spki_der(input: &[u8]) -> std::result::Result<&[u8], &'static str> {
    let (element, tail) = der_element(input)?;
    if element.tag != 0x30 || !tail.is_empty() {
        return Err("invalid subject public key info");
    }
    validate_spki_content(element.content)?;
    Ok(element.full)
}

fn certificate_spki(cert: &[u8]) -> std::result::Result<&[u8], &'static str> {
    let (certificate, tail) = der_element(cert)?;
    if certificate.tag != 0x30 || !tail.is_empty() {
        return Err("invalid certificate");
    }
    let (tbs, rest) = der_element(certificate.content)?;
    if tbs.tag != 0x30 {
        return Err("invalid certificate");
    }
    let (_signature_algorithm, rest) = der_element(rest)?;
    let (_signature, rest) = der_element(rest)?;
    if !rest.is_empty() {
        return Err("invalid certificate");
    }
    let (first, after_first) = der_element(tbs.content)?;
    let mut fields = if first.tag == 0xa0 { after_first } else { tbs.content };
    for _ in 0..5 {
        let (_field, rest) = der_element(fields)?;
        fields = rest;
    }
    let (spki, _rest) = der_element(fields)?;
    if spki.tag != 0x30 {
        return Err("invalid certificate");
    }
    validate_spki_content(spki.content)?;
    Ok(spki.full)
}

fn base64_digit(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn base64_decode(input: &[u8]) -> Option<Vec<u8>> {
    if input.is_empty() || input.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(input.len() / 4 * 3);
    let chunks = input.len() / 4;
    for (index, chunk) in input.chunks_exact(4).enumerate() {
        let padding = if index + 1 == chunks {
            chunk.iter().rev().take_while(|&&byte| byte == b'=').count()
        } else {
            0
        };
        if padding > 2 || chunk[..4 - padding].contains(&b'=') {
            return None;
        }
        let v0 = base64_digit(chunk[0])?;
        let v1 = base64_digit(chunk[1])?;
        let v2 = if chunk[2] == b'=' { 0 } else { base64_digit(chunk[2])? };
        let v3 = if chunk[3] == b'=' { 0 } else { base64_digit(chunk[3])? };
        if chunk[2] == b'=' && (v1 & 0x0f) != 0 {
            return None;
        }
        if chunk[3] == b'=' && chunk[2] != b'=' && (v2 & 0x03) != 0 {
            return None;
        }
        out.push((v0 << 2) | (v1 >> 4));
        if chunk[2] != b'=' {
            out.push((v1 << 4) | (v2 >> 2));
        }
        if chunk[3] != b'=' {
            out.push((v2 << 6) | v3);
        }
    }
    Some(out)
}

fn malformed_pin(value: &[u8]) -> Error {
    Error::fatal(format!("malformed http.pinnedPubKey value '{}'", String::from_utf8_lossy(value)))
}

fn parse_pin_hashes(value: &[u8]) -> Result<Vec<[u8; 32]>> {
    let mut hashes = Vec::new();
    for token in value.split(|&byte| byte == b';') {
        let encoded = token.strip_prefix(b"sha256//").ok_or_else(|| malformed_pin(value))?;
        let decoded = base64_decode(encoded).ok_or_else(|| malformed_pin(value))?;
        let hash: [u8; 32] = decoded.try_into().map_err(|_| malformed_pin(value))?;
        hashes.push(hash);
    }
    Ok(hashes)
}

const PUBLIC_KEY_MARKER: &[u8] = b"-----BEGIN PUBLIC KEY-----";
const CERTIFICATE_MARKER: &[u8] = b"-----BEGIN CERTIFICATE-----";

fn public_key_pem(bytes: &[u8], path: &Path) -> Result<Vec<u8>> {
    let mut reader = BufReader::new(bytes);
    let mut found: Option<Vec<u8>> = None;
    for item in rustls_pemfile::read_all(&mut reader) {
        let item = item.map_err(|error| Error::io("unable to read pinned public key file", path, &error))?;
        if let rustls_pemfile::Item::SubjectPublicKeyInfo(key) = item
            && found.is_none()
        {
            found = Some(key.as_ref().to_vec());
        }
    }
    let spki = found.ok_or_else(|| {
        Error::fatal(format!("no public key found in pinned public key file {}", path.display()))
    })?;
    let valid = spki_der(&spki)
        .map_err(|reason| Error::fatal(format!("invalid pinned public key in {}: {reason}", path.display())))?;
    Ok(valid.to_vec())
}

fn read_regular_file(path: &Path, limit: u64, action: &str) -> Result<Vec<u8>> {
    let file = std::fs::File::open(path).map_err(|error| Error::io(action, path, &error))?;
    let metadata = file.metadata().map_err(|error| Error::io(action, path, &error))?;
    if !metadata.is_file() {
        return Err(Error::fatal(format!("{} is not a regular file", path.display())));
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| Error::io(action, path, &error))?;
    if bytes.len() as u64 > limit {
        return Err(Error::fatal(format!("{} is too large", path.display())));
    }
    Ok(bytes)
}

fn load_pin_file(path: &Path) -> Result<[u8; 32]> {
    let bytes = read_regular_file(path, MAX_PIN_FILE_SIZE, "unable to read pinned public key file")?;
    let is_pem = bytes.windows(PUBLIC_KEY_MARKER.len()).any(|window| window == PUBLIC_KEY_MARKER)
        || bytes.starts_with(b"-----BEGIN ");
    let spki = if is_pem {
        public_key_pem(&bytes, path)?
    } else {
        spki_der(&bytes)
            .map_err(|reason| {
                Error::fatal(format!("invalid pinned public key file {}: {reason}", path.display()))
            })?
            .to_vec()
    };
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&Sha256::digest(&spki));
    Ok(hash)
}

fn parse_pinned_pubkey(pin: &PinnedPubKey) -> Result<Vec<[u8; 32]>> {
    match pin {
        PinnedPubKey::Hashes(value) => parse_pin_hashes(value),
        PinnedPubKey::Path(path) => Ok(vec![load_pin_file(path)?]),
    }
}

#[derive(Clone, Copy)]
enum TlsVersion {
    Default,
    Tls12,
    Tls13,
}

fn parse_tls_version(version: Option<&[u8]>) -> Result<TlsVersion> {
    match version {
        None | Some(b"default") => Ok(TlsVersion::Default),
        Some(b"tlsv1.2") => Ok(TlsVersion::Tls12),
        Some(b"tlsv1.3") => Ok(TlsVersion::Tls13),
        Some(other) => Err(Error::unsupported(format!(
            "http.sslVersion {}",
            String::from_utf8_lossy(other)
        ))),
    }
}

fn protocol_versions(version: TlsVersion) -> &'static [&'static SupportedProtocolVersion] {
    match version {
        TlsVersion::Default => DEFAULT_VERSIONS,
        TlsVersion::Tls12 => TLS12_ONLY,
        TlsVersion::Tls13 => TLS13_ONLY,
    }
}

fn read_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let file = std::fs::File::open(path)
        .map_err(|error| Error::io("unable to open certificate file", path, &error))?;
    let mut reader = BufReader::new(file);
    let certs = rustls_pemfile::certs(&mut reader)
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|error| Error::io("unable to read certificate file", path, &error))?;
    if certs.is_empty() {
        return Err(Error::fatal(format!("no certificates found in {}", path.display())));
    }
    Ok(certs)
}

fn add_root_certs(roots: &mut RootCertStore, certs: Vec<CertificateDer<'static>>, source: &Path) -> Result<()> {
    for cert in certs {
        roots.add(cert).map_err(|error| {
            Error::fatal(format!("invalid certificate in {}: {error}", source.display()))
        })?;
    }
    Ok(())
}

fn load_ca_directory(roots: &mut RootCertStore, directory: &Path) -> Result<()> {
    let entries = std::fs::read_dir(directory)
        .map_err(|error| Error::io("unable to read CA certificate directory", directory, &error))?;
    let mut count = 0usize;
    for entry in entries {
        let entry = entry.map_err(|error| Error::io("unable to read CA certificate directory", directory, &error))?;
        let path = entry.path();
        let bytes = read_regular_file(&path, u64::MAX, "unable to read CA certificate")?;
        if bytes.is_empty() {
            return Err(Error::fatal(format!("no certificates found in {}", path.display())));
        }
        if bytes.windows(CERTIFICATE_MARKER.len()).any(|window| window == CERTIFICATE_MARKER) {
            let mut reader = BufReader::new(bytes.as_slice());
            let certs = rustls_pemfile::certs(&mut reader)
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|error| Error::io("unable to read CA certificate", &path, &error))?;
            if certs.is_empty() {
                return Err(Error::fatal(format!("no certificates found in {}", path.display())));
            }
            count += certs.len();
            add_root_certs(roots, certs, &path)?;
        } else {
            roots.add(CertificateDer::from(bytes)).map_err(|error| {
                Error::fatal(format!("invalid certificate in {}: {error}", path.display()))
            })?;
            count += 1;
        }
    }
    if count == 0 {
        return Err(Error::fatal(format!(
            "no certificates found in CA certificate directory {}",
            directory.display()
        )));
    }
    Ok(())
}

fn root_store(settings: &Settings) -> Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    if settings.ssl_ca_info.is_some() || settings.ssl_ca_path.is_some() {
        if let Some(path) = &settings.ssl_ca_info {
            let certs = read_certs(path)?;
            add_root_certs(&mut roots, certs, path)?;
        }
        if let Some(directory) = &settings.ssl_ca_path {
            load_ca_directory(&mut roots, directory)?;
        }
        if roots.is_empty() {
            return Err(Error::fatal("no trusted CA certificates configured"));
        }
        return Ok(roots);
    }
    let native = rustls_native_certs::load_native_certs();
    for cert in native.certs {
        let _ = roots.add(cert);
    }
    if roots.is_empty() {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }
    Ok(roots)
}

fn client_identity(settings: &Settings) -> Result<Option<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)>> {
    let Some(cert_path) = &settings.ssl_cert else { return Ok(None) };
    if settings.ssl_cert_password_protected {
        return Err(Error::unsupported("password-protected http.sslCert"));
    }
    let certs = read_certs(cert_path)?;
    let key_path = settings.ssl_key.as_ref().unwrap_or(cert_path);
    let file = std::fs::File::open(key_path)
        .map_err(|error| Error::io("unable to open key file", key_path, &error))?;
    let mut reader = BufReader::new(file);
    let key = rustls_pemfile::private_key(&mut reader)
        .map_err(|error| Error::io("unable to read key file", key_path, &error))?
        .ok_or_else(|| Error::fatal(format!("no private key found in {}", key_path.display())))?;
    Ok(Some((certs, key)))
}

pub fn client_config(settings: &Settings) -> Result<Arc<ClientConfig>> {
    let versions = protocol_versions(parse_tls_version(settings.ssl_version.as_deref())?);
    if settings.ssl_cipher_list.is_some() {
        return Err(Error::unsupported("http.sslCipherList"));
    }
    let pins = match &settings.pinned_pubkey {
        Some(pin) => Some(parse_pinned_pubkey(pin)?),
        None => None,
    };
    let provider = Arc::new(rustls_graviola::default_provider());
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(versions)
        .map_err(|error| Error::fatal(format!("cannot configure TLS: {error}")))?;
    let verifier: Arc<dyn ServerCertVerifier> = if settings.ssl_verify {
        let roots = Arc::new(root_store(settings)?);
        rustls::client::WebPkiServerVerifier::builder_with_provider(roots, provider.clone())
            .build()
            .map_err(|error| Error::fatal(format!("cannot configure TLS: {error}")))?
    } else {
        Arc::new(NoVerification { provider: provider.clone() })
    };
    let verifier: Arc<dyn ServerCertVerifier> = match pins {
        Some(hashes) => Arc::new(PinnedVerifier { inner: verifier, hashes }),
        None => verifier,
    };
    let builder = builder.dangerous().with_custom_certificate_verifier(verifier);
    let config = match client_identity(settings)? {
        Some((certs, key)) => builder
            .with_client_auth_cert(certs, key)
            .map_err(|error| Error::fatal(format!("cannot configure client certificate: {error}")))?,
        None => builder.with_no_client_auth(),
    };
    Ok(Arc::new(config))
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use rustls::pki_types::ServerName;
    use rustls::{ClientConnection, Connection, ProtocolVersion, ServerConfig, ServerConnection};

    use super::*;

    const LEAF_PIN: &str = "sha256//CPzBlElXBvQdwNw/rkIjuwvJGEmJqFtQ3GmULF629tk=";
    const CA_PIN: &str = "sha256//7uwvcbrK1/1syQKDePHHasTrlsNSCYW/nCDg0xUU+jM=";
    const WRONG_PIN: &str = "sha256//AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

    const CA_PEM: &str = r#"-----BEGIN CERTIFICATE-----
MIIC/TCCAeWgAwIBAgIJAK5KyqpLc53pMA0GCSqGSIb3DQEBCwUAMBsxGTAXBgNV
BAMMEHhnaXQgdGxzIHRlc3QgQ0EwIBcNMjYxMjI2MTQzNzQ1WhgPMjEyNjEyMDIx
NDM3NDVaMBsxGTAXBgNVBAMMEHhnaXQgdGxzIHRlc3QgQ0EwggEiMA0GCSqGSIb3
DQEBAQUAA4IBDwAwggEKAoIBAQCozopN42AhOnQExnAwW1NBRdlm5CrUF0WvT97R
yU3aYe3AfaX4LCs/r3etdi7Hj4+kMaDf8NMnjw+c96FXGOJ8vzp74XcqApt46cgP
Q2narJZ59w9mXHRVUkAPe55YR8cl7HbP/ihuLXiuLEaYJlRnlgfM30XEev2TlPIR
Ys8X7zVN+H+6ofrevS0CKCgwtSC9fJ2LVi/N6DaPec8r6tg5fa6OSuRzodgixVjN
e+o7PlaispZSnRno/k1AV9da7Og5EzP01pYStWvVLSD1W0gGdSd8fcfRtWmgeQJf
Wp/2ZqCcDQKsfZcwwCh+9u+peH38bvdykec48Jru34Zh8JeRAgMBAAGjQjBAMA8G
A1UdEwEB/wQFMAMBAf8wDgYDVR0PAQH/BAQDAgEGMB0GA1UdDgQWBBQZjlQ4Mekx
ulMejKiNWHgbuNDc1DANBgkqhkiG9w0BAQsFAAOCAQEAeUyOXm17LBd3Vh10VS1x
x1VxexQ/FVAhIsfa4Do+BxBMp8akfyjjTywsaGTkOjHKixKR2Hc/qTqy0pGIMtiY
LMKUOyna6+/VjcMFq1OZt36bqzdLDkp18IRa+BTcCzy0meP7BsKCTQ0GzrxnA/0B
RfKOGWf4J3nkB6RkxBQdBX3oWIJ80vnr59KKfAQNF19hrM1SzM6Kew6X92Ee7grD
OVUbAe3QRKrdRY7wknAcuNWiHZPB0eSc8LfDT2LyQqtfKhiOy+kYZ8sw1CD/PE6f
slW7vno/iehwGU08upSiJUdHYpyc0AaT1JwIps0GJUeNbjgDPFxkYM3U009wS8cg
2g==
-----END CERTIFICATE-----
"#;
    const CA2_PEM: &str = r#"-----BEGIN CERTIFICATE-----
MIIDCTCCAfGgAwIBAgIJANfw33UN8rUYMA0GCSqGSIb3DQEBCwUAMCExHzAdBgNV
BAMMFnhnaXQgdW5yZWxhdGVkIHRlc3QgQ0EwIBcNMjYxMjI2MTQzNzQ1WhgPMjEy
NjEyMDIxNDM3NDVaMCExHzAdBgNVBAMMFnhnaXQgdW5yZWxhdGVkIHRlc3QgQ0Ew
ggEiMA0GCSqGSIb3DQEBAQUAA4IBDwAwggEKAoIBAQDnLRrNfZV5zpOsQlTGnsID
w4PhGOVb7IKJBGlV1RetNRbE36sWghvUGbTznVJEZsMZp6ErzVhrGYspn2uCs2Bd
fomIUD8dx4UreEcPNAJP96jYHpiRzf0aPcf9kR3xmu8RzvolCTdsWBHULypLlBah
8NMut0raRHBwgcSkWFsHZhR1zk0uYWsue4RWWNhbxSH1DlQXiOZlZSztFMMsacBV
oQQzW4Hgh7dJOVDA+UAax86B0PZgWRMRv7WKsDgFNOsxk2p7kAwYwn+P/i7B2u6o
lubJ2qaOAAgEXRASVvPprNOoTPywNN0jzvIuszYNaUk8jGTdGDO4Ea+AdRyedUb/
AgMBAAGjQjBAMA8GA1UdEwEB/wQFMAMBAf8wDgYDVR0PAQH/BAQDAgEGMB0GA1Ud
DgQWBBQHIgS0yjSXXOYx95J+v9WJNYeuuTANBgkqhkiG9w0BAQsFAAOCAQEAzRkK
d080djq/SdpH/5SadBPXX7XYu+V4MDbuNlAVOxOhsk3pUXRxj4eX3AcEAtcg+4pK
LU4CsAt3v2E8sXeUIYrUWYK4B3w0KJbmoC/vBm1mwfkmVQZXAUiD7knd6W2y8iJV
YYMnQSxMcVVSmN86Fp22dbC7n437FutgesvbiSWPSycvB2IhCsJdK12lq6TFT6wG
KCzUurvmSFI2OO089IcUPLSqPIyag72VlR+3WBBDdRqAebpvnfzinemd6KeHiPr0
sQTDh221pv83ZidTKVYz3rrFBj3unnbCPoYYv1S9R5g+7bX8xzEWFZ/Mc9RpSJug
15c7WkA5XNzSgelMsA==
-----END CERTIFICATE-----
"#;
    const LEAF_PEM: &str = r#"-----BEGIN CERTIFICATE-----
MIIDBTCCAe2gAwIBAgIJAK3wm61W5eCYMA0GCSqGSIb3DQEBCwUAMBsxGTAXBgNV
BAMMEHhnaXQgdGxzIHRlc3QgQ0EwIBcNMjYxMjI2MTQzNzQ2WhgPMjEyNjEyMDIx
NDM3NDZaMBQxEjAQBgNVBAMMCWxvY2FsaG9zdDCCASIwDQYJKoZIhvcNAQEBBQAD
ggEPADCCAQoCggEBAMTSYVB7X7rnWs9iIyHWqrD8B/W1kt9nxTcmYgs0bB9iR/1s
Hg9hoqPVkrdrof2SzN2wFWd+h6T9sIuejAwfUhC59oPJU/WoZXoZWVuYUFZKjJDZ
u584z5bTNKSHCjIbd01MHmySegRePx87e5CQrkdMv6HUBFe3kOXJCW2dmMA5iJlU
JnJbENqUR/Mtjsz8xChmdkfN3EICHPYkZco9v8OgEU/3FFPSBu3Tqb3ZRVMIgM4e
7YPK+Xp3zlQox4Hx//n8JGHF0unYGvjO5kGl5er2fCL7aocaagL+4O9sC9FWe2MP
B+9sV3mCZWbufRTsjB1JQxT9/OBlokkqAJ5ipKsCAwEAAaNRME8wDAYDVR0TAQH/
BAIwADAOBgNVHQ8BAf8EBAMCBaAwEwYDVR0lBAwwCgYIKwYBBQUHAwEwGgYDVR0R
BBMwEYIJbG9jYWxob3N0hwR/AAABMA0GCSqGSIb3DQEBCwUAA4IBAQCczYXrWG4G
+tGX3VTfP1+Wu93uLsUI8O3DwSL7Vt4jYUFhk4w4Hsg/u8edUXS50G7/0qAfvKxF
J8chA8R2cqFCBIZG3fnY6USB3V2elQkzmQ3E+TxW4dZAsn76oRVY9KTMbRnKp3Ck
VYXBoVBR/tuGtCLbjE6TW/MYurtY9SBEa4DuzqZcgMghkTFuL0axS948V/ShUu4t
wLh/MTVgtM6a0iBKPxyCPGg+J/qOPGyQbY+VEEhDvwm1hYbMD+B1rZ59PSYiICcO
V2qXqgjeK9K5Rzu+gNeTr6o4VzzWl0BWA6tF96VYvyPKBuRFmSlUp3hAs7QIr5kC
DUxhbVD/z953
-----END CERTIFICATE-----
"#;
    const LEAF_KEY_PEM: &str = r#"-----BEGIN PRIVATE KEY-----
MIIEuwIBADANBgkqhkiG9w0BAQEFAASCBKUwggShAgEAAoIBAQDE0mFQe1+651rP
YiMh1qqw/Af1tZLfZ8U3JmILNGwfYkf9bB4PYaKj1ZK3a6H9kszdsBVnfoek/bCL
nowMH1IQufaDyVP1qGV6GVlbmFBWSoyQ2bufOM+W0zSkhwoyG3dNTB5sknoEXj8f
O3uQkK5HTL+h1ARXt5DlyQltnZjAOYiZVCZyWxDalEfzLY7M/MQoZnZHzdxCAhz2
JGXKPb/DoBFP9xRT0gbt06m92UVTCIDOHu2Dyvl6d85UKMeB8f/5/CRhxdLp2Br4
zuZBpeXq9nwi+2qHGmoC/uDvbAvRVntjDwfvbFd5gmVm7n0U7IwdSUMU/fzgZaJJ
KgCeYqSrAgMBAAECggEALW05FLBE+ghnxzGpVigLoWmqFKXhzjpPJFlxi5B/3AZ9
AxqvHXG1bgbfJAJtku8M5aW8avSjLgt3ceIYBLw93qptISGYhTxmn3W2UBOphyER
rGT0jt033GHG5qpcShBYyrhk1T5BdzyhaP37mPQrpT0rhZg/oFc31DFAQdJ77PFy
DYvMHiTU0sQL+Efc5Pqq8OvypCb4IJC6ZAIYwT/rCnqOfiw99CCHPFwbN3dLtJbS
/9vkfzR5Rm7O1xYflFXKEqxt7lh0/aQAFjNl9nmM+ND+Re7r16rDm+iY3HS5/LTS
IswkCfiBcGGK8HQjz0hSIhRGq+VXyRE59yejNiCa8QKBgQD+Z/xA1WmSLS56gfoV
Vg6gUO+q7glDwY6M86Q2KnrOZhkPEuez9S2VSCI+FS2xLD09tsouR+vWgdjLx6b4
4BZOybmOw0FOBYbNyI4Fx1PykvPb6j0x/q6G30sPUSny8tq7P0vtBHvp2g7L3qJK
Bh/kq3zCX4Q8mpqhJJp3qzJZPQKBgQDGDgqXbECeD+rZuU1iBt0U2n7S7l8lQPhW
A5NdkXdAZWMcw4ebIBTMr583ieSPhCP8vckL0MpyXZdfVKx6vyXzL60Y1rNPRf0w
/SZwIpd8W7v27VdS24KuDYcgB0xyi3Ao8VKLBhOszc7ePvZjRMClx3a3eUIKfx22
xSWmKmZEBwJ/NKtSjhmgwaKY/MPsAn7OiGI5PCoLwPtRh9zpIk2pHxIEHhrL3XXk
+gL1E+VOkF+YTi6JrQs2yDIZsBaleuDpvWYGBIhn/L8oKXJb9NZPiujhk6XrBW60
szeHUqR7CtE8d4ejMG69OKzsY0i0UJ7z+2OFcLhVqDZZzQLG9/95bQKBgEYjaNrR
Kl0PlAMA3YeumJKvAiTe5/EAfjGv2HtVbZ7viNcB478q8FLAiykW+0tb54a1C0LU
8SzpOhc3nFFn6h+iLbHTLvMO/ShhLkCd73nJ3toGmVstg6zx+317ODaEbPcC51F2
mHck93K7Z3QmP/c1mTRGi/29oJ8+WCPtdgP3AoGBAMOf7vfmo+rrzO1VM3hY09Nt
yLfI7eO/slS2QeZSktoEpd74A8AMWEkKjPIz16kM+lfc/xidVrn2zvdp+gDh1+ie
XwT5IM7EAJMZejXdVqDb4dbVbL4MqnKmyL7bcLAoTyJl0t/8KGbBU/zI7ff8uwOA
8PFGvkUAzGcqva2nBRiJ
-----END PRIVATE KEY-----
"#;
    const LEAF_PUB_PEM: &str = r#"-----BEGIN PUBLIC KEY-----
MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAxNJhUHtfuudaz2IjIdaq
sPwH9bWS32fFNyZiCzRsH2JH/WweD2Gio9WSt2uh/ZLM3bAVZ36HpP2wi56MDB9S
ELn2g8lT9ahlehlZW5hQVkqMkNm7nzjPltM0pIcKMht3TUwebJJ6BF4/Hzt7kJCu
R0y/odQEV7eQ5ckJbZ2YwDmImVQmclsQ2pRH8y2OzPzEKGZ2R83cQgIc9iRlyj2/
w6ART/cUU9IG7dOpvdlFUwiAzh7tg8r5enfOVCjHgfH/+fwkYcXS6dga+M7mQaXl
6vZ8IvtqhxpqAv7g72wL0VZ7Yw8H72xXeYJlZu59FOyMHUlDFP384GWiSSoAnmKk
qwIDAQAB
-----END PUBLIC KEY-----
"#;
    const CA_PUB_PEM: &str = r#"-----BEGIN PUBLIC KEY-----
MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAqM6KTeNgITp0BMZwMFtT
QUXZZuQq1BdFr0/e0clN2mHtwH2l+CwrP693rXYux4+PpDGg3/DTJ48PnPehVxji
fL86e+F3KgKbeOnID0Np2qyWefcPZlx0VVJAD3ueWEfHJex2z/4obi14rixGmCZU
Z5YHzN9FxHr9k5TyEWLPF+81Tfh/uqH63r0tAigoMLUgvXydi1Yvzeg2j3nPK+rY
OX2ujkrkc6HYIsVYzXvqOz5WorKWUp0Z6P5NQFfXWuzoORMz9NaWErVr1S0g9VtI
BnUnfH3H0bVpoHkCX1qf9magnA0CrH2XMMAofvbvqXh9/G73cpHnOPCa7t+GYfCX
kQIDAQAB
-----END PUBLIC KEY-----
"#;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("xgit-tls-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn write(&self, name: &str, contents: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, contents).unwrap();
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn certificate(pem: &str) -> CertificateDer<'static> {
        let mut reader = BufReader::new(pem.as_bytes());
        rustls_pemfile::certs(&mut reader).next().unwrap().unwrap()
    }

    fn private_key() -> PrivateKeyDer<'static> {
        let mut reader = BufReader::new(LEAF_KEY_PEM.as_bytes());
        rustls_pemfile::private_key(&mut reader).unwrap().unwrap()
    }

    fn public_key_der(pem: &str) -> Vec<u8> {
        let mut reader = BufReader::new(pem.as_bytes());
        for item in rustls_pemfile::read_all(&mut reader) {
            if let rustls_pemfile::Item::SubjectPublicKeyInfo(key) = item.unwrap() {
                return key.as_ref().to_vec();
            }
        }
        panic!("no public key in PEM");
    }

    fn provider() -> Arc<CryptoProvider> {
        Arc::new(rustls_graviola::default_provider())
    }

    fn server_config(versions: &[&'static SupportedProtocolVersion]) -> Arc<ServerConfig> {
        Arc::new(
            ServerConfig::builder_with_provider(provider())
                .with_protocol_versions(versions)
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![certificate(LEAF_PEM)], private_key())
                .unwrap(),
        )
    }

    fn handshake(
        client_config: Arc<ClientConfig>,
        server_config: Arc<ServerConfig>,
    ) -> std::result::Result<ProtocolVersion, String> {
        let name = ServerName::try_from("localhost").unwrap();
        let mut client =
            Connection::Client(ClientConnection::new(client_config, name).map_err(|error| error.to_string())?);
        let mut server = Connection::Server(ServerConnection::new(server_config).map_err(|error| error.to_string())?);
        for _ in 0..32 {
            if !client.is_handshaking() && !server.is_handshaking() {
                return client.protocol_version().ok_or_else(|| "handshake negotiated no version".to_owned());
            }
            let mut buffer = Vec::new();
            while client.wants_write() {
                client.write_tls(&mut buffer).map_err(|error| error.to_string())?;
            }
            if !buffer.is_empty() {
                let mut input = buffer.as_slice();
                while !input.is_empty() {
                    if server.read_tls(&mut input).map_err(|error| error.to_string())? == 0 {
                        break;
                    }
                }
                server.process_new_packets().map_err(|error| error.to_string())?;
            }
            let mut buffer = Vec::new();
            while server.wants_write() {
                server.write_tls(&mut buffer).map_err(|error| error.to_string())?;
            }
            if !buffer.is_empty() {
                let mut input = buffer.as_slice();
                while !input.is_empty() {
                    if client.read_tls(&mut input).map_err(|error| error.to_string())? == 0 {
                        break;
                    }
                }
                client.process_new_packets().map_err(|error| error.to_string())?;
            }
        }
        Err("handshake did not complete".to_owned())
    }

    fn pin_error(settings: &Settings) -> String {
        let config = client_config(settings).unwrap();
        let error = handshake(config, server_config(DEFAULT_VERSIONS)).unwrap_err();
        assert!(error.to_lowercase().contains("pinned"), "{error}");
        error
    }

    #[test]
    fn certificate_spki_matches_public_key_and_pin() {
        let leaf = certificate(LEAF_PEM);
        let spki = certificate_spki(leaf.as_ref()).unwrap();
        assert_eq!(spki, public_key_der(LEAF_PUB_PEM).as_slice());
        let hex: String = Sha256::digest(spki).iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, "08fcc194495706f41dc0dc3fae4223bb0bc9184989a85b50dc69942c5eb6f6d9");

        let ca = certificate(CA_PEM);
        let ca_spki = certificate_spki(ca.as_ref()).unwrap();
        assert_eq!(ca_spki, public_key_der(CA_PUB_PEM).as_slice());
        let hex: String = Sha256::digest(ca_spki).iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, "eeec2f71bacad7fd6cc9028378f1c76ac4eb96c3520985bf9c20e0d31514fa33");

        assert!(certificate_spki(&[]).is_err());
        assert!(certificate_spki(&[0x30, 0x00]).is_err());
        assert!(spki_der(&[0x30, 0x00]).is_err());
    }

    #[test]
    fn base64_decoding_is_strict() {
        assert_eq!(base64_decode(b"Zg=="), Some(b"f".to_vec()));
        assert_eq!(base64_decode(b"Zm8="), Some(b"fo".to_vec()));
        assert_eq!(base64_decode(b"Zm9v"), Some(b"foo".to_vec()));
        assert_eq!(base64_decode(b"AAAA"), Some(vec![0, 0, 0]));
        assert_eq!(base64_decode(b"Zg"), None);
        assert_eq!(base64_decode(b"Zg=A"), None);
        assert_eq!(base64_decode(b"Zg==="), None);
        assert_eq!(base64_decode(b"Zh=="), None);
        assert_eq!(base64_decode(b""), None);
    }

    #[test]
    fn verifier_enforces_pin_without_chain_verification() {
        let provider = provider();
        let cert = certificate(LEAF_PEM);
        let name = ServerName::try_from("localhost").unwrap();
        let now = UnixTime::now();

        let matcher = PinnedVerifier {
            inner: Arc::new(NoVerification { provider: provider.clone() }),
            hashes: parse_pin_hashes(LEAF_PIN.as_bytes()).unwrap(),
        };
        assert!(matcher.verify_server_cert(&cert, &[], &name, &[], now).is_ok());
        assert!(!matcher.supported_verify_schemes().is_empty());

        let mismatcher = PinnedVerifier {
            inner: Arc::new(NoVerification { provider: provider.clone() }),
            hashes: parse_pin_hashes(WRONG_PIN.as_bytes()).unwrap(),
        };
        let error = mismatcher.verify_server_cert(&cert, &[], &name, &[], now).unwrap_err();
        assert!(error.to_string().to_lowercase().contains("pinned"), "{error}");

        let bad_cert = CertificateDer::from(vec![0x30u8, 0x00]);
        let error = mismatcher.verify_server_cert(&bad_cert, &[], &name, &[], now).unwrap_err();
        assert!(error.to_string().to_lowercase().contains("pinned"), "{error}");
    }

    #[test]
    fn explicit_ca_info_uses_only_configured_roots() {
        let dir = TempDir::new("ca-info-only");
        let ca2 = dir.write("ca2.pem", CA2_PEM.as_bytes());
        let mut settings = Settings::default();
        settings.ssl_ca_info = Some(ca2);
        assert_eq!(root_store(&settings).unwrap().len(), 1);
        let config = client_config(&settings).unwrap();
        let error = handshake(config, server_config(DEFAULT_VERSIONS)).unwrap_err();
        assert!(error.to_lowercase().contains("certificate"), "{error}");
    }

    #[test]
    fn explicit_ca_info_verifies_matching_root() {
        let dir = TempDir::new("ca-info-ok");
        let ca = dir.write("ca.pem", CA_PEM.as_bytes());
        let mut settings = Settings::default();
        settings.ssl_ca_info = Some(ca);
        assert_eq!(
            handshake(client_config(&settings).unwrap(), server_config(DEFAULT_VERSIONS)).unwrap(),
            ProtocolVersion::TLSv1_3
        );
    }

    #[test]
    fn explicit_ca_info_errors_fail_closed() {
        let dir = TempDir::new("ca-info-errors");
        let empty = dir.write("empty.pem", b"");
        let garbage = dir.write("garbage.pem", b"not a certificate");
        let corrupt = dir.write("corrupt.pem", b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n");
        for path in [dir.path().join("missing.pem"), empty, garbage, corrupt, dir.path().to_owned()] {
            let mut settings = Settings::default();
            settings.ssl_ca_info = Some(path);
            assert!(client_config(&settings).is_err());
        }
    }

    #[test]
    fn explicit_ca_path_never_falls_back_and_errors_fail_closed() {
        let base = TempDir::new("ca-path-errors");
        let empty_dir = base.path().join("empty");
        std::fs::create_dir(&empty_dir).unwrap();
        let file_as_dir = base.write("not-a-dir", b"x");
        let dir_with_empty = base.path().join("with-empty");
        std::fs::create_dir(&dir_with_empty).unwrap();
        std::fs::write(dir_with_empty.join("empty.pem"), b"").unwrap();
        let dir_with_garbage = base.path().join("with-garbage");
        std::fs::create_dir(&dir_with_garbage).unwrap();
        std::fs::write(dir_with_garbage.join("bad.pem"), b"not a certificate").unwrap();
        let dir_with_corrupt = base.path().join("with-corrupt");
        std::fs::create_dir(&dir_with_corrupt).unwrap();
        std::fs::write(
            dir_with_corrupt.join("bad.pem"),
            b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        let dir_with_valid_plus_bad = base.path().join("valid-plus-bad");
        std::fs::create_dir(&dir_with_valid_plus_bad).unwrap();
        std::fs::write(dir_with_valid_plus_bad.join("ca.pem"), CA_PEM).unwrap();
        std::fs::write(dir_with_valid_plus_bad.join("bad.pem"), b"bad").unwrap();
        for directory in [
            base.path().join("missing"),
            file_as_dir,
            empty_dir,
            dir_with_empty,
            dir_with_garbage,
            dir_with_corrupt,
            dir_with_valid_plus_bad,
        ] {
            let mut settings = Settings::default();
            settings.ssl_ca_path = Some(directory);
            assert!(client_config(&settings).is_err());
        }
    }

    #[test]
    fn explicit_ca_path_loads_pem_and_der_only() {
        let dir = TempDir::new("ca-path-ok");
        let pem_dir = dir.path().join("pem");
        let der_dir = dir.path().join("der");
        std::fs::create_dir(&pem_dir).unwrap();
        std::fs::create_dir(&der_dir).unwrap();
        std::fs::write(pem_dir.join("ca.pem"), CA_PEM).unwrap();
        std::fs::write(der_dir.join("ca.der"), certificate(CA_PEM).as_ref()).unwrap();
        for directory in [pem_dir, der_dir] {
            let mut settings = Settings::default();
            settings.ssl_ca_path = Some(directory);
            assert_eq!(root_store(&settings).unwrap().len(), 1);
            assert_eq!(
                handshake(client_config(&settings).unwrap(), server_config(DEFAULT_VERSIONS)).unwrap(),
                ProtocolVersion::TLSv1_3
            );
        }
    }

    #[test]
    fn explicit_ca_info_and_ca_path_combine() {
        let dir = TempDir::new("ca-combine");
        let info = dir.write("ca.pem", CA_PEM.as_bytes());
        let capath = dir.path().join("extra");
        std::fs::create_dir(&capath).unwrap();
        std::fs::write(capath.join("ca2.pem"), CA2_PEM).unwrap();
        let mut settings = Settings::default();
        settings.ssl_ca_info = Some(info);
        settings.ssl_ca_path = Some(capath);
        assert_eq!(root_store(&settings).unwrap().len(), 2);
        assert!(client_config(&settings).is_ok());
    }

    #[test]
    fn pinned_hash_match_and_mismatch() {
        let mut settings = Settings::default();
        settings.ssl_verify = false;
        settings.pinned_pubkey = Some(PinnedPubKey::Hashes(LEAF_PIN.as_bytes().to_vec()));
        assert_eq!(
            handshake(client_config(&settings).unwrap(), server_config(DEFAULT_VERSIONS)).unwrap(),
            ProtocolVersion::TLSv1_3
        );

        settings.pinned_pubkey = Some(PinnedPubKey::Hashes(format!("{WRONG_PIN};{LEAF_PIN}").into_bytes()));
        assert_eq!(
            handshake(client_config(&settings).unwrap(), server_config(DEFAULT_VERSIONS)).unwrap(),
            ProtocolVersion::TLSv1_3
        );

        settings.pinned_pubkey = Some(PinnedPubKey::Hashes(format!("{WRONG_PIN};{CA_PIN}").into_bytes()));
        pin_error(&settings);
    }

    #[test]
    fn ssl_verify_false_with_pin_mismatch_fails() {
        let mut settings = Settings::default();
        settings.ssl_verify = false;
        assert_eq!(
            handshake(client_config(&settings).unwrap(), server_config(DEFAULT_VERSIONS)).unwrap(),
            ProtocolVersion::TLSv1_3
        );
        settings.pinned_pubkey = Some(PinnedPubKey::Hashes(WRONG_PIN.as_bytes().to_vec()));
        pin_error(&settings);
    }

    #[test]
    fn pin_matches_behind_verified_chain_and_mismatch_fails() {
        let dir = TempDir::new("pin-chain");
        let ca = dir.write("ca.pem", CA_PEM.as_bytes());
        let ca2 = dir.write("ca2.pem", CA2_PEM.as_bytes());
        let mut settings = Settings::default();
        settings.ssl_ca_info = Some(ca);
        settings.pinned_pubkey = Some(PinnedPubKey::Hashes(LEAF_PIN.as_bytes().to_vec()));
        assert_eq!(
            handshake(client_config(&settings).unwrap(), server_config(DEFAULT_VERSIONS)).unwrap(),
            ProtocolVersion::TLSv1_3
        );

        settings.pinned_pubkey = Some(PinnedPubKey::Hashes(CA_PIN.as_bytes().to_vec()));
        pin_error(&settings);

        settings.ssl_ca_info = Some(ca2);
        settings.pinned_pubkey = Some(PinnedPubKey::Hashes(LEAF_PIN.as_bytes().to_vec()));
        let error = handshake(client_config(&settings).unwrap(), server_config(DEFAULT_VERSIONS)).unwrap_err();
        assert!(error.to_lowercase().contains("certificate"), "{error}");
    }

    #[test]
    fn malformed_pins_fail_closed() {
        let malformed = [
            "sha256//",
            "sha256//AAAA",
            "sha256//A",
            "sha256//AAAAA",
            "sha256//AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "sha256//AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==",
            "sha256//*******************************************=",
            "md5//SExYpFMrZ5FZcOgr+mOBTxpe26FFDkDj5nJmHQz0BS8=",
            "",
        ];
        for value in malformed {
            let mut settings = Settings::default();
            settings.ssl_verify = false;
            settings.pinned_pubkey = Some(PinnedPubKey::Hashes(value.as_bytes().to_vec()));
            assert!(client_config(&settings).is_err(), "{value:?} was accepted");
        }
        for value in [format!("{LEAF_PIN};"), format!("{LEAF_PIN};garbage"), format!("{LEAF_PIN};;{CA_PIN}")] {
            let mut settings = Settings::default();
            settings.ssl_verify = false;
            settings.pinned_pubkey = Some(PinnedPubKey::Hashes(value.into_bytes()));
            assert!(client_config(&settings).is_err());
        }
    }

    #[test]
    fn pinned_key_file_matches_pem_and_der() {
        let dir = TempDir::new("pin-files");
        let pem = dir.write("leaf-pub.pem", LEAF_PUB_PEM.as_bytes());
        let der = dir.write("leaf-pub.der", &public_key_der(LEAF_PUB_PEM));
        let ca_pem = dir.write("ca-pub.pem", CA_PUB_PEM.as_bytes());
        for path in [pem, der] {
            let mut settings = Settings::default();
            settings.ssl_verify = false;
            settings.pinned_pubkey = Some(PinnedPubKey::Path(path));
            assert_eq!(
                handshake(client_config(&settings).unwrap(), server_config(DEFAULT_VERSIONS)).unwrap(),
                ProtocolVersion::TLSv1_3
            );
        }
        let mut settings = Settings::default();
        settings.ssl_verify = false;
        settings.pinned_pubkey = Some(PinnedPubKey::Path(ca_pem));
        pin_error(&settings);
    }

    #[test]
    fn invalid_pinned_key_files_fail_closed() {
        let dir = TempDir::new("pin-files-bad");
        let empty = dir.write("empty", b"");
        let garbage = dir.write("garbage", b"not a public key");
        let cert_pem = dir.write("cert.pem", LEAF_PEM.as_bytes());
        let cert_der = dir.write("cert.der", certificate(LEAF_PEM).as_ref());
        let bad_pem = dir.write("bad.pem", b"-----BEGIN PUBLIC KEY-----\nAAAA\n-----END PUBLIC KEY-----\n");
        let bad_der = dir.write("bad.der", &[0x30, 0x03, 0x02, 0x01, 0x00]);
        for path in [
            dir.path().join("missing"),
            empty,
            garbage,
            cert_pem,
            cert_der,
            bad_pem,
            bad_der,
        ] {
            let mut settings = Settings::default();
            settings.ssl_verify = false;
            settings.pinned_pubkey = Some(PinnedPubKey::Path(path.clone()));
            assert!(client_config(&settings).is_err(), "{} was accepted", path.display());
        }
    }

    #[test]
    fn ssl_version_selects_only_requested_protocol() {
        let tls13_server = server_config(TLS13_ONLY);
        let tls12_server = server_config(TLS12_ONLY);
        let both_server = server_config(DEFAULT_VERSIONS);

        let config = client_config(&version_settings("tlsv1.2")).unwrap();
        assert!(handshake(config.clone(), tls13_server.clone()).is_err());
        assert_eq!(handshake(config.clone(), tls12_server.clone()), Ok(ProtocolVersion::TLSv1_2));
        assert_eq!(handshake(config, both_server.clone()), Ok(ProtocolVersion::TLSv1_2));

        let config = client_config(&version_settings("tlsv1.3")).unwrap();
        assert_eq!(handshake(config.clone(), tls13_server.clone()), Ok(ProtocolVersion::TLSv1_3));
        assert!(handshake(config.clone(), tls12_server.clone()).is_err());
        assert_eq!(handshake(config, both_server.clone()), Ok(ProtocolVersion::TLSv1_3));

        let config = client_config(&version_settings("default")).unwrap();
        assert_eq!(handshake(config.clone(), tls13_server.clone()), Ok(ProtocolVersion::TLSv1_3));
        assert_eq!(handshake(config.clone(), tls12_server.clone()), Ok(ProtocolVersion::TLSv1_2));
        assert_eq!(handshake(config, both_server.clone()), Ok(ProtocolVersion::TLSv1_3));

        let mut unset = Settings::default();
        unset.ssl_verify = false;
        let config = client_config(&unset).unwrap();
        assert_eq!(handshake(config.clone(), tls13_server), Ok(ProtocolVersion::TLSv1_3));
        assert_eq!(handshake(config.clone(), tls12_server), Ok(ProtocolVersion::TLSv1_2));
        assert_eq!(handshake(config, both_server), Ok(ProtocolVersion::TLSv1_3));
    }

    fn version_settings(version: &str) -> Settings {
        let mut settings = Settings::default();
        settings.ssl_verify = false;
        settings.ssl_version = Some(version.as_bytes().to_vec());
        settings
    }

    #[test]
    fn unknown_ssl_versions_are_refused() {
        for version in ["tlsv1", "tlsv1.0", "tlsv1.1", "sslv2", "sslv3", "tlsv1.4", "TLSv1.2", ""] {
            let mut settings = Settings::default();
            settings.ssl_version = Some(version.as_bytes().to_vec());
            let error = client_config(&settings).unwrap_err();
            assert!(matches!(&error, Error::Unsupported(_)), "{version:?}: {error:?}");
            assert_eq!(error.status(), 128);
        }
    }
}
