//! URL normalization and matching, ported from upstream `urlmatch.c`.

use std::cmp::Ordering;

use super::{UrlInfo, hex2chr};

const URL_UNSAFE_CHARS: &[u8] = b" <>\"%{}|\\^`";
const URL_RESERVED: &[u8] = b":/?#[]@!$&'()*+,;=";
const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

fn is_url_scheme_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.')
}

fn is_host_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b'[' | b':' | b']')
}

fn append_normalized_escapes(
    out: &mut Vec<u8>,
    from: &[u8],
    esc_extra: &[u8],
    esc_ok: &[u8],
) -> bool {
    let mut index = 0;
    while index < from.len() {
        let mut byte = from[index];
        index += 1;
        let mut was_escaped = false;
        if byte == b'%' {
            if from.len() - index < 2 {
                return false;
            }
            let Some(value) = hex2chr(from[index], from[index + 1]) else {
                return false;
            };
            byte = value;
            index += 2;
            was_escaped = true;
        }
        let escaped = byte <= 0x1F
            || byte >= 0x7F
            || URL_UNSAFE_CHARS.contains(&byte)
            || esc_extra.contains(&byte)
            || (was_escaped && esc_ok.contains(&byte));
        if escaped {
            out.push(b'%');
            out.push(HEX_UPPER[usize::from(byte >> 4)]);
            out.push(HEX_UPPER[usize::from(byte & 0x0F)]);
        } else {
            out.push(byte);
        }
    }
    true
}

fn token_end(token: &[u8]) -> usize {
    token
        .iter()
        .position(|&byte| byte == b'.')
        .unwrap_or(token.len())
}

fn match_host(url_info: &UrlInfo, pattern_info: &UrlInfo) -> bool {
    let mut url = &url_info.url[url_info.host_off..url_info.host_off + url_info.host_len];
    let mut pattern =
        &pattern_info.url[pattern_info.host_off..pattern_info.host_off + pattern_info.host_len];
    while !url.is_empty() && !pattern.is_empty() {
        let url_next = token_end(url);
        let pattern_next = token_end(pattern);
        let pattern_component = &pattern[..pattern_next];
        let url_component = &url[..url_next];
        let wildcard = pattern_component == b"*";
        if !wildcard
            && (pattern_component.len() != url_component.len()
                || pattern_component != url_component)
        {
            return false;
        }
        url = if url_next < url.len() { &url[url_next + 1..] } else { &url[url_next..] };
        pattern = if pattern_next < pattern.len() {
            &pattern[pattern_next + 1..]
        } else {
            &pattern[pattern_next..]
        };
    }
    url.is_empty() && pattern.is_empty()
}

