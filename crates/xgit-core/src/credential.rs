//! Credentials for helpers and HTTP: reading, writing, configuration and prompting.
//!
//! Ported from upstream `credential.c`, with the helper protocol's record format.

mod config;
mod helper;
mod prompt;
mod url;

use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::parse_bool;
use crate::error::message;
use crate::odb::Notices;
use crate::{Error, Result};

pub use config::{apply_config, maybe_bool};
pub use helper::{approve, fill, reject};
pub use prompt::getpass;
pub use url::{
    describe, format, from_potentially_partial_url, from_url, from_url_gently, matches,
};

/// Upstream `TIME_MAX`.
pub const TIME_MAX: u64 = u64::MAX;

/// Which stage of the credential exchange a capability or record belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpType {
    Initial,
    Helper,
    Response,
}

/// The flags upstream keeps for one capability at each stage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Capability {
    pub request_initial: bool,
    pub request_helper: bool,
    pub response: bool,
}

impl Capability {
    fn set(&mut self, op: OpType) {
        match op {
            OpType::Initial => self.request_initial = true,
            OpType::Helper => self.request_helper = true,
            OpType::Response => self.response = true,
        }
    }

    fn has(&self, op: OpType) -> bool {
        match op {
            OpType::Helper => self.request_initial,
            OpType::Response => self.request_initial && self.request_helper,
            OpType::Initial => false,
        }
    }
}

/// A single credential and its context. Upstream `struct credential`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Credential {
    pub helpers: Vec<Vec<u8>>,
    pub wwwauth_headers: Vec<Vec<u8>>,
    pub state_headers: Vec<Vec<u8>>,
    pub state_headers_to_send: Vec<Vec<u8>>,
    pub approved: bool,
    pub ephemeral: bool,
    pub configured: bool,
    pub multistage: bool,
    pub quit: bool,
    pub use_http_path: bool,
    pub username_from_proto: bool,
    pub sanitize_prompt: bool,
    pub protect_protocol: bool,
    pub capa_authtype: Capability,
    pub capa_state: Capability,
    pub username: Option<Vec<u8>>,
    pub password: Option<Vec<u8>>,
    pub credential: Option<Vec<u8>>,
    pub protocol: Option<Vec<u8>>,
    pub host: Option<Vec<u8>>,
    pub path: Option<Vec<u8>>,
    pub oauth_refresh_token: Option<Vec<u8>>,
    pub password_expiry_utc: u64,
    pub authtype: Option<Vec<u8>>,
}

impl Default for Credential {
    fn default() -> Self {
        Self::new()
    }
}

impl Credential {
    /// Upstream `CREDENTIAL_INIT`.
    pub fn new() -> Self {
        Self {
            helpers: Vec::new(),
            wwwauth_headers: Vec::new(),
            state_headers: Vec::new(),
            state_headers_to_send: Vec::new(),
            approved: false,
            ephemeral: false,
            configured: false,
            multistage: false,
            quit: false,
            use_http_path: false,
            username_from_proto: false,
            sanitize_prompt: true,
            protect_protocol: true,
            capa_authtype: Capability::default(),
            capa_state: Capability::default(),
            username: None,
            password: None,
            credential: None,
            protocol: None,
            host: None,
            path: None,
            oauth_refresh_token: None,
            password_expiry_utc: TIME_MAX,
            authtype: None,
        }
    }

    /// Upstream `credential_clear`.
    pub fn clear(&mut self) {
        *self = Self::new();
    }

    /// Upstream `credential_clear_secrets`.
    pub fn clear_secrets(&mut self) {
        self.password = None;
        self.credential = None;
    }

    /// Upstream `credential_next_state`.
    pub fn next_state(&mut self) {
        self.state_headers_to_send.clear();
        std::mem::swap(&mut self.state_headers, &mut self.state_headers_to_send);
    }

    /// Upstream `credential_set_all_capabilities`.
    pub fn set_all_capabilities(&mut self, op: OpType) {
        self.capa_authtype.set(op);
        self.capa_state.set(op);
    }

