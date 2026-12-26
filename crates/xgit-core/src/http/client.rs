//! An HTTP/1.1 client for smart HTTP, over TCP or Rustls, with Git's authentication,
//! redirect, cookie and retry rules. Ported from upstream `http.c` and `remote-curl.c`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

use crate::config::Config;
use crate::credential::{self, Credential};
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::http::config::{Follow, ProactiveAuth, Settings};
use crate::http::cookies::Jar;
use crate::http::tls;
use crate::http::trace::Trace;
use crate::http::url::{self, HttpUrl};
use crate::odb::Notices;
use crate::trace2::{self, RepositoryId};
use crate::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Head,
}

impl Method {
    fn name(self) -> &'static [u8] {
        match self {
            Self::Get => b"GET",
            Self::Post => b"POST",
            Self::Head => b"HEAD",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    All,
    Ipv4,
    Ipv6,
}

#[derive(Clone, Debug)]
pub enum ProxyScheme {
    Http,
    Https,
    Socks4,
    Socks4a,
    Socks5,
    Socks5h,
}

#[derive(Clone, Debug)]
pub struct Proxy {
    pub scheme: ProxyScheme,
    pub host: Vec<u8>,
    pub port: u16,
}

pub struct Response {
    pub status: u16,
    pub headers: Vec<(Vec<u8>, Vec<u8>)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn header_values(&self, name: &[u8]) -> Vec<&[u8]> {
        self.headers
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_slice())
            .collect()
    }

    pub fn header(&self, name: &[u8]) -> Option<&[u8]> {
        self.header_values(name).into_iter().next()
    }
}

pub struct Request<'a> {
    pub method: Method,
    pub url: HttpUrl,
    pub headers: Vec<Vec<u8>>,
    pub body: &'a [u8],
    pub initial: bool,
    pub update_base: bool,
    pub all_capabilities: bool,
    pub probe: bool,
    pub service: Option<Vec<u8>>,
    pub verbosity: i32,
}

pub trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

pub struct Client {
    pub environment: Environment,
    pub config: Config,
    pub settings: Settings,
    pub base_url: HttpUrl,
    pub auth: Credential,
    pub proxy_auth: Credential,
    pub proxy: Option<Proxy>,
    pub cookies: Jar,
    pub trace: Trace,
    pub repo_id: Option<RepositoryId>,
    pub accept_language: Option<Vec<u8>>,
    pub user_agent: Vec<u8>,
    pub family: Family,
    pub notices: Notices,
    pub cookie_save: bool,
    pub cookie_path: Option<std::path::PathBuf>,
    pub redirected: bool,
}

impl Client {
    pub fn new(
        environment: &Environment,
        config: &Config,
        base_url: HttpUrl,
        repo_id: Option<RepositoryId>,
    ) -> Result<Self> {
        let settings = Settings::load(environment, config, &base_url.absolute())?;
        let notices = Notices::default();
        let mut auth = Credential::new();
        credential::from_url(&mut auth, &base_url.credential_url(), &notices)
            .map_err(|error| {
                let _ = notices.write_to(&mut std::io::stderr().lock());
                error
            })?;
        let _ = notices.write_to(&mut std::io::stderr().lock());
        let trace = Trace::new(environment);
        let mut client = Self {
            environment: environment.clone(),
            config: config.clone(),
            settings,
            base_url,
            auth,
            proxy_auth: Credential::new(),
            proxy: None,
            cookies: Jar::default(),
            trace,
            repo_id,
            accept_language: accept_language(environment),
            user_agent: Vec::new(),
            family: Family::All,
            notices: Notices::default(),
            cookie_save: false,
            cookie_path: None,
            redirected: false,
        };
        client.user_agent = client
            .settings
            .user_agent
            .clone()
            .unwrap_or_else(|| format!("git/{}", crate::COMPATIBLE_WITH).into_bytes());
        client.init_proxy()?;
        client.init_cookies()?;
        Ok(client)
    }

    pub fn flush_notices(&mut self) {
        let _ = self.notices.write_to(&mut std::io::stderr().lock());
    }

    pub fn is_large_request(&self, len: usize) -> bool {
        len + 65520 > self.settings.post_buffer
    }

    fn init_cookies(&mut self) -> Result<()> {
        let Some(path) = self.settings.cookie_file.clone() else { return Ok(()) };
        if path.as_os_str() == "-" {
            let _ = std::io::stderr().write_all(b"warning: refusing to read cookies from http.cookiefile '-'\n");
            self.settings.cookie_file = None;
            return Ok(());
        }
        self.cookies = Jar::load(&path)?;
        if self.settings.save_cookies {
            if path.as_os_str().is_empty() {
                let _ = std::io::stderr().write_all(b"warning: ignoring http.savecookies for empty http.cookiefile\n");
            } else {
                self.cookie_save = true;
                self.cookie_path = Some(path);
            }
        }
        Ok(())
    }

