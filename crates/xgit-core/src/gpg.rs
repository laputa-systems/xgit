//! Making and checking OpenPGP, X.509 and SSH signatures through the configured signing
//! programs. Behavior follows upstream `gpg-interface.c`.

mod openpgp;
mod parse;
mod process;
mod signing;
mod ssh;

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt as _;
use std::path::PathBuf;

use crate::config::{Config, Entry};
use crate::environment::Environment;
use crate::odb::Notices;
use crate::{Error, Result};

pub use parse::{
    parse_buffer_signed_by_header, parse_signature, parse_signed_buffer, remove_signature,
    PayloadType, SignatureCheck,
};
pub use signing::{get_signing_key, get_signing_key_id, sign_buffer, SigningKey};

/// Print the tag contents before validating it. Upstream `GPG_VERIFY_VERBOSE`.
pub const GPG_VERIFY_VERBOSE: u32 = 1 << 0;
/// Print the raw signing program status output. Upstream `GPG_VERIFY_RAW`.
pub const GPG_VERIFY_RAW: u32 = 1 << 1;
/// Suppress the verifier output, as `--format` does. Upstream `GPG_VERIFY_OMIT_STATUS`.
pub const GPG_VERIFY_OMIT_STATUS: u32 = 1 << 2;

/// How much a verified signature is trusted, in the order `gpg.minTrustLevel` compares.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum TrustLevel {
    #[default]
    Undefined,
    Never,
    Marginal,
    Fully,
    Ultimate,
}

impl TrustLevel {
    /// The lowercase name used by `%(signature:trust)` and configuration.
    pub fn name(self) -> &'static str {
        match self {
            Self::Undefined => "undefined",
            Self::Never => "never",
            Self::Marginal => "marginal",
            Self::Fully => "fully",
            Self::Ultimate => "ultimate",
        }
    }

    /// Parses an uppercase `TRUST_<LEVEL>` suffix.
    pub(crate) fn from_status(level: &[u8]) -> Option<Self> {
        match level {
            b"UNDEFINED" => Some(Self::Undefined),
            b"NEVER" => Some(Self::Never),
            b"MARGINAL" => Some(Self::Marginal),
            b"FULLY" => Some(Self::Fully),
            b"ULTIMATE" => Some(Self::Ultimate),
            _ => None,
        }
    }

    /// Parses a `gpg.minTrustLevel` value, case-insensitively as upstream uppercases it.
    pub fn from_config(value: &[u8]) -> Option<Self> {
        let upper: Vec<u8> = value.iter().map(u8::to_ascii_uppercase).collect();
        Self::from_status(&upper)
    }
}

/// The signature format chosen by armor or `gpg.format`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    OpenPgp,
    X509,
    Ssh,
}

impl Format {
    /// Resolves a `gpg.format` value case-sensitively. Upstream `get_format_by_name`.
    pub fn from_name(name: &[u8]) -> Option<Self> {
        match name {
            b"openpgp" => Some(Self::OpenPgp),
            b"x509" => Some(Self::X509),
            b"ssh" => Some(Self::Ssh),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::OpenPgp => "openpgp",
            Self::X509 => "x509",
            Self::Ssh => "ssh",
        }
    }

    fn default_program(self) -> &'static str {
        match self {
            Self::OpenPgp => "gpg",
            Self::X509 => "gpgsm",
            Self::Ssh => "ssh-keygen",
        }
    }

    /// Detects the format from the armor at the start of the signature. Upstream
    /// `get_format_by_sig`.
    pub fn from_signature(signature: &[u8]) -> Option<Self> {
        if signature.starts_with(b"-----BEGIN PGP SIGNATURE-----")
            || signature.starts_with(b"-----BEGIN PGP MESSAGE-----")
        {
            Some(Self::OpenPgp)
        } else if signature.starts_with(b"-----BEGIN SIGNED MESSAGE-----") {
            Some(Self::X509)
        } else if signature.starts_with(b"-----BEGIN SSH SIGNATURE-----") {
            Some(Self::Ssh)
        } else {
            None
        }
    }

    /// Whether `format` names a known signature format or `unknown`.
    pub fn valid_signature_format(format: &[u8]) -> bool {
        Self::from_name(format).is_some() || format == b"unknown"
    }
}

