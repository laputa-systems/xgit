//! Reading `trailer.*` configuration.

use crate::config::{self, Config};

use super::{
    Conf, Settings, config_error_nonbool, parse_if_exists, parse_if_missing, parse_where, warn,
};
use crate::Result;

impl Settings {
    pub(crate) fn load(config: &Config, comment_line: &[u8]) -> Result<Self> {
        let mut settings = Self {
            default_conf: Conf::default_conf(),
            items: Vec::new(),
            separators: b":".to_vec(),
            comment_line: comment_line.to_vec(),
        };
        for entry in config.entries() {
            let Some((None, variable)) = config::split_key(&entry.key, "trailer") else {
                continue;
            };
            let value = match entry.value.as_deref() {
                Some(value) => value,
                None => continue,
            };
            if variable.eq_ignore_ascii_case(b"where") {
                if let Some(where_) = parse_where(value) {
                    settings.default_conf.where_ = where_;
                } else {
                    warn(&[
                        b"unknown value '",
                        value,
                        b"' for key '",
                        &entry.key,
                        b"'",
                    ]
                    .concat());
                }
            } else if variable.eq_ignore_ascii_case(b"ifexists") {
                if let Some(if_exists) = parse_if_exists(value) {
                    settings.default_conf.if_exists = if_exists;
                } else {
                    warn(&[b"unknown value '", value, b"' for key '", &entry.key, b"'"].concat());
                }
            } else if variable.eq_ignore_ascii_case(b"ifmissing") {
                if let Some(if_missing) = parse_if_missing(value) {
                    settings.default_conf.if_missing = if_missing;
                } else {
                    warn(&[b"unknown value '", value, b"' for key '", &entry.key, b"'"].concat());
                }
            } else if variable.eq_ignore_ascii_case(b"separators") {
                if entry.value.is_none() {
                    return Err(config_error_nonbool(&entry.key));
                }
                settings.separators = value.to_vec();
            }
        }
        for entry in config.entries() {
            let Some((Some(name), variable)) = config::split_key(&entry.key, "trailer") else {
                continue;
            };
            let kind = if variable.eq_ignore_ascii_case(b"key") {
                1
            } else if variable.eq_ignore_ascii_case(b"command") {
                2
            } else if variable.eq_ignore_ascii_case(b"cmd") {
                3
            } else if variable.eq_ignore_ascii_case(b"where") {
                4
            } else if variable.eq_ignore_ascii_case(b"ifexists") {
                5
            } else if variable.eq_ignore_ascii_case(b"ifmissing") {
                6
            } else {
                continue;
            };
            let index = match settings.items.iter().position(|item| item.name.eq_ignore_ascii_case(name)) {
                Some(index) => index,
                None => {
                    let mut conf = settings.default_conf.clone();
                    conf.name = name.to_vec();
                    settings.items.push(conf);
                    settings.items.len() - 1
                }
            };
            let item = &mut settings.items[index];
            let value = entry.value.as_deref();
            match kind {
                1 => match value {
                    None => return Err(config_error_nonbool(&entry.key)),
                    Some(value) => item.key = Some(value.to_vec()),
                },
                2 => match value {
                    None => return Err(config_error_nonbool(&entry.key)),
                    Some(value) => item.command = Some(value.to_vec()),
                },
                3 => match value {
                    None => return Err(config_error_nonbool(&entry.key)),
                    Some(value) => item.cmd = Some(value.to_vec()),
                },
                4 => {
                    let text = value.unwrap_or_default();
                    if let Some(where_) = parse_where(text) {
                        item.where_ = where_;
                    } else {
                        warn(&[
                            b"unknown value '",
                            text,
                            b"' for key '",
                            &entry.key,
                            b"'",
                        ]
                        .concat());
                    }
                }
                5 => {
                    let text = value.unwrap_or_default();
                    if let Some(if_exists) = parse_if_exists(text) {
                        item.if_exists = if_exists;
                    } else {
                        warn(&[
                            b"unknown value '",
                            text,
                            b"' for key '",
                            &entry.key,
                            b"'",
                        ]
                        .concat());
                    }
                }
                6 => {
                    let text = value.unwrap_or_default();
                    if let Some(if_missing) = parse_if_missing(text) {
                        item.if_missing = if_missing;
                    } else {
                        warn(&[
                            b"unknown value '",
                            text,
                            b"' for key '",
                            &entry.key,
                            b"'",
                        ]
                        .concat());
                    }
                }
                _ => {}
            }
        }
        Ok(settings)
    }
}

/// The token a configured or parsed item becomes in the output.
pub(crate) fn token_from_item(conf: &Conf, token: Option<Vec<u8>>) -> Vec<u8> {
    if let Some(key) = &conf.key {
        return key.clone();
    }
    match token {
        Some(token) => token,
        None => conf.name.clone(),
    }
}