    fn init_proxy(&mut self) -> Result<()> {
        self.settings.resolve_proxy(&self.environment, self.base_url.is_tls());
        let Some(raw) = self.settings.proxy.clone() else { return Ok(()) };
        if raw.is_empty() {
            return Ok(());
        }
        if let Some(host) = &self.settings.no_proxy
            && no_proxy_matches(host, &self.base_url.host)
        {
            return Ok(());
        }
        let full = if raw.windows(3).any(|window| window == b"://") {
            raw.clone()
        } else {
            let mut value = b"http://".to_vec();
            value.extend_from_slice(&raw);
            value
        };
        let notices = Notices::default();
        if !credential::from_url_gently(&mut self.proxy_auth, &full, false, &notices) {
            let _ = notices.write_to(&mut std::io::stderr().lock());
            return Err(Error::fatal(message([&"Invalid proxy URL '" as _, &raw as _, &"'" as _])));
        }
        let protocol = self.proxy_auth.protocol.clone().unwrap_or_else(|| b"http".to_vec());
        let scheme = match protocol.as_slice() {
            b"http" => ProxyScheme::Http,
            b"https" => ProxyScheme::Https,
            b"socks4" => ProxyScheme::Socks4,
            b"socks4a" => ProxyScheme::Socks4a,
            b"socks5" => ProxyScheme::Socks5,
            b"socks5h" => ProxyScheme::Socks5h,
            other => {
                return Err(Error::fatal(message([
                    &"Invalid proxy URL '" as _,
                    &raw as _,
                    &"': unsupported proxy scheme '" as _,
                    &other as _,
                    &"'" as _,
                ])));
            }
        };
        let host = self.proxy_auth.host.clone().unwrap_or_default();
        let (host, port) = split_host_port(&host, default_proxy_port(&scheme));
        if self.proxy_auth.path.is_some() {
            let socks = matches!(scheme, ProxyScheme::Socks4 | ProxyScheme::Socks4a | ProxyScheme::Socks5 | ProxyScheme::Socks5h);
            if !socks {
                return Err(Error::fatal(message([
                    &"Invalid proxy URL '" as _,
                    &raw as _,
                    &"': only SOCKS proxies support paths" as _,
                ])));
            }
            if !host.eq_ignore_ascii_case(b"localhost") {
                return Err(Error::fatal(message([
                    &"Invalid proxy URL '" as _,
                    &raw as _,
                    &"': host must be localhost if a path is present" as _,
                ])));
            }
        }
        if host.is_empty() {
            return Err(Error::fatal(message([&"Invalid proxy URL '" as _, &raw as _, &"'" as _])));
        }
        if self.proxy_auth.username.is_some()
            && self.proxy_auth.password.is_none()
            && self.proxy_auth.credential.is_none()
        {
            credential::fill(&mut self.proxy_auth, &self.environment, &self.config, &self.notices, false)?;
            self.flush_notices();
        }
        self.proxy = Some(Proxy { scheme, host, port });
        Ok(())
    }

    pub fn save_cookies(&mut self) {
        if self.cookie_save
            && let Some(path) = &self.cookie_path
        {
            let _ = self.cookies.save(path);
        }
    }
}

fn default_proxy_port(scheme: &ProxyScheme) -> u16 {
    match scheme {
        ProxyScheme::Http | ProxyScheme::Https => 80,
        _ => 1080,
    }
}

fn split_host_port(host: &[u8], default: u16) -> (Vec<u8>, u16) {
    if let Some(colon) = host.iter().rposition(|&byte| byte == b':')
        && !host.starts_with(b"[")
        && let Ok(port) = std::str::from_utf8(&host[colon + 1..]).unwrap_or("").parse::<u16>()
    {
        return (host[..colon].to_vec(), port);
    }
    (host.to_vec(), default)
}

fn no_proxy_matches(no_proxy: &[u8], host: &[u8]) -> bool {
    let host = if host.starts_with(b"[") {
        host
    } else {
        host
    };
    for entry in no_proxy.split(|&byte| byte == b',' || byte == b' ' || byte == b'\t') {
        let entry = entry.strip_prefix(b".").unwrap_or(entry);
        if entry.is_empty() {
            continue;
        }
        if entry == b"*" {
            return true;
        }
        let entry = match entry.iter().rposition(|&byte| byte == b':') {
            Some(colon) if !entry.starts_with(b"[") => &entry[..colon],
            _ => entry,
        };
        if host.eq_ignore_ascii_case(entry) {
            return true;
        }
        if host.len() > entry.len()
            && host[host.len() - entry.len()..].eq_ignore_ascii_case(entry)
            && host[host.len() - entry.len() - 1] == b'.'
        {
            return true;
        }
    }
    false
}

pub fn accept_language(environment: &Environment) -> Option<Vec<u8>> {
    let value = environment.get("LANGUAGE")?;
    let text = value.as_encoded_bytes();
    if text.is_empty() {
        return None;
    }
    let mut tags: Vec<Vec<u8>> = Vec::new();
    let mut at = 0usize;
    while at < text.len() && tags.len() < 999 {
        let mut tag = Vec::new();
        while at < text.len() {
            let byte = text[at];
            if byte.is_ascii_alphanumeric() || byte == b'_' {
                tag.push(if byte == b'_' { b'-' } else { byte });
                at += 1;
            } else {
                break;
            }
        }
        while at < text.len() && text[at] != b':' {
            at += 1;
        }
        if !tag.is_empty() {
            tags.push(tag);
        }
        if at >= text.len() {
            break;
        }
        at += 1;
    }
    if tags.is_empty() {
        return None;
    }
    tags.push(b"*".to_vec());
    let num_langs = tags.len();
    let mut max_q = 1usize;
    let mut decimal_places = 0usize;
    while max_q < num_langs && decimal_places <= 3 {
        decimal_places += 1;
        max_q *= 10;
    }
    let mut out = b"Accept-Language: ".to_vec();
    let mut last_len = 0usize;
    for (index, tag) in tags.iter().enumerate() {
        if index > 0 {
            out.extend_from_slice(b", ");
        }
        out.extend_from_slice(tag);
        if index > 0 {
            let q = max_q - index;
            out.extend_from_slice(format!(";q=0.{:0width$}", q, width = decimal_places).as_bytes());
            if decimal_places == 0 {
                out.extend_from_slice(b";q=0");
            }
        }
        if out.len() > 4000 {
            out.truncate(last_len);
            break;
        }
        last_len = out.len();
    }
    Some(out)
}

