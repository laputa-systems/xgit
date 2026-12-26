//! Rustls client configuration using the graviola crypto provider.

use std::io::BufReader;
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::RootCertStore;
use rustls::{ClientConfig, DigitallySignedStruct, Error as TlsError, SignatureScheme};

use crate::http::config::Settings;
use crate::{Error, Result};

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

fn read_certs(path: &std::path::Path) -> Result<Vec<CertificateDer<'static>>> {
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

fn root_store(settings: &Settings) -> Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    if let Some(path) = &settings.ssl_ca_info {
        for cert in read_certs(path)? {
            let _ = roots.add(cert);
        }
        return Ok(roots);
    }
    if let Some(directory) = &settings.ssl_ca_path {
        if let Ok(entries) = std::fs::read_dir(directory) {
            for entry in entries.flatten() {
                if let Ok(certs) = read_certs(&entry.path()) {
                    for cert in certs {
                        let _ = roots.add(cert);
                    }
                }
            }
        }
        if !roots.is_empty() {
            return Ok(roots);
        }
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
    if let Some(version) = &settings.ssl_version {
        let supported = version == b"tlsv1.2" || version == b"tlsv1.3" || version == b"default";
        if !supported {
            return Err(Error::unsupported(format!(
                "http.sslVersion {}",
                String::from_utf8_lossy(version)
            )));
        }
    }
    if settings.pinned_pubkey.is_some() {
        return Err(Error::unsupported("http.pinnedPubKey"));
    }
    if settings.ssl_cipher_list.is_some() {
        return Err(Error::unsupported("http.sslCipherList"));
    }
    let provider = Arc::new(rustls_graviola::default_provider());
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|error| Error::fatal(format!("cannot configure TLS: {error}")))?;
    let builder = if settings.ssl_verify {
        builder.with_root_certificates(root_store(settings)?)
    } else {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerification { provider }))
    };
    let config = match client_identity(settings)? {
        Some((certs, key)) => builder
            .with_client_auth_cert(certs, key)
            .map_err(|error| Error::fatal(format!("cannot configure client certificate: {error}")))?,
        None => builder.with_no_client_auth(),
    };
    Ok(Arc::new(config))
}