fn normalize_1(url: &[u8], allow_globs: bool) -> Result<UrlInfo, &'static str> {
    let end = url.len();
    let spanned = url.iter().take_while(|&&byte| is_url_scheme_char(byte)).count();
    if spanned == 0
        || !url[0].is_ascii_alphabetic()
        || spanned + 3 > end
        || url[spanned] != b':'
        || url[spanned + 1] != b'/'
        || url[spanned + 2] != b'/'
    {
        return Err("invalid URL scheme name or missing '://' suffix");
    }
    let scheme_len = spanned;
    let mut norm: Vec<u8> = url[..spanned + 3].iter().map(u8::to_ascii_lowercase).collect();
    let mut cur = spanned + 3;

    let at_pos = url[cur..end]
        .iter()
        .position(|&byte| byte == b'@')
        .map(|offset| cur + offset);
    let slash_pos = url[cur..end]
        .iter()
        .position(|&byte| matches!(byte, b'/' | b'?' | b'#'))
        .map_or(end, |offset| cur + offset);

    let mut user_off = 0;
    let mut user_len = 0;
    let mut passwd_off = 0;
    let mut passwd_len = 0;
    if let Some(at) = at_pos
        && at < slash_pos
    {
        user_off = norm.len();
        if at > cur {
            if !append_normalized_escapes(&mut norm, &url[cur..at], b"", URL_RESERVED) {
                return Err("invalid %XX escape sequence");
            }
            let user_start = scheme_len + 3;
            if let Some(colon) = norm[user_start..].iter().position(|&byte| byte == b':') {
                passwd_off = user_start + colon + 1;
                passwd_len = norm.len() - passwd_off;
                user_len = (passwd_off - 1) - user_start;
            } else {
                user_len = norm.len() - user_start;
            }
        }
        norm.push(b'@');
        cur = at + 1;
    }

    let mut host_off = 0;
    let mut host_len = 0;
    let missing_host = cur == end || matches!(url[cur], b':' | b'/' | b'?' | b'#');
    if missing_host {
        if !norm.starts_with(b"file:") {
            return Err("missing host and scheme is not 'file:'");
        }
    } else {
        host_off = norm.len();
    }

    let mut colon_pos = slash_pos;
    let mut found_colon = false;
    if slash_pos > cur {
        let mut candidate = slash_pos - 1;
        while candidate > cur && url[candidate] != b':' && url[candidate] != b']' {
            candidate -= 1;
        }
        if url[candidate] == b':' {
            found_colon = true;
            colon_pos = candidate;
        }
    }
    if found_colon
        && host_off == 0
        && colon_pos < slash_pos
        && colon_pos + 1 != slash_pos
    {
        return Err("a 'file:' URL may not have a port number");
    }

    let spanned_host = url[cur..end]
        .iter()
        .take_while(|&&byte| is_host_char(byte) || (allow_globs && byte == b'*'))
        .count();
    if spanned_host < colon_pos - cur {
        return Err("invalid characters in host name");
    }
    for &byte in &url[cur..colon_pos] {
        norm.push(byte.to_ascii_lowercase());
    }
    cur = colon_pos;

    let mut port_off = 0;
    let mut port_len = 0;
    if colon_pos < slash_pos {
        let mut port_start = colon_pos + 1;
        while port_start < slash_pos && url[port_start] == b'0' {
            port_start += 1;
        }
        if port_start == slash_pos && url[port_start - 1] == b'0' {
            port_start -= 1;
        }
        if port_start == slash_pos {
            // A colon without digits names the scheme's default port.
        } else if slash_pos - port_start == 2
            && norm.starts_with(b"http:")
            && &url[port_start..slash_pos] == b"80"
        {
            // Default port for http.
        } else if slash_pos - port_start == 3
            && norm.starts_with(b"https:")
            && &url[port_start..slash_pos] == b"443"
        {
            // Default port for https.
        } else {
            let digits = url[port_start..slash_pos]
                .iter()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
            if digits < slash_pos - port_start {
                return Err("invalid port number");
            }
            let length = slash_pos - port_start;
            let port = if length <= 5 {
                url[port_start..slash_pos]
                    .iter()
                    .fold(0u32, |value, &byte| value * 10 + u32::from(byte - b'0'))
            } else {
                0
            };
            if port == 0 || port > 65535 {
                return Err("invalid port number");
            }
            norm.push(b':');
            port_off = norm.len();
            norm.extend_from_slice(&url[port_start..slash_pos]);
            port_len = length;
        }
        cur = slash_pos;
    }
    if host_off != 0 {
        host_len = norm.len() - host_off - if port_len != 0 { port_len + 1 } else { 0 };
    }

    let path_off = norm.len();
    let path_start = path_off;
    norm.push(b'/');
    if cur < end && url[cur] == b'/' {
        cur += 1;
    }
    loop {
        let segment_start = norm.len();
        let next_slash = url[cur..end]
            .iter()
            .position(|&byte| matches!(byte, b'/' | b'?' | b'#'))
            .map_or(end, |offset| cur + offset);
        if !append_normalized_escapes(
            &mut norm,
            &url[cur..next_slash],
            b"",
            URL_RESERVED,
        ) {
            return Err("invalid %XX escape sequence");
        }
        let mut skip_add_slash = false;
        if norm[segment_start..] == *b"." {
            if segment_start == path_start + 1 {
                norm.truncate(norm.len() - 1);
                skip_add_slash = true;
            } else {
                norm.truncate(norm.len() - 2);
            }
        } else if norm[segment_start..] == *b".." {
            let mut previous_slash = norm.len() - 3;
            if previous_slash == path_start {
                return Err("invalid '..' path segment");
            }
            previous_slash -= 1;
            while norm[previous_slash] != b'/' {
                previous_slash -= 1;
            }
            if previous_slash == path_start {
                norm.truncate(previous_slash + 1);
                skip_add_slash = true;
            } else {
                norm.truncate(previous_slash);
            }
        }
        cur = next_slash;
        if cur >= end || url[cur] != b'/' {
            break;
        }
        cur += 1;
        if !skip_add_slash {
            norm.push(b'/');
        }
    }
    let path_len = norm.len() - path_off;

    if cur < end
        && !append_normalized_escapes(&mut norm, &url[cur..end], b"", URL_RESERVED)
    {
        return Err("invalid %XX escape sequence");
    }

    Ok(UrlInfo {
        url: norm,
        scheme_len,
        user_off,
        user_len,
        passwd_off,
        passwd_len,
        host_off,
        host_len,
        port_off,
        port_len,
        path_off,
        path_len,
    })
}

