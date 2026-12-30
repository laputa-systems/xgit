//! What `git receive-pack` offers to a client before reading its commands: every visible ref,
//! the alternate repository's refs as `.have`, shallow boundaries and the capabilities.
//! Ported from `write_head_info` and `show_ref` of upstream `builtin/receive-pack.c`,
//! `odb_for_each_alternate_ref` of `odb.c` and `ref_is_hidden` of `refs.c`.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::ffi::OsStringExt as _;
use std::path::Path;

use crate::config::Config;
use crate::connect;
use crate::environment::Environment;
use crate::odb::{Notices, Odb};
use crate::oid::{HashKind, Oid};
use crate::refs::Refs;
use crate::repository::Repository;
use crate::run_command::{ChildProcess, Stream};
use crate::wildmatch;
use crate::{Error, Result, COMPATIBLE_WITH};

use super::config::Settings;
use super::wire::{concat, flush, packet, write_all};

const LOCAL_REPO_ENV: [&str; 15] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

pub(super) fn ref_is_hidden(refname: Option<&[u8]>, refname_full: &[u8], rules: &[Vec<u8>]) -> bool {
    for rule in rules.iter().rev() {
        let (negated, rule) = match rule.strip_prefix(b"!") {
            Some(rest) => (true, rest),
            None => (false, rule.as_slice()),
        };
        let (full, rule) = match rule.strip_prefix(b"^") {
            Some(rest) => (true, rest),
            None => (false, rule),
        };
        let subject = if full { Some(refname_full) } else { refname };
        let Some(subject) = subject else { continue };
        if let Some(rest) = subject.strip_prefix(rule)
            && (rest.is_empty() || rest[0] == b'/')
        {
            return !negated;
        }
    }
    false
}

fn capabilities(
    hash: HashKind,
    settings: &Settings,
    push_cert_nonce: Option<&[u8]>,
    session_id: Option<&[u8]>,
) -> Vec<u8> {
    let mut caps = b"report-status report-status-v2 delete-refs side-band-64k quiet".to_vec();
    if settings.advertise_atomic_push {
        caps.extend_from_slice(b" atomic");
    }
    if settings.prefer_ofs_delta {
        caps.extend_from_slice(b" ofs-delta");
    }
    if let Some(nonce) = push_cert_nonce {
        caps.extend_from_slice(b" push-cert=");
        caps.extend_from_slice(nonce);
    }
    if settings.advertise_push_options {
        caps.extend_from_slice(b" push-options");
    }
    if let Some(session) = session_id {
        caps.extend_from_slice(b" session-id=");
        caps.extend_from_slice(session);
    }
    caps.extend_from_slice(b" object-format=");
    caps.extend_from_slice(hash.name().as_bytes());
    caps.extend_from_slice(b" agent=git/");
    caps.extend_from_slice(COMPATIBLE_WITH.as_bytes());
    caps
}

fn show_ref(
    out: &mut dyn std::io::Write,
    path: &[u8],
    oid: &Oid,
    caps: &[u8],
    sent_capabilities: &mut bool,
) -> Result<()> {
    let mut line = oid.to_string().into_bytes();
    line.push(b' ');
    line.extend_from_slice(path);
    if !*sent_capabilities {
        line.push(0);
        line.extend_from_slice(caps);
        *sent_capabilities = true;
    }
    line.push(b'\n');
    packet(out, &line)
}

pub(super) fn write_head_info(
    repository: &Repository,
    odb: &Odb,
    refs: &Refs,
    config: &Config,
    environment: &Environment,
    entered_directory: &Path,
    hash: HashKind,
    settings: &Settings,
    namespace: &super::namespace::Namespace,
    push_cert_nonce: Option<&[u8]>,
    session_id: Option<&[u8]>,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    let caps = capabilities(hash, settings, push_cert_nonce, session_id);
    let mut seen = std::collections::HashSet::new();
    let mut sent_capabilities = false;
    for reference in refs.list(b"refs/")? {
        let path = namespace.strip(&reference.name);
        if ref_is_hidden(path, &reference.name, &settings.hidden_refs) {
            continue;
        }
        let advertised = match path {
            None => {
                if !seen.insert(reference.oid) {
                    continue;
                }
                b".have".as_slice()
            }
            Some(logical) => {
                seen.insert(reference.oid);
                logical
            }
        };
        show_ref(out, advertised, &reference.oid, &caps, &mut sent_capabilities)?;
    }
    for oid in alternate_have_oids(repository, odb, config, environment, entered_directory, hash, err)? {
        if seen.insert(oid) {
            show_ref(out, b".have", &oid, &caps, &mut sent_capabilities)?;
        }
    }
    if !sent_capabilities {
        let null = Oid::null(hash);
        show_ref(out, b"capabilities^{}", &null, &caps, &mut sent_capabilities)?;
    }
    advertise_shallow(environment, repository, hash, out)?;
    flush(out)
}

fn advertise_shallow(
    environment: &Environment,
    repository: &Repository,
    hash: HashKind,
    out: &mut dyn std::io::Write,
) -> Result<()> {
    let path = match environment.get("GIT_SHALLOW_FILE") {
        Some(path) if path.is_empty() => return Ok(()),
        Some(path) => Path::new(path).to_path_buf(),
        None => repository.common_dir.join("shallow"),
    };
    let text = match std::fs::read(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(Error::io("cannot read", &path, &error)),
    };
    if text.is_empty() {
        return Ok(());
    }
    for line in text.split(|&byte| byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Some(oid) = Oid::from_hex(hash, line) else { continue };
        let text = concat(&[b"shallow ", oid.to_string().as_bytes(), b"\n"]);
        packet(out, &text)?;
    }
    Ok(())
}