fn header_name(line: &[u8]) -> &[u8] {
    match line.iter().position(|&byte| byte == b':') {
        Some(colon) => &line[..colon],
        None => line,
    }
}


impl Client {
    fn resolve_addresses(&self, host: &[u8], port: u16) -> Result<Vec<SocketAddr>> {
        let host_text = String::from_utf8_lossy(host).into_owned();
        for entry in &self.settings.curlopt_resolve {
            let text = String::from_utf8_lossy(entry).into_owned();
            let mut parts = text.splitn(3, ':');
            let (Some(entry_host), Some(entry_port), Some(addresses)) = (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            if !entry_host.eq_ignore_ascii_case(&host_text) || entry_port.parse::<u16>().ok() != Some(port) {
                continue;
            }
            let mut out = Vec::new();
            for address in addresses.split(',') {
                if let Ok(addr) = address.trim().parse::<std::net::IpAddr>() {
                    out.push(SocketAddr::new(addr, port));
                }
            }
            if !out.is_empty() {
                return Ok(self.filter_family(out));
            }
        }
        let mut out = Vec::new();
        if let Ok(address) = host_text.parse::<std::net::IpAddr>() {
            out.push(SocketAddr::new(address, port));
        } else {
            match (host_text.as_str(), port).to_socket_addrs() {
                Ok(iter) => out.extend(iter),
                Err(error) => {
                    return Err(Error::fatal(message([
                        &"Could not resolve host: " as _,
                        &host as _,
                        &format!(" ({})", errno_text(&error)) as _,
                    ])));
                }
            }
        }
        Ok(self.filter_family(out))
    }

    fn filter_family(&self, addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
        match self.family {
            Family::All => addrs,
            Family::Ipv4 => addrs.into_iter().filter(SocketAddr::is_ipv4).collect(),
            Family::Ipv6 => addrs.into_iter().filter(SocketAddr::is_ipv6).collect(),
        }
    }

    fn tcp_connect(&self, host: &[u8], port: u16) -> Result<TcpStream> {
        let addrs = self.resolve_addresses(host, port)?;
        let mut last = None;
        for addr in addrs {
            match TcpStream::connect(addr) {
                Ok(stream) => return Ok(stream),
                Err(error) => last = Some(error),
            }
        }
        let detail = last.map(|error| errno_text(&error)).unwrap_or_else(|| "no addresses".to_owned());
        Err(Error::fatal(message([
            &"Failed to connect to " as _,
            &host as _,
            &format!(" port {port}: ") as _,
            &detail as _,
        ])))
    }

    fn tls_stream(&self, host: &[u8], stream: TcpStream) -> Result<Box<dyn Stream>> {
        let config = tls::client_config(&self.settings)?;
        let name_text = String::from_utf8_lossy(host).into_owned();
        let server_name = rustls::pki_types::ServerName::try_from(name_text)
            .map_err(|_| Error::fatal(message([&"invalid host name for TLS: " as _, &host as _])))?;
        let connection = rustls::ClientConnection::new(config, server_name)
            .map_err(|error| Error::fatal(format!("TLS handshake failed: {error}")))?;
        Ok(Box::new(rustls::StreamOwned::new(connection, stream)))
    }

    fn connect_proxy(&self, proxy: &Proxy) -> Result<TcpStream> {
        match proxy.scheme {
            ProxyScheme::Http => self.tcp_connect(&proxy.host, proxy.port),
            ProxyScheme::Https => Err(Error::unsupported("TLS to an https proxy")),
            ProxyScheme::Socks4 | ProxyScheme::Socks4a | ProxyScheme::Socks5 | ProxyScheme::Socks5h => {
                Err(Error::unsupported("the SOCKS proxy protocol"))
            }
        }
    }

    fn open_stream(&mut self, url: &HttpUrl, proxy_header: Option<&[u8]>) -> Result<(Box<dyn Stream>, bool)> {
        if let Some(proxy) = self.proxy.clone() {
            let mut stream = self.connect_proxy(&proxy)?;
            match proxy.scheme {
                ProxyScheme::Http => {
                    if url.is_tls() {
                        let authority = url.authority();
                        let mut request = b"CONNECT ".to_vec();
                        request.extend_from_slice(&authority);
                        request.extend_from_slice(b" HTTP/1.1\r\nHost: ");
                        request.extend_from_slice(&authority);
                        request.extend_from_slice(b"\r\n");
                        if let Some(value) = proxy_header {
                            request.extend_from_slice(b"Proxy-Authorization: ");
                            request.extend_from_slice(value);
                            request.extend_from_slice(b"\r\n");
                        }
                        request.extend_from_slice(b"\r\n");
                        stream
                            .write_all(&request)
                            .map_err(|error| Error::fatal(format!("proxy connect error: {}", errno_text(&error))))?;
                        let mut reader = BufReader::new(stream);
                        let mut line = Vec::new();
                        read_line(&mut reader, &mut line)?;
                        let status = parse_status_line(&line)?;
                        loop {
                            line.clear();
                            read_line(&mut reader, &mut line)?;
                            if line.is_empty() {
                                break;
                            }
                        }
                        if status != 200 {
                            return Err(Error::fatal(format!("The requested URL returned error: {status}")));
                        }
                        let inner = reader.into_inner();
                        let tls = self.tls_stream(&url.host, inner)?;
                        return Ok((tls, false));
                    }
                    return Ok((Box::new(stream), true));
                }
                _ => {
                    let _ = &mut stream;
                    return Err(Error::unsupported("the SOCKS proxy protocol"));
                }
            }
        }
        let stream = self.tcp_connect(&url.host, url.port)?;
        if url.is_tls() {
            let tls = self.tls_stream(&url.host, stream)?;
            Ok((tls, false))
        } else {
            Ok((Box::new(stream), false))
        }
    }
}

fn read_line(reader: &mut impl BufRead, out: &mut Vec<u8>) -> Result<()> {
    out.clear();
    let count = reader
        .read_until(b'\n', out)
        .map_err(|error| Error::fatal(format!("read error: {}", errno_text(&error))))?;
    if count == 0 {
        return Err(Error::fatal("the remote end hung up unexpectedly"));
    }
    if out.last() == Some(&b'\n') {
        out.pop();
    }
    if out.last() == Some(&b'\r') {
        out.pop();
    }
    Ok(())
}

fn parse_status_line(line: &[u8]) -> Result<u16> {
    let text = String::from_utf8_lossy(line);
    let mut parts = text.split_whitespace();
    let protocol = parts.next().unwrap_or_default();
    if !protocol.starts_with("HTTP/") {
        return Err(Error::fatal(message([&"invalid HTTP response: '" as _, &line as _, &"'" as _])));
    }
    let code = parts.next().unwrap_or_default();
    code.parse::<u16>().map_err(|_| Error::fatal(message([&"invalid HTTP status: '" as _, &line as _, &"'" as _])))
}

fn decode_body(raw: &[u8], encoding: &[u8]) -> Result<Vec<u8>> {
    let encoding = encoding.trim_ascii();
    if encoding.is_empty() || encoding.eq_ignore_ascii_case(b"identity") {
        return Ok(raw.to_vec());
    }
    let gzip = encoding.eq_ignore_ascii_case(b"gzip") || encoding.eq_ignore_ascii_case(b"x-gzip");
    let deflate = encoding.eq_ignore_ascii_case(b"deflate");
    if !gzip && !deflate {
        return Err(Error::unsupported(format!(
            "Content-Encoding {}",
            String::from_utf8_lossy(encoding)
        )));
    }
    let bits: u8 = if gzip { 31 } else { 47 };
    let mut inflate = zlib_rs::Inflate::new(true, bits);
    let mut out = Vec::new();
    let mut input = raw;
    let mut chunk = [0u8; 16384];
    loop {
        let before_in = inflate.total_in();
        let before_out = inflate.total_out();
        let status = inflate
            .decompress(input, &mut chunk, zlib_rs::InflateFlush::NoFlush)
            .map_err(|error| Error::fatal(format!("invalid compressed response: {}", error.as_str())))?;
        let consumed = (inflate.total_in() - before_in) as usize;
        input = &input[consumed.min(input.len())..];
        let produced = (inflate.total_out() - before_out) as usize;
        out.extend_from_slice(&chunk[..produced]);
        if status == zlib_rs::Status::StreamEnd {
            break;
        }
        if produced == 0 && consumed == 0 {
            break;
        }
    }
    Ok(out)
}

fn base64(data: &[u8]) -> Vec<u8> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[(b0 >> 2) as usize]);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize]);
        out.push(if chunk.len() > 1 { TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] } else { b'=' });
        out.push(if chunk.len() > 2 { TABLE[(b2 & 0x3f) as usize] } else { b'=' });
    }
    out
}

