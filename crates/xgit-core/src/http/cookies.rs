//! The Netscape cookie file `http.cookieFile` names, with the default-path and save rules
//! libcurl applies. Ported from upstream `http.c`'s cookie handling.

use std::path::Path;

use crate::http::url::HttpUrl;
use crate::Result;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cookie {
    pub domain: Vec<u8>,
    pub include_subdomains: bool,
    pub path: Vec<u8>,
    pub secure: bool,
    pub expires: u64,
    pub name: Vec<u8>,
    pub value: Vec<u8>,
}

#[derive(Default)]
pub struct Jar {
    pub cookies: Vec<Cookie>,
    /// An existing line that did not parse as a cookie, kept verbatim when saving.
    trailing: Vec<Vec<u8>>,
}

fn split_tabs(line: &[u8]) -> Vec<&[u8]> {
    line.split(|&byte| byte == b'\t').collect()
}

impl Jar {
    pub fn load(path: &Path) -> Result<Self> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(crate::Error::io("unable to open local file", path, &error)),
        };
        let mut jar = Self::default();
        for raw in bytes.split(|&byte| byte == b'\n') {
            let line = raw.strip_suffix(b"\r").unwrap_or(raw);
            if line.is_empty() {
                continue;
            }
            if line.first() == Some(&b'#') {
                continue;
            }
            let fields = split_tabs(line);
            if fields.len() < 7 {
                let header = line
                    .strip_prefix(b"Set-Cookie:")
                    .or_else(|| line.strip_prefix(b"set-cookie:"))
                    .map(|rest| rest.strip_prefix(b" ").unwrap_or(rest));
                let pair = header.unwrap_or(line);
                if let Some(eq) = pair.iter().position(|&byte| byte == b'=') {
                    let name = pair[..eq].trim_ascii();
                    let value = pair[eq + 1..].trim_ascii();
                    if !name.is_empty() && !name.contains(&b' ') {
                        jar.cookies.push(Cookie {
                            domain: Vec::new(),
                            include_subdomains: true,
                            path: b"/".to_vec(),
                            secure: false,
                            expires: 0,
                            name: name.to_vec(),
                            value: value.to_vec(),
                        });
                        continue;
                    }
                }
                jar.trailing.push(line.to_vec());
                continue;
            }
            let expires = std::str::from_utf8(fields[4]).ok().and_then(|text| text.parse::<u64>().ok()).unwrap_or(0);
            jar.cookies.push(Cookie {
                domain: fields[0].to_vec(),
                include_subdomains: fields[1] == b"TRUE",
                path: fields[2].to_vec(),
                secure: fields[3] == b"TRUE",
                expires,
                name: fields[5].to_vec(),
                value: fields[6..].join(&b'\t'),
            });
        }
        Ok(jar)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let mut out = Vec::new();
        out.extend_from_slice(b"# Netscape HTTP Cookie File\n");
        for cookie in &self.cookies {
            out.extend_from_slice(&cookie.domain);
            out.push(b'\t');
            out.extend_from_slice(if cookie.include_subdomains { b"TRUE" } else { b"FALSE" });
            out.push(b'\t');
            out.extend_from_slice(&cookie.path);
            out.push(b'\t');
            out.extend_from_slice(if cookie.secure { b"TRUE" } else { b"FALSE" });
            out.push(b'\t');
            out.extend_from_slice(cookie.expires.to_string().as_bytes());
            out.push(b'\t');
            out.extend_from_slice(&cookie.name);
            out.push(b'\t');
            out.extend_from_slice(&cookie.value);
            out.push(b'\n');
        }
        for line in &self.trailing {
            out.extend_from_slice(line);
            out.push(b'\n');
        }
        let mut temp = path.as_os_str().to_os_string();
        temp.push(".temp");
        let temp = std::path::PathBuf::from(temp);
        std::fs::write(&temp, &out)
            .map_err(|error| crate::Error::io("unable to write", &temp, &error))?;
        std::fs::rename(&temp, path)
            .map_err(|error| crate::Error::io("unable to write", path, &error))?;
        Ok(())
    }

    fn host_matches(cookie: &Cookie, host: &[u8]) -> bool {
        if cookie.domain.is_empty() {
            return true;
        }
        let domain = cookie.domain.strip_prefix(b".").unwrap_or(&cookie.domain);
        if host.eq_ignore_ascii_case(domain) {
            return true;
        }
        cookie.include_subdomains
            && host.len() > domain.len()
            && host[host.len() - domain.len()..].eq_ignore_ascii_case(domain)
            && host[host.len() - domain.len() - 1] == b'.'
    }

    fn path_matches(cookie_path: &[u8], request_path: &[u8]) -> bool {
        if cookie_path.is_empty() {
            return true;
        }
        if request_path == cookie_path {
            return true;
        }
        if request_path.len() > cookie_path.len()
            && request_path.starts_with(cookie_path)
            && (cookie_path.ends_with(b"/") || request_path[cookie_path.len()] == b'/')
        {
            return true;
        }
        false
    }

    pub fn header(&self, url: &HttpUrl) -> Option<Vec<u8>> {
        let path = url.path.split(|&byte| byte == b'?').next().unwrap_or(&url.path);
        let mut parts: Vec<Vec<u8>> = Vec::new();
        for cookie in &self.cookies {
            if cookie.secure && !url.is_tls() {
                continue;
            }
            if !Self::host_matches(cookie, &url.host) || !Self::path_matches(&cookie.path, path) {
                continue;
            }
            if cookie.expires != 0 && cookie.expires < crate::credential::now() {
                continue;
            }
            let mut pair = cookie.name.clone();
            pair.push(b'=');
            pair.extend_from_slice(&cookie.value);
            parts.push(pair);
        }
        if parts.is_empty() {
            return None;
        }
        Some(parts.join(&b"; "[..]))
    }

    pub fn add_from_response(&mut self, url: &HttpUrl, block: &[u8]) {
        let path = url.path.split(|&byte| byte == b'?').next().unwrap_or(&url.path);
        let default_path = match path.iter().rposition(|&byte| byte == b'/') {
            Some(0) | None => b"/".to_vec(),
            Some(at) => path[..at].to_vec(),
        };
        for raw in block.split(|&byte| byte == b'\n') {
            let line = raw.strip_suffix(b"\r").unwrap_or(raw);
            let Some(colon) = line.iter().position(|&byte| byte == b':') else { continue };
            if !line[..colon].eq_ignore_ascii_case(b"set-cookie") {
                continue;
            }
            let value = &line[colon + 1..];
            let value = value.strip_prefix(b" ").unwrap_or(value);
            let mut parts = value.split(|&byte| byte == b';');
            let Some(pair) = parts.next() else { continue };
            let Some(eq) = pair.iter().position(|&byte| byte == b'=') else { continue };
            let name = pair[..eq].to_vec();
            let value = pair[eq + 1..].to_vec();
            let mut cookie = Cookie {
                domain: url.host.clone(),
                include_subdomains: false,
                path: default_path.clone(),
                secure: false,
                expires: 0,
                name,
                value,
            };
            for attribute in parts {
                let attribute = attribute.strip_prefix(b" ").unwrap_or(attribute);
                if attribute.len() >= 5 && attribute[..5].eq_ignore_ascii_case(b"path=") {
                    cookie.path = attribute[5..].to_vec();
                } else if attribute.len() >= 7 && attribute[..7].eq_ignore_ascii_case(b"domain=") {
                    let domain = attribute[7..].to_vec();
                    if let Some(stripped) = domain.strip_prefix(b".") {
                        cookie.domain = stripped.to_vec();
                        cookie.include_subdomains = true;
                    } else {
                        cookie.domain = domain;
                    }
                } else if attribute.eq_ignore_ascii_case(b"secure") {
                    cookie.secure = true;
                } else if attribute.len() >= 9 && attribute[..9].eq_ignore_ascii_case(b"max-age=") {
                    if let Ok(seconds) = std::str::from_utf8(&attribute[9..]).unwrap_or("").parse::<i64>() {
                        if seconds <= 0 {
                            cookie.expires = 1;
                        } else {
                            cookie.expires = crate::credential::now().saturating_add(seconds as u64);
                        }
                    }
                }
            }
            self.cookies.retain(|existing| {
                !(existing.name == cookie.name
                    && existing.domain == cookie.domain
                    && existing.path == cookie.path)
            });
            if cookie.expires != 1 {
                self.cookies.push(cookie);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::url;

    #[test]
    fn default_path_and_matching_follow_the_request() {
        let url = url::parse(b"http://127.0.0.1:8080/smart_cookies/repo.git/info/refs").unwrap();
        let mut jar = Jar::default();
        jar.add_from_response(&url, b"Set-Cookie: name=value\r\n");
        assert_eq!(jar.cookies[0].path, b"/smart_cookies/repo.git/info");
        assert_eq!(jar.header(&url).unwrap(), b"name=value");
        let other = url::parse(b"http://127.0.0.1:8080/other/refs").unwrap();
        assert!(jar.header(&other).is_none());
    }
}
