//! Reading `credential.*` settings, including URL-matched subsections.
//! Ported from upstream `credential.c` and `urlmatch.c`.

use crate::config::{Config, parse_bool};
use crate::error::message;
use crate::odb::Notices;
use crate::url;
use crate::{Error, Result};

use super::{Credential, format, from_potentially_partial_url, matches};

fn proto_is_http(protocol: Option<&[u8]>) -> bool {
    matches!(protocol, Some(b"https" | b"http"))
}

fn match_partial_url(url: &[u8], c: &Credential, notices: &Notices) -> bool {
    let mut want = Credential::new();
    let matched = if from_potentially_partial_url(&mut want, url, notices) {
        matches(&want, c, false)
    } else {
        notices.warning(message([
            &"skipping credential lookup for key: credential." as _,
            &url as _,
        ]));
        false
    };
    want.clear();
    matched
}

/// Upstream `urlmatch_config_entry` with `select_all`: whether this entry applies.
fn entry_matches(config_url: &[u8], c: &Credential, normalized: Option<&url::UrlInfo>, notices: &Notices) -> bool {
    match url::url_normalize_pattern(config_url) {
        Ok(pattern) => normalized.is_some_and(|url| url::match_urls(url, &pattern).is_some()),
        Err(_) => match_partial_url(config_url, c, notices),
    }
}

/// Upstream `git_config_bool` for a named key.
fn boolean(key: &[u8], value: &[u8]) -> Result<bool> {
    parse_bool(value).ok_or_else(|| {
        Error::fatal(message([
            &"bad boolean config value '" as _,
            &value as _,
            &"' for '" as _,
            &key as _,
            &"'" as _,
        ]))
    })
}

/// Upstream `credential_config_callback`; `false` stops reading configuration.
fn apply_one(c: &mut Credential, key_name: &[u8], full_key: &[u8], value: Option<&[u8]>, notices: &Notices) -> Result<bool> {
    let Some(value) = value else {
        let key = [&b"credential."[..], key_name].concat();
        notices.error(message([&"missing value for '" as _, &key as _, &"'" as _]));
        return Ok(false);
    };
    match key_name {
        b"helper" => {
            if value.is_empty() {
                c.helpers.clear();
            } else {
                c.helpers.push(value.to_vec());
            }
        }
        b"username" => {
            if !c.username_from_proto {
                c.username = Some(value.to_vec());
            }
        }
        b"usehttppath" => c.use_http_path = boolean(full_key, value)?,
        b"sanitizeprompt" => c.sanitize_prompt = boolean(full_key, value)?,
        b"protectprotocol" => c.protect_protocol = boolean(full_key, value)?,
        _ => {}
    }
    Ok(true)
}

/// Upstream `credential_apply_config`.
pub fn apply_config(c: &mut Credential, config: &Config, notices: &Notices) -> Result<()> {
    if c.host.is_none() {
        return Err(Error::fatal("refusing to work with credential missing host field"));
    }
    if c.protocol.is_none() {
        return Err(Error::fatal("refusing to work with credential missing protocol field"));
    }
    if c.configured {
        return Ok(());
    }

    let mut url_text = Vec::new();
    format(c, &mut url_text);
    let normalized = url::url_normalize(&url_text).ok();

    for entry in config.entries() {
        let Some(rest) = entry.key.strip_prefix(b"credential.") else { continue };
        let (key_name, matched) = match rest.iter().rposition(|&byte| byte == b'.') {
            Some(dot) => {
                let config_url = &rest[..dot];
                let matched = entry_matches(config_url, c, normalized.as_ref(), notices);
                (&rest[dot + 1..], matched)
            }
            None => (rest, true),
        };
        if !matched {
            continue;
        }
        let full_key = [&b"credential."[..], key_name].concat();
        if !apply_one(c, key_name, &full_key, entry.value.as_deref(), notices)? {
            break;
        }
    }

    c.configured = true;
    if !c.use_http_path && proto_is_http(c.protocol.as_deref()) {
        c.path = None;
    }
    Ok(())
}

/// Upstream `repo_config_get_maybe_bool`: `None` when the value is not a bool or integer.
pub fn maybe_bool(entry: &crate::config::Entry) -> Option<bool> {
    entry.value.as_deref().map_or(Some(true), parse_bool)
}
