//! The `promisor-remote` protocol v2 capability: what a server advertises and how a
//! client accepts it. Ported from upstream `promisor-remote.c`.

use std::io::Write as _;

use crate::config::{Config, Pattern};
use crate::environment::Environment;
use crate::list_objects::FilterOptions;
use crate::oid::HashKind;
use crate::repository::Repository;
use crate::url::{self, UrlInfo};
use crate::wildmatch;
use crate::Result;

use super::{mark_accepted, remotes_from};

/// Upstream `MAX_REMOTES_WITH_SIMILAR_NAMES`.
const MAX_REMOTES_WITH_SIMILAR_NAMES: usize = 20;

/// The optional remote fields the capability can carry, in canonical order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    Filter,
    Token,
}

impl Field {
    fn config_suffix(self) -> &'static [u8] {
        match self {
            Self::Filter => b"partialclonefilter",
            Self::Token => b"token",
        }
    }
}

struct RemoteInfo {
    name: Vec<u8>,
    local_name: Option<Vec<u8>>,
    url: Vec<u8>,
    filter: Option<Vec<u8>>,
    token: Option<Vec<u8>>,
}

fn stderr_write(bytes: &[u8]) {
    if let Some(mut file) = crate::system::stderr_file() {
        let _ = file.write_all(bytes);
    }
}

