//! Credential URLs: parsing, formatting and matching. Ported from upstream `credential.c`.

use crate::error::message;
use crate::odb::Notices;
use crate::url::{url_decode, url_decode_mem};
use crate::{Error, Result};

use super::Credential;

const ENCODE_SLASH: u8 = 1;
const ENCODE_HOST_AND_PORT: u8 = 2;
const URL_UNSAFE_CHARS: &[u8] = b" <>\"%{}|\\^`:?#[]@!$&'()*+,;=";

fn check_url_component(url: &[u8], quiet: bool, name: &str, value: Option<&[u8]>, notices: &Notices) -> bool {
    let Some(value) = value else { return true };
    if !value.contains(&b'\n') {
        return true;
    }
    if !quiet {
        notices.warning(message([
            &"url contains a newline in its " as _,
            &name.as_bytes() as _,
            &" component: " as _,
            &url as _,
        ]));
    }
    false
}

fn from_url_1(
    c: &mut Credential,
    url: &[u8],
    allow_partial: bool,
    quiet: bool,
    notices: &Notices,
) -> bool {
    c.clear();

    let proto_end = url.windows(3).position(|window| window == b"://");
    if !allow_partial && (proto_end.is_none() || proto_end == Some(0)) {
        if !quiet {
            notices.warning(message([&"url has no scheme: " as _, &url as _]));
        }
        return false;
    }
    let cp = proto_end.map_or(0, |end| end + 3);
    let rest = &url[cp..];
    let at = rest.iter().position(|&byte| byte == b'@').map(|i| cp + i);
    let colon = rest.iter().position(|&byte| byte == b':').map(|i| cp + i);
    let slash = rest
        .iter()
        .position(|&byte| matches!(byte, b'/' | b'?' | b'#'))
        .map_or(url.len(), |i| cp + i);

    let host;
    if at.is_none() || slash <= at.unwrap_or(0) {
        host = cp;
    } else {
        let at = at.unwrap_or(0);
        match colon {
            Some(colon) if at > colon => {
                c.username = Some(decode(&url[cp..colon]));
                if c.username.as_ref().is_some_and(|name| !name.is_empty()) {
                    c.username_from_proto = true;
                }
                c.password = Some(decode(&url[colon + 1..at]));
            }
            _ => {
                c.username = Some(decode(&url[cp..at]));
                if c.username.as_ref().is_some_and(|name| !name.is_empty()) {
                    c.username_from_proto = true;
                }
            }
        }
        host = at + 1;
    }

    if let Some(proto_end) = proto_end.filter(|&end| end > 0) {
        c.protocol = Some(url[..proto_end].to_vec());
    }
    if !allow_partial || slash > host {
        c.host = Some(decode(&url[host..slash]));
    }
    let mut path_start = slash;
    while path_start < url.len() && url[path_start] == b'/' {
        path_start += 1;
    }
    if path_start < url.len() {
        let mut path = url_decode(&url[path_start..]);
        while path.len() > 1 && path.last() == Some(&b'/') {
            path.pop();
        }
        c.path = Some(path);
    }

    check_url_component(url, quiet, "username", c.username.as_deref(), notices)
        && check_url_component(url, quiet, "password", c.password.as_deref(), notices)
        && check_url_component(url, quiet, "protocol", c.protocol.as_deref(), notices)
        && check_url_component(url, quiet, "host", c.host.as_deref(), notices)
        && check_url_component(url, quiet, "path", c.path.as_deref(), notices)
}

fn decode(url: &[u8]) -> Vec<u8> {
    url_decode_mem(url)
}

/// Upstream `credential_from_url_gently`: `false` when the URL is rejected.
pub fn from_url_gently(c: &mut Credential, url: &[u8], quiet: bool, notices: &Notices) -> bool {
    from_url_1(c, url, false, quiet, notices)
}

/// Upstream `credential_from_url`.
pub fn from_url(c: &mut Credential, url: &[u8], notices: &Notices) -> Result<()> {
    if from_url_gently(c, url, false, notices) {
        Ok(())
    } else {
        Err(Error::fatal(message([
            &"credential url cannot be parsed: " as _,
            &url as _,
        ])))
    }
}