fn alternate_environment(environment: &Environment) -> Environment {
    let mut clean = environment.clone();
    for name in LOCAL_REPO_ENV {
        clean.remove(name);
    }
    clean
}

fn alternate_have_oids(
    repository: &Repository,
    odb: &Odb,
    config: &Config,
    environment: &Environment,
    entered_directory: &Path,
    hash: HashKind,
    err: &mut dyn std::io::Write,
) -> Result<Vec<Oid>> {
    let own = crate::config::real_path(&repository.common_dir).ok();
    let mut oids = Vec::new();
    for alternate in odb.alternates() {
        let bytes = alternate.as_os_str().as_bytes();
        let Some(base) = bytes.strip_suffix(b"/objects") else { continue };
        let repo_dir = std::path::PathBuf::from(OsStr::from_bytes(base));
        if !repo_dir.join("refs").is_dir() {
            continue;
        }
        if repo_dir.join("shallow").exists() || repo_dir.join("info/grafts").exists() {
            continue;
        }
        if let Some(own) = &own
            && crate::config::real_path(&repo_dir).ok().as_ref() == Some(own)
        {
            continue;
        }
        let command = config
            .get("core.alternaterefscommand")
            .map(|entry| entry.string().map(<[u8]>::to_vec))
            .transpose()?;
        let found = match command {
            Some(command) => {
                read_alternate_refs_command(&command, &repo_dir, environment, entered_directory, hash, err)?
            }
            None => {
                let prefixes = config
                    .get("core.alternaterefsprefixes")
                    .map(|entry| entry.string().map(<[u8]>::to_vec))
                    .transpose()?
                    .map(|value| {
                        value
                            .split(|byte| byte.is_ascii_whitespace())
                            .filter(|part| !part.is_empty())
                            .map(<[u8]>::to_vec)
                            .collect::<Vec<_>>()
                    });
                read_alternate_refs_internal(&repo_dir, prefixes.as_deref(), environment)?
            }
        };
        oids.extend(found);
    }
    Ok(oids)
}

fn for_each_ref_pattern_matches(patterns: &[Vec<u8>], name: &[u8]) -> bool {
    let flags = wildmatch::Flags { ignore_case: false, pathname: true };
    for pattern in patterns {
        let plen = pattern.len();
        if plen <= name.len()
            && name.starts_with(pattern)
            && (name.len() == plen || name[plen] == b'/' || pattern.last() == Some(&b'/'))
        {
            return true;
        }
        if wildmatch::matches(pattern, name, flags) {
            return true;
        }
    }
    false
}

fn read_alternate_refs_internal(
    repo_dir: &Path,
    prefixes: Option<&[Vec<u8>]>,
    environment: &Environment,
) -> Result<Vec<Oid>> {
    let clean = alternate_environment(environment);
    let repository = match connect::open_local_repository(&clean, repo_dir.as_os_str().as_bytes()) {
        Ok(repository) => repository,
        Err(_) => return Ok(Vec::new()),
    };
    let refs = match Refs::open(&repository) {
        Ok(refs) => refs,
        Err(_) => return Ok(Vec::new()),
    };
    let mut oids = Vec::new();
    for reference in refs.list(b"refs/")? {
        if let Some(prefixes) = prefixes
            && !prefixes.is_empty()
            && !for_each_ref_pattern_matches(prefixes, &reference.name)
        {
            continue;
        }
        oids.push(reference.oid);
    }
    Ok(oids)
}

fn read_alternate_refs_command(
    command: &[u8],
    repo_dir: &Path,
    environment: &Environment,
    entered_directory: &Path,
    hash: HashKind,
    err: &mut dyn std::io::Write,
) -> Result<Vec<Oid>> {
    let clean = alternate_environment(environment);
    let arguments = vec![
        OsString::from_vec(command.to_vec()),
        OsString::from(repo_dir.as_os_str()),
    ];
    let mut process = ChildProcess::new(&clean, arguments);
    process.shell = true;
    process.base = Some(entered_directory);
    process.stdin = Stream::Null;
    process.stdout = Stream::Pipe;
    let notices = Notices::default();
    let mut running = match process.start(&notices) {
        Ok(running) => running,
        Err(_) => {
            let _ = notices.write_to(err);
            return Ok(Vec::new());
        }
    };
    let exchange = running.exchange(b"");
    let _ = running.finish();
    let _ = notices.write_to(err);
    let output = exchange.output;
    let mut oids = Vec::new();
    let mut at = 0usize;
    while at < output.len() {
        let end = output[at..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(output.len(), |offset| at + offset);
        let line = &output[at..end];
        at = if end < output.len() { end + 1 } else { end };
        let Some(oid) = Oid::from_hex(hash, line) else {
            let text = concat(&[b"warning: invalid line while parsing alternate refs: ", line, b"\n"]);
            write_all(err, &text)?;
            break;
        };
        oids.push(oid);
    }
    Ok(oids)
}
