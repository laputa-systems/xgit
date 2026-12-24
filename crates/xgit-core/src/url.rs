//! URL decoding, parsing, normalization and matching, ported from upstream
//! `url.c` and `urlmatch.c`.

mod rewrite;
mod urlmatch;

pub use rewrite::{rewrite_fetch_url, rewrite_instead_of_url, rewrite_push_url};
pub use urlmatch::{
    UrlMatchItem, compare_matches, match_urls, url_match_prefix, url_normalize,
    url_normalize_pattern,
};

/// The normalized form of a URL together with the byte ranges of its components.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UrlInfo {
    pub url: Vec<u8>,
    pub scheme_len: usize,
    pub user_off: usize,
    pub user_len: usize,
    pub passwd_off: usize,
    pub passwd_len: usize,
    pub host_off: usize,
    pub host_len: usize,
    pub port_off: usize,
    pub port_len: usize,
    pub path_off: usize,
    pub path_len: usize,
}

impl UrlInfo {
    /// Total length of the normalized URL.
    pub fn url_len(&self) -> usize {
        self.url.len()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UrlScheme {
    Unknown,
    Local,
    File,
    Ssh,
    Git,
}

/// Whether `ch` is unreserved under RFC 3986.
pub fn is_rfc3986_unreserved(ch: u8) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_' | b'.' | b'~')
}

/// Like [`is_rfc3986_unreserved`], but uppercase letters are not allowed unescaped.
pub fn is_casefolding_rfc3986_unreserved(ch: u8) -> bool {
    ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, b'-' | b'.' | b'_' | b'~')
}

fn is_urlschemechar(first: bool, ch: u8) -> bool {
    ch.is_ascii_alphanumeric() || (!first && matches!(ch, b'+' | b'-' | b'.'))
}

/// Whether `url` begins with a scheme followed by `://`.
pub fn is_url(url: &[u8]) -> bool {
    let Some((&first, rest)) = url.split_first() else {
        return false;
    };
    if !is_urlschemechar(true, first) {
        return false;
    }
    let mut index = 0;
    while index < rest.len() && rest[index] != b':' {
        if !is_urlschemechar(false, rest[index]) {
            return false;
        }
        index += 1;
    }
    rest.get(index) == Some(&b':')
        && rest.get(index + 1) == Some(&b'/')
        && rest.get(index + 2) == Some(&b'/')
}

/// Decodes the pair of hexadecimal digits `high`, `low`.
pub(super) fn hex2chr(high: u8, low: u8) -> Option<u8> {
    let high = hexval(high)?;
    let low = hexval(low)?;
    Some((high << 4) | low)
}

