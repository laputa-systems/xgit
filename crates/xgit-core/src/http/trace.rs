//! `GIT_TRACE_CURL` and `GIT_CURL_VERBOSE` output in libcurl's wire format, with its
//! redaction rules. Ported from upstream `http.c` (`curl_trace`, `curl_dump_header`,
//! `curl_dump_data`, `redact_sensitive_header`).

use std::fs::OpenOptions;
use std::io::{self, Write};

use crate::config::parse_bool;
use crate::environment::Environment;

enum Target {
    Stderr,
    File(std::fs::File),
}

pub struct Trace {
    target: Option<Target>,
    data: bool,
    redact: bool,
}

fn target_value(environment: &Environment, name: &str) -> Option<Vec<u8>> {
    environment.get(name).map(|value| value.as_encoded_bytes().to_vec())
}

fn is_disabled(value: &[u8]) -> bool {
    value.is_empty() || value == b"0" || value.eq_ignore_ascii_case(b"false")
}

impl Trace {
    pub fn new(environment: &Environment) -> Self {
        let trace_var = target_value(environment, "GIT_TRACE_CURL");
        let verbose_set = environment.get("GIT_CURL_VERBOSE").is_some();
        let trace_enabled = trace_var.as_deref().is_some_and(|value| !is_disabled(value));
        let mut target = None;
        if trace_enabled {
            let value = trace_var.unwrap_or_default();
            target = if matches!(value.as_slice(), b"1" | b"2" | b"true") {
                Some(Target::Stderr)
            } else {
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(String::from_utf8_lossy(&value).as_ref())
                    .ok()
                    .map(Target::File)
            };
        } else if verbose_set {
            target = Some(Target::Stderr);
        }
        let data = if verbose_set {
            false
        } else {
            !target_value(environment, "GIT_TRACE_CURL_NO_DATA")
                .as_deref()
                .and_then(parse_bool)
                .unwrap_or(false)
        };
        let redact = target_value(environment, "GIT_TRACE_REDACT")
            .as_deref()
            .and_then(parse_bool)
            .unwrap_or(true);
        Self { target, data, redact }
    }

    pub fn enabled(&self) -> bool {
        self.target.is_some()
    }

    pub fn write(&mut self, bytes: &[u8]) {
        match &mut self.target {
            Some(Target::Stderr) => {
                let _ = io::stderr().lock().write_all(bytes);
            }
            Some(Target::File(file)) => {
                let _ = file.write_all(bytes);
            }
            None => {}
        }
    }


    fn header_text(&self, line: &[u8]) -> Vec<u8> {
        if self.redact {
            redact_header(line)
        } else {
            line.to_vec()
        }
    }

    pub fn send_headers(&mut self, block: &[u8]) {
        if !self.enabled() {
            return;
        }
        self.dump_headers(b"=> Send header", block, true);
    }

    pub fn recv_headers(&mut self, block: &[u8]) {
        if !self.enabled() {
            return;
        }
        self.dump_headers(b"<= Recv header", block, true);
    }

    fn dump_headers(&mut self, prefix: &[u8], block: &[u8], redact: bool) {
        let mut out = prefix.to_vec();
        out.extend_from_slice(format!(", {:10} bytes (0x{:08x})\n", block.len(), block.len()).as_bytes());
        self.write(&out);
        for raw in block.split(|&byte| byte == b'\n') {
            let line = raw.strip_suffix(b"\r").unwrap_or(raw);
            if line.is_empty() {
                continue;
            }
            let mut out = prefix.to_vec();
            out.extend_from_slice(b": ");
            let text = if redact && self.redact {
                self.header_text(line)
            } else {
                line.to_vec()
            };
            out.extend_from_slice(&text);
            out.push(b'\n');
            self.write(&out);
        }
    }

    pub fn send_data(&mut self, data: &[u8]) {
        if self.enabled() && self.data {
            self.dump_data(b"=> Send data", data);
        }
    }

    pub fn recv_data(&mut self, data: &[u8]) {
        if self.enabled() && self.data {
            self.dump_data(b"<= Recv data", data);
        }
    }

    fn dump_data(&mut self, prefix: &[u8], data: &[u8]) {
        let mut out = prefix.to_vec();
        out.extend_from_slice(format!(", {:10} bytes (0x{:08x})\n", data.len(), data.len()).as_bytes());
        self.write(&out);
        for chunk in data.chunks(60) {
            let mut line = prefix.to_vec();
            line.extend_from_slice(b": ");
            for &byte in chunk {
                line.push(if (0x20..0x80).contains(&byte) { byte } else { b'.' });
            }
            line.push(b'\n');
            self.write(&line);
        }
    }
}

fn starts_iprefix<'a>(haystack: &'a [u8], needle: &[u8]) -> Option<&'a [u8]> {
    if haystack.len() >= needle.len() && haystack[..needle.len()].eq_ignore_ascii_case(needle) {
        Some(&haystack[needle.len()..])
    } else {
        None
    }
}

fn redact_header(line: &[u8]) -> Vec<u8> {
    if let Some(rest) = starts_iprefix(line, b"Authorization:")
        .or_else(|| starts_iprefix(line, b"Proxy-Authorization:"))
    {
        let scheme_end = rest.iter().position(|byte| !byte.is_ascii_whitespace()).unwrap_or(rest.len());
        let after_scheme = &rest[scheme_end..];
        let token_len = after_scheme
            .iter()
            .position(|byte| byte.is_ascii_whitespace())
            .unwrap_or(after_scheme.len());
        let prefix_len = line.len() - rest.len() + scheme_end + token_len;
        let mut out = line[..prefix_len].to_vec();
        out.extend_from_slice(b" <redacted>");
        return out;
    }
    if let Some(rest) = starts_iprefix(line, b"Cookie:")
        .or_else(|| starts_iprefix(line, b"Set-Cookie:"))
    {
        let space = rest.iter().take_while(|byte| byte.is_ascii_whitespace()).count();
        let prefix_len = line.len() - rest.len() + space;
        let mut out = line[..prefix_len].to_vec();
        let cookies = &rest[space..];
        let mut first = true;
        for cookie in cookies.split(|&byte| byte == b';') {
            if !first {
                out.push(b';');
            }
            let cookie = cookie.strip_prefix(b" ").unwrap_or(cookie);
            if first {
                first = false;
            } else {
                out.push(b' ');
            }
            if let Some(eq) = cookie.iter().position(|&byte| byte == b'=') {
                out.extend_from_slice(&cookie[..eq]);
                out.extend_from_slice(b"=<redacted>");
            } else {
                out.extend_from_slice(cookie);
            }
        }
        return out;
    }
    line.to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hides_authorization_and_cookie_values() {
        assert_eq!(redact_header(b"Authorization: Basic abc=="), b"Authorization: Basic <redacted>");
        assert_eq!(redact_header(b"Proxy-Authorization: Basic abc"), b"Proxy-Authorization: Basic <redacted>");
        assert_eq!(redact_header(b"Cookie: Foo=1; Bar="), b"Cookie: Foo=<redacted>; Bar=<redacted>");
        assert_eq!(redact_header(b"Set-Cookie: Foo=1; Path=/"), b"Set-Cookie: Foo=<redacted>; Path=<redacted>");
        assert_eq!(redact_header(b"Content-Type: a/b"), b"Content-Type: a/b");
    }
}