fn warn(text: Vec<u8>) {
    let mut line = b"warning: ".to_vec();
    line.extend_from_slice(&text);
    line.push(b'\n');
    stderr_write(&line);
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Upstream `allow_unsanitized` for `strbuf_addstr_urlencode`.
fn allow_unsanitized(byte: u8) -> bool {
    byte > 32 && byte < 127 && byte != b',' && byte != b';' && byte != b'%'
}

fn urlencode_unsanitized(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    for &byte in raw {
        if allow_unsanitized(byte) {
            out.push(byte);
        } else {
            out.extend_from_slice(format!("%{byte:02x}").as_bytes());
        }
    }
    out
}

fn has_control_char(text: &[u8]) -> bool {
    text.iter().any(|&byte| byte < 0x20 || byte == 0x7f)
}

fn config_value(config: &Config, key: &[u8]) -> Option<Vec<u8>> {
    config.entries().iter().rev().find(|entry| entry.key == key).and_then(|entry| entry.value.clone())
}

fn remote_value(config: &Config, name: &[u8], suffix: &[u8]) -> Option<Vec<u8>> {
    let mut key = b"remote.".to_vec();
    key.extend_from_slice(name);
    key.push(b'.');
    key.extend_from_slice(suffix);
    config_value(config, &key)
}

/// Reads `promisor.sendFields`, `promisor.checkFields` or `promisor.storeFields`.
fn config_fields(config: &Config, key: &str, shown: &str) -> Result<Vec<Field>> {
    let Some(value) = config.string(key)? else { return Ok(Vec::new()) };
    let mut fields = Vec::new();
    for raw in value.split(|byte| matches!(byte, b',' | b' ' | b'\t' | b'\n')) {
        if raw.is_empty() {
            continue;
        }
        let field = if raw.eq_ignore_ascii_case(b"partialCloneFilter") {
            Field::Filter
        } else if raw.eq_ignore_ascii_case(b"token") {
            Field::Token
        } else {
            warn(format!("unsupported field '{}' in '{}' config", lossy(raw), shown).into_bytes());
            continue;
        };
        if !fields.contains(&field) {
            fields.push(field);
        }
    }
    Ok(fields)
}

fn config_info(
    config: &Config,
    partial_clone: Option<&[u8]>,
    fields: &[Field],
) -> Result<Vec<RemoteInfo>> {
    let mut infos = Vec::new();
    for remote in remotes_from(config, partial_clone)? {
        let Some(url) = remote_value(config, &remote.name, b"url") else { continue };
        if url.is_empty() {
            continue;
        }
        let mut info = RemoteInfo {
            name: remote.name.clone(),
            local_name: None,
            url,
            filter: None,
            token: None,
        };
        for field in fields {
            let Some(value) = remote_value(config, &remote.name, field.config_suffix()) else {
                continue;
            };
            if value.is_empty() {
                continue;
            }
            match field {
                Field::Filter => info.filter = Some(value),
                Field::Token => info.token = Some(value),
            }
        }
        infos.push(info);
    }
    Ok(infos)
}

/// Prepares the value of the server's `promisor-remote` capability. Upstream
/// `promisor_remote_info`.
pub fn promisor_remote_info(repository: &Repository) -> Result<Option<Vec<u8>>> {
    let advertise = repository.config.flag("promisor.advertise")?.unwrap_or(false);
    if !advertise {
        return Ok(None);
    }
    let fields = config_fields(
        &repository.config,
        "promisor.sendfields",
        "promisor.sendFields",
    )?;
    let infos = config_info(
        &repository.config,
        repository.format.partial_clone.as_deref(),
        &fields,
    )?;
    if infos.is_empty() {
        return Ok(None);
    }
    let mut out = Vec::new();
    for (index, info) in infos.iter().enumerate() {
        if index > 0 {
            out.push(b';');
        }
        out.extend_from_slice(b"name=");
        out.extend_from_slice(&urlencode_unsanitized(&info.name));
        out.extend_from_slice(b",url=");
        out.extend_from_slice(&urlencode_unsanitized(&info.url));
        if let Some(filter) = &info.filter {
            out.extend_from_slice(b",partialCloneFilter=");
            out.extend_from_slice(&urlencode_unsanitized(filter));
        }
        if let Some(token) = &info.token {
            out.extend_from_slice(b",token=");
            out.extend_from_slice(&urlencode_unsanitized(token));
        }
    }
    Ok(Some(out))
}

fn parse_advertised(raw: &[u8]) -> Option<RemoteInfo> {
    let mut info = RemoteInfo {
        name: Vec::new(),
        local_name: None,
        url: Vec::new(),
        filter: None,
        token: None,
    };
    for element in raw.split(|&byte| byte == b',') {
        let Some(at) = element.iter().position(|&byte| byte == b'=') else {
            warn(format!("invalid element '{}' from remote info", lossy(element)).into_bytes());
            continue;
        };
        let (key, value) = element.split_at(at);
        let value = &value[1..];
        let decoded = url::url_percent_decode(value);
        match key {
            b"name" => info.name = decoded,
            b"url" => info.url = decoded,
            b"partialCloneFilter" => info.filter = Some(decoded),
            b"token" => info.token = Some(decoded),
            _ => {}
        }
    }
    if info.name.is_empty() || info.url.is_empty() {
        warn(
            format!(
                "server advertised a promisor remote without a name or URL: '{}', ignoring this remote",
                lossy(raw)
            )
            .into_bytes(),
        );
        return None;
    }
    Some(info)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Accept {
    None,
    KnownUrl,
    KnownName,
    All,
}

fn accept_from_server(config: &Config) -> Result<Accept> {
    let Some(value) = config.string("promisor.acceptfromserver")? else {
        return Ok(Accept::None);
    };
    if value.is_empty() || value.eq_ignore_ascii_case(b"None") {
        Ok(Accept::None)
    } else if value.eq_ignore_ascii_case(b"KnownUrl") {
        Ok(Accept::KnownUrl)
    } else if value.eq_ignore_ascii_case(b"KnownName") {
        Ok(Accept::KnownName)
    } else if value.eq_ignore_ascii_case(b"All") {
        Ok(Accept::All)
    } else {
        warn(
            format!(
                "unknown '{}' value for '{}' config option",
                lossy(value),
                "promisor.acceptfromserver"
            )
            .into_bytes(),
        );
        Ok(Accept::None)
    }
}

struct AllowedUrl {
    remote_name: Option<Vec<u8>>,
    pattern: UrlInfo,
}

fn valid_accept_url(raw: &[u8], hash: HashKind) -> Option<AllowedUrl> {
    let (remote_name, pattern_part) = match raw.iter().position(|&byte| byte == b'=') {
        Some(at) => {
            let name = &raw[..at];
            if !crate::remote::valid_remote_name(name, hash) {
                warn(
                    format!(
                        "invalid remote name '{}' before '=' sign in '{}' from promisor.acceptFromServerUrl config",
                        lossy(name),
                        lossy(raw)
                    )
                    .into_bytes(),
                );
                return None;
            }
            (Some(name.to_vec()), &raw[at + 1..])
        }
        None => (None, raw),
    };
    if has_control_char(pattern_part) {
        warn(
            format!(
                "invalid url pattern '{}' in '{}' from promisor.acceptFromServerUrl config",
                lossy(pattern_part),
                lossy(raw)
            )
            .into_bytes(),
        );
        return None;
    }
    let Ok(pattern) = url::url_normalize_pattern(pattern_part) else {
        warn(
            format!(
                "invalid url pattern '{}' in '{}' from promisor.acceptFromServerUrl config",
                lossy(pattern_part),
                lossy(raw)
            )
            .into_bytes(),
        );
        return None;
    };
    Some(AllowedUrl { remote_name, pattern })
}

fn load_accept_urls(config: &Config, hash: HashKind) -> Vec<AllowedUrl> {
    config
        .entries()
        .iter()
        .filter(|entry| entry.key.as_slice() == b"promisor.acceptfromserverurl")
        .filter_map(|entry| entry.value.as_deref())
        .filter_map(|value| valid_accept_url(value, hash))
        .collect()
}

fn match_one_url(pattern: &UrlInfo, url: &UrlInfo) -> bool {
    if pattern.scheme_len != url.scheme_len
        || pattern.url[..pattern.scheme_len] != url.url[..url.scheme_len]
    {
        return false;
    }
    if pattern.port_len != url.port_len
        || pattern.url[pattern.port_off..pattern.port_off + pattern.port_len]
            != url.url[url.port_off..url.port_off + url.port_len]
    {
        return false;
    }
    let flags = wildmatch::Flags::default();
    wildmatch::matches(
        &pattern.url[pattern.host_off..pattern.host_off + pattern.host_len],
        &url.url[url.host_off..url.host_off + url.host_len],
        flags,
    ) && wildmatch::matches(
        &pattern.url[pattern.path_off..pattern.path_off + pattern.path_len],
        &url.url[url.path_off..url.path_off + url.path_len],
        flags,
    )
}

fn url_matches_accept_list<'a>(accept_urls: &'a [AllowedUrl], advertised: &[u8]) -> Option<&'a AllowedUrl> {
    let info = url::url_normalize(advertised).ok()?;
    accept_urls.iter().find(|allowed| match_one_url(&allowed.pattern, &info))
}

