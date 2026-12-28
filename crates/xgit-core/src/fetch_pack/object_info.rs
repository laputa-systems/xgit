//! Client side of the protocol v2 `object-info` command, which `git cat-file
//! --batch-command` `remote-object-info` uses to learn object size and type without
//! downloading the objects. Ported from upstream `fetch-object-info.c`.

use std::io::{Cursor, Read};

use crate::config::Config;
use crate::connect::{self, Connection, ProtocolVersion};
use crate::environment::Environment;
use crate::error::message;
use crate::object::ObjectKind;
use crate::oid::{HashKind, Oid};
use crate::pktline::{self, ReadStatus};
use crate::repository::Repository;
use crate::transport;
use crate::url::UrlScheme;
use crate::{Error, Result};

use super::client::{self, Caps};
use super::link::Link;

/// The attributes the server answered for the requested object ids. A field stays `None`
/// when the server does not advertise that attribute.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ObjectInfoResults {
    pub sizes: Option<Vec<u64>>,
    pub types: Option<Vec<ObjectKind>>,
    pub unrecognized: Vec<bool>,
}

fn parse_size(text: &[u8]) -> Option<u64> {
    if text.is_empty() || !text.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(text).ok()?.parse().ok()
}

fn negotiate(
    caps: &Caps,
    client_hash: HashKind,
    wants_size: bool,
    wants_type: bool,
) -> Result<(bool, bool, HashKind)> {
    if !caps.v2_supports(b"object-info") {
        return Err(Error::fatal("object-info capability is not enabled on the server"));
    }
    let ask_size = wants_size && caps.supports_feature(b"object-info", b"size");
    let ask_type = wants_type && caps.supports_feature(b"object-info", b"type");
    let Some(name) = caps.v2_value(b"object-format") else {
        if client_hash != HashKind::Sha1 {
            return Err(Error::fatal(message([
                &"the server does not support algorithm '" as _,
                &client_hash.name().as_bytes() as _,
                &"'" as _,
            ])));
        }
        return Ok((ask_size, ask_type, HashKind::Sha1));
    };
    let Some(server_hash) = HashKind::from_name(name) else {
        return Err(Error::fatal(message([
            &"mismatched algorithms: client " as _,
            &client_hash.name().as_bytes() as _,
            &"; server " as _,
            &name as _,
        ])));
    };
    if server_hash != client_hash {
        return Err(Error::fatal(message([
            &"mismatched algorithms: client " as _,
            &client_hash.name().as_bytes() as _,
            &"; server " as _,
            &name as _,
        ])));
    }
    Ok((ask_size, ask_type, server_hash))
}

fn build_request(
    environment: &Environment,
    config: &Config,
    caps: &Caps,
    hash: HashKind,
    server_options: &[Vec<u8>],
    oids: &[Oid],
    ask_size: bool,
    ask_type: bool,
) -> Result<Vec<u8>> {
    let mut request = Vec::new();
    client::push_line(&mut request, b"command=object-info");
    if caps.v2_supports(b"agent") {
        let agent = format!("agent=git/{}", crate::COMPATIBLE_WITH);
        client::push_line(&mut request, agent.as_bytes());
    }
    if config.flag("transfer.advertisesid")?.unwrap_or(false) && caps.v2_supports(b"session-id") {
        let mut copy = environment.clone();
        let session = crate::trace2::session_id(&mut copy);
        let mut line = b"session-id=".to_vec();
        line.extend_from_slice(&session);
        client::push_line(&mut request, &line);
    }
    if !server_options.is_empty() {
        if !caps.v2_supports(b"server-option") {
            return Err(Error::fatal("server doesn't support 'server-option'"));
        }
        for option in server_options {
            let mut line = b"server-option=".to_vec();
            line.extend_from_slice(option);
            client::push_line(&mut request, &line);
        }
    }
    if caps.v2_value(b"object-format").is_some() {
        let mut line = b"object-format=".to_vec();
        line.extend_from_slice(hash.name().as_bytes());
        client::push_line(&mut request, &line);
    }
    client::push_delim(&mut request);
    if ask_size {
        client::push_line(&mut request, b"size");
    }
    if ask_type {
        client::push_line(&mut request, b"type");
    }
    for oid in oids {
        let mut line = b"oid ".to_vec();
        line.extend_from_slice(oid.to_string().as_bytes());
        client::push_line(&mut request, &line);
    }
    client::push_flush(&mut request);
    Ok(request)
}

fn expect_stateless_end<R: Read>(reader: &mut pktline::Reader<R>) -> Result<()> {
    match reader.read()? {
        ReadStatus::ResponseEnd => Ok(()),
        _ => Err(Error::fatal("stateless delimiter expected")),
    }
}

