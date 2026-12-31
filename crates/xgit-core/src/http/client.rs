//! An HTTP/1.1 client for smart HTTP over Smolith h12tiny, with Git's authentication,
//! redirect, cookie and retry rules. Ported from upstream `http.c` and `remote-curl.c`.

use std::error::Error as StdError;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use h12tiny_client_sync::http::{
    HeaderMap, HeaderName, HeaderValue, Method as HttpMethod, Request as HttpRequest, Uri, Version,
};
use h12tiny_client_sync::{
    Client as H12Client, Error as H12Error, ErrorKind as H12ErrorKind, Proxy as H12Proxy, Resolver,
    ResponseHead,
};
use h12tiny_tls_system::SystemClientConfigBuilder;
use rustls::SupportedProtocolVersion;

use crate::config::Config;
use crate::credential::{self, Credential};
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::http::config::{Follow, ProactiveAuth, Settings};
use crate::http::cookies::Jar;
use crate::http::trace::Trace;
use crate::http::url::{self, HttpUrl};
use crate::odb::Notices;
use crate::trace2::{self, RepositoryId};
use crate::{Error, Result};

const TLS12_ONLY: &[&SupportedProtocolVersion] = &[&rustls::version::TLS12];
const TLS13_ONLY: &[&SupportedProtocolVersion] = &[&rustls::version::TLS13];

const MAX_AUTH_RETRIES: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}

