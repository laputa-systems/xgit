//! `http.*` settings for one base URL, including URL-specific subsections.
//!
//! Ported from upstream `http.c` (`http_options`, `http_init`) and `urlmatch.c`.

use std::path::PathBuf;

use h12tiny_tls_system::SpkiPin;

use crate::config::{Config, Entry, split_key};
use crate::environment::Environment;
use crate::url::{UrlInfo, UrlMatchItem, compare_matches, match_urls, url_normalize, url_normalize_pattern};
use crate::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Follow {
    None,
    Initial,
    Always,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProactiveAuth {
    None,
    Auto,
    Basic,
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub post_buffer: usize,
    pub follow: Follow,
    pub extra_headers: Vec<Vec<u8>>,
    pub user_agent: Option<Vec<u8>>,
    pub cookie_file: Option<PathBuf>,
    pub cookie_file_set: bool,
    pub save_cookies: bool,
    pub proxy: Option<Vec<u8>>,
    pub proxy_auth_method: Option<Vec<u8>>,
    pub no_proxy: Option<Vec<u8>>,
    pub ssl_verify: bool,
    pub ssl_ca_info: Option<PathBuf>,
    pub ssl_ca_path: Option<PathBuf>,
    pub ssl_cert: Option<PathBuf>,
    pub ssl_key: Option<PathBuf>,
    pub ssl_cert_password_protected: bool,
    pub ssl_version: Option<Vec<u8>>,
    pub ssl_cipher_list: Option<Vec<u8>>,
    pub ssl_try: bool,
    pub pinned_pubkey: Option<Vec<SpkiPin>>,
    pub proactive_auth: ProactiveAuth,
    pub empty_auth: Option<bool>,
    pub retry_after: i64,
    pub max_retries: i64,
    pub max_retry_time: i64,
    pub retry_status_codes: Option<Vec<u8>>,
    pub low_speed_limit: i64,
    pub low_speed_time: i64,
    pub http_version: Option<Vec<u8>>,
    pub curlopt_resolve: Vec<Vec<u8>>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            post_buffer: 16 * 65520,
            follow: Follow::Initial,
            extra_headers: Vec::new(),
            user_agent: None,
            cookie_file: None,
            cookie_file_set: false,
            save_cookies: false,
            proxy: None,
            proxy_auth_method: None,
            no_proxy: None,
            ssl_verify: true,
            ssl_ca_info: None,
            ssl_ca_path: None,
            ssl_cert: None,
            ssl_key: None,
            ssl_cert_password_protected: false,
            ssl_version: None,
            ssl_cipher_list: None,
            ssl_try: false,
            pinned_pubkey: None,
            proactive_auth: ProactiveAuth::None,
            empty_auth: None,
            retry_after: 10,
            max_retries: 0,
            max_retry_time: 300,
            retry_status_codes: None,
            low_speed_limit: 0,
            low_speed_time: 0,
            http_version: None,
            curlopt_resolve: Vec::new(),
        }
    }
}

fn env_bytes(environment: &Environment, name: &str) -> Option<Vec<u8>> {
    environment.get(name).map(|value| value.as_encoded_bytes().to_vec())
}

fn env_integer(environment: &Environment, name: &str) -> Option<i64> {
    let text = env_bytes(environment, name)?;
    let text = std::str::from_utf8(&text).ok()?;
    text.trim().parse::<i64>().ok()
}

fn bool_value(entry: &Entry) -> Result<bool> {
    entry.flag()
}

fn path_value(entry: &Entry, environment: &Environment) -> Result<Option<PathBuf>> {
    entry.path(environment)
}

fn malformed_pin(value: &[u8]) -> Error {
    Error::fatal(format!(
        "malformed http.pinnedPubKey value '{}'",
        String::from_utf8_lossy(value)
    ))
}