impl Client {
    fn auth_header(&self) -> Option<Vec<u8>> {
        if let (Some(authtype), Some(credential)) = (&self.auth.authtype, &self.auth.credential)
            && !authtype.is_empty()
            && !credential.is_empty()
        {
            let mut out = authtype.clone();
            out.push(b' ');
            out.extend_from_slice(credential);
            return Some(out);
        }
        let password = self.auth.password.as_ref()?;
        let username = self.auth.username.as_deref().unwrap_or(b"");
        let mut joined = username.to_vec();
        joined.push(b':');
        joined.extend_from_slice(password);
        let mut out = b"Basic ".to_vec();
        out.extend_from_slice(&base64(&joined));
        Some(out)
    }

    fn proxy_auth_header(&self) -> Option<Vec<u8>> {
        if self.proxy.is_none() {
            return None;
        }
        if let (Some(authtype), Some(credential)) = (&self.proxy_auth.authtype, &self.proxy_auth.credential)
            && !authtype.is_empty()
            && !credential.is_empty()
        {
            let mut out = authtype.clone();
            out.push(b' ');
            out.extend_from_slice(credential);
            return Some(out);
        }
        let password = self.proxy_auth.password.as_ref()?;
        let username = self.proxy_auth.username.as_deref().unwrap_or(b"");
        let mut joined = username.to_vec();
        joined.push(b':');
        joined.extend_from_slice(password);
        let mut out = b"Basic ".to_vec();
        out.extend_from_slice(&base64(&joined));
        Some(out)
    }