impl Method {
    fn name(self) -> &'static [u8] {
        match self {
            Self::Get => b"GET",
            Self::Post => b"POST",
        }
    }

    fn http(self) -> HttpMethod {
        match self {
            Self::Get => HttpMethod::GET,
            Self::Post => HttpMethod::POST,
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

#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(Vec<u8>, Vec<u8>)>,
    pub body: Vec<u8>,
    pub rate_limit_exhausted: bool,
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
    negotiate_allowed: bool,
    empty_auth_try_negotiate: bool,
    empty_auth_negotiate_attempted: bool,
    tls: Option<rustls::ClientConfig>,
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
        credential::from_url(&mut auth, &base_url.credential_url(), &notices).map_err(|error| {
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
            negotiate_allowed: true,
            empty_auth_try_negotiate: false,
            empty_auth_negotiate_attempted: false,
            tls: None,
        };
        client.user_agent = client
            .settings
            .user_agent
            .clone()
            .unwrap_or_else(|| format!("git/{}", crate::COMPATIBLE_WITH).into_bytes());
        client.init_proxy()?;
        client.init_cookies()?;
        if client.base_url.is_tls() {
            client.tls = Some(tls_config(&client.settings)?);
        }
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
            let shown = anonymize_authority(&raw);
            return Err(Error::fatal(message([&"Invalid proxy URL '" as _, &shown as _, &"'" as _])));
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
                let shown = anonymize_authority(&raw);
                return Err(Error::fatal(message([
                    &"Invalid proxy URL '" as _,
                    &shown as _,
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
                let shown = anonymize_authority(&raw);
                return Err(Error::fatal(message([
                    &"Invalid proxy URL '" as _,
                    &shown as _,
                    &"': only SOCKS proxies support paths" as _,
                ])));
            }
            if !host.eq_ignore_ascii_case(b"localhost") {
                let shown = anonymize_authority(&raw);
                return Err(Error::fatal(message([
                    &"Invalid proxy URL '" as _,
                    &shown as _,
                    &"': host must be localhost if a path is present" as _,
                ])));
            }
        }
        if host.is_empty() {
            let shown = anonymize_authority(&raw);
            return Err(Error::fatal(message([&"Invalid proxy URL '" as _, &shown as _, &"'" as _])));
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

    fn ensure_tls_config(&mut self) -> Result<&rustls::ClientConfig> {
        if self.tls.is_none() {
            self.tls = Some(tls_config(&self.settings)?);
        }
        Ok(self.tls.as_ref().expect("TLS configuration was just built"))
    }

    fn io_timeout(&self) -> Option<Duration> {
        (self.settings.low_speed_limit > 0 && self.settings.low_speed_time > 0)
            .then(|| Duration::from_secs(self.settings.low_speed_time.max(0) as u64))
    }

    fn h12_proxy(&self, proxy_header: Option<&[u8]>) -> Result<Option<H12Proxy>> {
        let Some(proxy) = &self.proxy else { return Ok(None) };
        match proxy.scheme {
            ProxyScheme::Http => {}
            ProxyScheme::Https => return Err(Error::unsupported("TLS to an https proxy")),
            ProxyScheme::Socks4 | ProxyScheme::Socks4a | ProxyScheme::Socks5 | ProxyScheme::Socks5h => {
                return Err(Error::unsupported("the SOCKS proxy protocol"));
            }
        }
        let host = String::from_utf8_lossy(&proxy.host).into_owned();
        let mut h12proxy = H12Proxy::http(host, proxy.port);
        if let Some(value) = proxy_header {
            let value = HeaderValue::from_bytes(value).map_err(|_| Error::fatal("invalid proxy credentials"))?;
            h12proxy = h12proxy.authorization(value);
        }
        Ok(Some(h12proxy))
    }
}

fn anonymize_authority(raw: &[u8]) -> Vec<u8> {
    let Some(sep) = raw.windows(3).position(|window| window == b"://") else { return raw.to_vec() };
    let rest = &raw[sep + 3..];
    let end = rest.iter().position(|&byte| matches!(byte, b'/' | b'?' | b'#')).unwrap_or(rest.len());
    let authority = &rest[..end];
    let Some(at) = authority.iter().rposition(|&byte| byte == b'@') else { return raw.to_vec() };
    let mut out = raw[..sep + 3].to_vec();
    out.extend_from_slice(&authority[at + 1..]);
    out.extend_from_slice(&rest[end..]);
    out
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

fn parse_tls_version(version: Option<&[u8]>) -> Result<Option<&'static [&'static SupportedProtocolVersion]>> {
    match version {
        None | Some(b"default") => Ok(None),
        Some(b"tlsv1.2") => Ok(Some(TLS12_ONLY)),
        Some(b"tlsv1.3") => Ok(Some(TLS13_ONLY)),
        Some(other) => Err(Error::unsupported(format!(
            "http.sslVersion {}",
            String::from_utf8_lossy(other)
        ))),
    }
}

fn tls_config_error(error: h12tiny_tls_system::SystemTrustError) -> Error {
    Error::fatal(format!("cannot configure TLS: {error}"))
}

fn tls_config(settings: &Settings) -> Result<rustls::ClientConfig> {
    if settings.ssl_cipher_list.is_some() {
        return Err(Error::unsupported("http.sslCipherList"));
    }
    let versions = parse_tls_version(settings.ssl_version.as_deref())?;
    let provider = Arc::new(rustls_graviola::default_provider());
    let mut builder = SystemClientConfigBuilder::new(provider, vec![b"http/1.1".to_vec()]);
    if let Some(versions) = versions {
        builder = builder.protocol_versions(versions.iter().copied());
    }
    if settings.ssl_verify {
        match (&settings.ssl_ca_info, &settings.ssl_ca_path) {
            (Some(file), None) => {
                builder = builder.root_certificates_from_pem_file(file).map_err(tls_config_error)?;
            }
            (None, Some(directory)) => {
                builder = builder.root_certificates_from_pem_directory(directory).map_err(tls_config_error)?;
            }
            (Some(file), Some(directory)) => {
                let mut roots = h12tiny_tls_system::root_store_from_pem_file(file).map_err(tls_config_error)?;
                let extra =
                    h12tiny_tls_system::root_store_from_pem_directory(directory).map_err(tls_config_error)?;
                roots.roots.extend(extra.roots);
                builder = builder.root_certificates(roots);
            }
            (None, None) => {}
        }
    } else {
        builder = builder.danger_no_certificate_verification();
    }
    if settings.ssl_cert_password_protected {
        return Err(Error::unsupported("password-protected http.sslCert"));
    }
    if let Some(cert) = &settings.ssl_cert {
        builder = builder
            .client_auth_from_pem_files(cert, settings.ssl_key.as_deref())
            .map_err(tls_config_error)?;
    }
    if let Some(pins) = &settings.pinned_pubkey {
        builder = builder.pinned_public_keys(pins.clone()).map_err(tls_config_error)?;
    }
    builder.build().map_err(tls_config_error)
}

fn filter_family(family: Family, addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    match family {
        Family::All => addrs,
        Family::Ipv4 => addrs.into_iter().filter(SocketAddr::is_ipv4).collect(),
        Family::Ipv6 => addrs.into_iter().filter(SocketAddr::is_ipv6).collect(),
    }
}

fn resolve_host(entries: &[Vec<u8>], family: Family, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    for entry in entries {
        let text = String::from_utf8_lossy(entry);
        let mut parts = text.splitn(3, ':');
        let (Some(entry_host), Some(entry_port), Some(addresses)) =
            (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if !entry_host.eq_ignore_ascii_case(host) || entry_port.parse::<u16>().ok() != Some(port) {
            continue;
        }
        let mut out = Vec::new();
        for address in addresses.split(',') {
            if let Ok(addr) = address.trim().parse::<std::net::IpAddr>() {
                out.push(SocketAddr::new(addr, port));
            }
        }
        if !out.is_empty() {
            return Ok(filter_family(family, out));
        }
    }
    let mut out = Vec::new();
    if let Ok(address) = host.parse::<std::net::IpAddr>() {
        out.push(SocketAddr::new(address, port));
    } else {
        match (host, port).to_socket_addrs() {
            Ok(iter) => out.extend(iter),
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("Could not resolve host: {host} ({})", errno_text(&error)),
                ));
            }
        }
    }
    Ok(filter_family(family, out))
}

fn tls_error_detail(error: &H12Error) -> String {
    fn describe(source: &(dyn StdError + 'static)) -> String {
        if let Some(io_error) = source.downcast_ref::<io::Error>() {
            return errno_text(io_error);
        }
        source.to_string()
    }
    let mut source = error.source();
    let mut detail = None;
    while let Some(cause) = source {
        detail = Some(describe(cause));
        source = cause.source();
    }
    detail.unwrap_or_else(|| error.to_string())
}

fn map_h12_error(error: H12Error, url: &HttpUrl) -> Error {
    let target = String::from_utf8_lossy(&url.absolute()).into_owned();
    let reason = if error.is_pin_mismatch() {
        format!(
            "TLS public key pin mismatch: {}",
            h12tiny_tls_system::PIN_MISMATCH_MESSAGE
        )
    } else if error.is_tls() {
        format!("TLS error: {}", tls_error_detail(&error))
    } else {
        match error.kind() {
            H12ErrorKind::Timeout => "Operation timed out".to_owned(),
            H12ErrorKind::Proxy => format!("proxy error: {}", tls_error_detail(&error)),
            H12ErrorKind::UnsupportedContentEncoding => {
                format!("unsupported content encoding: {}", tls_error_detail(&error))
            }
            _ => tls_error_detail(&error),
        }
    };
    Error::fatal(format!("unable to access '{target}': {reason}"))
}

fn read_body_error(error: io::Error, url: &HttpUrl) -> Error {
    let target = String::from_utf8_lossy(&url.absolute()).into_owned();
    let reason = match error.kind() {
        io::ErrorKind::UnexpectedEof => "the remote end hung up unexpectedly".to_owned(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => "Operation timed out".to_owned(),
        _ => format!("read error: {}", errno_text(&error)),
    };
    Error::fatal(format!("unable to access '{target}': {reason}"))
}

fn header_map_to_vec(headers: &HeaderMap) -> Vec<(Vec<u8>, Vec<u8>)> {
    headers
        .iter()
        .map(|(name, value)| (name.as_str().as_bytes().to_vec(), value.as_bytes().to_vec()))
        .collect()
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
        let proxy = self.h12_proxy(proxy_header)?;
        let tls = if url.is_tls() { Some(self.ensure_tls_config()?.clone()) } else { None };
        let mut lines: Vec<Vec<u8>> = Vec::new();
        let mut host = b"Host: ".to_vec();
        host.extend_from_slice(&url.host_header());
        lines.push(host);
        let mut agent = b"User-Agent: ".to_vec();
        agent.extend_from_slice(&self.user_agent);
        lines.push(agent);
        if method == Method::Get && !Self::has_explicit_header(headers, b"accept") {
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
        let mut request_headers = HeaderMap::new();
        for line in &lines {
            if header_name(line).eq_ignore_ascii_case(b"proxy-authorization") {
                continue;
            }
            let Some(colon) = line.iter().position(|&byte| byte == b':') else {
                return Err(Error::fatal(format!(
                    "invalid request header '{}'",
                    String::from_utf8_lossy(line)
                )));
            };
            let name = HeaderName::from_bytes(line[..colon].trim_ascii()).map_err(|_| {
                Error::fatal(format!("invalid request header '{}'", String::from_utf8_lossy(line)))
            })?;
            let value = HeaderValue::from_bytes(line[colon + 1..].trim_ascii()).map_err(|_| {
                Error::fatal(format!("invalid request header '{}'", String::from_utf8_lossy(line)))
            })?;
            request_headers.append(name, value);
        }
        let absolute_form = self.proxy.is_some() && !url.is_tls();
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
        self.trace.send_data(body);
        let uri_text = String::from_utf8(url.absolute()).map_err(|_| {
            Error::fatal(format!(
                "unable to access '{}': invalid URL",
                String::from_utf8_lossy(&url.absolute())
            ))
        })?;
        let uri: Uri = uri_text.parse().map_err(|_| {
            Error::fatal(format!("unable to access '{uri_text}': invalid URL"))
        })?;
        let resolver_entries = self.settings.curlopt_resolve.clone();
        let family = self.family;
        let resolver: Arc<dyn Resolver> =
            Arc::new(move |host: &str, port: u16| resolve_host(&resolver_entries, family, host, port));
        let mut builder = H12Client::builder().resolver(resolver).decode_content(true);
        if let Some(proxy) = proxy {
            builder = builder.proxy(proxy);
        }
        if let Some(tls) = tls {
            builder = builder.tls_config(tls);
        }
        let client = builder.build();
        let timeout = self.io_timeout();
        let response = if chunked {
            let mut request = HttpRequest::new(body);
            *request.method_mut() = method.http();
            *request.uri_mut() = uri;
            *request.headers_mut() = request_headers;
            client.request_streaming_chunked(request, timeout)
        } else {
            let mut request = HttpRequest::new(body.to_vec());
            *request.method_mut() = method.http();
            *request.uri_mut() = uri;
            *request.headers_mut() = request_headers;
            client.request_with_timeout(request, timeout)
        };
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                if let Some(proxy_response) = error.proxy_response() {
                    let headers = header_map_to_vec(&proxy_response.headers);
                    return Ok(Response {
                        status: proxy_response.status.as_u16(),
                        headers,
                        body: Vec::new(),
                        rate_limit_exhausted: false,
                    });
                }
                return Err(map_h12_error(error, url));
            }
        };
        let status_code = response.status();
        let status = status_code.as_u16();
        let version = response.version();
        let headers = header_map_to_vec(response.headers());
        let mut synthesized_head = Vec::new();
        let raw_block = match ResponseHead::from_response(&response) {
            Some(head) => head.as_bytes(),
            None => {
                synthesized_head.extend_from_slice(match version {
                    Version::HTTP_10 => b"HTTP/1.0".as_slice(),
                    _ => b"HTTP/1.1".as_slice(),
                });
                synthesized_head.push(b' ');
                synthesized_head.extend_from_slice(status.to_string().as_bytes());
                if let Some(reason) = status_code.canonical_reason() {
                    synthesized_head.push(b' ');
                    synthesized_head.extend_from_slice(reason.as_bytes());
                }
                synthesized_head.extend_from_slice(b"\r\n");
                for (name, value) in &headers {
                    synthesized_head.extend_from_slice(name);
                    synthesized_head.extend_from_slice(b": ");
                    synthesized_head.extend_from_slice(value);
                    synthesized_head.extend_from_slice(b"\r\n");
                }
                synthesized_head.extend_from_slice(b"\r\n");
                synthesized_head.as_slice()
            }
        };
        self.trace.recv_headers(raw_block);
        self.cookies.add_from_response(url, raw_block);
        let mut body_reader = response.into_body();
        if let Some(timeout) = timeout {
            body_reader
                .set_read_timeout(Some(timeout))
                .map_err(|error| read_body_error(error, url))?;
        }
        let deliver = (200..300).contains(&status);
        let mut buffer = vec![0u8; 65536];
        if deliver {
            loop {
                let count = body_reader.read(&mut buffer).map_err(|error| read_body_error(error, url))?;
                if count == 0 {
                    break;
                }
                self.trace.recv_data(&buffer[..count]);
                sink(&buffer[..count])?;
            }
            Ok(Response { status, headers, body: Vec::new(), rate_limit_exhausted: false })
        } else {
            let mut collected = Vec::new();
            loop {
                let count = body_reader.read(&mut buffer).map_err(|error| read_body_error(error, url))?;
                if count == 0 {
                    break;
                }
                self.trace.recv_data(&buffer[..count]);
                collected.extend_from_slice(&buffer[..count]);
            }
            Ok(Response { status, headers, body: collected, rate_limit_exhausted: false })
        }
    }

    fn always_auth_proactively(&self) -> bool {
        matches!(self.settings.proactive_auth, ProactiveAuth::Auto | ProactiveAuth::Basic)
    }

    fn has_credentials(&self) -> bool {
        (self.auth.username.is_some() && self.auth.password.is_some())
            || (self.auth.authtype.is_some() && self.auth.credential.is_some())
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

    fn retry_wait(&mut self, status: u16, retry_after: Option<i64>, attempt: i64) -> RetryOutcome {
        if self.settings.max_retries <= 0 {
            return RetryOutcome::Stop;
        }
        if attempt > self.settings.max_retries {
            trace2::data("http", self.repo_id, "http/429-error", b"retries-exhausted");
            return RetryOutcome::Exhausted;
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
                    return RetryOutcome::Stop;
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
                    return RetryOutcome::Stop;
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
        RetryOutcome::Retry
    }

    pub fn execute(
        &mut self,
        req: &Request<'_>,
        sink: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<Response> {
        self.proactive_fill()?;
        let large_request = req.method == Method::Post && !req.probe && self.is_large_request(req.body.len());
        if large_request {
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
        let gzip_body = if req.method == Method::Post
            && !req.probe
            && req
                .service
                .as_deref()
                .is_some_and(|service| service == b"git-upload-pack" || service == b"git-upload-archive")
            && req.body.len() > 1024
            && !large_request
        {
            Some(gzip_request_body(req.body)?)
        } else {
            None
        };
        let mut url = req.url.clone();
        let mut redirects = 0usize;
        let mut auth_retries = 0usize;
        let mut rate_attempts = 0i64;
        let mut strip_sensitive = false;
        loop {
            let auth_header = if strip_sensitive { None } else { self.auth_header() };
            let proxy_header = self.proxy_auth_header();
            let mut headers: Vec<Vec<u8>> = if strip_sensitive {
                req.headers
                    .iter()
                    .filter(|line| {
                        let name = header_name(line);
                        !name.eq_ignore_ascii_case(b"authorization") && !name.eq_ignore_ascii_case(b"cookie")
                    })
                    .cloned()
                    .collect()
            } else {
                req.headers.clone()
            };
            if gzip_body.is_some() {
                headers.push(b"Content-Encoding: gzip".to_vec());
            }
            let body = gzip_body.as_deref().unwrap_or(req.body);
            let chunked = large_request;
            let response = self.send_raw(
                req.method,
                &url,
                &headers,
                body,
                auth_header.as_deref(),
                proxy_header.as_deref(),
                chunked,
                req.verbosity,
                &req.service,
                sink,
            )?;
            let status = response.status;
            if status == 401 {
                self.auth.wwwauth_headers = response
                    .header_values(b"www-authenticate")
                    .into_iter()
                    .map(|value| value.to_vec())
                    .collect();
                if self.has_credentials() {
                    if self.auth.multistage && auth_retries < MAX_AUTH_RETRIES {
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
                    if self.always_auth_proactively() {
                        self.settings.proactive_auth = ProactiveAuth::None;
                    }
                    return Ok(response);
                }
                if strip_sensitive || auth_retries >= MAX_AUTH_RETRIES {
                    return Ok(response);
                }
                let negotiate_offered = offers_negotiate(&self.auth.wwwauth_headers);
                if self.settings.empty_auth.is_none()
                    && !self.empty_auth_try_negotiate
                    && negotiate_offered
                {
                    self.empty_auth_try_negotiate = true;
                } else if self.empty_auth_try_negotiate
                    && !self.empty_auth_negotiate_attempted
                    && self.negotiate_allowed
                {
                    // No GSSAPI ticket exists for the Negotiate attempt, so it carries no
                    // authorization; retry once to reflect that failed attempt.
                    self.empty_auth_negotiate_attempted = true;
                    auth_retries += 1;
                    continue;
                } else {
                    self.negotiate_allowed = false;
                }
                let waiting_for_negotiate = self.empty_auth_try_negotiate
                    && self.auth.password.is_none()
                    && self.auth.credential.is_none()
                    && self.negotiate_allowed;
                if !waiting_for_negotiate {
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
                }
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
                    let same_origin = url.scheme == next.scheme
                        && url.host.eq_ignore_ascii_case(&next.host)
                        && url.port == next.port;
                    if req.update_base {
                        self.update_base_after_redirect(&url, &next)?;
                    }
                    if !same_origin {
                        strip_sensitive = true;
                        self.auth.clear_secrets();
                    }
                    url = next;
                    redirects += 1;
                    continue;
                }
            }
            if is_retryable_status(&self.settings, status) {
                let retry_after = parse_retry_after(&response);
                trace2::data_integer("http", self.repo_id, "http/429-retry-after", retry_after.unwrap_or(-1));
                if request_can_retry(req) {
                    rate_attempts += 1;
                    match self.retry_wait(status, retry_after, rate_attempts) {
                        RetryOutcome::Retry => continue,
                        RetryOutcome::Exhausted => {
                            let mut response = response;
                            response.rate_limit_exhausted = status == 429;
                            return Ok(response);
                        }
                        RetryOutcome::Stop => {}
                    }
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

fn offers_negotiate(challenges: &[Vec<u8>]) -> bool {
    challenges.iter().any(|challenge| {
        challenge
            .split(|&byte| byte == b' ' || byte == b'\t')
            .next()
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case(b"negotiate"))
    })
}

fn redirect_scheme(base: &HttpUrl, location: &[u8]) -> Vec<u8> {
    let trimmed = location.trim_ascii();
    if let Some(sep) = trimmed.windows(3).position(|window| window == b"://") {
        trimmed[..sep].iter().map(|byte| byte.to_ascii_lowercase()).collect()
    } else {
        base.scheme.clone()
    }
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

enum RetryOutcome {
    Retry,
    Exhausted,
    Stop,
}

fn request_can_retry(req: &Request<'_>) -> bool {
    match req.service.as_deref() {
        Some(service) => service == b"git-upload-pack" || service == b"git-upload-archive",
        None => true,
    }
}

fn gzip_request_body(body: &[u8]) -> Result<Vec<u8>> {
    let config = zlib_rs::DeflateConfig {
        level: 9,
        window_bits: 15 + 16,
        ..zlib_rs::DeflateConfig::default()
    };
    // The wrapper adds 18 bytes instead of zlib's 6.
    let mut out = vec![0u8; zlib_rs::compress_bound(body.len()) + 12];
    let (compressed, status) = zlib_rs::compress_slice(&mut out, body, config);
    if status != zlib_rs::ReturnCode::Ok {
        return Err(Error::fatal("cannot deflate request; zlib deflate error"));
    }
    Ok(compressed.to_vec())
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    const CA_PEM: &str = r#"-----BEGIN CERTIFICATE-----
MIIC/TCCAeWgAwIBAgIJAK5KyqpLc53pMA0GCSqGSIb3DQEBCwUAMBsxGTAXBgNV
BAMMEHhnaXQgdGxzIHRlc3QgQ0EwIBcNMjYxMjI2MTQzNzQ1WhgPMjEyNjEyMDIx
NDM3NDVaMBsxGTAXBgNVBAMMEHhnaXQgdGxzIHRlc3QgQ0EwggEiMA0GCSqGSIb3
DQEBAQUAA4IBDwAwggEKAoIBAQCozopN42AhOnQExnAwW1NBRdlm5CrUF0WvT97R
yU3aYe3AfaX4LCs/r3etdi7Hj4+kMaDf8NMnjw+c96FXGOJ8vzp74XcqApt46cgP
Q2narJZ59w9mXHRVUkAPe55YR8cl7HbP/ihuLXiuLEaYJlRnlgfM30XEev2TlPIR
Ys8X7zVN+H+6ofrevS0CKCgwtSC9fJ2LVi/N6DaPec8r6tg5fa6OSuRzodgixVjN
e+o7PlaispZSnRno/k1AV9da7Og5EzP01pYStWvVLSD1W0gGdSd8fcfRtWmgeQJf
Wp/2ZqCcDQKsfZcwwCh+9u+peH38bvdykec48Jru34Zh8JeRAgMBAAGjQjBAMA8G
A1UdEwEB/wQFMAMBAf8wDgYDVR0PAQH/BAQDAgEGMB0GA1UdDgQWBBQZjlQ4Mekx
ulMejKiNWHgbuNDc1DANBgkqhkiG9w0BAQsFAAOCAQEAeUyOXm17LBd3Vh10VS1x
x1VxexQ/FVAhIsfa4Do+BxBMp8akfyjjTywsaGTkOjHKixKR2Hc/qTqy0pGIMtiY
LMKUOyna6+/VjcMFq1OZt36bqzdLDkp18IRa+BTcCzy0meP7BsKCTQ0GzrxnA/0B
RfKOGWf4J3nkB6RkxBQdBX3oWIJ80vnr59KKfAQNF19hrM1SzM6Kew6X92Ee7grD
OVUbAe3QRKrdRY7wknAcuNWiHZPB0eSc8LfDT2LyQqtfKhiOy+kYZ8sw1CD/PE6f
slW7vno/iehwGU08upSiJUdHYpyc0AaT1JwIps0GJUeNbjgDPFxkYM3U009wS8cg
2g==
-----END CERTIFICATE-----
"#;
    const CA2_PEM: &str = r#"-----BEGIN CERTIFICATE-----
MIIDCTCCAfGgAwIBAgIJANfw33UN8rUYMA0GCSqGSIb3DQEBCwUAMCExHzAdBgNV
BAMMFnhnaXQgdW5yZWxhdGVkIHRlc3QgQ0EwIBcNMjYxMjI2MTQzNzQ1WhgPMjEy
NjEyMDIxNDM3NDVaMCExHzAdBgNVBAMMFnhnaXQgdW5yZWxhdGVkIHRlc3QgQ0Ew
ggEiMA0GCSqGSIb3DQEBAQUAA4IBDwAwggEKAoIBAQDnLRrNfZV5zpOsQlTGnsID
w4PhGOVb7IKJBGlV1RetNRbE36sWghvUGbTznVJEZsMZp6ErzVhrGYspn2uCs2Bd
fomIUD8dx4UreEcPNAJP96jYHpiRzf0aPcf9kR3xmu8RzvolCTdsWBHULypLlBah
8NMut0raRHBwgcSkWFsHZhR1zk0uYWsue4RWWNhbxSH1DlQXiOZlZSztFMMsacBV
oQQzW4Hgh7dJOVDA+UAax86B0PZgWRMRv7WKsDgFNOsxk2p7kAwYwn+P/i7B2u6o
lubJ2qaOAAgEXRASVvPprNOoTPywNN0jzvIuszYNaUk8jGTdGDO4Ea+AdRyedUb/
AgMBAAGjQjBAMA8GA1UdEwEB/wQFMAMBAf8wDgYDVR0PAQH/BAQDAgEGMB0GA1Ud
DgQWBBQHIgS0yjSXXOYx95J+v9WJNYeuuTANBgkqhkiG9w0BAQsFAAOCAQEAzRkK
d080djq/SdpH/5SadBPXX7XYu+V4MDbuNlAVOxOhsk3pUXRxj4eX3AcEAtcg+4pK
LU4CsAt3v2E8sXeUIYrUWYK4B3w0KJbmoC/vBm1mwfkmVQZXAUiD7knd6W2y8iJV
YYMnQSxMcVVSmN86Fp22dbC7n437FutgesvbiSWPSycvB2IhCsJdK12lq6TFT6wG
KCzUurvmSFI2OO089IcUPLSqPIyag72VlR+3WBBDdRqAebpvnfzinemd6KeHiPr0
sQTDh221pv83ZidTKVYz3rrFBj3unnbCPoYYv1S9R5g+7bX8xzEWFZ/Mc9RpSJug
15c7WkA5XNzSgelMsA==
-----END CERTIFICATE-----
"#;
    const LEAF_PEM: &str = r#"-----BEGIN CERTIFICATE-----
MIIDBTCCAe2gAwIBAgIJAK3wm61W5eCYMA0GCSqGSIb3DQEBCwUAMBsxGTAXBgNV
BAMMEHhnaXQgdGxzIHRlc3QgQ0EwIBcNMjYxMjI2MTQzNzQ2WhgPMjEyNjEyMDIx
NDM3NDZaMBQxEjAQBgNVBAMMCWxvY2FsaG9zdDCCASIwDQYJKoZIhvcNAQEBBQAD
ggEPADCCAQoCggEBAMTSYVB7X7rnWs9iIyHWqrD8B/W1kt9nxTcmYgs0bB9iR/1s
Hg9hoqPVkrdrof2SzN2wFWd+h6T9sIuejAwfUhC59oPJU/WoZXoZWVuYUFZKjJDZ
u584z5bTNKSHCjIbd01MHmySegRePx87e5CQrkdMv6HUBFe3kOXJCW2dmMA5iJlU
JnJbENqUR/Mtjsz8xChmdkfN3EICHPYkZco9v8OgEU/3FFPSBu3Tqb3ZRVMIgM4e
7YPK+Xp3zlQox4Hx//n8JGHF0unYGvjO5kGl5er2fCL7aocaagL+4O9sC9FWe2MP
B+9sV3mCZWbufRTsjB1JQxT9/OBlokkqAJ5ipKsCAwEAAaNRME8wDAYDVR0TAQH/
BAIwADAOBgNVHQ8BAf8EBAMCBaAwEwYDVR0lBAwwCgYIKwYBBQUHAwEwGgYDVR0R
BBMwEYIJbG9jYWxob3N0hwR/AAABMA0GCSqGSIb3DQEBCwUAA4IBAQCczYXrWG4G
+tGX3VTfP1+Wu93uLsUI8O3DwSL7Vt4jYUFhk4w4Hsg/u8edUXS50G7/0qAfvKxF
J8chA8R2cqFCBIZG3fnY6USB3V2elQkzmQ3E+TxW4dZAsn76oRVY9KTMbRnKp3Ck
VYXBoVBR/tuGtCLbjE6TW/MYurtY9SBEa4DuzqZcgMghkTFuL0axS948V/ShUu4t
wLh/MTVgtM6a0iBKPxyCPGg+J/qOPGyQbY+VEEhDvwm1hYbMD+B1rZ59PSYiICcO
V2qXqgjeK9K5Rzu+gNeTr6o4VzzWl0BWA6tF96VYvyPKBuRFmSlUp3hAs7QIr5kC
DUxhbVD/z953
-----END CERTIFICATE-----
"#;
    const LEAF_KEY_PEM: &str = r#"-----BEGIN PRIVATE KEY-----
MIIEuwIBADANBgkqhkiG9w0BAQEFAASCBKUwggShAgEAAoIBAQDE0mFQe1+651rP
YiMh1qqw/Af1tZLfZ8U3JmILNGwfYkf9bB4PYaKj1ZK3a6H9kszdsBVnfoek/bCL
nowMH1IQufaDyVP1qGV6GVlbmFBWSoyQ2bufOM+W0zSkhwoyG3dNTB5sknoEXj8f
O3uQkK5HTL+h1ARXt5DlyQltnZjAOYiZVCZyWxDalEfzLY7M/MQoZnZHzdxCAhz2
JGXKPb/DoBFP9xRT0gbt06m92UVTCIDOHu2Dyvl6d85UKMeB8f/5/CRhxdLp2Br4
zuZBpeXq9nwi+2qHGmoC/uDvbAvRVntjDwfvbFd5gmVm7n0U7IwdSUMU/fzgZaJJ
KgCeYqSrAgMBAAECggEALW05FLBE+ghnxzGpVigLoWmqFKXhzjpPJFlxi5B/3AZ9
AxqvHXG1bgbfJAJtku8M5aW8avSjLgt3ceIYBLw93qptISGYhTxmn3W2UBOphyER
rGT0jt033GHG5qpcShBYyrhk1T5BdzyhaP37mPQrpT0rhZg/oFc31DFAQdJ77PFy
DYvMHiTU0sQL+Efc5Pqq8OvypCb4IJC6ZAIYwT/rCnqOfiw99CCHPFwbN3dLtJbS
/9vkfzR5Rm7O1xYflFXKEqxt7lh0/aQAFjNl9nmM+ND+Re7r16rDm+iY3HS5/LTS
IswkCfiBcGGK8HQjz0hSIhRGq+VXyRE59yejNiCa8QKBgQD+Z/xA1WmSLS56gfoV
Vg6gUO+q7glDwY6M86Q2KnrOZhkPEuez9S2VSCI+FS2xLD09tsouR+vWgdjLx6b4
4BZOybmOw0FOBYbNyI4Fx1PykvPb6j0x/q6G30sPUSny8tq7P0vtBHvp2g7L3qJK
Bh/kq3zCX4Q8mpqhJJp3qzJZPQKBgQDGDgqXbECeD+rZuU1iBt0U2n7S7l8lQPhW
A5NdkXdAZWMcw4ebIBTMr583ieSPhCP8vckL0MpyXZdfVKx6vyXzL60Y1rNPRf0w
/SZwIpd8W7v27VdS24KuDYcgB0xyi3Ao8VKLBhOszc7ePvZjRMClx3a3eUIKfx22
xSWmKmZEBwJ/NKtSjhmgwaKY/MPsAn7OiGI5PCoLwPtRh9zpIk2pHxIEHhrL3XXk
+gL1E+VOkF+YTi6JrQs2yDIZsBaleuDpvWYGBIhn/L8oKXJb9NZPiujhk6XrBW60
szeHUqR7CtE8d4ejMG69OKzsY0i0UJ7z+2OFcLhVqDZZzQLG9/95bQKBgEYjaNrR
Kl0PlAMA3YeumJKvAiTe5/EAfjGv2HtVbZ7viNcB478q8FLAiykW+0tb54a1C0LU
8SzpOhc3nFFn6h+iLbHTLvMO/ShhLkCd73nJ3toGmVstg6zx+317ODaEbPcC51F2
mHck93K7Z3QmP/c1mTRGi/29oJ8+WCPtdgP3AoGBAMOf7vfmo+rrzO1VM3hY09Nt
yLfI7eO/slS2QeZSktoEpd74A8AMWEkKjPIz16kM+lfc/xidVrn2zvdp+gDh1+ie
XwT5IM7EAJMZejXdVqDb4dbVbL4MqnKmyL7bcLAoTyJl0t/8KGbBU/zI7ff8uwOA
8PFGvkUAzGcqva2nBRiJ
-----END PRIVATE KEY-----
"#;

    const EXPIRED_CA_PEM: &str = r#"-----BEGIN CERTIFICATE-----
MIIC5DCCAcygAwIBAgIJAK1s+3TALfEUMA0GCSqGSIb3DQEBCwUAMB8xHTAbBgNV
BAMMFHhnaXQgZXhwaXJlZCB0ZXN0IENBMB4XDTI2MTIzMDE4NDE0NVoXDTM2MTIy
NzE4NDE0NVowHzEdMBsGA1UEAwwUeGdpdCBleHBpcmVkIHRlc3QgQ0EwggEiMA0G
CSqGSIb3DQEBAQUAA4IBDwAwggEKAoIBAQCtxQu3MjfvVS4QknkBlFOo0ViElQ2x
Frg7ssPO7k1+XrPLQINhl7sU3hMqJaFgoZD1qEMNMLodI1Hc9w4o4ZOtCDBL6+Sg
+vgLcc6SrZWOybmDIqA/UXC8U/bpLUr7iGTeSC+ADOcxK/+xj4gHtd2ngIohlpdk
wpfoVjBShHvGNDIg3dJyZt+Cf7IGy40lHzumujds3c+s810UolQYTidSTtBhOH26
pzYuhjCso4NYoNAsR/U/YcdxGsfA851AEk4bDzFd94nf/CKn17OMb5afGRQHqdx1
80qoVKjOgFVFIQ3oZWTdxRY5tXFn6+Nkz7jWpbEHqnZcREzMdkGkKALZAgMBAAGj
IzAhMA8GA1UdEwEB/wQFMAMBAf8wDgYDVR0PAQH/BAQDAgEGMA0GCSqGSIb3DQEB
CwUAA4IBAQBpBjMq7kyY71QbrtZIPc99t6qeILDTaJRRklZJiBIWd+0iih0ujEna
BI/bkXQqelrqyfVqlYdoePzd9G0eH2jySwD//TBDFfbOziIRmqEcXVUFzdeGsC0s
cKgv2YFLFM3rxQXT9LpMwl9/A4spaPQDeKFqVjCs5a1jOIwoO5SiPqnJAi8IEDcv
j1+sEqE9DbM7rm39fnUnXPnGb/alOp8XupHaqIbcFPzPXAJ8an9SHfMn5RoKb+MN
mZ4/E/HXBYB9rpCbjJPbQG3vmlqcnwqXxNS5QhFQSgz3du6iv9Uh6y4hkgwPp0KD
qr3Pkawdzgq2CLKn4e0mjNplbd6WePOs
-----END CERTIFICATE-----
"#;
    const EXPIRED_LEAF_PEM: &str = r#"-----BEGIN CERTIFICATE-----
MIIDADCCAeigAwIBAgICIAAwDQYJKoZIhvcNAQELBQAwHzEdMBsGA1UEAwwUeGdp
dCBleHBpcmVkIHRlc3QgQ0EwHhcNMjAwMTAxMDAwMDAwWhcNMjEwMTAxMDAwMDAw
WjAUMRIwEAYDVQQDDAlsb2NhbGhvc3QwggEiMA0GCSqGSIb3DQEBAQUAA4IBDwAw
ggEKAoIBAQC/IjeCOAc+b7NFo6VLlbQmOSIjcNN/ypT+FY/KbIpvb8UxYvxo15KB
7uAm65WkuSKjApefI/paiO/Dymwl8eCvV6gETaEGmLdSM73SJfbMd8Urykh0W6vL
alMws2/0g4Cv97YQjAiV6zhB56/1kVjvWH2gbOl59fdoYkX/+I/n4mYaWZwU9nM1
dVko4uDgdSh3OCNTqVgJ3IjhS+2vrd46GUbIrodKDFdwej2eoda6Z3UMjIk98YJI
L/I95q6mOEc4d0Q3Gb6vuaV575kJ+xVdH1tZZiv0VKJPBBRTPORXm+Z3MY6ZjzWX
ihKFOpYBMe5mdt+OpF19zAbw6B3VdNmHAgMBAAGjUTBPMAwGA1UdEwEB/wQCMAAw
DgYDVR0PAQH/BAQDAgeAMBMGA1UdJQQMMAoGCCsGAQUFBwMBMBoGA1UdEQQTMBGC
CWxvY2FsaG9zdIcEfwAAATANBgkqhkiG9w0BAQsFAAOCAQEAp/76aHDdcSZ46MO9
CxNcGLM3pNg4yCZpREuJxsFdzkZZlAYiON2DQkE+8Xd9kT8haW8pCKbo0cc/DWBW
mY5GCRY5SAu3i4YQu9ak60oaEGwgKvAVC605fV2EYxzYMEhmoPbn+sDxwGRdM24n
0388NEdZphuv2vXKVETKWnRoS/aQXyrthJTokAhZyYDkGpS4PAk513viSp/7V/IR
sfsw3uMgQv8zSGQt+Hn1t9d8DaAETxfJUCxQ26e0wARadzKmIYHnRJ5w4d86NglA
HRAsHg+KLwCg40AYDxqst1k/lfXiACl3G+xNtow7qM1YxrAszT0QJIPbiNlvhiCX
7HCSKQ==
-----END CERTIFICATE-----
"#;
    const EXPIRED_LEAF_KEY_PEM: &str = r#"-----BEGIN PRIVATE KEY-----
MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQC/IjeCOAc+b7NF
o6VLlbQmOSIjcNN/ypT+FY/KbIpvb8UxYvxo15KB7uAm65WkuSKjApefI/paiO/D
ymwl8eCvV6gETaEGmLdSM73SJfbMd8Urykh0W6vLalMws2/0g4Cv97YQjAiV6zhB
56/1kVjvWH2gbOl59fdoYkX/+I/n4mYaWZwU9nM1dVko4uDgdSh3OCNTqVgJ3Ijh
S+2vrd46GUbIrodKDFdwej2eoda6Z3UMjIk98YJIL/I95q6mOEc4d0Q3Gb6vuaV5
75kJ+xVdH1tZZiv0VKJPBBRTPORXm+Z3MY6ZjzWXihKFOpYBMe5mdt+OpF19zAbw
6B3VdNmHAgMBAAECggEBAIYtCBizKmqrUYeGrQhVrKTUoOGOV/szBMsl6c5pyfkW
1rCn05fqFaB/R/4qjd+YU/dpX3VJdXvO+7pPxQISPe/5siprMKqH1NGxHwWCvzGk
ttbZ52k/3WcsWgArR2G4W0OsurP9Ch3shY7GjeDvSyai0XYoXvLOOAOgUZGzNZrL
PtbWoEt2fpAWi/SHT1KEWQTTtXxqlqQHOy0zBIjzfd/FJ7ToV7S2R+tu9r3fYU23
goGBqHDOcZbufUIa+7RUAak0+e62RkGSVER+S+SBEpQAMLtD5o0LzPpzUOTldbcA
BATMPz7yZ0EfbBTjtfUWexLm2hiZKVPY4F5gvLlzeBkCgYEA4B/liJSTve4a0OBY
7R1VZzp0bNxUTehkFfoQqBIj63YLPK46i0QPTPhooQX+QixM5K2tNeAcoRPmYtts
qaOSCs4gtBX3c95/BkiYmGRhzZsdP1xMCgY9GVwHszFswQl3z0anRfDgxDbg/BT5
oNRxWmGB+8Iq3tILHRwdUA8xPeUCgYEA2lEpEVYi8LbOsDfqp/4943Oi4wT0xSPn
IOvFXrX7pWRNkLMVXrwqf4/I6BsM6x0oweYiv9o8HmvekTv7IXb9pv6Arc+/kcIh
LUepNVkfSso+qvlJds8rNHJ95M/NqfdMoep9I/o9h5C7nxYphBA7f/O9qGykwKzo
6ho6uZjV4vsCgYEArvRXQpnxBseTCVDIOji2zUFVVxFbggGR95HgZMLcZVcdiH3d
V4+Gfig/zMsX4uIgGDb3SmIrFxaotqzhEz+LpoGoB8xKAZpDAE21SOi7bDvUxfwv
o3ehRGWR4TEI21ufuh9GPpO9cY4BbOaWwxRzdAE/7Z5xxsSiRlQHEdL6Nn0CgYBm
dTKF3Vv2hoTH9OYew1X+OhXW30uUfb4KGDx/r36TZ1hzsWg1FrAHP861B4TvjrbD
ESN70IroaA2DMZgxY2u1hLmVWOt6F5aEbp492D60VehFS0ssBBwtuBHXYaMOwm3n
i2oBiX548fbruXXwccHK0fRPZ/WGK2AABiFLWyv+IwKBgD3zsaL0yl++fj7pEEkq
u6vC7WmDjKAj5KnWQHCCQT+gEFstUPP02x+T7yvhTFi8HA4e32IARXv43eK1IQD5
qV+mXR32h4W+MtTd0NZoVBv2qZtCfn07NphVTDcdhbzHpoRHKfqWzAqD0YVLbqiI
YfnXPkXrW9ZSC/taVi4O2qRe
-----END PRIVATE KEY-----
"#;

    const LEAF_PIN: &str = "sha256//CPzBlElXBvQdwNw/rkIjuwvJGEmJqFtQ3GmULF629tk=";
    const WRONG_PIN: &str = "sha256//AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

    static TEMP_DIR_COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let id = TEMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("xgit-http-{}-{name}-{id}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn write(&self, name: &str, contents: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, contents).unwrap();
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn environment() -> Environment {
        let mut environment = Environment::default();
        environment.set("GIT_CONFIG_NOSYSTEM", "1");
        environment.set("GIT_CONFIG_GLOBAL", "/dev/null");
        environment.set("XDG_CONFIG_HOME", "/dev/null");
        environment.set("HOME", "/home/tester");
        environment
    }

    fn client_for(environment: &Environment, url: &str) -> Result<Client> {
        let config = Config::load(environment, None)?;
        let parsed = url::parse(url.as_bytes())?;
        Client::new(environment, &config, parsed, None)
    }

    fn request(url: &str) -> Request<'static> {
        Request {
            method: Method::Get,
            url: url::parse(url.as_bytes()).unwrap(),
            headers: Vec::new(),
            body: b"",
            initial: true,
            update_base: false,
            all_capabilities: false,
            probe: false,
            service: None,
            verbosity: 0,
        }
    }

    fn serve_http(
        listener: TcpListener,
        responses: Vec<Vec<u8>>,
    ) -> std::thread::JoinHandle<Vec<Vec<u8>>> {
        std::thread::spawn(move || {
            let mut requests = Vec::new();
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                let mut head = Vec::new();
                let mut buffer = [0u8; 1024];
                while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                    match stream.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(count) => head.extend_from_slice(&buffer[..count]),
                        Err(_) => break,
                    }
                }
                requests.push(head);
                let _ = stream.write_all(&response);
                let _ = stream.flush();
            }
            requests
        })
    }

    fn tls_server(
        listener: TcpListener,
        cert_pem: &'static str,
        key_pem: &'static str,
        response: &'static [u8],
    ) -> std::thread::JoinHandle<()> {
        let dir = TempDir::new("server");
        let cert = dir.write("cert.pem", cert_pem.as_bytes());
        let key = dir.write("key.pem", key_pem.as_bytes());
        let (certs, key) = h12tiny_tls_system::client_identity_from_pem_files(&cert, Some(&key)).unwrap();
        let provider = Arc::new(rustls_graviola::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .unwrap();
        let config = Arc::new(config);
        std::thread::spawn(move || {
            let _dir = dir;
            let Ok((stream, _)) = listener.accept() else { return };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
            let Ok(connection) = rustls::ServerConnection::new(config) else { return };
            let mut tls = rustls::StreamOwned::new(connection, stream);
            let mut head = Vec::new();
            let mut buffer = [0u8; 1024];
            while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                match tls.read(&mut buffer) {
                    Ok(0) | Err(_) => return,
                    Ok(count) => head.extend_from_slice(&buffer[..count]),
                }
            }
            let _ = tls.write_all(response);
            let _ = tls.flush();
        })
    }

    #[test]
    fn ssl_version_mapping_and_refusals() {
        assert!(parse_tls_version(None).unwrap().is_none());
        assert!(parse_tls_version(Some(b"default")).unwrap().is_none());
        assert_eq!(parse_tls_version(Some(b"tlsv1.2")).unwrap().unwrap(), TLS12_ONLY);
        assert_eq!(parse_tls_version(Some(b"tlsv1.3")).unwrap().unwrap(), TLS13_ONLY);
        for version in [b"".as_slice(), b"tlsv1", b"tlsv1.0", b"tlsv1.1", b"sslv3", b"TLSv1.2"] {
            let error = parse_tls_version(Some(version)).unwrap_err();
            assert!(matches!(error, Error::Unsupported(_)), "{version:?}: {error:?}");
        }

        let mut settings = Settings::default();
        settings.ssl_verify = false;
        settings.ssl_cipher_list = Some(b"ECDHE".to_vec());
        let error = tls_config(&settings).unwrap_err();
        assert!(matches!(error, Error::Unsupported(ref text) if text == b"http.sslCipherList"));

        for version in [None, Some(b"default".to_vec()), Some(b"tlsv1.2".to_vec()), Some(b"tlsv1.3".to_vec())] {
            let mut settings = Settings::default();
            settings.ssl_verify = false;
            settings.ssl_version = version;
            assert!(tls_config(&settings).is_ok());
        }
        let mut protected = Settings::default();
        protected.ssl_verify = false;
        protected.ssl_cert_password_protected = true;
        let error = tls_config(&protected).unwrap_err();
        assert!(matches!(error, Error::Unsupported(ref text) if text == b"password-protected http.sslCert"));
    }

    #[test]
    fn explicit_ca_loaders_fail_closed_before_request() {
        let dir = TempDir::new("ca-loaders");
        let ca = dir.write("ca.pem", CA_PEM.as_bytes());
        let mut valid = Settings::default();
        valid.ssl_ca_info = Some(ca.clone());
        assert!(tls_config(&valid).is_ok());

        let empty = dir.write("empty.pem", b"");
        let garbage = dir.write("garbage.pem", b"not a certificate");
        let corrupt = dir.write("corrupt.pem", b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n");
        for path in [dir.path().join("missing.pem"), empty, garbage, corrupt, dir.path().to_owned()] {
            let mut settings = Settings::default();
            settings.ssl_ca_info = Some(path);
            assert!(tls_config(&settings).is_err());
        }

        let ca_dir = dir.path().join("capath");
        std::fs::create_dir(&ca_dir).unwrap();
        std::fs::write(ca_dir.join("ca.pem"), CA_PEM).unwrap();
        let mut valid = Settings::default();
        valid.ssl_ca_path = Some(ca_dir.clone());
        assert!(tls_config(&valid).is_ok());

        let empty_dir = dir.path().join("empty-dir");
        std::fs::create_dir(&empty_dir).unwrap();
        let file_as_dir = dir.write("not-a-dir", b"x");
        let with_empty = dir.path().join("with-empty");
        std::fs::create_dir(&with_empty).unwrap();
        std::fs::write(with_empty.join("empty.pem"), b"").unwrap();
        let with_garbage = dir.path().join("with-garbage");
        std::fs::create_dir(&with_garbage).unwrap();
        std::fs::write(with_garbage.join("bad.pem"), b"not a certificate").unwrap();
        let with_valid_and_bad = dir.path().join("with-valid-bad");
        std::fs::create_dir(&with_valid_and_bad).unwrap();
        std::fs::write(with_valid_and_bad.join("ca.pem"), CA_PEM).unwrap();
        std::fs::write(with_valid_and_bad.join("bad.pem"), b"bad").unwrap();
        for directory in [dir.path().join("missing"), file_as_dir, empty_dir, with_empty, with_garbage, with_valid_and_bad] {
            let mut settings = Settings::default();
            settings.ssl_ca_path = Some(directory);
            assert!(tls_config(&settings).is_err());
        }

        let mut combined = Settings::default();
        combined.ssl_ca_info = Some(ca);
        combined.ssl_ca_path = Some(ca_dir);
        assert!(tls_config(&combined).is_ok());

        let mut env = environment();
        env.push_config(b"http.sslCAInfo", Some(dir.path().join("missing.pem").to_str().unwrap().as_bytes()));
        let error = client_for(&env, "https://127.0.0.1:1/repo.git").err().expect("client construction failed");
        assert!(matches!(error, Error::Fatal(ref text) if String::from_utf8_lossy(text).contains("TLS")), "{error:?}");
    }

    #[test]
    fn pin_mismatch_and_certificate_failure_are_classified() {
        let ok_response = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".as_slice();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tls_server(listener, LEAF_PEM, LEAF_KEY_PEM, ok_response);
        let url = format!("https://127.0.0.1:{port}/repo.git");
        let mut env = environment();
        env.push_config(b"http.sslVerify", Some(b"false"));
        env.push_config(b"http.pinnedPubKey", Some(WRONG_PIN.as_bytes()));
        let mut client = client_for(&env, &url).unwrap();
        let mut sink = |_: &[u8]| Ok(());
        let error = client.execute(&request(&url), &mut sink).unwrap_err();
        let message = match error {
            Error::Fatal(message) => String::from_utf8_lossy(&message).into_owned(),
            other => panic!("unexpected error: {other:?}"),
        };
        assert!(message.contains("unable to access 'https://127.0.0.1:"), "{message}");
        assert!(message.contains("pinned public key"), "{message}");
        drop(server.join());

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tls_server(listener, LEAF_PEM, LEAF_KEY_PEM, ok_response);
        let url = format!("https://127.0.0.1:{port}/repo.git");
        let mut env = environment();
        env.push_config(b"http.sslVerify", Some(b"false"));
        env.push_config(b"http.pinnedPubKey", Some(LEAF_PIN.as_bytes()));
        let mut client = client_for(&env, &url).unwrap();
        {
            let mut body = Vec::new();
            let mut sink = |chunk: &[u8]| {
                body.extend_from_slice(chunk);
                Ok(())
            };
            let response = client.execute(&request(&url), &mut sink).unwrap();
            assert_eq!(response.status, 200);
            assert_eq!(body, b"ok");
        }
        drop(server.join());

        let dir = TempDir::new("ca-pin");
        let ca = dir.write("ca.pem", CA_PEM.as_bytes());
        let ca2 = dir.write("ca2.pem", CA2_PEM.as_bytes());

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tls_server(listener, LEAF_PEM, LEAF_KEY_PEM, ok_response);
        let url = format!("https://localhost:{port}/repo.git");
        let mut env = environment();
        env.push_config(b"http.sslCAInfo", Some(ca.to_str().unwrap().as_bytes()));
        env.push_config(
            b"http.curloptResolve",
            Some(format!("localhost:{port}:127.0.0.1").as_bytes()),
        );
        let mut client = client_for(&env, &url).unwrap();
        let mut discard = |_: &[u8]| Ok(());
        let response = client.execute(&request(&url), &mut discard).unwrap();
        assert_eq!(response.status, 200);
        drop(server.join());

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tls_server(listener, LEAF_PEM, LEAF_KEY_PEM, ok_response);
        let url = format!("https://localhost:{port}/repo.git");
        let mut env = environment();
        env.push_config(b"http.sslCAInfo", Some(ca2.to_str().unwrap().as_bytes()));
        env.push_config(
            b"http.curloptResolve",
            Some(format!("localhost:{port}:127.0.0.1").as_bytes()),
        );
        let mut client = client_for(&env, &url).unwrap();
        let error = client.execute(&request(&url), &mut discard).unwrap_err();
        let message = match error {
            Error::Fatal(message) => String::from_utf8_lossy(&message).into_owned(),
            other => panic!("unexpected error: {other:?}"),
        };
        assert!(message.contains("unable to access 'https://localhost:"), "{message}");
        assert!(message.contains("TLS"), "{message}");
        drop(server.join());
    }

    #[test]
    fn expired_and_wrong_host_certificates_fail_validation() {
        let ok_response = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".as_slice();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tls_server(listener, EXPIRED_LEAF_PEM, EXPIRED_LEAF_KEY_PEM, ok_response);
        let dir = TempDir::new("expired");
        let ca = dir.write("expired-ca.pem", EXPIRED_CA_PEM.as_bytes());
        let url = format!("https://localhost:{port}/repo.git");
        let mut env = environment();
        env.push_config(b"http.sslCAInfo", Some(ca.to_str().unwrap().as_bytes()));
        env.push_config(
            b"http.curloptResolve",
            Some(format!("localhost:{port}:127.0.0.1").as_bytes()),
        );
        let mut client = client_for(&env, &url).unwrap();
        let mut sink = |_: &[u8]| Ok(());
        let error = client.execute(&request(&url), &mut sink).unwrap_err();
        let message = match error {
            Error::Fatal(message) => String::from_utf8_lossy(&message).into_owned(),
            other => panic!("unexpected error: {other:?}"),
        };
        assert!(message.contains("unable to access 'https://localhost:"), "{message}");
        assert!(message.contains("TLS"), "{message}");
        drop(server.join());

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tls_server(listener, LEAF_PEM, LEAF_KEY_PEM, ok_response);
        let dir = TempDir::new("wrong-host");
        let ca = dir.write("ca.pem", CA_PEM.as_bytes());
        let url = format!("https://wrong.example:{port}/repo.git");
        let mut env = environment();
        env.push_config(b"http.sslCAInfo", Some(ca.to_str().unwrap().as_bytes()));
        env.push_config(
            b"http.curloptResolve",
            Some(format!("wrong.example:{port}:127.0.0.1").as_bytes()),
        );
        let mut client = client_for(&env, &url).unwrap();
        let error = client.execute(&request(&url), &mut sink).unwrap_err();
        let message = match error {
            Error::Fatal(message) => String::from_utf8_lossy(&message).into_owned(),
            other => panic!("unexpected error: {other:?}"),
        };
        assert!(message.contains("unable to access 'https://wrong.example:"), "{message}");
        assert!(message.contains("TLS"), "{message}");
        drop(server.join());
    }

    #[test]
    fn matching_pin_passes_with_certificate_verification_enabled() {
        let ok_response = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".as_slice();
        let dir = TempDir::new("pin-verify");
        let ca = dir.write("ca.pem", CA_PEM.as_bytes());

        for (pin, expected) in [(LEAF_PIN.as_bytes(), true), (WRONG_PIN.as_bytes(), false)] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tls_server(listener, LEAF_PEM, LEAF_KEY_PEM, ok_response);
            let url = format!("https://localhost:{port}/repo.git");
            let mut env = environment();
            env.push_config(b"http.sslCAInfo", Some(ca.to_str().unwrap().as_bytes()));
            env.push_config(
                b"http.curloptResolve",
                Some(format!("localhost:{port}:127.0.0.1").as_bytes()),
            );
            env.push_config(b"http.pinnedPubKey", Some(pin));
            let mut client = client_for(&env, &url).unwrap();
            let mut sink = |_: &[u8]| Ok(());
            let result = client.execute(&request(&url), &mut sink);
            if expected {
                assert_eq!(result.unwrap().status, 200);
            } else {
                let message = match result.unwrap_err() {
                    Error::Fatal(message) => String::from_utf8_lossy(&message).into_owned(),
                    other => panic!("unexpected error: {other:?}"),
                };
                assert!(message.contains("pinned public key"), "{message}");
            }
            drop(server.join());
        }
    }

    #[test]
    fn basic_challenge_fills_credentials_and_retries() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = TempDir::new("credential");
        let helper = dir.write(
            "helper.sh",
            b"#!/bin/sh\nif test \"$1\" = get\nthen\n\techo username=alice\n\techo password=secret\nfi\n",
        );
        let mut permissions = std::fs::metadata(&helper).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&helper, permissions).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = serve_http(
            listener,
            vec![
                b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"example.com\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_vec(),
            ],
        );
        let url = format!("http://127.0.0.1:{port}/repo.git");
        let mut env = environment();
        env.push_config(b"credential.helper", Some(helper.to_str().unwrap().as_bytes()));
        let mut client = client_for(&env, &url).unwrap();
        let mut body = Vec::new();
        let mut sink = |chunk: &[u8]| {
            body.extend_from_slice(chunk);
            Ok(())
        };
        let response = client.execute(&request(&url), &mut sink).unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(body, b"ok");
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        let first = String::from_utf8_lossy(&requests[0]).to_ascii_lowercase();
        let second = String::from_utf8_lossy(&requests[1]).to_ascii_lowercase();
        assert!(!first.contains("authorization:"), "{first}");
        assert!(second.contains("authorization: basic"), "{second}");
        assert_eq!(client.auth.username.as_deref(), Some(&b"alice"[..]));
        assert_eq!(client.auth.password.as_deref(), Some(&b"secret"[..]));
    }

    #[test]
    fn only_rpc_upload_services_are_retried() {
        let mut req = request("http://127.0.0.1/repo.git");
        assert!(request_can_retry(&req));
        req.service = Some(b"git-upload-pack".to_vec());
        assert!(request_can_retry(&req));
        req.service = Some(b"git-upload-archive".to_vec());
        assert!(request_can_retry(&req));
        req.service = Some(b"git-receive-pack".to_vec());
        assert!(!request_can_retry(&req));
    }

    #[test]
    fn gzip_request_body_round_trips() {
        let input: Vec<u8> = b"want 1234567890abcdef refs/heads/main\n"
            .iter()
            .copied()
            .cycle()
            .take(4096)
            .collect();
        let compressed = gzip_request_body(&input).unwrap();
        assert!(compressed.len() < input.len());
        let mut inflate = zlib_rs::Inflate::new(true, 31);
        let mut out = vec![0u8; input.len() + 1];
        let status = inflate
            .decompress(&compressed, &mut out, zlib_rs::InflateFlush::NoFlush)
            .unwrap();
        assert_eq!(status, zlib_rs::Status::StreamEnd);
        assert_eq!(inflate.total_in(), compressed.len() as u64);
        assert_eq!(&out[..inflate.total_out() as usize], input.as_slice());
    }

    #[test]
    fn negotiate_challenge_scheme_is_recognized_case_insensitively() {
        assert!(offers_negotiate(&[
            b"Basic realm=\"example.com\"".to_vec(),
            b"NeGoTiAtE".to_vec(),
        ]));
        assert!(!offers_negotiate(&[
            b"Basic realm=\"example.com\"".to_vec(),
            b"Bearer authorize_uri=\"id.example.com\"".to_vec(),
        ]));
    }

    #[test]
    fn redirect_policy_respects_follow_and_strips_authorization_across_hosts() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = serve_http(
            listener,
            vec![b"HTTP/1.1 302 Found\r\nLocation: /next\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()],
        );
        let url = format!("http://127.0.0.1:{port}/start");
        let mut env = environment();
        env.push_config(b"http.followRedirects", Some(b"false"));
        let mut client = client_for(&env, &url).unwrap();
        let mut sink = |_: &[u8]| Ok(());
        let response = client.execute(&request(&url), &mut sink).unwrap();
        assert_eq!(response.status, 302);
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 1);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = serve_http(
            listener,
            vec![
                format!("HTTP/1.1 302 Found\r\nLocation: http://localhost:{port}/second\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes(),
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_vec(),
            ],
        );
        let url = format!("http://127.0.0.1:{port}/start");
        let mut env = environment();
        env.push_config(
            b"http.curloptResolve",
            Some(format!("localhost:{port}:127.0.0.1").as_bytes()),
        );
        let mut client = client_for(&env, &url).unwrap();
        client.auth.username = Some(b"user".to_vec());
        client.auth.password = Some(b"pass".to_vec());
        let mut body = Vec::new();
        let mut sink = |chunk: &[u8]| {
            body.extend_from_slice(chunk);
            Ok(())
        };
        let response = client.execute(&request(&url), &mut sink).unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(body, b"ok");
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        let first = String::from_utf8_lossy(&requests[0]).to_ascii_lowercase();
        let second = String::from_utf8_lossy(&requests[1]).to_ascii_lowercase();
        assert!(first.contains("authorization: basic"), "{first}");
        assert!(!second.contains("authorization:"), "{second}");
    }

    #[test]
    fn socks_and_https_proxies_are_refused() {
        for (proxy, expected) in [
            ("socks4://127.0.0.1:1080", b"the SOCKS proxy protocol".as_slice()),
            ("socks4a://127.0.0.1:1080", b"the SOCKS proxy protocol".as_slice()),
            ("socks5://127.0.0.1:1080", b"the SOCKS proxy protocol".as_slice()),
            ("socks5h://127.0.0.1:1080", b"the SOCKS proxy protocol".as_slice()),
            ("https://127.0.0.1:8443", b"TLS to an https proxy".as_slice()),
        ] {
            let mut env = environment();
            env.push_config(b"http.proxy", Some(proxy.as_bytes()));
            let url = "http://example.invalid/repo.git";
            let mut client = client_for(&env, url).unwrap();
            let mut sink = |_: &[u8]| Ok(());
            let error = client.execute(&request(url), &mut sink).unwrap_err();
            assert!(
                matches!(&error, Error::Unsupported(text) if text == expected),
                "{proxy}: {error:?}"
            );
        }
    }

    #[test]
    fn interrupted_stream_reports_unexpected_eof() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = serve_http(
            listener,
            vec![b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nabc".to_vec()],
        );
        let url = format!("http://127.0.0.1:{port}/stream");
        let env = environment();
        let mut client = client_for(&env, &url).unwrap();
        let mut body = Vec::new();
        let mut sink = |chunk: &[u8]| {
            body.extend_from_slice(chunk);
            Ok(())
        };
        let error = client.execute(&request(&url), &mut sink).unwrap_err();
        let message = match error {
            Error::Fatal(message) => String::from_utf8_lossy(&message).into_owned(),
            other => panic!("unexpected error: {other:?}"),
        };
        assert!(message.contains("unable to access 'http://127.0.0.1:"), "{message}");
        assert!(message.contains("the remote end hung up unexpectedly"), "{message}");
        assert_eq!(body, b"abc");
        drop(server.join());
    }

    #[test]
    fn trace_redacts_credentials_and_cookies() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = serve_http(
            listener,
            vec![b"HTTP/1.1 200 OK\r\nSet-Cookie: Foo=1\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_vec()],
        );
        let dir = TempDir::new("trace");
        let trace_path = dir.path().join("trace");
        let url = format!("http://127.0.0.1:{port}/repo.git");
        let mut env = environment();
        env.set("GIT_TRACE_CURL", trace_path.to_str().unwrap());
        let mut client = client_for(&env, &url).unwrap();
        client.auth.username = Some(b"user".to_vec());
        client.auth.password = Some(b"pass".to_vec());
        let mut sink = |_: &[u8]| Ok(());
        assert_eq!(client.execute(&request(&url), &mut sink).unwrap().status, 200);
        drop(server.join());
        drop(client);
        let trace = std::fs::read_to_string(&trace_path).unwrap();
        let lowered = trace.to_ascii_lowercase();
        assert!(trace.contains("Authorization: Basic <redacted>"), "{trace}");
        assert!(!trace.contains("dXNlcjpwYXNz"), "{trace}");
        assert!(lowered.contains("set-cookie: foo=<redacted>"), "{trace}");
        assert!(!lowered.contains("foo=1"), "{trace}");
    }

    #[test]
    fn credentials_do_not_appear_in_errors() {
        let url = "http://alice:s3cret@127.0.0.1:1/repo.git";
        let env = environment();
        let mut client = client_for(&env, url).unwrap();
        let mut sink = |_: &[u8]| Ok(());
        let error = client.execute(&request(url), &mut sink).unwrap_err();
        let message = match error {
            Error::Fatal(message) => String::from_utf8_lossy(&message).into_owned(),
            other => panic!("unexpected error: {other:?}"),
        };
        assert!(message.contains("unable to access 'http://127.0.0.1:1/repo.git'"), "{message}");
        assert!(!message.contains("s3cret"), "{message}");
        assert!(!message.contains("alice"), "{message}");
    }
}