fn pinned_pubkey_value(entry: &Entry, environment: &Environment) -> Result<Option<Vec<SpkiPin>>> {
    let value = entry.string()?;
    let without_optional = value.strip_prefix(b":(optional)").unwrap_or(value);
    if without_optional.starts_with(b"sha256//") {
        if without_optional.len() != value.len() {
            return Err(malformed_pin(value));
        }
        let mut pins = Vec::new();
        for token in value.split(|&byte| byte == b';') {
            let text = std::str::from_utf8(token).map_err(|_| malformed_pin(value))?;
            let pin = SpkiPin::parse_sha256_base64(text).map_err(|_| malformed_pin(value))?;
            pins.push(pin);
        }
        return Ok(Some(pins));
    }
    let Some(path) = path_value(entry, environment)? else { return Ok(None) };
    let pin = SpkiPin::from_public_key_file(&path).map_err(|error| {
        Error::fatal(format!(
            "unable to load pinned public key file {}: {error}",
            path.display()
        ))
    })?;
    Ok(Some(vec![pin]))
}

impl Settings {
    pub fn load(environment: &Environment, config: &Config, base_url: &[u8]) -> Result<Self> {
        let normalized: Option<UrlInfo> = url_normalize(base_url).ok();
        let mut candidates: Vec<(Option<UrlMatchItem>, usize, &Entry)> = Vec::new();
        for (index, entry) in config.entries().iter().enumerate() {
            let Some((subsection, name)) = split_key(&entry.key, "http") else { continue };
            let _ = name;
            match subsection {
                None => candidates.push((None, index, entry)),
                Some(sub) => {
                    let Ok(pattern) = url_normalize_pattern(sub) else { continue };
                    let Some(url) = &normalized else { continue };
                    if let Some(item) = match_urls(url, &pattern) {
                        candidates.push((Some(item), index, entry));
                    }
                }
            }
        }
        candidates.sort_by(|(left, left_index, _), (right, right_index, _)| {
            let specificity = match (left, right) {
                (Some(left), Some(right)) => compare_matches(left, right),
                (Some(_), None) => std::cmp::Ordering::Greater,
                (None, Some(_)) => std::cmp::Ordering::Less,
                (None, None) => std::cmp::Ordering::Equal,
            };
            specificity.then(left_index.cmp(right_index))
        });
        let mut settings = Settings::default();
        for (_, _, entry) in candidates {
            let name = &entry.key[entry.key.iter().rposition(|&byte| byte == b'.').unwrap_or(0) + 1..];
            settings.apply(environment, name, entry)?;
        }
        settings.apply_environment(environment)?;
        if let Some(version) = &settings.http_version
            && version != b"HTTP/1.1"
        {
            return Err(Error::unsupported(format!(
                "http.version {}",
                String::from_utf8_lossy(version)
            )));
        }
        Ok(settings)
    }

