//! Protocol v2 services: capability advertisement, `ls-refs`, `fetch`, `object-info` and
//! `bundle-uri`. Ported from upstream `serve.c`, `ls-refs.c`, `protocol-caps.c`,
//! `upload-pack.c` (the v2 half) and `bundle-uri.c`.

use std::io::{Read, Write};

use crate::error::message;
use crate::oid::{HashKind, Oid};
use crate::pktline::{self, ReadStatus};
use crate::refs::Resolution;
use crate::{Error, Result};

use crate::upload_pack::{
    check_filter, flush, flush_output, packet_line, parse_filter_option, PacketWriter, Policy, Service,
    UploadData, Unborn, INFINITE_DEPTH,
};

/// The lines a protocol v2 server advertises for `repository`.
pub(crate) fn v2_advertisement_lines(
    repository: &crate::repository::Repository,
    environment: &crate::environment::Environment,
    hash: HashKind,
) -> Result<Vec<Vec<u8>>> {
    let protected = crate::config::Config::load_protected(environment)?;
    let policy = Policy::read(&repository.config, &protected, environment, &repository.git_dir)?;
    let promisor_info = if policy.promisor_advertise {
        crate::promisor::promisor_remote_info(repository)?
    } else {
        None
    };
    Ok(capability_lines(&policy, promisor_info.as_deref(), hash))
}

fn capability_lines(
    policy: &Policy,
    promisor_info: Option<&[u8]>,
    service_hash: HashKind,
) -> Vec<Vec<u8>> {
    let mut lines = Vec::new();
    lines.push(b"version 2".to_vec());
    let mut agent = b"agent=".to_vec();
    agent.extend_from_slice(&policy.user_agent);
    lines.push(agent);
    let mut lsrefs = b"ls-refs".to_vec();
    if policy.lsrefs_unborn == Unborn::Advertise {
        lsrefs.extend_from_slice(b"=unborn");
    }
    lines.push(lsrefs);
    let mut fetch = b"fetch=shallow wait-for-done".to_vec();
    if policy.allow_filter {
        fetch.extend_from_slice(b" filter");
    }
    if policy.allow_ref_in_want {
        fetch.extend_from_slice(b" ref-in-want");
    }
    if policy.allow_sideband_all {
        fetch.extend_from_slice(b" sideband-all");
    }
    if policy.allow_packfile_uris {
        fetch.extend_from_slice(b" packfile-uris");
    }
    lines.push(fetch);
    lines.push(b"server-option".to_vec());
    let mut object_format = b"object-format=".to_vec();
    object_format.extend_from_slice(service_hash.name().as_bytes());
    lines.push(object_format);
    if let Some(session) = &policy.session_id {
        let mut line = b"session-id=".to_vec();
        line.extend_from_slice(session);
        lines.push(line);
    }
    if policy.advertise_object_info {
        lines.push(b"object-info=size type".to_vec());
    }
    if policy.advertise_bundle_uris {
        lines.push(b"bundle-uri".to_vec());
    }
    if let Some(info) = promisor_info {
        let mut line = b"promisor-remote=".to_vec();
        line.extend_from_slice(info);
        lines.push(line);
    }
    lines
}

