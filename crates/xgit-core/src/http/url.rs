//! HTTP URLs as requests use them: authority, origin-form path, and redirect resolution.
//!
//! Ported from upstream `http.c` (`quote_ref_url`, `update_url_from_redirect`) and the URL
//! handling of `remote-curl.c`.

use crate::error::message;
use crate::{Error, Result};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpUrl {
    pub scheme: Vec<u8>,
    pub userinfo: Option<Vec<u8>>,
    pub host: Vec<u8>,
    pub port: u16,
    pub path: Vec<u8>,
}

impl HttpUrl {
    pub fn is_tls(&self) -> bool {
        self.scheme == b"https"
    }

    pub fn authority(&self) -> Vec<u8> {
        let mut out = Vec::new();
        if self.host.contains(&b':') && !self.host.starts_with(b"[") {
            out.push(b'[');
            out.extend_from_slice(&self.host);
            out.push(b']');
        } else {
            out.extend_from_slice(&self.host);
        }
        if self.port != default_port(&self.scheme) {
            out.push(b':');
            out.extend_from_slice(self.port.to_string().as_bytes());
        }
        out
    }

    pub fn host_header(&self) -> Vec<u8> {
        self.authority()
    }

    pub fn absolute(&self) -> Vec<u8> {
        let mut out = self.scheme.clone();
        out.extend_from_slice(b"://");
        out.extend_from_slice(&self.authority());
        out.extend_from_slice(&self.path);
        out
    }

    pub fn credential_url(&self) -> Vec<u8> {
        let mut out = self.scheme.clone();
        out.extend_from_slice(b"://");
        if let Some(userinfo) = &self.userinfo {
            out.extend_from_slice(userinfo);
            out.push(b'@');
        }
        out.extend_from_slice(&self.authority());
        out.extend_from_slice(&self.path);
        out
    }

    pub fn request_target(&self) -> Vec<u8> {
        let mut out = self.path.clone();
        if out.is_empty() {
            out.push(b'/');
        }
        out
    }

}

fn default_port(scheme: &[u8]) -> u16 {
    if scheme == b"https" { 443 } else { 80 }
}

fn parse_port(bytes: &[u8]) -> Option<u16> {
    if bytes.is_empty() || bytes.len() > 5 || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let value: u32 = bytes.iter().fold(0u32, |value, &digit| value * 10 + u32::from(digit - b'0'));
    (value > 0 && value <= 65535).then_some(value as u16)
}

fn lower(mut bytes: Vec<u8>) -> Vec<u8> {
    for byte in &mut bytes {
        *byte = byte.to_ascii_lowercase();
    }
    bytes
}

/// Parses an absolute http or https URL, preserving the request path and query verbatim.
pub fn parse(raw: &[u8]) -> Result<HttpUrl> {
    let Some(sep) = raw.windows(3).position(|window| window == b"://") else {
        return Err(Error::fatal(message([&"invalid URL '" as _, &raw as _, &"'" as _])));
    };
    let scheme = lower(raw[..sep].to_vec());
    if scheme != b"http" && scheme != b"https" {
        return Err(Error::fatal(message([
            &"unsupported URL scheme '" as _,
            &scheme as _,
            &"'" as _,
        ])));
    }
    let rest = &raw[sep + 3..];
    let authority_end = rest
        .iter()
        .position(|&byte| matches!(byte, b'/' | b'?' | b'#'))
        .unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let (userinfo, host_start) = match authority.iter().rposition(|&byte| byte == b'@') {
        Some(at) => (Some(authority[..at].to_vec()), at + 1),
        None => (None, 0),
    };
    let host_port = &authority[host_start..];
    let (host, port) = if host_port.first() == Some(&b'[') {
        let Some(close) = host_port.iter().position(|&byte| byte == b']') else {
            return Err(Error::fatal("invalid URL: unterminated IPv6 literal"));
        };
        let host = host_port[1..close].to_vec();
        let after = &host_port[close + 1..];
        let port = if after.is_empty() {
            default_port(&scheme)
        } else if let Some(digits) = after.strip_prefix(b":") {
            parse_port(digits).ok_or_else(|| Error::fatal("invalid port number"))?
        } else {
            return Err(Error::fatal("invalid URL: trailing characters after IPv6 literal"));
        };
        (host, port)
    } else if let Some(colon) = host_port.iter().position(|&byte| byte == b':') {
        let host = lower(host_port[..colon].to_vec());
        let port = match parse_port(&host_port[colon + 1..]) {
            Some(port) => port,
            None if host_port[colon + 1..].is_empty() => default_port(&scheme),
            None => return Err(Error::fatal("invalid port number")),
        };
        (host, port)
    } else {
        (lower(host_port.to_vec()), default_port(&scheme))
    };
    if host.is_empty() {
        return Err(Error::fatal("invalid URL: empty host"));
    }
    let mut tail = rest[authority_end..].to_vec();
    if let Some(hash) = tail.iter().position(|&byte| byte == b'#') {
        tail.truncate(hash);
    }
    let path = if tail.is_empty() {
        b"/".to_vec()
    } else if tail.first() == Some(&b'?') {
        [b"/".as_slice(), &tail].concat()
    } else {
        tail
    };
    Ok(HttpUrl { scheme, userinfo, host, port, path })
}