fn reload_config(environment: &Environment, repository: &Repository) -> Result<Config> {
    Config::load(environment, Some(repository.into()))
}

fn match_field_against_config(field: Field, value: &[u8], info: &RemoteInfo) -> bool {
    match field {
        Field::Filter => info.filter.as_deref() == Some(value),
        Field::Token => info.token.as_deref() == Some(value),
    }
}

fn all_fields_match(
    advertised: &RemoteInfo,
    config_info: &[RemoteInfo],
    config_entry: Option<&RemoteInfo>,
    fields: &[Field],
) -> bool {
    for &field in fields {
        let value = match field {
            Field::Filter => advertised.filter.as_deref(),
            Field::Token => advertised.token.as_deref(),
        };
        let Some(value) = value else { return false };
        let matched = match config_entry {
            Some(entry) => match_field_against_config(field, value, entry),
            None => config_info
                .iter()
                .any(|entry| match_field_against_config(field, value, entry)),
        };
        if !matched {
            return false;
        }
    }
    true
}

fn sanitize_remote_name(buffer: &mut Vec<u8>, url_text: &[u8], hash: HashKind) -> bool {
    let mut previous = b'-';
    let mut at = 0;
    while at < buffer.len() {
        if !buffer[at].is_ascii_alphanumeric() {
            buffer[at] = b'-';
        }
        if previous == b'-' && buffer[at] == b'-' {
            buffer.remove(at);
        } else {
            previous = buffer[at];
            at += 1;
        }
    }
    while buffer.last() == Some(&b'-') {
        buffer.pop();
    }
    if buffer.is_empty() {
        warn(
            format!(
                "couldn't generate a valid remote name from advertised url '{}', ignoring this remote",
                lossy(url_text)
            )
            .into_bytes(),
        );
        return false;
    }
    let mut prefixed = b"promisor-auto-".to_vec();
    prefixed.extend_from_slice(buffer);
    *buffer = prefixed;
    if !crate::remote::valid_remote_name(buffer, hash) {
        warn(
            format!(
                "generated remote name '{}' from advertised url '{}' is invalid, ignoring this remote",
                lossy(buffer),
                lossy(url_text)
            )
            .into_bytes(),
        );
        return false;
    }
    true
}

