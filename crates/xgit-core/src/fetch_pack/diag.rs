//! `git fetch-pack --diag-url`: print how a URL would be split, without connecting.
//!
//! Ported from the `CONNECT_DIAG_URL` branches of upstream `connect.c`.

use crate::config::Config;
use crate::connect;
use crate::environment::Environment;
use crate::url::UrlScheme;
use crate::Result;

pub(crate) use super::server::v2_advertisement_lines;

fn scheme_name(scheme: UrlScheme) -> &'static str {
    match scheme {
        UrlScheme::Local | UrlScheme::File => "file",
        UrlScheme::Ssh => "ssh",
        UrlScheme::Git => "git",
        UrlScheme::Unknown => "unknown protocol",
    }
}

fn numeric_port(text: &[u8]) -> bool {
    !text.is_empty()
        && text.iter().all(u8::is_ascii_digit)
        && text.iter().try_fold(0u32, |value, &digit| {
            value.checked_mul(10)?.checked_add(u32::from(digit - b'0'))
        }).is_some_and(|value| value < 65536)
}

fn plain_host_and_port(host: &[u8]) -> (Vec<u8>, Option<Vec<u8>>) {
    if let Some(colon) = host.iter().position(|&byte| byte == b':') {
        let after = &host[colon + 1..];
        if after.is_empty() {
            return (host[..colon].to_vec(), None);
        }
        if numeric_port(after) {
            return (host[..colon].to_vec(), Some(after.to_vec()));
        }
    }
    (host.to_vec(), None)
}

fn get_port(host: &[u8]) -> Option<Vec<u8>> {
    let colon = host.iter().position(|&byte| byte == b':')?;
    let after = &host[colon + 1..];
    numeric_port(after).then(|| after.to_vec())
}

fn ssh_host_and_port(host: &[u8]) -> (Vec<u8>, Option<Vec<u8>>) {
    let at = host.windows(2).position(|window| window == b"@[").map(|at| at + 1).unwrap_or(0);
    if host.get(at) == Some(&b'[')
        && let Some(close) = host[at + 1..].iter().position(|&byte| byte == b']')
    {
        let close = at + 1 + close;
        let mut name = host[..at].to_vec();
        name.extend_from_slice(&host[at + 1..close]);
        if let Some(after) = host[close + 1..].strip_prefix(b":") {
            if after.is_empty() {
                return (name, None);
            }
            if numeric_port(after) {
                return (name, Some(after.to_vec()));
            }
        }
        let port = get_port(&name);
        return (name, port);
    }
    let (name, port) = plain_host_and_port(host);
    let port = port.or_else(|| get_port(&name));
    (name, port)
}

fn line(out: &mut Vec<u8>, key: &str, value: &[u8]) {
    out.extend_from_slice(b"Diag: ");
    out.extend_from_slice(key.as_bytes());
    out.push(b'=');
    out.extend_from_slice(value);
    out.push(b'\n');
}

pub fn diag_url(environment: &Environment, config: &Config, url_text: &[u8]) -> Result<Vec<u8>> {
    let parsed = connect::parse_connect_url(url_text)?;
    let mut out = Vec::new();
    if parsed.scheme != UrlScheme::Ssh {
        line(&mut out, "url", url_text);
        line(&mut out, "protocol", scheme_name(parsed.scheme).as_bytes());
        line(&mut out, "hostandport", &parsed.host);
        line(&mut out, "path", &parsed.path);
        return Ok(out);
    }
    connect::check_transport_allowed(environment, config, "ssh")?;
    let (host, port) = ssh_host_and_port(&parsed.host);
    line(&mut out, "url", url_text);
    line(&mut out, "protocol", b"ssh");
    line(&mut out, "userandhost", &host);
    line(&mut out, "port", port.as_deref().unwrap_or(b"NONE"));
    line(&mut out, "path", &parsed.path);
    Ok(out)
}