    fn apply(&mut self, environment: &Environment, name: &[u8], entry: &Entry) -> Result<()> {
        match name {
            b"postbuffer" => {
                let value = entry.integer()?;
                if value < 0 {
                    warning("negative value for http.postBuffer; defaulting to 65520");
                    self.post_buffer = 65520;
                } else if value < 65520 {
                    self.post_buffer = 65520;
                } else {
                    self.post_buffer = usize::try_from(value).unwrap_or(usize::MAX);
                }
            }
            b"followredirects" => {
                let value = entry.value.as_deref().unwrap_or_default();
                if value == b"initial" {
                    self.follow = Follow::Initial;
                } else if bool_value(entry)? {
                    self.follow = Follow::Always;
                } else {
                    self.follow = Follow::None;
                }
            }
            b"extraheader" => {
                let value = entry.string()?;
                if value.is_empty() {
                    self.extra_headers.clear();
                } else {
                    self.extra_headers.push(value.to_vec());
                }
            }
            b"useragent" => self.user_agent = Some(entry.string()?.to_vec()),
            b"cookiefile" => {
                self.cookie_file = path_value(entry, environment)?;
                self.cookie_file_set = true;
            }
            b"savecookies" => self.save_cookies = bool_value(entry)?,
            b"proxy" => self.proxy = Some(entry.string()?.to_vec()),
            b"proxyauthmethod" => self.proxy_auth_method = Some(entry.string()?.to_vec()),
            b"sslverify" => self.ssl_verify = bool_value(entry)?,
            b"sslcainfo" => self.ssl_ca_info = path_value(entry, environment)?,
            b"sslcapath" => self.ssl_ca_path = path_value(entry, environment)?,
            b"sslcert" => self.ssl_cert = path_value(entry, environment)?,
            b"sslkey" => self.ssl_key = path_value(entry, environment)?,
            b"sslcertpasswordprotected" => self.ssl_cert_password_protected = bool_value(entry)?,
            b"sslversion" => self.ssl_version = Some(entry.string()?.to_vec()),
            b"sslcipherlist" => self.ssl_cipher_list = Some(entry.string()?.to_vec()),
            b"ssltry" => self.ssl_try = bool_value(entry)?,
            b"pinnedpubkey" => self.pinned_pubkey = pinned_pubkey_value(entry, environment)?,
            b"proactiveauth" => {
                let value = entry.string()?;
                self.proactive_auth = match value {
                    b"auto" => ProactiveAuth::Auto,
                    b"basic" => ProactiveAuth::Basic,
                    b"none" => ProactiveAuth::None,
                    _ => {
                        warning("Unknown value for http.proactiveauth");
                        self.proactive_auth
                    }
                };
            }
            b"emptyauth" => {
                let value = entry.value.as_deref().unwrap_or_default();
                self.empty_auth = if value == b"auto" {
                    None
                } else {
                    Some(bool_value(entry)?)
                };
            }
            b"retryafter" => self.retry_after = entry.integer()?,
            b"maxretries" => self.max_retries = entry.integer()?,
            b"maxretrytime" => self.max_retry_time = entry.integer()?,
            b"retrystatuscodes" => self.retry_status_codes = Some(entry.string()?.to_vec()),
            b"lowspeedlimit" => self.low_speed_limit = entry.integer()?,
            b"lowspeedtime" => self.low_speed_time = entry.integer()?,
            b"version" => self.http_version = Some(entry.string()?.to_vec()),
            b"curloptresolve" => {
                let value = entry.string()?;
                if value.is_empty() {
                    self.curlopt_resolve.clear();
                } else {
                    self.curlopt_resolve.push(value.to_vec());
                }
            }
            b"proxysslcert" | b"proxysslkey" | b"proxysslcainfo" | b"proxysslcertpasswordprotected" | b"schannelcheckrevoke"
            | b"schannelusesslcainfo" | b"sslbackend" | b"sslcerttype" | b"sslkeytype" | b"delegation" => {
                return Err(Error::unsupported(format!(
                    "the http.{} setting",
                    String::from_utf8_lossy(name)
                )));
            }
            _ => {}
        }
        Ok(())
    }