/// Normalizes a URL as RFC 3986 requires.
pub fn url_normalize(url: &[u8]) -> Result<UrlInfo, &'static str> {
    normalize_1(url, false)
}

/// Like [`url_normalize`], but also allows `*` globs in the host name.
pub fn url_normalize_pattern(url: &[u8]) -> Result<UrlInfo, &'static str> {
    normalize_1(url, true)
}

/// The best URL pattern match for one configuration key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UrlMatchItem {
    pub hostmatch_len: usize,
    pub pathmatch_len: usize,
    pub user_matched: bool,
}

/// Length of the path match between `url_prefix` and `url`, or 0 for no match.
pub fn url_match_prefix(url: &[u8], url_prefix: &[u8]) -> usize {
    let mut prefix_len = url_prefix.len();
    if prefix_len == 0 || (prefix_len == 1 && url_prefix[0] == b'/') {
        return if url.is_empty() || url[0] == b'/' { 1 } else { 0 };
    }
    if url_prefix[prefix_len - 1] == b'/' {
        prefix_len -= 1;
    }
    if url.len() < prefix_len || url[..prefix_len] != url_prefix[..prefix_len] {
        return 0;
    }
    if url.len() == prefix_len || url[prefix_len] == b'/' {
        return prefix_len + 1;
    }
    0
}

/// Matches `url` against `url_prefix`, returning how specific the match is.
pub fn match_urls(url: &UrlInfo, url_prefix: &UrlInfo) -> Option<UrlMatchItem> {
    let mut user_matched = false;

    if url_prefix.scheme_len != url.scheme_len
        || url.url[..url.scheme_len] != url_prefix.url[..url_prefix.scheme_len]
    {
        return None;
    }

    if url_prefix.user_off != 0 {
        if url.user_off == 0
            || url.user_len != url_prefix.user_len
            || url.url[url.user_off..url.user_off + url.user_len]
                != url_prefix.url
                    [url_prefix.user_off..url_prefix.user_off + url_prefix.user_len]
        {
            return None;
        }
        user_matched = true;
    }

    if !match_host(url, url_prefix) {
        return None;
    }

    if url_prefix.port_len != url.port_len
        || url.url[url.port_off..url.port_off + url.port_len]
            != url_prefix.url[url_prefix.port_off..url_prefix.port_off + url_prefix.port_len]
    {
        return None;
    }

    let pathmatch_len = url_match_prefix(
        &url.url[url.path_off..],
        &url_prefix.url[url_prefix.path_off..],
    );
    if pathmatch_len == 0 {
        return None;
    }

    Some(UrlMatchItem {
        hostmatch_len: url_prefix.host_len,
        pathmatch_len,
        user_matched,
    })
}