/// The signing configuration in effect, read from config in order as upstream's callback does.
#[derive(Clone, Debug)]
pub struct Settings {
    format: Format,
    openpgp_program: Option<Vec<u8>>,
    x509_program: Option<Vec<u8>>,
    ssh_program: Option<Vec<u8>>,
    min_trust_level: TrustLevel,
    signing_key: Option<Vec<u8>>,
    ssh_default_key_command: Option<Vec<u8>>,
    ssh_allowed_signers: Option<PathBuf>,
    ssh_revocation_file: Option<PathBuf>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            format: Format::OpenPgp,
            openpgp_program: None,
            x509_program: None,
            ssh_program: None,
            min_trust_level: TrustLevel::Undefined,
            signing_key: None,
            ssh_default_key_command: None,
            ssh_allowed_signers: None,
            ssh_revocation_file: None,
        }
    }
}

fn invalid_value(entry: &Entry, value: &[u8]) -> Error {
    let problem = crate::error::message([
        &"invalid value for '" as _,
        &entry.key as _,
        &"': '" as _,
        &value as _,
        &"'" as _,
    ]);
    let mut text = problem;
    text.extend_from_slice(b"\nfatal: ");
    text.extend_from_slice(&entry.refusal());
    Error::Failed { message: text, status: 128 }
}

fn path_bytes(path: PathBuf) -> Vec<u8> {
    path.into_os_string().into_vec()
}

impl Settings {
    /// Reads every signing setting, in the order the configuration gives them.
    ///
    /// # Errors
    ///
    /// A bare setting or an invalid `gpg.format` or `gpg.minTrustLevel` is reported where
    /// upstream's config callback reports it.
    pub fn from_config(config: &Config, environment: &Environment) -> Result<Self> {
        let mut settings = Self::default();
        for entry in config.entries() {
            match entry.key.as_slice() {
                b"user.signingkey" => settings.signing_key = Some(entry.string()?.to_vec()),
                b"gpg.format" => {
                    let value = entry.string()?;
                    settings.format =
                        Format::from_name(value).ok_or_else(|| invalid_value(entry, value))?;
                }
                b"gpg.mintrustlevel" => {
                    let value = entry.string()?;
                    settings.min_trust_level =
                        TrustLevel::from_config(value).ok_or_else(|| invalid_value(entry, value))?;
                }
                b"gpg.ssh.defaultkeycommand" => {
                    settings.ssh_default_key_command = Some(entry.string()?.to_vec());
                }
                b"gpg.ssh.allowedsignersfile" => {
                    settings.ssh_allowed_signers = entry.path(environment)?;
                }
                b"gpg.ssh.revocationfile" => {
                    settings.ssh_revocation_file = entry.path(environment)?;
                }
                b"gpg.program" | b"gpg.openpgp.program" => {
                    if let Some(path) = entry.path(environment)? {
                        settings.openpgp_program = Some(path_bytes(path));
                    }
                }
                b"gpg.x509.program" => {
                    if let Some(path) = entry.path(environment)? {
                        settings.x509_program = Some(path_bytes(path));
                    }
                }
                b"gpg.ssh.program" => {
                    if let Some(path) = entry.path(environment)? {
                        settings.ssh_program = Some(path_bytes(path));
                    }
                }
                _ => {}
            }
        }
        Ok(settings)
    }

    pub fn format(&self) -> Format {
        self.format
    }

    pub fn min_trust_level(&self) -> TrustLevel {
        self.min_trust_level
    }

    /// The program for `format`: its own `gpg.<fmt>.program`, else the default name.
    pub(crate) fn program(&self, format: Format) -> Vec<u8> {
        let configured = match format {
            Format::OpenPgp => &self.openpgp_program,
            Format::X509 => &self.x509_program,
            Format::Ssh => &self.ssh_program,
        };
        configured.clone().unwrap_or_else(|| format.default_program().as_bytes().to_vec())
    }

    pub(crate) fn program_argument(&self, format: Format) -> OsString {
        OsString::from_vec(self.program(format))
    }

    pub(crate) fn signing_key(&self) -> Option<&[u8]> {
        self.signing_key.as_deref()
    }

    pub(crate) fn ssh_default_key_command(&self) -> Option<&[u8]> {
        self.ssh_default_key_command.as_deref()
    }

    pub(crate) fn ssh_allowed_signers(&self) -> Option<&PathBuf> {
        self.ssh_allowed_signers.as_ref()
    }

    pub(crate) fn ssh_revocation_file(&self) -> Option<&PathBuf> {
        self.ssh_revocation_file.as_ref()
    }
}