    fn apply_environment(&mut self, environment: &Environment) -> Result<()> {
        if environment.get("GIT_SSL_NO_VERIFY").is_some() {
            self.ssl_verify = false;
        }
        if let Some(value) = env_bytes(environment, "GIT_SSL_CERT") {
            self.ssl_cert = Some(PathBuf::from(String::from_utf8_lossy(&value).as_ref()));
        }
        if let Some(value) = env_bytes(environment, "GIT_SSL_KEY") {
            self.ssl_key = Some(PathBuf::from(String::from_utf8_lossy(&value).as_ref()));
        }
        if let Some(value) = env_bytes(environment, "GIT_SSL_CAINFO") {
            self.ssl_ca_info = Some(PathBuf::from(String::from_utf8_lossy(&value).as_ref()));
        }
        if let Some(value) = env_bytes(environment, "GIT_SSL_CAPATH") {
            self.ssl_ca_path = Some(PathBuf::from(String::from_utf8_lossy(&value).as_ref()));
        }
        if let Some(value) = env_bytes(environment, "GIT_HTTP_USER_AGENT") {
            self.user_agent = Some(value);
        }
        if let Some(value) = env_integer(environment, "GIT_HTTP_RETRY_AFTER") {
            self.retry_after = value;
        }
        if let Some(value) = env_integer(environment, "GIT_HTTP_MAX_RETRIES") {
            self.max_retries = value;
        }
        if let Some(value) = env_integer(environment, "GIT_HTTP_MAX_RETRY_TIME") {
            self.max_retry_time = value;
        }
        if let Some(value) = env_bytes(environment, "GIT_HTTP_RETRY_STATUS_CODES") {
            self.retry_status_codes = Some(value);
        }
        if let Some(value) = env_integer(environment, "GIT_HTTP_LOW_SPEED_LIMIT") {
            self.low_speed_limit = value;
        }
        if let Some(value) = env_integer(environment, "GIT_HTTP_LOW_SPEED_TIME") {
            self.low_speed_time = value;
        }
        if let Some(value) = env_bytes(environment, "GIT_SSL_VERSION") {
            self.ssl_version = Some(value);
        }
        if let Some(value) = env_bytes(environment, "GIT_SSL_CIPHER_LIST") {
            self.ssl_cipher_list = Some(value);
        }
        Ok(())
    }

    /// Applies the proxy environment fallbacks, whose choice depends on the target scheme.
    pub fn resolve_proxy(&mut self, environment: &Environment, tls: bool) {
        if self.proxy.is_some() {
            return;
        }
        let mut value = if tls {
            env_bytes(environment, "HTTPS_PROXY").or_else(|| env_bytes(environment, "https_proxy"))
        } else {
            env_bytes(environment, "http_proxy")
        };
        if value.is_none() {
            value = env_bytes(environment, "ALL_PROXY").or_else(|| env_bytes(environment, "all_proxy"));
        }
        if value.is_some() {
            self.proxy = value;
            self.no_proxy = env_bytes(environment, "NO_PROXY").or_else(|| env_bytes(environment, "no_proxy"));
        }
    }
}