/// Upstream `credential_from_potentially_partial_url`.
pub fn from_potentially_partial_url(c: &mut Credential, url: &[u8], notices: &Notices) -> bool {
    from_url_1(c, url, true, false, notices)
}

/// Upstream `credential_match`.
pub fn matches(want: &Credential, have: &Credential, match_password: bool) -> bool {
    fn check(want: &Option<Vec<u8>>, have: &Option<Vec<u8>>) -> bool {
        match want {
            None => true,
            Some(want) => have.as_ref().is_some_and(|have| want == have),
        }
    }
    check(&want.protocol, &have.protocol)
        && check(&want.host, &have.host)
        && check(&want.path, &have.path)
        && check(&want.username, &have.username)
        && (!match_password || check(&want.password, &have.password))
        && (!match_password || check(&want.credential, &have.credential))
}

fn percentencode(out: &mut Vec<u8>, source: &[u8], flags: u8) {
    for &ch in source {
        let encoded = ch <= 0x1f
            || ch >= 0x7f
            || (ch == b'/' && flags & ENCODE_SLASH != 0)
            || if flags & ENCODE_HOST_AND_PORT != 0 {
                !ch.is_ascii_alphanumeric() && !b"-.:[]".contains(&ch)
            } else {
                URL_UNSAFE_CHARS.contains(&ch)
            };
        if encoded {
            out.extend_from_slice(format!("%{ch:02X}").as_bytes());
        } else {
            out.push(ch);
        }
    }
}

/// Upstream `credential_describe`.
pub fn describe(c: &Credential, out: &mut Vec<u8>) {
    let Some(protocol) = &c.protocol else { return };
    out.extend_from_slice(protocol);
    out.extend_from_slice(b"://");
    if let Some(username) = &c.username
        && !username.is_empty()
    {
        out.extend_from_slice(username);
        out.push(b'@');
    }
    if let Some(host) = &c.host {
        out.extend_from_slice(host);
    }
    if let Some(path) = &c.path {
        out.push(b'/');
        out.extend_from_slice(path);
    }
}

/// Upstream `credential_format`, with components percent-encoded.
pub fn format(c: &Credential, out: &mut Vec<u8>) {
    let Some(protocol) = &c.protocol else { return };
    out.extend_from_slice(protocol);
    out.extend_from_slice(b"://");
    if let Some(username) = &c.username
        && !username.is_empty()
    {
        percentencode(out, username, ENCODE_SLASH);
        out.push(b'@');
    }
    if let Some(host) = &c.host {
        percentencode(out, host, ENCODE_HOST_AND_PORT);
    }
    if let Some(path) = &c.path {
        out.push(b'/');
        percentencode(out, path, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_full_url() {
        let notices = Notices::default();
        let mut c = Credential::new();
        assert!(from_url_gently(&mut c, b"https://user:pa%20ss@example.com:8080/a/b/", false, &notices));
        assert_eq!(c.protocol.as_deref(), Some(&b"https"[..]));
        assert_eq!(c.username.as_deref(), Some(&b"user"[..]));
        assert_eq!(c.password.as_deref(), Some(&b"pa ss"[..]));
        assert_eq!(c.host.as_deref(), Some(&b"example.com:8080"[..]));
        assert_eq!(c.path.as_deref(), Some(&b"a/b"[..]));
    }

    #[test]
    fn partial_url_leaves_missing_parts_unset() {
        let notices = Notices::default();
        let mut c = Credential::new();
        assert!(from_potentially_partial_url(&mut c, b"example.com", &notices));
        assert_eq!(c.protocol, None);
        assert_eq!(c.host.as_deref(), Some(&b"example.com"[..]));
    }

    #[test]
    fn formats_with_percent_encoding() {
        let mut c = Credential::new();
        c.protocol = Some(b"https".to_vec());
        c.username = Some(b"a b".to_vec());
        c.host = Some(b"example.com".to_vec());
        let mut out = Vec::new();
        format(&c, &mut out);
        assert_eq!(out, b"https://a%20b@example.com");
    }
}
