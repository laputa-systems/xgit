//! The small HTTP client `git archive --remote=http...` needs: a POST of the argument packet
//! stream, Basic authentication through the credential machinery, and the response body.

use std::io::{self, BufRead as _, BufReader, Read, Write as _};
use std::net::TcpStream;

use crate::config::Config;
use crate::credential::{self, Credential};
use crate::environment::Environment;
use crate::error::errno_text;
use crate::odb::Notices;
use crate::{Error, Result};

struct Target {
    authority: Vec<u8>,
    connect: String,
    service_path: Vec<u8>,
}

pub struct HttpBody {
    reader: BufReader<TcpStream>,
    state: BodyState,
}

enum BodyState {
    Length(u64),
    Eof,
    Chunked { remaining: u64, need_crlf: bool, done: bool },
}

fn parse_url(url: &[u8]) -> Result<Target> {
    let Some(rest) = url.strip_prefix(b"http://") else {
        return Err(Error::unsupported("https transport"));
    };
    let slash = rest.iter().position(|&byte| byte == b'/').unwrap_or(rest.len());
    let authority_full = &rest[..slash];
    let authority = match authority_full.iter().rposition(|&byte| byte == b'@') {
        Some(at) => &authority_full[at + 1..],
        None => authority_full,
    };
    let mut path = if slash < rest.len() { rest[slash..].to_vec() } else { b"/".to_vec() };
    if path.last() != Some(&b'/') {
        path.push(b'/');
    }
    path.extend_from_slice(b"git-upload-archive");
    let host = String::from_utf8(authority.to_vec()).map_err(|_| Error::fatal("invalid host name"))?;
    let connect = if authority.contains(&b':') {
        host
    } else {
        format!("{host}:80")
    };
    Ok(Target { authority: authority.to_vec(), connect, service_path: path })
}

fn access_error(url: &[u8], error: &io::Error) -> Error {
    let mut text = b"unable to access '".to_vec();
    text.extend_from_slice(url);
    text.extend_from_slice(b"': ");
    text.extend_from_slice(errno_text(error).as_bytes());
    Error::fatal(text)
}

struct Response {
    reader: BufReader<TcpStream>,
    status: u16,
    headers: Vec<(Vec<u8>, Vec<u8>)>,
}

fn trim_line(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

fn request(
    environment: &Environment,
    config: &Config,
    url: &[u8],
    target: &Target,
    body: &[u8],
    authorization: Option<&[u8]>,
) -> Result<Response> {
    let _ = (environment, config);
    let mut stream = TcpStream::connect(&target.connect).map_err(|error| access_error(url, &error))?;
    let mut message = Vec::new();
    message.extend_from_slice(b"POST ");
    message.extend_from_slice(&target.service_path);
    message.extend_from_slice(b" HTTP/1.1\r\nHost: ");
    message.extend_from_slice(&target.authority);
    message.extend_from_slice(b"\r\nUser-Agent: git/2.98.0\r\n");
    message.extend_from_slice(b"Accept: application/x-git-upload-archive-result\r\n");
    message.extend_from_slice(b"Content-Type: application/x-git-upload-archive-request\r\n");
    message.extend_from_slice(b"Git-Protocol: version=2\r\n");
    if let Some(authorization) = authorization {
        message.extend_from_slice(b"Authorization: ");
        message.extend_from_slice(authorization);
        message.extend_from_slice(b"\r\n");
    }
    message.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
    message.extend_from_slice(b"Connection: close\r\n\r\n");
    message.extend_from_slice(body);
    stream.write_all(&message).map_err(|error| access_error(url, &error))?;
    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    reader.read_until(b'\n', &mut line).map_err(|error| access_error(url, &error))?;
    let status_line = trim_line(&line);
    let mut parts = status_line.split(|&byte| byte == b' ');
    let _protocol = parts.next();
    let status = parts
        .next()
        .and_then(|code| std::str::from_utf8(code).ok())
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| {
            let mut text = b"unable to access '".to_vec();
            text.extend_from_slice(url);
            text.extend_from_slice(b"': invalid server response");
            Error::fatal(text)
        })?;
    let mut headers = Vec::new();
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line).map_err(|error| access_error(url, &error))?;
        if read == 0 {
            break;
        }
        let text = trim_line(&line);
        if text.is_empty() {
            break;
        }
        if let Some(colon) = text.iter().position(|&byte| byte == b':') {
            let name = text[..colon].iter().map(|byte| byte.to_ascii_lowercase()).collect();
            let value = text[colon + 1..].iter().copied().skip_while(|byte| *byte == b' ' || *byte == b'\t').collect();
            headers.push((name, value));
        }
    }
    Ok(Response { reader, status, headers })
}

fn header<'a>(headers: &'a [(Vec<u8>, Vec<u8>)], name: &[u8]) -> Option<&'a [u8]> {
    headers.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_slice())
}