/// Orders two matches from least to most specific, as configuration selection does.
pub fn compare_matches(a: &UrlMatchItem, b: &UrlMatchItem) -> Ordering {
    if a.hostmatch_len != b.hostmatch_len {
        a.hostmatch_len.cmp(&b.hostmatch_len)
    } else if a.pathmatch_len != b.pathmatch_len {
        a.pathmatch_len.cmp(&b.pathmatch_len)
    } else if a.user_matched != b.user_matched {
        if b.user_matched { Ordering::Less } else { Ordering::Greater }
    } else {
        Ordering::Equal
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn normalized(url: &str) -> UrlInfo {
        url_normalize(url.as_bytes()).expect("valid URL")
    }

    #[test]
    fn normalizes_case_escapes_and_dot_segments() {
        assert_eq!(
            normalized("HTTP://Example.COM/a/./b/../c").url,
            b"http://example.com/a/c"
        );
        assert_eq!(
            normalized("http://host/a%2fb%20c").url,
            b"http://host/a%2Fb%20c"
        );
        assert_eq!(
            normalized("http://host/%7euser").url,
            b"http://host/~user"
        );
        assert_eq!(
            normalized("http://host/a/%2e%2e/b").url,
            b"http://host/b"
        );
        assert_eq!(normalized("http://host/.").url, b"http://host/");
        assert_eq!(normalized("http://host/a/..").url, b"http://host/");
    }

    #[test]
    fn refusals_match_upstream_messages() {
        assert_eq!(
            url_normalize(b"http://").unwrap_err(),
            "missing host and scheme is not 'file:'"
        );
        assert_eq!(
            url_normalize(b"1http://host").unwrap_err(),
            "invalid URL scheme name or missing '://' suffix"
        );
        assert_eq!(
            url_normalize(b"http://host:abc/").unwrap_err(),
            "invalid port number"
        );
        assert_eq!(
            url_normalize(b"http://host:100000/").unwrap_err(),
            "invalid port number"
        );
        assert_eq!(
            url_normalize(b"file://:123/path").unwrap_err(),
            "a 'file:' URL may not have a port number"
        );
        assert_eq!(
            url_normalize(b"http://ho st/path").unwrap_err(),
            "invalid characters in host name"
        );
        assert_eq!(
            url_normalize(b"http://host/%zz").unwrap_err(),
            "invalid %XX escape sequence"
        );
        assert_eq!(
            url_normalize(b"http://host/..").unwrap_err(),
            "invalid '..' path segment"
        );
    }

    #[test]
    fn patterns_accept_host_globs_only_when_asked() {
        assert!(url_normalize(b"https://*.example.com/").is_err());
        let pattern = url_normalize_pattern(b"https://*.example.com/a").expect("valid pattern");
        assert_eq!(pattern.host_len, b"*.example.com".len());
        let url = normalized("https://api.example.com/a/b");
        assert!(match_urls(&url, &pattern).is_some());
        let other = normalized("https://example.org/a/b");
        assert!(match_urls(&other, &pattern).is_none());
    }

    #[test]
    fn matches_scheme_host_port_user_and_path_boundaries() {
        let url = normalized("https://user@example.com:1234/repo/path");
        let same = normalized("https://user@example.com:1234/repo");
        let item = match_urls(&url, &same).expect("prefix matches");
        assert_eq!(item.hostmatch_len, b"example.com".len());
        assert_eq!(item.pathmatch_len, b"/repo/".len());
        assert!(item.user_matched);

        let no_user = normalized("https://example.com:1234/repo");
        assert!(match_urls(&url, &no_user).is_some());
        let other_user = normalized("https://other@example.com:1234/repo");
        assert!(match_urls(&url, &other_user).is_none());
        let other_port = normalized("https://user@example.com:9999/repo");
        assert!(match_urls(&url, &other_port).is_none());
        let partial = normalized("https://user@example.com:1234/rep");
        assert!(match_urls(&url, &partial).is_none());
        let exact = normalized("https://user@example.com:1234/repo/path");
        let exact_match = match_urls(&url, &exact).expect("exact prefix matches");
        assert_eq!(exact_match.pathmatch_len, b"/repo/path".len() + 1);
    }

    #[test]
    fn match_prefix_handles_root_and_trailing_slashes() {
        assert_eq!(url_match_prefix(b"", b"/"), 1);
        assert_eq!(url_match_prefix(b"/x", b"/"), 1);
        assert_eq!(url_match_prefix(b"x", b"/"), 0);
        assert_eq!(url_match_prefix(b"/a/bc", b"/a/b"), 0);
        assert_eq!(url_match_prefix(b"/a/b/c", b"/a/b/"), 5);
        assert_eq!(url_match_prefix(b"/a/b", b"/a/b"), 5);
        assert_eq!(url_match_prefix(b"/a/b", b"/a/b/"), 5);
        assert_eq!(url_match_prefix(b"/a/bc", b"/a/b/"), 0);
    }

    #[test]
    fn more_specific_matches_order_after_less_specific_ones() {
        let weak = UrlMatchItem { hostmatch_len: 3, pathmatch_len: 1, user_matched: false };
        let strong_host = UrlMatchItem { hostmatch_len: 5, pathmatch_len: 1, user_matched: false };
        let strong_path = UrlMatchItem { hostmatch_len: 3, pathmatch_len: 4, user_matched: false };
        let with_user = UrlMatchItem { hostmatch_len: 3, pathmatch_len: 1, user_matched: true };
        assert_eq!(compare_matches(&weak, &strong_host), Ordering::Less);
        assert_eq!(compare_matches(&strong_host, &strong_path), Ordering::Greater);
        assert_eq!(compare_matches(&weak, &with_user), Ordering::Less);
        assert_eq!(compare_matches(&weak, &weak), Ordering::Equal);
    }
}