fn remote_name_from_url(url_text: &[u8], hash: HashKind) -> Option<Vec<u8>> {
    let Ok(info) = url::url_normalize(url_text) else {
        warn(
            format!(
                "couldn't normalize advertised url '{}', ignoring this remote",
                lossy(url_text)
            )
            .into_bytes(),
        );
        return None;
    };
    let mut buffer = Vec::new();
    if info.host_len > 0 {
        buffer.extend_from_slice(&info.url[info.host_off..info.host_off + info.host_len]);
        buffer.push(b'-');
    }
    if info.port_len > 0 {
        buffer.extend_from_slice(&info.url[info.port_off..info.port_off + info.port_len]);
        buffer.push(b'-');
    }
    if info.path_len > 0 {
        buffer.extend_from_slice(&info.url[info.path_off..info.path_off + info.path_len]);
        while buffer.last() == Some(&b'/') {
            buffer.pop();
        }
        if buffer.ends_with(b".git") {
            buffer.truncate(buffer.len() - 4);
        }
    }
    if sanitize_remote_name(&mut buffer, url_text, hash) {
        Some(buffer)
    } else {
        None
    }
}

fn configure_auto_remote(
    environment: &Environment,
    repository: &Repository,
    name: &[u8],
    url_text: &[u8],
    advertised_as: &[u8],
    reuse: bool,
) -> Result<()> {
    if !reuse {
        let mut line = b"Auto-creating promisor remote '".to_vec();
        line.extend_from_slice(name);
        line.extend_from_slice(b"' for URL '");
        line.extend_from_slice(url_text);
        line.extend_from_slice(b"'\n");
        stderr_write(&line);
        let key = [b"remote." as &[u8], name, b".url"].concat();
        crate::remote::set_config(environment, repository, &key, Some(url_text), Pattern::Any)?;
    }
    let key = [b"remote." as &[u8], name, b".promisor"].concat();
    crate::remote::set_config(environment, repository, &key, Some(b"true"), Pattern::Any)?;
    let key = [b"remote." as &[u8], name, b".advertisedas"].concat();
    crate::remote::set_config(environment, repository, &key, Some(advertised_as), Pattern::Any)?;
    Ok(())
}

fn handle_matching_allowed_url(
    environment: &Environment,
    repository: &Repository,
    config: &mut Config,
    allowed_name: Option<&[u8]>,
    remote_url: &[u8],
    remote_name: &[u8],
) -> Result<Option<Vec<u8>>> {
    let hash = repository.format.hash;
    let basename = match allowed_name {
        Some(name) => name.to_vec(),
        None => match remote_name_from_url(remote_url, hash) {
            Some(name) => name,
            None => return Ok(None),
        },
    };
    let mut index = 0;
    let mut name = basename.clone();
    let mut reuse = false;
    while index < MAX_REMOTES_WITH_SIMILAR_NAMES {
        match remote_value(config, &name, b"url") {
            None => break,
            Some(existing) if existing == remote_url => {
                reuse = true;
                break;
            }
            Some(_) => {
                index += 1;
                name = basename.clone();
                name.push(b'-');
                name.extend_from_slice(index.to_string().as_bytes());
            }
        }
    }
    if index >= MAX_REMOTES_WITH_SIMILAR_NAMES {
        let mut text = b"too many remotes accepted with name like '".to_vec();
        text.extend_from_slice(&basename);
        text.extend_from_slice(b"-X', ignoring this remote");
        warn(text);
        return Ok(None);
    }
    configure_auto_remote(environment, repository, &name, remote_url, remote_name, reuse)?;
    *config = reload_config(environment, repository)?;
    Ok(Some(name))
}