fn read_results<R: Read>(
    reader: &mut pktline::Reader<R>,
    oids: &[Oid],
    ask_size: bool,
    ask_type: bool,
    stateless: bool,
) -> Result<ObjectInfoResults> {
    let wanted = usize::from(ask_size) + usize::from(ask_type);
    let mut sizes: Option<Vec<u64>> = None;
    let mut types: Option<Vec<ObjectKind>> = None;
    let mut size_index = 0usize;
    let mut type_index = 0usize;
    for index in 0..wanted {
        let line = match reader.read()? {
            ReadStatus::Normal(line) => line,
            _ => {
                if stateless {
                    expect_stateless_end(reader)?;
                }
                return Err(Error::fatal(format!(
                    "object-info: expected {wanted} attributes, got {index}"
                )));
            }
        };
        if line == b"size" {
            if !ask_size {
                return Err(Error::fatal("object-info: unrequested 'size' attribute"));
            }
            if sizes.is_some() {
                return Err(Error::fatal("object-info: duplicate 'size' attribute"));
            }
            size_index = index;
            sizes = Some(vec![0; oids.len()]);
        } else if line == b"type" {
            if !ask_type {
                return Err(Error::fatal("object-info: unrequested 'type' attribute"));
            }
            if types.is_some() {
                return Err(Error::fatal("object-info: duplicate 'type' attribute"));
            }
            type_index = index;
            types = Some(vec![ObjectKind::Blob; oids.len()]);
        } else {
            return Err(Error::fatal(message([
                &"object-info: unknown attribute '" as _,
                &line as _,
                &"'" as _,
            ])));
        }
    }
    let mut unrecognized = vec![false; oids.len()];
    for (index, oid) in oids.iter().enumerate() {
        let line = match reader.read()? {
            ReadStatus::Normal(line) => line,
            _ => {
                return Err(Error::fatal(format!(
                    "object-info: expected {} objects, got {index}",
                    oids.len()
                )));
            }
        };
        let fields: Vec<&[u8]> = line.split(|&byte| byte == b' ').collect();
        let expected = oid.to_string();
        let first = fields.first().copied().unwrap_or_default();
        if first != expected.as_bytes() {
            return Err(Error::fatal(message([
                &"object-info: expected OID: " as _,
                &expected.as_bytes() as _,
                &", got " as _,
                &first as _,
            ])));
        }
        if fields.len() >= 2 && fields[1].is_empty() {
            unrecognized[index] = true;
            continue;
        }
        if wanted + 1 != fields.len() {
            return Err(Error::fatal(message([
                &"object-info: unexpected number of attributes: " as _,
                &line as _,
            ])));
        }
        if let Some(values) = sizes.as_mut() {
            let text = fields[size_index + 1];
            let Some(size) = parse_size(text) else {
                return Err(Error::fatal(message([
                    &"object-info: object " as _,
                    &fields[0] as _,
                    &" has invalid size " as _,
                    &text as _,
                ])));
            };
            values[index] = size;
        }
        if let Some(values) = types.as_mut() {
            let text = fields[type_index + 1];
            let Some(kind) = ObjectKind::from_name(text) else {
                return Err(Error::fatal(message([
                    &"object-info: object " as _,
                    &fields[0] as _,
                    &" has invalid type '" as _,
                    &text as _,
                    &"'" as _,
                ])));
            };
            values[index] = kind;
        }
    }
    match reader.read()? {
        ReadStatus::Flush => {}
        _ => {
            return Err(Error::fatal(format!(
                "object-info: expected flush after {} objects",
                oids.len()
            )));
        }
    }
    if stateless {
        expect_stateless_end(reader)?;
    }
    Ok(ObjectInfoResults { sizes, types, unrecognized })
}