/// Checks one detached signature over `sigc.payload`, using the format its armor names.
///
/// Returns `true` only when the verifier succeeds, the result is good (`G`) or expired key
/// (`Y`), and its trust reaches `gpg.minTrustLevel`. Problems that upstream reports with
/// `error()` go to `notices`; the return value is then `false`.
///
/// # Errors
///
/// The configuration or a fatal condition, such as a signature armor naming no format.
pub fn check_signature(
    sigc: &mut SignatureCheck,
    signature: &[u8],
    settings: &Settings,
    environment: &Environment,
    notices: &Notices,
) -> Result<bool> {
    sigc.result = b'N';
    sigc.trust_level = TrustLevel::Undefined;
    sigc.verified = false;
    let Some(format) = Format::from_signature(signature) else {
        let shown = match signature.iter().position(|&byte| byte == 0) {
            Some(end) => &signature[..end],
            None => signature,
        };
        return Err(Error::fatal(crate::error::message([
            &"bad/incompatible signature '" as _,
            &shown as _,
            &"'" as _,
        ])));
    };
    if parse::parse_payload_metadata(sigc) {
        return Ok(false);
    }
    let failed_to_run = match format {
        Format::OpenPgp | Format::X509 => {
            openpgp::verify(sigc, format, signature, settings, environment, notices)
        }
        Format::Ssh => ssh::verify(sigc, signature, settings, environment, notices),
    };
    let ran_and_failed = failed_to_run != 0;
    if ran_and_failed && sigc.output.is_none() {
        return Ok(false);
    }
    let mut bad = ran_and_failed;
    if sigc.result != b'G' && sigc.result != b'Y' {
        bad = true;
    }
    if sigc.trust_level < settings.min_trust_level {
        bad = true;
    }
    sigc.verified = !bad;
    Ok(sigc.verified)
}

/// Checks the `gpgsig` header of a commit object, for `hash`. Upstream `verify_commit_buffer`.
///
/// An unsigned commit returns a check whose result is `N` and no output. Problems that
/// upstream reports with `error()` go to `notices`.
pub fn check_commit_signature(
    content: &[u8],
    hash: crate::oid::HashKind,
    config: &Config,
    environment: &Environment,
    notices: &Notices,
) -> Result<SignatureCheck> {
    let mut sigc = SignatureCheck { result: b'N', ..SignatureCheck::default() };
    let Some((payload, signature)) = parse_buffer_signed_by_header(content, hash) else {
        return Ok(sigc);
    };
    let settings = Settings::from_config(config, environment)?;
    sigc.payload = Some(payload);
    sigc.payload_type = PayloadType::Commit;
    check_signature(&mut sigc, &signature, &settings, environment, notices)?;
    Ok(sigc)
}

/// The verifier's output chosen by `--raw`: status lines or the human-readable text.
pub fn signature_output(sigc: &SignatureCheck, flags: u32) -> Option<&[u8]> {
    if flags & GPG_VERIFY_RAW != 0 {
        sigc.gpg_status.as_deref()
    } else {
        sigc.output.as_deref()
    }
}

/// What checking a tag object's signature produced and what upstream prints for it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TagSignature {
    /// The object has no appended signature.
    pub missing: bool,
    /// The signature is good and meets `gpg.minTrustLevel`.
    pub verified: bool,
    /// Bytes for standard output: the signed payload under [`GPG_VERIFY_VERBOSE`], or the
    /// whole object when it has no signature.
    pub stdout: Vec<u8>,
    /// Bytes for standard error: the verifier's output unless [`GPG_VERIFY_OMIT_STATUS`].
    pub stderr: Vec<u8>,
}

/// Checks the appended signature of tag object bytes. Upstream `run_gpg_verify`.
///
/// The signing settings are read from `config` only when the object has a signature, as
/// upstream reads them lazily on first use. Problems that upstream reports with `error()` go
/// to `notices`; callers print them before [`TagSignature::stderr`].
pub fn run_gpg_verify(
    data: &[u8],
    flags: u32,
    config: &Config,
    environment: &Environment,
    notices: &Notices,
) -> Result<TagSignature> {
    let mut outcome = TagSignature::default();
    let Some((payload, signature)) = parse_signature(data) else {
        outcome.missing = true;
        if flags & GPG_VERIFY_VERBOSE != 0 {
            outcome.stdout = data.to_vec();
        }
        return Ok(outcome);
    };
    let settings = Settings::from_config(config, environment)?;
    let mut check = SignatureCheck {
        payload: Some(payload),
        payload_type: PayloadType::Tag,
        ..SignatureCheck::default()
    };
    outcome.verified = check_signature(&mut check, &signature, &settings, environment, notices)?;
    if flags & GPG_VERIFY_OMIT_STATUS == 0 {
        if flags & GPG_VERIFY_VERBOSE != 0
            && let Some(payload) = check.payload()
        {
            outcome.stdout = payload.to_vec();
        }
        if let Some(output) = signature_output(&check, flags) {
            outcome.stderr = output.to_vec();
        }
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests;