fn should_accept_remote(
    environment: &Environment,
    repository: &Repository,
    config: &mut Config,
    accept: Accept,
    advertised: &mut RemoteInfo,
    accept_urls: &[AllowedUrl],
    config_info: &[RemoteInfo],
    fields: &[Field],
) -> Result<bool> {
    let remote_name = advertised.name.clone();
    let remote_url = advertised.url.clone();
    let known = config_info.iter().find(|info| info.name == remote_name);
    let Some(known) = known else {
        if let Some(allowed) = url_matches_accept_list(accept_urls, &remote_url) {
            let allowed_name = allowed.remote_name.clone();
            if let Some(name) = handle_matching_allowed_url(
                environment,
                repository,
                config,
                allowed_name.as_deref(),
                &remote_url,
                &remote_name,
            )? {
                advertised.local_name = Some(name);
                return Ok(true);
            }
        }
        return Ok(accept == Accept::All && all_fields_match(advertised, config_info, None, fields));
    };
    if known.url == remote_url && url_matches_accept_list(accept_urls, &remote_url).is_some() {
        return Ok(all_fields_match(advertised, config_info, Some(known), fields));
    }
    if accept == Accept::All {
        return Ok(all_fields_match(advertised, config_info, None, fields));
    }
    if accept == Accept::KnownName {
        return Ok(all_fields_match(advertised, config_info, Some(known), fields));
    }
    if known.url != remote_url {
        warn(
            format!(
                "known remote named '{}' but with URL '{}' instead of '{}', ignoring this remote",
                lossy(&remote_name),
                lossy(&known.url),
                lossy(&remote_url)
            )
            .into_bytes(),
        );
        return Ok(false);
    }
    if accept == Accept::KnownUrl {
        return Ok(all_fields_match(advertised, config_info, Some(known), fields));
    }
    Ok(false)
}

fn valid_filter(filter: &[u8], remote_name: &[u8]) -> bool {
    match crate::list_filter::parse_one(filter) {
        Ok(_) => true,
        Err(error) => {
            warn(
                format!(
                    "invalid filter '{}' for remote '{}' will not be stored: {}",
                    lossy(filter),
                    lossy(remote_name),
                    lossy(&error)
                )
                .into_bytes(),
            );
            false
        }
    }
}

fn valid_token(token: &[u8], remote_name: &[u8]) -> bool {
    if has_control_char(token) {
        warn(
            format!(
                "invalid token '{}' for remote '{}' will not be stored",
                lossy(token),
                lossy(remote_name)
            )
            .into_bytes(),
        );
        return false;
    }
    true
}

fn store_message(field: &str, remote_name: &[u8], current: Option<&[u8]>, advertised: &[u8]) -> Vec<u8> {
    let mut line = format!(
        "Storing new {field} from server for remote '{}'.\n    '",
        lossy(remote_name)
    )
    .into_bytes();
    line.extend_from_slice(current.unwrap_or_default());
    line.extend_from_slice(b"' -> '");
    line.extend_from_slice(advertised);
    line.extend_from_slice(b"'\n");
    line
}

fn store_advertised_fields(
    environment: &Environment,
    repository: &Repository,
    config: &mut Config,
    advertised: &RemoteInfo,
    stored_fields: &[Field],
    store_filter: bool,
    store_token: bool,
) -> Result<bool> {
    if !store_filter && !store_token {
        return Ok(false);
    }
    let local_name = advertised.local_name.as_deref().unwrap_or(&advertised.name);
    let info = config_info(
        config,
        repository.format.partial_clone.as_deref(),
        stored_fields,
    )?;
    let Some(existing) = info.iter().find(|remote| remote.name == local_name) else {
        return Ok(false);
    };
    let mut changed = false;
    if store_filter
        && let Some(filter) = advertised.filter.as_deref()
        && existing.filter.as_deref() != Some(filter)
        && valid_filter(filter, local_name)
    {
        stderr_write(&store_message("filter", local_name, existing.filter.as_deref(), filter));
        let key = [b"remote." as &[u8], local_name, b".partialclonefilter"].concat();
        crate::remote::set_config(environment, repository, &key, Some(filter), Pattern::Any)?;
        changed = true;
    }
    if store_token
        && let Some(token) = advertised.token.as_deref()
        && existing.token.as_deref() != Some(token)
        && valid_token(token, local_name)
    {
        stderr_write(&store_message("token", local_name, existing.token.as_deref(), token));
        let key = [b"remote." as &[u8], local_name, b".token"].concat();
        crate::remote::set_config(environment, repository, &key, Some(token), Pattern::Any)?;
        changed = true;
    }
    if changed {
        *config = reload_config(environment, repository)?;
    }
    Ok(changed)
}