    fn has_explicit_header(headers: &[Vec<u8>], name: &[u8]) -> bool {
        headers.iter().any(|line| header_name(line).eq_ignore_ascii_case(name))
    }

    #[allow(clippy::too_many_arguments)]
    fn send_raw(
        &mut self,
        method: Method,
        url: &HttpUrl,
        headers: &[Vec<u8>],
        body: &[u8],
        auth_header: Option<&[u8]>,
        proxy_header: Option<&[u8]>,
        chunked: bool,
        verbosity: i32,
        service: &Option<Vec<u8>>,
        sink: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<Response> {
        let (mut stream, absolute_form) = self.open_stream(url, proxy_header)?;
        let mut lines: Vec<Vec<u8>> = Vec::new();
        let mut host = b"Host: ".to_vec();
        host.extend_from_slice(&url.host_header());
        lines.push(host);
        let mut agent = b"User-Agent: ".to_vec();
        agent.extend_from_slice(&self.user_agent);
        lines.push(agent);
        if matches!(method, Method::Get | Method::Head) && !Self::has_explicit_header(headers, b"accept") {
            lines.push(b"Accept: */*".to_vec());
        }
        if !Self::has_explicit_header(headers, b"accept-encoding") {
            lines.push(b"Accept-Encoding: deflate, gzip".to_vec());
        }
        for line in headers {
            if !line.is_empty() {
                lines.push(line.clone());
            }
        }
        if let Some(value) = auth_header {
            let mut line = b"Authorization: ".to_vec();
            line.extend_from_slice(value);
            lines.push(line);
        }
        if let Some(value) = proxy_header
            && self.proxy.is_some()
        {
            let mut line = b"Proxy-Authorization: ".to_vec();
            line.extend_from_slice(value);
            lines.push(line);
        }
        if let Some(cookie) = self.cookies.header(url) {
            let mut line = b"Cookie: ".to_vec();
            line.extend_from_slice(&cookie);
            lines.push(line);
        }
        lines.push(b"Connection: close".to_vec());
        if method == Method::Post {
            if chunked {
                lines.push(b"Transfer-Encoding: chunked".to_vec());
            } else {
                let mut line = b"Content-Length: ".to_vec();
                line.extend_from_slice(body.len().to_string().as_bytes());
                lines.push(line);
            }
        }
        let target = if absolute_form { url.absolute() } else { url.request_target() };
        let mut request_line = method.name().to_vec();
        request_line.push(b' ');
        request_line.extend_from_slice(&target);
        request_line.extend_from_slice(b" HTTP/1.1");
        let mut block = request_line.clone();
        block.extend_from_slice(b"\r\n");
        for line in &lines {
            block.extend_from_slice(line);
            block.extend_from_slice(b"\r\n");
        }
        block.extend_from_slice(b"\r\n");
        self.trace.send_headers(&block);
        if let Some(service) = service
            && verbosity > 1
            && method == Method::Post
        {
            let name = String::from_utf8_lossy(service);
            let message = if chunked {
                format!("POST {name} (chunked)\n")
            } else {
                format!("POST {name} ({} bytes)\n", body.len())
            };
            let _ = std::io::stderr().lock().write_all(message.as_bytes());
        }
        let write_error = |error: std::io::Error| Error::fatal(format!("write failure: {}", errno_text(&error)));
        stream.write_all(&request_line).map_err(write_error)?;
        stream.write_all(b"\r\n").map_err(write_error)?;
        for line in &lines {
            stream.write_all(line).map_err(write_error)?;
            stream.write_all(b"\r\n").map_err(write_error)?;
        }
        stream.write_all(b"\r\n").map_err(write_error)?;
        self.trace.send_data(body);
        if chunked {
            for part in body.chunks(65536) {
                stream.write_all(format!("{:x}\r\n", part.len()).as_bytes()).map_err(write_error)?;
                stream.write_all(part).map_err(write_error)?;
                stream.write_all(b"\r\n").map_err(write_error)?;
            }
            stream.write_all(b"0\r\n\r\n").map_err(write_error)?;
        } else if !body.is_empty() {
            stream.write_all(body).map_err(write_error)?;
        }
        stream.flush().map_err(write_error)?;
        self.read_response(stream, method, url, sink)
    }

    fn read_response(
        &mut self,
        stream: Box<dyn Stream>,
        method: Method,
        url: &HttpUrl,
        sink: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<Response> {
        let mut reader = BufReader::new(stream);
        let mut raw_block = Vec::new();
        let mut line = Vec::new();
        let (status, headers) = loop {
            raw_block.clear();
            read_line(&mut reader, &mut line)?;
            let status = parse_status_line(&line)?;
            raw_block.extend_from_slice(&line);
            raw_block.extend_from_slice(b"\r\n");
            let mut headers = Vec::new();
            loop {
                read_line(&mut reader, &mut line)?;
                if line.is_empty() {
                    raw_block.extend_from_slice(b"\r\n");
                    break;
                }
                raw_block.extend_from_slice(&line);
                raw_block.extend_from_slice(b"\r\n");
                if let Some(colon) = line.iter().position(|&byte| byte == b':') {
                    let name = line[..colon].trim_ascii().to_vec();
                    let value = line[colon + 1..].trim_ascii().to_vec();
                    headers.push((name, value));
                }
            }
            self.trace.recv_headers(&raw_block);
            if (100..200).contains(&status) {
                continue;
            }
            break (status, headers);
        };
        self.cookies.add_from_response(url, &raw_block);
        let header = |name: &[u8]| headers.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.clone());
        let chunked = header(b"transfer-encoding")
            .is_some_and(|value| value.split(|&b| b == b',').any(|part| part.trim_ascii().eq_ignore_ascii_case(b"chunked")));
        let content_length = header(b"content-length")
            .and_then(|value| std::str::from_utf8(&value).ok().and_then(|text| text.trim().parse::<u64>().ok()));
        let encoding = header(b"content-encoding").unwrap_or_default();
        let deliver = (200..300).contains(&status);
        let no_body = method == Method::Head || status == 204 || status == 304;
        let mut body = Vec::new();
        if no_body {
            return Ok(Response { status, headers, body });
        }
        if deliver && encoding.trim_ascii().is_empty() {
            Self::read_body_streaming(&mut self.trace, &mut reader, chunked, content_length, sink)?;
        } else {
            Self::read_body_buffered(&mut self.trace, &mut reader, chunked, content_length, &mut body)?;
            if deliver {
                let decoded = decode_body(&body, &encoding)?;
                sink(&decoded)?;
            } else if !encoding.trim_ascii().is_empty() {
                body = decode_body(&body, &encoding)?;
            }
        }
        Ok(Response { status, headers, body })
    }

    fn read_body_streaming(
        trace: &mut Trace,
        reader: &mut impl BufRead,
        chunked: bool,
        content_length: Option<u64>,
        sink: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut buffer = vec![0u8; 65536];
        if chunked {
            loop {
                let mut line = Vec::new();
                let count = reader.read_until(b'\n', &mut line).map_err(|e| Error::fatal(format!("read error: {}", errno_text(&e))))?;
                if count == 0 {
                    return Err(Error::fatal("the remote end hung up unexpectedly"));
                }
                let line = line.strip_suffix(b"\n").unwrap_or(&line);
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                let size_text = line.split(|&b| b == b';').next().unwrap_or(line);
                let size = u64::from_str_radix(std::str::from_utf8(size_text).unwrap_or("").trim(), 16)
                    .map_err(|_| Error::fatal(message([&"invalid chunk size: '" as _, &line as _, &"'" as _])))?;
                if size == 0 {
                    loop {
                        let mut trailer = Vec::new();
                        reader.read_until(b'\n', &mut trailer).map_err(|e| Error::fatal(format!("read error: {}", errno_text(&e))))?;
                        if trailer == b"\r\n" || trailer == b"\n" || trailer.is_empty() {
                            break;
                        }
                    }
                    break;
                }
                let mut remaining = size;
                while remaining > 0 {
                    let want = remaining.min(buffer.len() as u64) as usize;
                    let count = reader.read(&mut buffer[..want]).map_err(|e| Error::fatal(format!("read error: {}", errno_text(&e))))?;
                    if count == 0 {
                        return Err(Error::fatal("the remote end hung up unexpectedly"));
                    }
                    trace.recv_data(&buffer[..count]);
                    sink(&buffer[..count])?;
                    remaining -= count as u64;
                }
                let mut crlf = [0u8; 2];
                reader.read_exact(&mut crlf).map_err(|e| Error::fatal(format!("read error: {}", errno_text(&e))))?;
            }
            return Ok(());
        }
        if let Some(mut remaining) = content_length {
            while remaining > 0 {
                let want = remaining.min(buffer.len() as u64) as usize;
                let count = reader.read(&mut buffer[..want]).map_err(|e| Error::fatal(format!("read error: {}", errno_text(&e))))?;
                if count == 0 {
                    return Err(Error::fatal("the remote end hung up unexpectedly"));
                }
                trace.recv_data(&buffer[..count]);
                sink(&buffer[..count])?;
                remaining -= count as u64;
            }
            return Ok(());
        }
        loop {
            let count = reader.read(&mut buffer).map_err(|e| Error::fatal(format!("read error: {}", errno_text(&e))))?;
            if count == 0 {
                break;
            }
            trace.recv_data(&buffer[..count]);
            sink(&buffer[..count])?;
        }
        Ok(())
    }

    fn read_body_buffered(
        trace: &mut Trace,
        reader: &mut impl BufRead,
        chunked: bool,
        content_length: Option<u64>,
        body: &mut Vec<u8>,
    ) -> Result<()> {
        let mut sink = |chunk: &[u8]| -> Result<()> {
            body.extend_from_slice(chunk);
            Ok(())
        };
        if chunked {
            return Self::read_body_streaming(trace, reader, true, None, &mut sink);
        }
        let mut buffer = vec![0u8; 65536];
        let mut remaining = content_length;
        loop {
            if let Some(0) = remaining {
                break;
            }
            let want = remaining.map_or(buffer.len(), |left| left.min(buffer.len() as u64) as usize);
            let count = reader
                .read(&mut buffer[..want])
                .map_err(|e| Error::fatal(format!("read error: {}", errno_text(&e))))?;
            if count == 0 {
                if remaining.is_some() {
                    return Err(Error::fatal("the remote end hung up unexpectedly"));
                }
                break;
            }
            trace.recv_data(&buffer[..count]);
            sink(&buffer[..count])?;
            if let Some(left) = &mut remaining {
                *left -= count as u64;
            }
        }
        Ok(())
    }

    fn proactive_fill(&mut self) -> Result<()> {
        match self.settings.proactive_auth {
            ProactiveAuth::None => return Ok(()),
            ProactiveAuth::Basic => {
                if self.auth.username.as_deref().unwrap_or(b"").is_empty()
                    && self.auth.credential.is_none()
                {
                    self.auth.wwwauth_headers.push(b"Basic".to_vec());
                }
            }
            ProactiveAuth::Auto => {}
        }
        let notices = std::mem::take(&mut self.notices);
        let result = credential::fill(&mut self.auth, &self.environment, &self.config, &notices, true);
        let _ = notices.write_to(&mut std::io::stderr().lock());
        self.notices = notices;
        result
    }

    fn update_base_after_redirect(&mut self, asked: &HttpUrl, got: &HttpUrl) -> Result<()> {
        let asked_text = asked.absolute();
        let got_text = got.absolute();
        if asked_text == got_text {
            return Ok(());
        }
        let base = self.base_url.absolute();
        let Some(tail) = asked_text.strip_prefix(base.as_slice()) else { return Ok(()) };
        if !got_text.ends_with(tail) || got_text.len() < tail.len() {
            return Err(Error::fatal(message([
                &"unable to update url base from redirection:\n  asked for: " as _,
                &asked_text as _,
                &"\n   redirect: " as _,
                &got_text as _,
            ])));
        }
        let new_base = &got_text[..got_text.len() - tail.len()];
        self.base_url = url::parse(new_base)?;
        let notices = Notices::default();
        credential::from_url(&mut self.auth, &self.base_url.absolute(), &notices)?;
        let _ = notices.write_to(&mut std::io::stderr().lock());
        self.redirected = true;
        Ok(())
    }

    fn retry_wait(&mut self, status: u16, retry_after: Option<i64>, attempt: i64) -> bool {
        if self.settings.max_retries <= 0 {
            return false;
        }
        if attempt > self.settings.max_retries {
            trace2::data("http", self.repo_id, "http/429-error", b"retries-exhausted");
            return false;
        }
        let delay = match retry_after {
            Some(value) => {
                if value > self.settings.max_retry_time {
                    let line = format!(
                        "error: response requested a delay greater than http.maxRetryTime ({value} > {} seconds)\n",
                        self.settings.max_retry_time
                    );
                    let _ = std::io::stderr().write_all(line.as_bytes());
                    trace2::data("http", self.repo_id, "http/429-error", b"exceeds-max-retry-time");
                    trace2::data_integer("http", self.repo_id, "http/429-requested-delay", value);
                    return false;
                }
                value
            }
            None => {
                let configured = self.settings.retry_after;
                if configured > self.settings.max_retry_time {
                    let line = format!(
                        "error: http.retryAfter exceeds http.maxRetryTime ({configured} > {} seconds)\n",
                        self.settings.max_retry_time
                    );
                    let _ = std::io::stderr().write_all(line.as_bytes());
                    trace2::data("http", self.repo_id, "http/429-error", b"config-exceeds-max-retry-time");
                    return false;
                }
                trace2::data("http", self.repo_id, "http/429-retry-source", b"config-default");
                let mut delay = configured;
                let mut step = 1;
                while step < attempt && delay > 0 {
                    if delay >= self.settings.max_retry_time - delay {
                        delay = self.settings.max_retry_time;
                        break;
                    }
                    delay *= 2;
                    step += 1;
                }
                delay
            }
        };
        if delay > 0 {
            let line = if status == 429 {
                format!("warning: rate limited, waiting {delay} seconds before retry\n")
            } else {
                format!("warning: HTTP {status}, waiting {delay} seconds before retry\n")
            };
            let _ = std::io::stderr().write_all(line.as_bytes());
            trace2::data_integer("http", self.repo_id, "http/retry-sleep-seconds", delay);
            std::thread::sleep(Duration::from_secs(delay.max(0) as u64));
        }
        true
    }

    pub fn execute(
        &mut self,
        req: &Request<'_>,
        sink: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<Response> {
        self.proactive_fill()?;
        if req.method == Method::Post && !req.probe && self.is_large_request(req.body.len()) {
            let headers: Vec<Vec<u8>> = req
                .headers
                .iter()
                .filter(|line| {
                    let name = header_name(line);
                    name.eq_ignore_ascii_case(b"content-type") || name.eq_ignore_ascii_case(b"accept")
                })
                .cloned()
                .collect();
            let probe = Request {
                method: Method::Post,
                url: req.url.clone(),
                headers,
                body: b"0000",
                initial: false,
                update_base: false,
                all_capabilities: false,
                probe: true,
                service: req.service.clone(),
                verbosity: req.verbosity,
            };
            let mut discard = |_: &[u8]| Ok(());
            let response = self.execute(&probe, &mut discard)?;
            if !(200..300).contains(&response.status) {
                return Ok(response);
            }
        }
        let mut url = req.url.clone();
        let mut redirects = 0usize;
        let mut auth_retries = 0usize;
        let mut rate_attempts = 0i64;
        loop {
            let auth_header = self.auth_header();
            let proxy_header = self.proxy_auth_header();
            let chunked = req.method == Method::Post && !req.probe && self.is_large_request(req.body.len());
            let response = self.send_raw(
                req.method,
                &url,
                &req.headers,
                req.body,
                auth_header.as_deref(),
                proxy_header.as_deref(),
                chunked,
                req.verbosity,
                &req.service,
                sink,
            )?;
            let status = response.status;
            if status == 401 {
                for value in response.header_values(b"www-authenticate") {
                    self.auth.wwwauth_headers.push(value.to_vec());
                }
                if auth_header.is_some() {
                    if self.auth.multistage && auth_retries < 4 {
                        self.auth.clear_secrets();
                        let notices = std::mem::take(&mut self.notices);
                        let result = credential::fill(
                            &mut self.auth,
                            &self.environment,
                            &self.config,
                            &notices,
                            req.all_capabilities,
                        );
                        let _ = notices.write_to(&mut std::io::stderr().lock());
                        self.notices = notices;
                        result?;
                        auth_retries += 1;
                        continue;
                    }
                    let notices = std::mem::take(&mut self.notices);
                    let result = credential::reject(&mut self.auth, &self.environment, &self.config, &notices);
                    let _ = notices.write_to(&mut std::io::stderr().lock());
                    self.notices = notices;
                    result?;
                    return Ok(response);
                }
                if auth_retries >= 4 {
                    return Ok(response);
                }
                let notices = std::mem::take(&mut self.notices);
                let result = credential::fill(
                    &mut self.auth,
                    &self.environment,
                    &self.config,
                    &notices,
                    req.all_capabilities,
                );
                let _ = notices.write_to(&mut std::io::stderr().lock());
                self.notices = notices;
                result?;
                auth_retries += 1;
                continue;
            }
            if status == 407 {
                if proxy_header.is_some() {
                    let notices = std::mem::take(&mut self.notices);
                    let result = credential::reject(&mut self.proxy_auth, &self.environment, &self.config, &notices);
                    let _ = notices.write_to(&mut std::io::stderr().lock());
                    self.notices = notices;
                    result?;
                }
                return Ok(response);
            }
            if matches!(status, 301 | 302 | 303 | 307 | 308)
                && let Some(location) = response.header(b"location")
            {
                let allowed = self.settings.follow == Follow::Always
                    || (self.settings.follow == Follow::Initial && req.initial);
                if allowed && redirects < 20 {
                    let scheme = redirect_scheme(&url, location);
                    let mut redirect_environment = self.environment.clone();
                    redirect_environment.set("GIT_PROTOCOL_FROM_USER", "0");
                    let scheme_text = String::from_utf8_lossy(&scheme).into_owned();
                    let allowed_protocol = (scheme == b"http" || scheme == b"https")
                        && crate::connect::transport_allowed(&redirect_environment, &self.config, &scheme_text)?;
                    if !allowed_protocol {
                        return Err(Error::fatal(format!(
                            "unable to access URL: protocol '{scheme_text}' is disabled"
                        )));
                    }
                    let next = url::resolve(&url, location)?;
                    if req.update_base {
                        self.update_base_after_redirect(&url, &next)?;
                    }
                    url = next;
                    redirects += 1;
                    continue;
                }
            }
            if is_retryable_status(&self.settings, status) {
                let retry_after = parse_retry_after(&response);
                trace2::data_integer("http", self.repo_id, "http/429-retry-after", retry_after.unwrap_or(-1));
                rate_attempts += 1;
                if self.retry_wait(status, retry_after, rate_attempts) {
                    continue;
                }
                return Ok(response);
            }
            if (200..300).contains(&status) {
                let notices = std::mem::take(&mut self.notices);
                let approved = credential::approve(&mut self.auth, &self.environment, &self.config, &notices)
                    .and_then(|()| credential::approve(&mut self.proxy_auth, &self.environment, &self.config, &notices));
                let _ = notices.write_to(&mut std::io::stderr().lock());
                self.notices = notices;
                approved?;
                self.save_cookies();
            }
            return Ok(response);
        }
    }
}

fn redirect_scheme(base: &HttpUrl, location: &[u8]) -> Vec<u8> {
    let trimmed = location.trim_ascii();
    if let Some(sep) = trimmed.windows(3).position(|window| window == b"://") {
        trimmed[..sep].iter().map(|byte| byte.to_ascii_lowercase()).collect()
    } else {
        base.scheme.clone()
    }
}

pub(crate) fn is_retryable_status(settings: &Settings, status: u16) -> bool {
    if !(400..600).contains(&status) {
        return false;
    }
    let list = settings.retry_status_codes.as_deref().unwrap_or(b"429");
    list.split(|&byte| byte == b',' || byte.is_ascii_whitespace())
        .filter(|part| !part.is_empty())
        .any(|part| std::str::from_utf8(part).ok().and_then(|text| text.parse::<u16>().ok()) == Some(status))
}

pub(crate) fn parse_retry_after(response: &Response) -> Option<i64> {
    let value = response.header_values(b"retry-after").into_iter().last()?;
    let text = std::str::from_utf8(value).ok()?.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(number) = text.parse::<i64>() {
        return Some(if number < 0 { 0 } else { number });
    }
    if let Some((timestamp, _)) = crate::date::parse_date_basic(text.as_bytes()) {
        return Some((timestamp - crate::date::current_time()).max(0));
    }
    None
}