pub(crate) fn advertise_capabilities(service: &Service, out: &mut dyn Write) -> Result<()> {
    for line in capability_lines(&service.policy, service.promisor_info.as_deref(), service.hash) {
        packet_line(out, &line)?;
    }
    flush(out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Command {
    LsRefs,
    Fetch,
    ObjectInfo,
    BundleUri,
}

impl Command {
    fn name(self) -> &'static [u8] {
        match self {
            Self::LsRefs => b"ls-refs",
            Self::Fetch => b"fetch",
            Self::ObjectInfo => b"object-info",
            Self::BundleUri => b"bundle-uri",
        }
    }

    fn decode(name: &[u8]) -> Option<Self> {
        match name {
            b"ls-refs" => Some(Self::LsRefs),
            b"fetch" => Some(Self::Fetch),
            b"object-info" => Some(Self::ObjectInfo),
            b"bundle-uri" => Some(Self::BundleUri),
            _ => None,
        }
    }
}

pub(crate) fn serve_loop(
    service: &Service,
    stateless_rpc: bool,
    input: &mut dyn Read,
    out: &mut dyn Write,
) -> Result<()> {
    if !stateless_rpc {
        advertise_capabilities(service, out)?;
        flush_output(out)?;
    }
    if stateless_rpc {
        process_request(service, input, out)?;
        flush_output(out)?;
        return Ok(());
    }
    loop {
        if process_request(service, input, out)? {
            break;
        }
        flush_output(out)?;
    }
    Ok(())
}

fn process_request(service: &Service, input: &mut dyn Read, out: &mut dyn Write) -> Result<bool> {
    let mut reader = pktline::Reader::new(input, service.hash);
    reader.die_on_err = true;
    let first = reader.peek()?;
    if first == ReadStatus::Eof {
        return Ok(true);
    }
    let mut command: Option<Command> = None;
    let mut client_hash = service.hash;
    let mut seen_any = false;
    enum Phase {
        Keys,
        Args { ended: bool },
    }
    let mut phase = Phase::Keys;
    loop {
        match phase {
            Phase::Keys => {
                let status = reader.read()?;
                match status {
                    ReadStatus::Normal(line) => {
                        if let Some(rest) = line.strip_prefix(b"command=") {
                            let decoded = match Command::decode(rest) {
                                Some(command) if command_allowed(service, command) => command,
                                _ => {
                                    return Err(Error::fatal(message([
                                        &"invalid command '" as _,
                                        &rest as _,
                                        &"'" as _,
                                    ])));
                                }
                            };
                            if let Some(previous) = command {
                                return Err(Error::fatal(message([
                                    &"command '" as _,
                                    &rest as _,
                                    &"' requested after already requesting command '" as _,
                                    &previous.name() as _,
                                    &"'" as _,
                                ])));
                            }
                            command = Some(decoded);
                            seen_any = true;
                        } else if let Some(value) = line.strip_prefix(b"object-format=") {
                            let Some(kind) = HashKind::from_name(value) else {
                                return Err(Error::fatal(message([
                                    &"unknown object format '" as _,
                                    &value as _,
                                    &"'" as _,
                                ])));
                            };
                            client_hash = kind;
                            seen_any = true;
                        } else if line.starts_with(b"agent=") {
                            seen_any = true;
                        } else if line.starts_with(b"server-option=") {
                            seen_any = true;
                        } else if line == b"promisor-remote" {
                            return Err(Error::fatal("promisor-remote capability requires an argument"));
                        } else if let Some(value) = line.strip_prefix(b"promisor-remote=") {
                            crate::promisor::mark_promisor_remotes_as_accepted(&service.repository, value)?;
                            seen_any = true;
                        } else if let Some(value) = line.strip_prefix(b"session-id=") {
                            crate::trace2::data("transfer", None, "client-sid", value);
                            seen_any = true;
                        } else {
                            return Err(Error::fatal(message([
                                &"unknown capability '" as _,
                                &line as _,
                                &"'" as _,
                            ])));
                        }
                    }
                    ReadStatus::Flush => {
                        if !seen_any {
                            return Ok(true);
                        }
                        phase = Phase::Args { ended: true };
                    }
                    ReadStatus::Delim => {
                        phase = Phase::Args { ended: false };
                    }
                    ReadStatus::ResponseEnd => {
                        return Err(Error::fatal("unexpected response end packet"));
                    }
                    ReadStatus::Eof => return Err(Error::fatal("the remote end hung up unexpectedly")),
                }
            }
            Phase::Args { ended: initial_ended } => {
                let Some(command) = command.take() else {
                    return Err(Error::fatal("no command requested"));
                };
                if client_hash != service.hash {
                    return Err(Error::fatal(format!(
                        "mismatched object format: server {}; client {}",
                        service.hash.name(),
                        client_hash.name()
                    )));
                }
                let mut args = Vec::new();
                let mut ended = initial_ended;
                while !ended {
                    let status = reader.read()?;
                    match status {
                        ReadStatus::Normal(line) => args.push(line),
                        ReadStatus::Flush => ended = true,
                        ReadStatus::Delim | ReadStatus::ResponseEnd | ReadStatus::Eof => {
                            let name = command.name();
                            return Err(Error::fatal(message([
                                &"expected flush after " as _,
                                &name as _,
                                &" arguments" as _,
                            ])));
                        }
                    }
                }
                match command {
                    Command::LsRefs => ls_refs(service, &args, out)?,
                    Command::Fetch => fetch_v2(service, &args, out)?,
                    Command::ObjectInfo => object_info(service, &args, out)?,
                    Command::BundleUri => bundle_uri(service, &args, out)?,
                }
                return Ok(false);
            }
        }
    }
}

fn command_allowed(service: &Service, command: Command) -> bool {
    match command {
        Command::LsRefs | Command::Fetch => true,
        Command::ObjectInfo => service.policy.advertise_object_info,
        Command::BundleUri => service.policy.advertise_bundle_uris,
    }
}

fn ls_refs(service: &Service, args: &[Vec<u8>], out: &mut dyn Write) -> Result<()> {
    let mut peel = false;
    let mut symrefs = false;
    let mut unborn = false;
    let mut prefixes: Vec<Vec<u8>> = Vec::new();
    for arg in args {
        match arg.as_slice() {
            b"peel" => peel = true,
            b"symrefs" => symrefs = true,
            b"unborn" => {
                unborn = matches!(service.policy.lsrefs_unborn, Unborn::Advertise | Unborn::Allow);
            }
            other => {
                if let Some(prefix) = other.strip_prefix(b"ref-prefix ") {
                    if prefixes.len() < 65536 {
                        prefixes.push(prefix.to_vec());
                    }
                } else {
                    return Err(Error::fatal(message([
                        &"unexpected line: '" as _,
                        &other as _,
                        &"'" as _,
                    ])));
                }
            }
        }
    }
    if prefixes.len() >= 65536 {
        prefixes.clear();
    }
    let matches = |name: &[u8]| prefixes.is_empty() || prefixes.iter().any(|prefix| name.starts_with(prefix));

    let head_full = service.namespace.full(b"HEAD");
    let target = service.head_target()?;
    let head_oid = service.head_oid()?;
    let head_visible = !service.is_hidden_ref(b"HEAD", &head_full) && matches(b"HEAD");
    if head_visible {
        match head_oid {
            Some(oid) => {
                let mut line = format!("{oid} HEAD").into_bytes();
                if symrefs && let Some(target) = &target {
                    line.extend_from_slice(b" symref-target:");
                    line.extend_from_slice(target);
                }
                if peel {
                    if let Some(peeled) = service.peeled(&oid)? {
                        line.extend_from_slice(format!(" peeled:{peeled}").as_bytes());
                    }
                }
                line.push(b'\n');
                crate::upload_pack::packet(out, &line)?;
            }
            None => {
                if unborn && symrefs && let Some(target) = &target {
                    let mut line = b"unborn HEAD symref-target:".to_vec();
                    line.extend_from_slice(target);
                    line.push(b'\n');
                    crate::upload_pack::packet(out, &line)?;
                }
            }
        }
    }
    for reference in service.refs_list()? {
        if service.is_hidden_ref(&reference.name, &reference.full_name) || !matches(&reference.name) {
            continue;
        }
        let mut line = format!("{} ", reference.oid).into_bytes();
        line.extend_from_slice(&reference.name);
        if symrefs && reference.is_symbolic {
            let target = match service.refs.resolve(&reference.full_name)? {
                Resolution::Found { name, .. } => service.namespace.strip(&name).to_vec(),
                _ => reference.name.clone(),
            };
            line.extend_from_slice(b" symref-target:");
            line.extend_from_slice(&target);
        }
        if peel && !reference.oid.is_null() {
            if let Some(peeled) = service.peeled(&reference.oid)? {
                line.extend_from_slice(format!(" peeled:{peeled}").as_bytes());
            }
        }
        line.push(b'\n');
        crate::upload_pack::packet(out, &line)?;
    }
    flush(out)
}

fn object_info(service: &Service, args: &[Vec<u8>], out: &mut dyn Write) -> Result<()> {
    let mut want_size = false;
    let mut want_type = false;
    let mut oids: Vec<Vec<u8>> = Vec::new();
    let mut writer = PacketWriter { out, sideband: false };
    for arg in args {
        match arg.as_slice() {
            b"size" => {
                want_size = true;
                continue;
            }
            b"type" => {
                want_type = true;
                continue;
            }
            _ => {}
        }
        if let Some(oid) = arg.strip_prefix(b"oid ") {
            oids.push(oid.to_vec());
            continue;
        }
        let text = message([
            &"object-info: unexpected line: '" as _,
            arg as _,
            &"'" as _,
        ]);
        writer.error(&text)?;
    }
    if !oids.is_empty() {
        if want_size {
            writer.write(b"size\n")?;
        }
        if want_type {
            writer.write(b"type\n")?;
        }
        for text in oids {
            let mut line = text.clone();
            let Some(oid) = Oid::from_hex(service.hash, &text) else {
                let error = message([
                    &"object-info: protocol error, expected to get oid, not '" as _,
                    &text as _,
                    &"'" as _,
                ]);
                writer.error(&error)?;
                continue;
            };
            match service.odb.info(&oid) {
                Ok(Some(info)) => {
                    if want_size {
                        line.extend_from_slice(format!(" {}", info.size).as_bytes());
                    }
                    if want_type {
                        line.push(b' ');
                        line.extend_from_slice(info.kind.name().as_bytes());
                    }
                }
                Ok(None) => line.push(b' '),
                Err(crate::odb::ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                Err(crate::odb::ReadError::Failed(error)) => return Err(error),
            }
            line.push(b'\n');
            writer.write(&line)?;
        }
    }
    flush(out)
}

pub(crate) fn bundle_uri_response(config: &crate::config::Config, out: &mut dyn Write) -> Result<()> {
    let mut stderr = crate::system::stderr_file();
    for entry in config.entries() {
        if !entry.key.starts_with(b"bundle.") {
            continue;
        }
        match entry.value.as_deref() {
            Some(value) if !value.is_empty() => {
                let mut line = entry.key.clone();
                line.push(b'=');
                line.extend_from_slice(value);
                packet_line(out, &line)?;
            }
            _ => {
                if let Some(stderr) = stderr.as_mut() {
                    let _ = stderr.write_all(b"warning: config '");
                    let _ = stderr.write_all(&entry.key);
                    let _ = stderr.write_all(b"' has no value\n");
                }
            }
        }
    }
    flush(out)
}

fn bundle_uri(service: &Service, args: &[Vec<u8>], out: &mut dyn Write) -> Result<()> {
    if let Some(arg) = args.first() {
        return Err(Error::fatal(message([
            &"bundle-uri: unexpected argument: '" as _,
            arg as _,
            &"'" as _,
        ])));
    }
    bundle_uri_response(&service.repository.config, out)
}

fn parse_want_ref(
    service: &Service,
    data: &mut UploadData,
    writer: &mut PacketWriter<'_>,
    name: &[u8],
) -> Result<()> {
    let full = service.namespace.full(name);
    let resolved = if service.is_hidden_ref(name, &full) {
        None
    } else {
        service.resolve_namespaced(name)?
    };
    let Some(oid) = resolved else {
        let text = message([&"unknown ref " as _, &name as _]);
        writer.error(&text)?;
        return Err(Error::fatal(text));
    };
    if data.wanted_refs.iter().any(|(existing, _)| existing == name) {
        let text = message([&"duplicate want-ref " as _, &name as _]);
        writer.error(&text)?;
        return Err(Error::fatal(text));
    }
    data.wanted_refs.push((name.to_vec(), oid));
    if !data.wanted.insert(oid) {
        return Ok(());
    }
    data.want_obj.push(oid);
    Ok(())
}

fn fetch_v2(service: &Service, args: &[Vec<u8>], out: &mut dyn Write) -> Result<()> {
    let mut data = UploadData::new(service);
    data.use_sideband = pktline::MAX_PACKET;
    let mut writer_sideband = false;
    let mut uri_protocols: Vec<Vec<u8>> = Vec::new();
    let mut seen_done = false;
    let mut seen_wait_for_done = false;
    let mut seen_haves = false;
    for arg in args {
        let line = arg.as_slice();
        if let Some(rest) = line.strip_prefix(b"want ") {
            let Some((oid, _)) = crate::upload_pack::parse_oid_and_rest(service.hash, rest) else {
                return Err(Error::fatal(message([
                    &"git upload-pack: protocol error, expected to get oid, not '" as _,
                    &line as _,
                    &"'" as _,
                ])));
            };
            if service.odb.info(&oid).map_err(Error::from)?.is_none() {
                let mut writer = PacketWriter { out, sideband: writer_sideband };
                let text = format!("upload-pack: not our ref {oid}");
                writer.error(text.as_bytes())?;
                return Err(Error::fatal(format!("git upload-pack: not our ref {oid}")));
            }
            if data.wanted.insert(oid) {
                data.want_obj.push(oid);
            }
            continue;
        }
        if let Some(name) = line.strip_prefix(b"want-ref ") {
            if !service.policy.allow_ref_in_want {
                return Err(Error::fatal(message([
                    &"unexpected line: '" as _,
                    &line as _,
                    &"'" as _,
                ])));
            }
            let mut writer = PacketWriter { out, sideband: writer_sideband };
            parse_want_ref(service, &mut data, &mut writer, name)?;
            continue;
        }
        if let Some(hex) = line.strip_prefix(b"have ") {
            let Some(oid) = Oid::from_hex(service.hash, hex) else {
                return Err(Error::fatal(message([
                    &"git upload-pack: expected SHA1 object, got '" as _,
                    &hex as _,
                    &"'" as _,
                ])));
            };
            data.got_oid(service, oid)?;
            seen_haves = true;
            continue;
        }
        match line {
            b"thin-pack" => {
                data.use_thin_pack = true;
                continue;
            }
            b"ofs-delta" => {
                data.use_ofs_delta = true;
                continue;
            }
            b"no-progress" => {
                data.no_progress = true;
                continue;
            }
            b"include-tag" => {
                data.use_include_tag = true;
                continue;
            }
            b"done" => {
                seen_done = true;
                continue;
            }
            b"wait-for-done" => {
                seen_wait_for_done = true;
                continue;
            }
            b"deepen-relative" => {
                data.deepen_relative = true;
                continue;
            }
            b"sideband-all" if service.policy.allow_sideband_all => {
                writer_sideband = true;
                continue;
            }
            _ => {}
        }
        if line.starts_with(b"sideband-all") && !service.policy.allow_sideband_all {
            return Err(Error::fatal(message([
                &"unexpected line: '" as _,
                &line as _,
                &"'" as _,
            ])));
        }
        if let Some(rest) = line.strip_prefix(b"shallow ") {
            crate::upload_pack::process_shallow_line(service, &mut data, rest, line)?;
            continue;
        }
        if let Some(rest) = line.strip_prefix(b"deepen ") {
            crate::upload_pack::process_deepen_line(&mut data, rest, line)?;
            continue;
        }
        if let Some(rest) = line.strip_prefix(b"deepen-since ") {
            crate::upload_pack::process_deepen_since_line(&mut data, rest, line)?;
            continue;
        }
        if let Some(rest) = line.strip_prefix(b"deepen-not ") {
            crate::upload_pack::process_deepen_not_line(service, &mut data, rest, line)?;
            continue;
        }
        if let Some(rest) = line.strip_prefix(b"filter ") {
            if !service.policy.allow_filter {
                return Err(Error::fatal(message([
                    &"unexpected line: '" as _,
                    &line as _,
                    &"'" as _,
                ])));
            }
            parse_filter_option(&mut data.filter, rest)?;
            if let Some(filter) = data.filter.as_ref()
                && let Some(text) = check_filter(&service.policy, filter)
            {
                let mut writer = PacketWriter { out, sideband: writer_sideband };
                writer.error(&text)?;
                return Err(Error::fatal(text));
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix(b"packfile-uris ") {
            if !service.policy.allow_packfile_uris {
                return Err(Error::fatal(message([
                    &"unexpected line: '" as _,
                    &line as _,
                    &"'" as _,
                ])));
            }
            if !uri_protocols.is_empty() {
                let text = b"multiple packfile-uris lines forbidden";
                let mut writer = PacketWriter { out, sideband: writer_sideband };
                writer.error(text)?;
                return Err(Error::fatal(text));
            }
            uri_protocols = rest.split(|&byte| byte == b',').map(<[u8]>::to_vec).collect();
            continue;
        }
        return Err(Error::fatal(message([
            &"unexpected line: '" as _,
            &line as _,
            &"'" as _,
        ])));
    }
    data.done = seen_done;
    data.wait_for_done = seen_wait_for_done;
    data.seen_haves = seen_haves;
    data.uri_protocols = uri_protocols;
    if !data.uri_protocols.is_empty() && !writer_sideband {
        data.uri_protocols.clear();
    }
    if crate::trace2::enabled() {
        let mut object = crate::trace2::json::Object::new();
        object.member("haves", crate::trace2::json::Value::integer(data.have_obj.len() as i64));
        object.member("wants", crate::trace2::json::Value::integer(data.want_obj.len() as i64));
        object.member("want-refs", crate::trace2::json::Value::integer(data.wanted_refs.len() as i64));
        object.member("depth", crate::trace2::json::Value::integer(data.depth));
        object.member("shallows", crate::trace2::json::Value::integer(data.client_shallows.len() as i64));
        object.member("deepen-since", crate::trace2::json::Value::boolean(data.deepen_since.is_some()));
        object.member("deepen-not", crate::trace2::json::Value::integer(data.deepen_not.len() as i64));
        object.member("deepen-relative", crate::trace2::json::Value::boolean(data.deepen_relative));
        object.member(
            "filter",
            match data.filter.as_ref().map(crate::upload_pack::filter_config_name) {
                Some(name) => crate::trace2::json::Value::string(name),
                None => crate::trace2::json::Value::null(),
            },
        );
        let value = object.finish();
        let id = crate::trace2::RepositoryId::of(&service.repository);
        crate::trace2::data_json("upload-pack", Some(id), "fetch-info", &value);
    }
    if data.want_obj.is_empty() && !data.wait_for_done {
        return Ok(());
    }
    let mut send_pack = true;
    if seen_haves && !seen_done {
        let mut writer = PacketWriter { out, sideband: writer_sideband };
        writer.write_line(b"acknowledgments")?;
        if data.have_obj.is_empty() {
            writer.write_line(b"NAK")?;
        }
        for oid in data.have_obj.clone() {
            writer.write_line(format!("ACK {oid}").as_bytes())?;
        }
        let ready = !data.wait_for_done && data.ok_to_give_up(service)?;
        if ready {
            writer.write_line(b"ready")?;
            writer.delim()?;
        } else {
            writer.flush()?;
            send_pack = false;
        }
    }
    if !send_pack {
        return Ok(());
    }
    let mut writer = PacketWriter { out, sideband: writer_sideband };
    send_shallow_info(service, &mut data, &mut writer)?;
    if !data.wanted_refs.is_empty() {
        writer.write_line(b"wanted-refs")?;
        for (name, oid) in &data.wanted_refs {
            let mut line = format!("{oid} ").into_bytes();
            line.extend_from_slice(name);
            line.push(b'\n');
            writer.write(&line)?;
        }
        writer.delim()?;
    }
    if data.uri_protocols.is_empty() {
        writer.write_line(b"packfile")?;
    }
    flush_output(out)?;
    crate::upload_pack::pack::create_pack_file(service, &data, out)
}

fn send_shallow_info(service: &Service, data: &mut UploadData, writer: &mut PacketWriter<'_>) -> Result<()> {
    if data.depth == 0
        && !data.deepen_rev_list
        && data.client_shallows.is_empty()
        && !service.repo_shallow_active
    {
        return Ok(());
    }
    writer.write_line(b"shallow-info")?;
    if !data.send_shallow_list(writer, service)? && service.repo_shallow_active {
        data.deepen(writer, service, INFINITE_DEPTH)?;
    }
    writer.delim()
}