/// Accepts the advertised promisor remotes according to the client configuration and
/// returns the names to send back. Upstream `promisor_remote_reply`.
pub fn promisor_remote_reply(
    environment: &Environment,
    repository: &Repository,
    info: &[u8],
) -> Result<Option<Vec<u8>>> {
    let mut config = reload_config(environment, repository)?;
    let accept = accept_from_server(&config)?;
    let accept_urls = load_accept_urls(&config, repository.format.hash);
    if accept == Accept::None && accept_urls.is_empty() {
        return Ok(None);
    }
    let check_fields = config_fields(
        &config,
        "promisor.checkfields",
        "promisor.checkFields",
    )?;
    let stored_fields = config_fields(
        &config,
        "promisor.storefields",
        "promisor.storeFields",
    )?;
    let store_filter = stored_fields.contains(&Field::Filter);
    let store_token = stored_fields.contains(&Field::Token);
    let config_info = config_info(
        &config,
        repository.format.partial_clone.as_deref(),
        &check_fields,
    )?;
    let mut accepted: Vec<RemoteInfo> = Vec::new();
    for raw in info.split(|&byte| byte == b';') {
        let Some(mut advertised) = parse_advertised(raw) else { continue };
        if should_accept_remote(
            environment,
            repository,
            &mut config,
            accept,
            &mut advertised,
            &accept_urls,
            &config_info,
            &check_fields,
        )? {
            store_advertised_fields(
                environment,
                repository,
                &mut config,
                &advertised,
                &stored_fields,
                store_filter,
                store_token,
            )?;
            accepted.push(advertised);
        }
    }
    let known = remotes_from(&config, repository.format.partial_clone.as_deref())?;
    for advertised in &accepted {
        let local_name = advertised.local_name.as_deref().unwrap_or(&advertised.name);
        if known.iter().any(|remote| remote.name == local_name) {
            mark_accepted(repository, local_name, advertised.filter.clone());
        }
    }
    if accepted.is_empty() {
        return Ok(None);
    }
    let mut reply = Vec::new();
    for (index, advertised) in accepted.iter().enumerate() {
        if index > 0 {
            reply.push(b';');
        }
        reply.extend_from_slice(&urlencode_unsanitized(&advertised.name));
    }
    Ok(Some(reply))
}

/// Marks server-side promisor remotes accepted by a client's capability reply. Upstream
/// `mark_promisor_remotes_as_accepted`.
pub fn mark_promisor_remotes_as_accepted(repository: &Repository, names: &[u8]) -> Result<()> {
    let known = remotes_from(&repository.config, repository.format.partial_clone.as_deref())?;
    for raw in names.split(|&byte| byte == b';') {
        let decoded = url::url_percent_decode(raw);
        if known.iter().any(|remote| remote.name == decoded) {
            mark_accepted(repository, &decoded, None);
        } else {
            warn(
                format!("accepted promisor remote '{}' not found", lossy(&decoded)).into_bytes(),
            );
        }
    }
    Ok(())
}

/// Combines the advertised filters of accepted remotes for `--filter=auto`. Upstream
/// `promisor_remote_construct_filter`.
pub fn promisor_remote_construct_filter(repository: &Repository) -> Result<Option<FilterOptions>> {
    let mut combined: Option<FilterOptions> = None;
    for remote in super::remotes(repository)? {
        if !remote.accepted {
            continue;
        }
        let Some(filter) = remote.advertised_filter.as_deref() else { continue };
        match crate::list_filter::parse_one(filter) {
            Ok(parsed) => {
                combined = Some(match combined.take() {
                    None => parsed,
                    Some(FilterOptions::Combine(mut parts)) => {
                        parts.push(parsed);
                        FilterOptions::Combine(parts)
                    }
                    Some(old) => FilterOptions::Combine(vec![old, parsed]),
                });
            }
            Err(error) => {
                warn(
                    format!(
                        "promisor remote '{}' advertised invalid filter '{}': {}",
                        lossy(&remote.name),
                        lossy(filter),
                        lossy(&error)
                    )
                    .into_bytes(),
                );
            }
        }
    }
    Ok(combined)
}