fn hexval(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn decode_internal(
    input: &[u8],
    stop_at: Option<&[u8]>,
    out: &mut Vec<u8>,
    decode_plus: bool,
) -> usize {
    let mut index = 0;
    while index < input.len() {
        let byte = input[index];
        if byte == 0 {
            break;
        }
        if let Some(stop) = stop_at
            && stop.contains(&byte)
        {
            index += 1;
            break;
        }
        if byte == b'%'
            && input.len() - index >= 3
            && let Some(value) = hex2chr(input[index + 1], input[index + 2])
            && value > 0
        {
            out.push(value);
            index += 3;
            continue;
        }
        if decode_plus && byte == b'+' {
            out.push(b' ');
        } else {
            out.push(byte);
        }
        index += 1;
    }
    index
}

/// Percent-decodes `url`, leaving a leading scheme before `:` untouched.
pub fn url_decode(url: &[u8]) -> Vec<u8> {
    url_decode_mem(url)
}

/// Percent-decodes a slice whose scheme prefix, if any, is left untouched.
pub fn url_decode_mem(url: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(url.len());
    let start = match url.iter().position(|&byte| byte == b':') {
        Some(colon) if colon > 0 => {
            out.extend_from_slice(&url[..colon]);
            colon
        }
        _ => 0,
    };
    decode_internal(&url[start..], None, &mut out, false);
    out
}

/// Percent-decodes `encoded` without treating a leading scheme specially.
pub fn url_percent_decode(encoded: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(encoded.len());
    decode_internal(encoded, None, &mut out, false);
    out
}

/// Decodes a form parameter name and advances `query` past its separator.
pub fn url_decode_parameter_name(query: &mut &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let rest = *query;
    let consumed = decode_internal(rest, Some(b"&="), &mut out, true);
    *query = &rest[consumed..];
    out
}

/// Decodes a form parameter value and advances `query` past it.
pub fn url_decode_parameter_value(query: &mut &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let rest = *query;
    let consumed = decode_internal(rest, Some(b"&"), &mut out, true);
    *query = &rest[consumed..];
    out
}

/// Appends `url` to `buf`, followed by `/` unless `buf` already ends with one or is empty.
pub fn end_url_with_slash(buf: &mut Vec<u8>, url: &[u8]) {
    buf.extend_from_slice(url);
    if buf.last().is_some_and(|&byte| byte != b'/') {
        buf.push(b'/');
    }
}

/// Returns `url` with a trailing `/` guaranteed.
pub fn str_end_url_with_slash(url: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(url.len() + 1);
    end_url_with_slash(&mut buf, url);
    buf
}

/// Whether `url` names a local path rather than an SSH remote.
pub fn url_is_local_not_ssh(url: &[u8]) -> bool {
    let colon = url.iter().position(|&byte| byte == b':');
    let slash = url.iter().position(|&byte| byte == b'/');
    // Windows drive-letter prefixes do not exist on the supported Unix targets.
    colon.is_none() || matches!((colon, slash), (Some(c), Some(s)) if s < c)
}

/// Classifies the scheme name in `name`.
pub fn url_get_scheme(name: &[u8]) -> UrlScheme {
    match name {
        b"ssh" | b"git+ssh" | b"ssh+git" => UrlScheme::Ssh,
        b"git" => UrlScheme::Git,
        b"file" => UrlScheme::File,
        _ => UrlScheme::Unknown,
    }
}

/// Parses a URL into its normalized form and component ranges.
///
/// On failure the error is upstream's human-readable reason.
pub fn url_parse(original: &[u8]) -> Result<UrlInfo, &'static str> {
    let mut url = if is_url(original) {
        url_decode(original)
    } else {
        original.to_vec()
    };
    let mut scheme = UrlScheme::Local;
    let mut scp_syntax = false;
    let mut host_start = 0;
    if let Some(at) = url.windows(3).position(|window| window == b"://") {
        scheme = url_get_scheme(&url[..at]);
        host_start = at + 3;
    } else if !url_is_local_not_ssh(&url) {
        scp_syntax = true;
        scheme = UrlScheme::Ssh;
        let mut prefixed = b"ssh://".to_vec();
        prefixed.extend_from_slice(&url);
        url = prefixed;
        host_start = b"ssh://".len();
    }

    if scp_syntax {
        let user_at = url[host_start..]
            .iter()
            .position(|&byte| byte == b'@')
            .map(|offset| host_start + offset);
        let host_begin = match user_at {
            Some(at) => at + 1,
            None => host_start,
        };
        let separator = if url.get(host_begin) == Some(&b'[') {
            let bracket_end = url[host_begin..]
                .iter()
                .position(|&byte| byte == b']')
                .map(|offset| host_begin + offset);
            let inner_colons = bracket_end.map_or(0, |end| {
                url[host_begin + 1..end]
                    .iter()
                    .filter(|&&byte| byte == b':')
                    .count()
            });
            if let Some(end) = bracket_end
                && inner_colons <= 1
            {
                let close_off = end;
                let open_off = host_begin;
                url.remove(close_off);
                url.remove(open_off);
                Some(close_off - 1)
            } else if let Some(end) = bracket_end {
                url[end + 1..]
                    .iter()
                    .position(|&byte| byte == b':')
                    .map(|offset| end + 1 + offset)
            } else {
                url[host_begin..]
                    .iter()
                    .position(|&byte| byte == b':')
                    .map(|offset| host_begin + offset)
            }
        } else {
            url[host_begin..]
                .iter()
                .position(|&byte| byte == b':')
                .map(|offset| host_begin + offset)
        };
        if let Some(separator) = separator {
            if url.get(separator + 1) == Some(&b'/') {
                url.remove(separator);
            } else {
                url[separator] = b'/';
            }
        }
    }

    let mut info = url_normalize(&url)?;
    if matches!(scheme, UrlScheme::Git | UrlScheme::Ssh)
        && info.url.get(info.path_off + 1) == Some(&b'~')
    {
        info.path_off += 1;
        info.path_len -= 1;
    }
    Ok(info)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(url: &str) -> Result<UrlInfo, &'static str> {
        url_parse(url.as_bytes())
    }

    fn component(info: &UrlInfo, component: &str) -> Vec<u8> {
        let (offset, len) = match component {
            "scheme" => (0, info.scheme_len),
            "user" => (info.user_off, info.user_len),
            "password" => (info.passwd_off, info.passwd_len),
            "host" => (info.host_off, info.host_len),
            "port" => (info.port_off, info.port_len),
            "path" => (info.path_off, info.path_len),
            other => panic!("unknown component {other}"),
        };
        info.url[offset..offset + len].to_vec()
    }

    #[test]
    fn decodes_scheme_relative_and_form_urls() {
        assert_eq!(url_decode(b"https%3A//x"), b"https://x");
        assert_eq!(url_decode(b"a:b%20"), b"a:b ");
        assert_eq!(url_decode(b"https://x/a%20b"), b"https://x/a b");
        assert_eq!(url_percent_decode(b"a%2Fb%00c%zz"), b"a/b%00c%zz");
        let mut query: &[u8] = b"a+b=c+d&next";
        assert_eq!(url_decode_parameter_name(&mut query), b"a b");
        assert_eq!(url_decode_parameter_value(&mut query), b"c d");
        assert_eq!(query, b"next");
    }

    #[test]
    fn decodes_zero_only_as_literal_text() {
        assert_eq!(url_percent_decode(b"%00%41"), b"%00A");
    }

    #[test]
    fn slash_completion_matches_upstream() {
        assert_eq!(str_end_url_with_slash(b"x"), b"x/");
        assert_eq!(str_end_url_with_slash(b"x/"), b"x/");
        let mut empty = Vec::new();
        end_url_with_slash(&mut empty, b"");
        assert!(empty.is_empty());
    }

    #[test]
    fn parses_and_extracts_standard_urls() {
        let info = parse("ssh://user@example.com:1234/repository/path").expect("valid URL");
        assert_eq!(info.url, b"ssh://user@example.com:1234/repository/path");
        assert_eq!(component(&info, "scheme"), b"ssh");
        assert_eq!(component(&info, "user"), b"user");
        assert_eq!(component(&info, "password"), b"");
        assert_eq!(component(&info, "host"), b"example.com");
        assert_eq!(component(&info, "port"), b"1234");
        assert_eq!(component(&info, "path"), b"/repository/path");
    }

    #[test]
    fn parses_scp_and_username_expansion() {
        let info = parse("user@example.com:~user/repository").expect("valid URL");
        assert_eq!(info.url, b"ssh://user@example.com/~user/repository");
        assert_eq!(component(&info, "scheme"), b"ssh");
        assert_eq!(component(&info, "user"), b"user");
        assert_eq!(component(&info, "host"), b"example.com");
        assert_eq!(component(&info, "path"), b"~user/repository");

        let expanded = parse("git://example.com/~user/repository").expect("valid URL");
        assert_eq!(component(&expanded, "path"), b"~user/repository");
        let http = parse("https://example.com/~user/repository").expect("valid URL");
        assert_eq!(component(&http, "path"), b"/~user/repository");
    }

    #[test]
    fn parses_bracketed_scp_hosts() {
        for (url, host, port, path) in [
            ("[myhost]:src", "myhost", "", "/src"),
            ("[myhost:123]:src", "myhost", "123", "/src"),
            ("[::1]:/repository/path", "[::1]", "", "/repository/path"),
            ("[::1]:repository/path", "[::1]", "", "/repository/path"),
            ("user@[::1]:~user/repo", "[::1]", "", "~user/repo"),
        ] {
            let info = parse(url).expect("valid URL");
            assert_eq!(component(&info, "host"), host.as_bytes(), "{url}");
            assert_eq!(component(&info, "port"), port.as_bytes(), "{url}");
            assert_eq!(component(&info, "path"), path.as_bytes(), "{url}");
        }
    }

    #[test]
    fn parses_file_and_query_urls() {
        let empty_host = parse("file://").expect("valid file URL");
        assert_eq!(empty_host.url, b"file:///");
        assert_eq!(component(&empty_host, "path"), b"/");
        let path = parse("file:///repository/path").expect("valid file URL");
        assert_eq!(component(&path, "path"), b"/repository/path");
        let query = parse("user@example.com:~user/repository?query").expect("valid URL");
        assert_eq!(component(&query, "path"), b"~user/repository");
        let fragment = parse("ssh://example.com/~user/repository#fragment").expect("valid URL");
        assert_eq!(component(&fragment, "path"), b"~user/repository");
    }

    #[test]
    fn normalizes_case_escapes_ports_and_dots() {
        let info = parse("HTTP://Example.COM:0080/a/./b/../c%2Fd?q").expect("valid URL");
        assert_eq!(info.url, b"http://example.com/a/c/d?q");
        assert_eq!(component(&info, "port"), b"");
        assert_eq!(component(&info, "path"), b"/a/c/d");
        let https = parse("https://example.com:443/x").expect("valid URL");
        assert_eq!(https.url, b"https://example.com/x");
        let default_kept = parse("http://example.com:443/x").expect("valid URL");
        assert_eq!(component(&default_kept, "port"), b"443");
        assert!(parse("file://host:80/path").is_ok());
        assert!(parse("file://:80/path").is_err());
    }

    #[test]
    fn refuses_invalid_urls() {
        assert_eq!(
            parse("https://").unwrap_err(),
            "missing host and scheme is not 'file:'"
        );
        assert_eq!(
            parse("not a url").unwrap_err(),
            "invalid URL scheme name or missing '://' suffix"
        );
        assert_eq!(parse("http://host:0/").unwrap_err(), "invalid port number");
        assert_eq!(
            parse("http://host:65536/").unwrap_err(),
            "invalid port number"
        );
        assert_eq!(
            parse("http://host:12x/").unwrap_err(),
            "invalid port number"
        );
        assert_eq!(
            parse("http://ho st/x").unwrap_err(),
            "invalid characters in host name"
        );
        assert_eq!(
            parse("http://host/%zz").unwrap_err(),
            "invalid %XX escape sequence"
        );
        assert_eq!(
            parse("http://host/../x").unwrap_err(),
            "invalid '..' path segment"
        );
        assert!(parse("http://user@host:123/").is_ok());
        assert!(parse("http://host:65535/").is_ok());
        assert!(parse("https://host:443/").is_ok());
    }

    #[test]
    fn local_path_classification_and_scheme_names() {
        assert!(url_is_local_not_ssh(b"/abs/path"));
        assert!(url_is_local_not_ssh(b"./rel"));
        assert!(url_is_local_not_ssh(b"no-colon"));
        assert!(!url_is_local_not_ssh(b"host:path"));
        assert!(!url_is_local_not_ssh(b"ssh://host/path"));
        assert!(is_url(b"git://x"));
        assert!(is_url(b"git+ssh://x"));
        assert!(is_url(b"1git://x"));
        assert!(!is_url(b"git_://x"));
        assert!(!is_url(b"git:x"));
        assert_eq!(url_get_scheme(b"ssh+git"), UrlScheme::Ssh);
        assert_eq!(url_get_scheme(b"git"), UrlScheme::Git);
        assert_eq!(url_get_scheme(b"file"), UrlScheme::File);
        assert_eq!(url_get_scheme(b"https"), UrlScheme::Unknown);
    }
}