    pub fn has_authtype(&self, op: OpType) -> bool {
        self.capa_authtype.has(op)
    }

    pub fn has_state(&self, op: OpType) -> bool {
        self.capa_state.has(op)
    }
}

/// Seconds since the epoch, as upstream calls `time(NULL)`.
pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_secs())
}

fn bool_value(key: &[u8], value: &[u8]) -> Result<bool> {
    parse_bool(value).ok_or_else(|| {
        Error::fatal(message([
            &"bad boolean config value '" as _,
            &value as _,
            &"' for '" as _,
            &key as _,
            &"'" as _,
        ]))
    })
}

/// Upstream `parse_timestamp(value, NULL, 10)` into a `timestamp_t`.
fn parse_expiry(value: &[u8]) -> u64 {
    let mut i = 0;
    while i < value.len() && value[i].is_ascii_whitespace() {
        i += 1;
    }
    let mut negative = false;
    if i < value.len() && (value[i] == b'+' || value[i] == b'-') {
        negative = value[i] == b'-';
        i += 1;
    }
    let start = i;
    while i < value.len() && value[i].is_ascii_digit() {
        i += 1;
    }
    if i == start {
        return TIME_MAX;
    }
    let mut number: u64 = 0;
    for &byte in &value[start..i] {
        let Some(next) = number.checked_mul(10).and_then(|n| n.checked_add(u64::from(byte - b'0'))) else {
            return TIME_MAX;
        };
        number = next;
    }
    if negative {
        number = number.wrapping_neg();
    }
    if number == 0 { TIME_MAX } else { number }
}

/// Upstream `credential_read`. `Ok(false)` is a malformed line, already warned about.
pub fn read(c: &mut Credential, input: &[u8], op_type: OpType, notices: &Notices) -> Result<bool> {
    let mut rest = input;
    while !rest.is_empty() {
        let (line, next) = match rest.iter().position(|&byte| byte == b'\n') {
            Some(end) => (&rest[..end], &rest[end + 1..]),
            None => (rest, &rest[rest.len()..]),
        };
        rest = next;
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            break;
        }
        let Some(eq) = line.iter().position(|&byte| byte == b'=') else {
            notices.warning(message([&"invalid credential line: " as _, &line as _]));
            return Ok(false);
        };
        let (key, value) = (&line[..eq], &line[eq + 1..]);
        match key {
            b"username" => {
                c.username = Some(value.to_vec());
                c.username_from_proto = true;
            }
            b"password" => c.password = Some(value.to_vec()),
            b"credential" => c.credential = Some(value.to_vec()),
            b"protocol" => c.protocol = Some(value.to_vec()),
            b"host" => c.host = Some(value.to_vec()),
            b"path" => c.path = Some(value.to_vec()),
            b"ephemeral" => c.ephemeral = bool_value(b"ephemeral", value)?,
            b"wwwauth[]" => c.wwwauth_headers.push(value.to_vec()),
            b"state[]" => c.state_headers.push(value.to_vec()),
            b"capability[]" => match value {
                b"authtype" => c.capa_authtype.set(op_type),
                b"state" => c.capa_state.set(op_type),
                _ => {}
            },
            b"continue" => c.multistage = bool_value(b"continue", value)?,
            b"quit" => c.quit = bool_value(b"quit", value)?,
            b"password_expiry_utc" => c.password_expiry_utc = parse_expiry(value),
            b"oauth_refresh_token" => c.oauth_refresh_token = Some(value.to_vec()),
            b"authtype" => c.authtype = Some(value.to_vec()),
            b"url" => from_url(c, value, notices)?,
            _ => {}
        }
    }
    Ok(true)
}