/// Resolves a `Location` header against the URL that received the redirect.
pub fn resolve(base: &HttpUrl, location: &[u8]) -> Result<HttpUrl> {
    let location = location.iter().copied().skip_while(|byte| byte.is_ascii_whitespace()).collect::<Vec<_>>();
    let location: Vec<u8> = location.into_iter().rev().skip_while(|byte| byte.is_ascii_whitespace()).collect::<Vec<_>>().into_iter().rev().collect();
    if location.is_empty() {
        return Err(Error::fatal("redirect without a location"));
    }
    if location.windows(3).any(|window| window == b"://") {
        return parse(&location);
    }
    if let Some(rest) = location.strip_prefix(b"//") {
        let mut joined = base.scheme.clone();
        joined.extend_from_slice(b":");
        joined.extend_from_slice(location.as_slice());
        let _ = rest;
        return parse(&joined);
    }
    let mut url = base.clone();
    if location.first() == Some(&b'/') {
        url.path = location;
        return Ok(url);
    }
    let base_path = base.path.split(|&byte| byte == b'?').next().unwrap_or(&base.path);
    let dir_end = base_path.iter().rposition(|&byte| byte == b'/').map_or(0, |at| at + 1);
    let mut path = base_path[..dir_end].to_vec();
    path.extend_from_slice(&location);
    url.path = normalize_path(&path);
    Ok(url)
}

fn normalize_path(path: &[u8]) -> Vec<u8> {
    let query_at = path.iter().position(|&byte| byte == b'?');
    let (path_part, query) = match query_at {
        Some(at) => (&path[..at], &path[at..]),
        None => (path, &[][..]),
    };
    let mut segments: Vec<&[u8]> = Vec::new();
    for segment in path_part.split(|&byte| byte == b'/') {
        match segment {
            b"" => {}
            b"." => {}
            b".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    let mut out = b"/".to_vec();
    for (index, segment) in segments.iter().enumerate() {
        if index > 0 {
            out.push(b'/');
        }
        out.extend_from_slice(segment);
    }
    if path_part.last() == Some(&b'/') && out.len() > 1 {
        out.push(b'/');
    }
    out.extend_from_slice(query);
    out
}

/// Upstream `quote_ref_url`: a ref name appended to the base, quoting everything outside
/// `[A-Za-z0-9/-.]`.
pub fn quote_ref_url(base: &[u8], name: &[u8]) -> Vec<u8> {
    let mut out = crate::url::str_end_url_with_slash(base);
    for &ch in name {
        if ch.is_ascii_alphanumeric() || matches!(ch, b'/' | b'-' | b'.') {
            out.push(ch);
        } else {
            out.extend_from_slice(format!("%{:02x}", ch).as_bytes());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_http_urls_and_keeps_the_path() {
        let url = parse(b"http://127.0.0.1:8080/a/b?service=x").unwrap();
        assert_eq!(url.scheme, b"http");
        assert_eq!(url.host, b"127.0.0.1");
        assert_eq!(url.port, 8080);
        assert_eq!(url.path, b"/a/b?service=x");
        assert_eq!(url.authority(), b"127.0.0.1:8080");
        let tls = parse(b"HTTPS://Example.COM/repo.git/").unwrap();
        assert_eq!(tls.host, b"example.com");
        assert_eq!(tls.port, 443);
        assert_eq!(tls.authority(), b"example.com");
    }

    #[test]
    fn resolves_redirects() {
        let base = parse(b"http://host/a/b/info/refs?service=x").unwrap();
        let same = resolve(&base, b"/c/d").unwrap();
        assert_eq!(same.absolute(), b"http://host/c/d");
        let up = resolve(&base, b"../x").unwrap();
        assert_eq!(up.path, b"/a/b/x");
        let full = resolve(&base, b"https://other/repo").unwrap();
        assert_eq!(full.absolute(), b"https://other/repo");
    }
}