fn base64(input: &[u8]) -> Vec<u8> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let first = u32::from(chunk[0]);
        let second = chunk.get(1).copied().map(u32::from).unwrap_or(0);
        let third = chunk.get(2).copied().map(u32::from).unwrap_or(0);
        let value = (first << 16) | (second << 8) | third;
        out.push(TABLE[((value >> 18) & 63) as usize]);
        out.push(TABLE[((value >> 12) & 63) as usize]);
        out.push(if chunk.len() > 1 { TABLE[((value >> 6) & 63) as usize] } else { b'=' });
        out.push(if chunk.len() > 2 { TABLE[(value & 63) as usize] } else { b'=' });
    }
    out
}

fn credential_header(
    environment: &Environment,
    config: &Config,
    url: &[u8],
    headers: &[(Vec<u8>, Vec<u8>)],
) -> Result<Vec<u8>> {
    let notices = Notices::default();
    let mut credential = Credential::new();
    let _ = credential::from_url(&mut credential, url, &notices);
    for (name, value) in headers {
        if name == b"www-authenticate" {
            credential.wwwauth_headers.push(value.clone());
        }
    }
    credential::fill(&mut credential, environment, config, &notices, false)?;
    let mut raw = credential.username.unwrap_or_default();
    raw.push(b':');
    raw.extend_from_slice(&credential.password.unwrap_or_default());
    let mut header = b"Basic ".to_vec();
    header.extend_from_slice(&base64(&raw));
    Ok(header)
}

pub fn post(
    environment: &Environment,
    config: &Config,
    url: &[u8],
    body: &[u8],
) -> Result<HttpBody> {
    let target = parse_url(url)?;
    let first = request(environment, config, url, &target, body, None)?;
    let response = if first.status == 401 {
        drop(first.reader);
        let authorization = credential_header(environment, config, url, &first.headers)?;
        request(environment, config, url, &target, body, Some(&authorization))?
    } else {
        first
    };
    if response.status != 200 {
        let mut text = b"unable to access '".to_vec();
        text.extend_from_slice(url);
        text.extend_from_slice(format!("': The requested URL returned error: {}", response.status).as_bytes());
        return Err(Error::fatal(text));
    }
    let state = if header(&response.headers, b"transfer-encoding")
        .is_some_and(|value| value.to_ascii_lowercase().windows(7).any(|window| window == b"chunked"))
    {
        BodyState::Chunked { remaining: 0, need_crlf: false, done: false }
    } else if let Some(length) = header(&response.headers, b"content-length")
        .and_then(|value| std::str::from_utf8(value).ok())
        .and_then(|text| text.trim().parse::<u64>().ok())
    {
        BodyState::Length(length)
    } else {
        BodyState::Eof
    };
    Ok(HttpBody { reader: response.reader, state })
}

fn parse_chunk_size(line: &[u8]) -> io::Result<u64> {
    let text = trim_line(line);
    let digits = text.split(|&byte| byte == b';').next().unwrap_or(text);
    let digits = digits.iter().skip_while(|byte| **byte == b' ').copied().collect::<Vec<_>>();
    std::str::from_utf8(&digits)
        .ok()
        .and_then(|text| u64::from_str_radix(text.trim(), 16).ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid chunk size"))
}

impl Read for HttpBody {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let HttpBody { reader, state } = self;
        match state {
            BodyState::Length(remaining) => {
                if *remaining == 0 {
                    return Ok(0);
                }
                let max = usize::try_from(*remaining).unwrap_or(usize::MAX).min(buffer.len());
                let read = reader.read(&mut buffer[..max])?;
                *remaining -= read as u64;
                Ok(read)
            }
            BodyState::Eof => reader.read(buffer),
            BodyState::Chunked { remaining, need_crlf, done } => {
                if *done {
                    return Ok(0);
                }
                if *remaining == 0 {
                    if *need_crlf {
                        let mut crlf = [0u8; 2];
                        reader.read_exact(&mut crlf)?;
                        *need_crlf = false;
                    }
                    let mut line = Vec::new();
                    let read = reader.read_until(b'\n', &mut line)?;
                    if read == 0 {
                        return Ok(0);
                    }
                    let size = parse_chunk_size(&line)?;
                    if size == 0 {
                        loop {
                            let mut trailer = Vec::new();
                            let read = reader.read_until(b'\n', &mut trailer)?;
                            if read == 0 || trim_line(&trailer).is_empty() {
                                break;
                            }
                        }
                        *done = true;
                        return Ok(0);
                    }
                    *remaining = size;
                    *need_crlf = true;
                }
                let max = usize::try_from(*remaining).unwrap_or(usize::MAX).min(buffer.len());
                let read = reader.read(&mut buffer[..max])?;
                if read == 0 {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated chunked body"));
                }
                *remaining -= read as u64;
                Ok(read)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc_4648_vectors() {
        assert_eq!(base64(b""), b"");
        assert_eq!(base64(b"f"), b"Zg==");
        assert_eq!(base64(b"fo"), b"Zm8=");
        assert_eq!(base64(b"foo"), b"Zm9v");
        assert_eq!(base64(b"user:pass"), b"dXNlcjpwYXNz");
    }

    #[test]
    fn chunk_sizes_accept_hex_and_extensions() {
        assert_eq!(parse_chunk_size(b"1a\r\n").unwrap(), 26);
        assert_eq!(parse_chunk_size(b"1A;name=value\r\n").unwrap(), 26);
        assert!(parse_chunk_size(b"zz\r\n").is_err());
    }
}