fn fetch_local(
    environment: &Environment,
    config: &Config,
    url: &[u8],
    version_requested: ProtocolVersion,
    server_options: &[Vec<u8>],
    client_hash: HashKind,
    oids: &[Oid],
    wants_size: bool,
    wants_type: bool,
) -> Result<ObjectInfoResults> {
    let Connection::Local(service) = connect::connect(environment, config, url, b"git-upload-pack", version_requested, 0)?
    else {
        return Err(Error::fatal("local transport did not open a repository"));
    };
    let directory = service.repository.git_dir.clone();
    let mut advertisement = Vec::new();
    let mut empty = std::io::empty();
    let advertised = crate::upload_pack::Options { advertise_refs: true, ..Default::default() };
    crate::upload_pack::run(
        service.repository,
        &service.environment,
        &directory,
        &mut empty,
        &mut advertisement,
        &advertised,
    )?;
    let Connection::Local(service) = connect::connect(environment, config, url, b"git-upload-pack", version_requested, 0)?
    else {
        return Err(Error::fatal("local transport did not open a repository"));
    };
    let mut reader = pktline::Reader::new(Cursor::new(advertisement), HashKind::Sha1);
    reader.die_on_err = true;
    let (version, caps) = client::discover_version(&mut reader)?;
    if version != ProtocolVersion::V2 {
        return Err(Error::fatal("object-info requires protocol v2"));
    }
    let (ask_size, ask_type, hash) = negotiate(&caps, client_hash, wants_size, wants_type)?;
    reader.hash = hash;
    let request = build_request(environment, config, &caps, hash, server_options, oids, ask_size, ask_type)?;
    let mut response = Vec::new();
    let mut input = Cursor::new(request);
    let single = crate::upload_pack::Options { stateless_rpc: true, ..Default::default() };
    crate::upload_pack::run(
        service.repository,
        &service.environment,
        &directory,
        &mut input,
        &mut response,
        &single,
    )?;
    let mut reader = pktline::Reader::new(Cursor::new(response), hash);
    reader.die_on_err = true;
    read_results(&mut reader, oids, ask_size, ask_type, false)
}

#[allow(clippy::too_many_arguments)]
fn fetch_on_link(
    link: &mut Link,
    environment: &Environment,
    config: &Config,
    server_options: &[Vec<u8>],
    client_hash: HashKind,
    oids: &[Oid],
    wants_size: bool,
    wants_type: bool,
) -> Result<ObjectInfoResults> {
    let stateless = link.is_stateless();
    let mut reader = pktline::Reader::new(link, HashKind::Sha1);
    reader.die_on_err = true;
    let (version, caps) = client::discover_version(&mut reader)?;
    if version != ProtocolVersion::V2 {
        return Err(Error::fatal("object-info requires protocol v2"));
    }
    let (ask_size, ask_type, hash) = negotiate(&caps, client_hash, wants_size, wants_type)?;
    reader.hash = hash;
    let request = build_request(environment, config, &caps, hash, server_options, oids, ask_size, ask_type)?;
    client::send_request(reader.input_mut(), &request)?;
    read_results(&mut reader, oids, ask_size, ask_type, stateless)
}

/// Asks `remote_name` (a configured remote or a URL) for the size and type of `oids`
/// through the protocol v2 `object-info` command, leaving the objects unfetched.
#[allow(clippy::too_many_arguments)]
pub fn fetch_object_info(
    environment: &Environment,
    config: &Config,
    repository: &Repository,
    remote_name: &[u8],
    oids: &[Oid],
    wants_size: bool,
    wants_type: bool,
) -> Result<ObjectInfoResults> {
    let client_hash = repository.format.hash;
    let remote = transport::remote_get(environment, config, Some(repository), client_hash, Some(remote_name))?
        .ok_or_else(|| Error::fatal("must supply valid remote when using remote-object-info"))?;
    let url = remote
        .url
        .first()
        .cloned()
        .ok_or_else(|| Error::fatal("must supply valid remote when using remote-object-info"))?;
    let program = remote.uploadpack.clone().unwrap_or_else(|| b"git-upload-pack".to_vec());
    let version_requested = connect::client_protocol_version(environment, config)?;
    let in_process = if crate::transport::http_scheme(&url).is_some() {
        false
    } else {
        let parsed = connect::parse_connect_url(&url)?;
        matches!(parsed.scheme, UrlScheme::Local | UrlScheme::File) && program == b"git-upload-pack"
    };
    if in_process {
        return fetch_local(
            environment,
            config,
            &url,
            version_requested,
            &remote.server_options,
            client_hash,
            oids,
            wants_size,
            wants_type,
        );
    }
    let mut link = Link::connect(environment, config, repository, &url, &program, version_requested, 0)?;
    let outcome = fetch_on_link(
        &mut link,
        environment,
        config,
        &remote.server_options,
        client_hash,
        oids,
        wants_size,
        wants_type,
    );
    let status = link.finish();
    match outcome {
        Err(error) => Err(error),
        Ok(_) if status != 0 => Err(Error::fatal("failed to get object info from the remote")),
        Ok(results) => Ok(results),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_strict_and_types_use_git_names() {
        assert_eq!(parse_size(b"0"), Some(0));
        assert_eq!(parse_size(b"12"), Some(12));
        assert_eq!(parse_size(b""), None);
        assert_eq!(parse_size(b"-1"), None);
        assert_eq!(parse_size(b"1x"), None);
        assert_eq!(ObjectKind::from_name(b"blob"), Some(ObjectKind::Blob));
        assert_eq!(ObjectKind::from_name(b"blobs"), None);
    }
}