fn write_item(
    c: &Credential,
    out: &mut Vec<u8>,
    key: &str,
    value: Option<&[u8]>,
    required: bool,
) -> Result<()> {
    let Some(value) = value else {
        if required {
            return Err(Error::fatal(format!("credential value for {key} is missing")));
        }
        return Ok(());
    };
    if value.contains(&b'\n') {
        return Err(Error::fatal(format!("credential value for {key} contains newline")));
    }
    if c.protect_protocol && value.contains(&b'\r') {
        return Err(Error::fatal(format!(
            "credential value for {key} contains carriage return\nIf this is intended, set `credential.protectProtocol=false`"
        )));
    }
    out.extend_from_slice(key.as_bytes());
    out.push(b'=');
    out.extend_from_slice(value);
    out.push(b'\n');
    Ok(())
}

/// Upstream `credential_write`.
pub fn write(c: &Credential, out: &mut Vec<u8>, op_type: OpType) -> Result<()> {
    if c.has_authtype(op_type) {
        write_item(c, out, "capability[]", Some(b"authtype"), false)?;
    }
    if c.has_state(op_type) {
        write_item(c, out, "capability[]", Some(b"state"), false)?;
    }
    if c.has_authtype(op_type) {
        write_item(c, out, "authtype", c.authtype.as_deref(), false)?;
        write_item(c, out, "credential", c.credential.as_deref(), false)?;
        if c.ephemeral {
            write_item(c, out, "ephemeral", Some(b"1"), false)?;
        }
    }
    write_item(c, out, "protocol", c.protocol.as_deref(), true)?;
    write_item(c, out, "host", c.host.as_deref(), true)?;
    write_item(c, out, "path", c.path.as_deref(), false)?;
    write_item(c, out, "username", c.username.as_deref(), false)?;
    write_item(c, out, "password", c.password.as_deref(), false)?;
    write_item(c, out, "oauth_refresh_token", c.oauth_refresh_token.as_deref(), false)?;
    if c.password_expiry_utc != TIME_MAX {
        let text = c.password_expiry_utc.to_string();
        write_item(c, out, "password_expiry_utc", Some(text.as_bytes()), false)?;
    }
    for header in &c.wwwauth_headers {
        write_item(c, out, "wwwauth[]", Some(header), false)?;
    }
    if c.has_state(op_type) {
        if c.multistage {
            write_item(c, out, "continue", Some(b"1"), false)?;
        }
        for header in &c.state_headers_to_send {
            write_item(c, out, "state[]", Some(header), false)?;
        }
    }
    Ok(())
}

/// Upstream `credential_announce_capabilities`.
pub fn announce_capabilities(c: &Credential, out: &mut Vec<u8>) {
    out.extend_from_slice(b"version 0\n");
    if c.capa_authtype.request_initial {
        out.extend_from_slice(b"capability authtype\n");
    }
    if c.capa_state.request_initial {
        out.extend_from_slice(b"capability state\n");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_and_writes_a_record() {
        let notices = Notices::default();
        let mut c = Credential::new();
        let input = b"protocol=https\nhost=example.com\nusername=me\npassword=pw\n\nignored=1\n";
        assert_eq!(read(&mut c, input, OpType::Initial, &notices), Ok(true));
        assert_eq!(c.protocol.as_deref(), Some(&b"https"[..]));
        assert_eq!(c.username.as_deref(), Some(&b"me"[..]));
        let mut out = Vec::new();
        write(&c, &mut out, OpType::Response).unwrap();
        assert_eq!(
            out,
            b"protocol=https\nhost=example.com\nusername=me\npassword=pw\n"
        );
    }

    #[test]
    fn rejects_a_line_without_equals() {
        let notices = Notices::default();
        let mut c = Credential::new();
        assert_eq!(read(&mut c, b"protocol=https\nnonsense\n", OpType::Initial, &notices), Ok(false));
        assert_eq!(notices.take().len(), 1);
    }

    #[test]
    fn expiry_parses_like_strtoumax() {
        assert_eq!(parse_expiry(b"9999999999"), 9999999999);
        assert_eq!(parse_expiry(b"0"), TIME_MAX);
        assert_eq!(parse_expiry(b"junk"), TIME_MAX);
        assert_eq!(parse_expiry(b"99999999999999999999999"), TIME_MAX);
    }
}