fn warning(text: &str) {
    let mut line = b"warning: ".to_vec();
    line.extend_from_slice(text.as_bytes());
    line.push(b'\n');
    let _ = std::io::Write::write_all(&mut std::io::stderr().lock(), &line);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn environment() -> Environment {
        let mut environment = Environment::default();
        environment.set("GIT_CONFIG_NOSYSTEM", "1");
        environment.set("GIT_CONFIG_GLOBAL", "/dev/null");
        environment.set("XDG_CONFIG_HOME", "/dev/null");
        environment.set("HOME", "/home/tester");
        environment
    }

    fn load(environment: &mut Environment) -> Result<Settings> {
        let config = Config::load(environment, None)?;
        Settings::load(environment, &config, b"https://example.com/repo.git")
    }

    const LEAF_PUB_PEM: &str = r#"-----BEGIN PUBLIC KEY-----
MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAxNJhUHtfuudaz2IjIdaq
sPwH9bWS32fFNyZiCzRsH2JH/WweD2Gio9WSt2uh/ZLM3bAVZ36HpP2wi56MDB9S
ELn2g8lT9ahlehlZW5hQVkqMkNm7nzjPltM0pIcKMht3TUwebJJ6BF4/Hzt7kJCu
R0y/odQEV7eQ5ckJbZ2YwDmImVQmclsQ2pRH8y2OzPzEKGZ2R83cQgIc9iRlyj2/
w6ART/cUU9IG7dOpvdlFUwiAzh7tg8r5enfOVCjHgfH/+fwkYcXS6dga+M7mQaXl
6vZ8IvtqhxpqAv7g72wL0VZ7Yw8H72xXeYJlZu59FOyMHUlDFP384GWiSSoAnmKk
qwIDAQAB
-----END PUBLIC KEY-----
"#;

    fn temp_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("xgit-http-config-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn pinned_pubkey_accepts_hashes_and_paths() {
        let expected = SpkiPin::parse_sha256_base64("sha256//SExYpFMrZ5FZcOgr+mOBTxpe26FFDkDj5nJmHQz0BS8=").unwrap();
        let mut hashes = environment();
        hashes.push_config(b"http.pinnedPubKey", Some(b"sha256//SExYpFMrZ5FZcOgr+mOBTxpe26FFDkDj5nJmHQz0BS8="));
        let pins = load(&mut hashes).unwrap().pinned_pubkey.unwrap();
        assert_eq!(pins.len(), 1);
        assert_eq!(pins[0].digest(), expected.digest());

        let mut hashes = environment();
        hashes.push_config(
            b"http.pinnedPubKey",
            Some(b"sha256//SExYpFMrZ5FZcOgr+mOBTxpe26FFDkDj5nJmHQz0BS8=;sha256//ovcGeqPjtWfvLWTNF+zAT5bj1Qhr4Gtl44Xs8+sQAP0="),
        );
        assert_eq!(load(&mut hashes).unwrap().pinned_pubkey.unwrap().len(), 2);

        let dir = temp_dir("pin-path");
        std::fs::write(dir.join("pin.pem"), LEAF_PUB_PEM).unwrap();
        let mut path = environment();
        path.set("HOME", dir.to_str().unwrap());
        path.push_config(b"http.pinnedPubKey", Some(b"~/pin.pem"));
        let pins = load(&mut path).unwrap().pinned_pubkey.unwrap();
        assert_eq!(pins, vec![SpkiPin::from_public_key_file(&dir.join("pin.pem")).unwrap()]);
        let _ = std::fs::remove_dir_all(&dir);

        let mut optional_hash = environment();
        optional_hash.push_config(b"http.pinnedPubKey", Some(b":(optional)sha256//SExYpFMrZ5FZcOgr+mOBTxpe26FFDkDj5nJmHQz0BS8="));
        assert!(load(&mut optional_hash).is_err());
    }

    #[test]
    fn malformed_pinned_pubkeys_fail_closed() {
        let dir = temp_dir("pin-bad");
        let missing = dir.join("missing.pem");
        std::fs::write(dir.join("garbage.pem"), b"not a public key").unwrap();
        for value in [
            b"".as_slice(),
            b"sha256//",
            b"sha256//AAAA",
            b"sha256//*******************************************=",
            b"md5//SExYpFMrZ5FZcOgr+mOBTxpe26FFDkDj5nJmHQz0BS8=",
            b"sha256//SExYpFMrZ5FZcOgr+mOBTxpe26FFDkDj5nJmHQz0BS8=;",
            b"sha256//SExYpFMrZ5FZcOgr+mOBTxpe26FFDkDj5nJmHQz0BS8=;garbage",
        ] {
            let mut env = environment();
            env.push_config(b"http.pinnedPubKey", Some(value));
            assert!(load(&mut env).is_err(), "{:?} was accepted", String::from_utf8_lossy(value));
        }
        for path in [missing, dir.join("garbage.pem"), dir.clone()] {
            let mut env = environment();
            env.push_config(b"http.pinnedPubKey", Some(path.to_str().unwrap().as_bytes()));
            assert!(load(&mut env).is_err(), "{} was accepted", path.display());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tls_settings_keep_paths_and_versions() {
        let mut env = environment();
        env.push_config(b"http.sslCAInfo", Some(b"~/ca.pem"));
        env.push_config(b"http.sslCAPath", Some(b"/etc/ca"));
        env.push_config(b"http.sslVersion", Some(b"tlsv1.2"));
        env.push_config(b"http.sslVerify", Some(b"false"));
        let settings = load(&mut env).unwrap();
        assert_eq!(settings.ssl_ca_info, Some(PathBuf::from("/home/tester/ca.pem")));
        assert_eq!(settings.ssl_ca_path, Some(PathBuf::from("/etc/ca")));
        assert_eq!(settings.ssl_version.as_deref(), Some(b"tlsv1.2".as_slice()));
        assert!(!settings.ssl_verify);
    }
}
