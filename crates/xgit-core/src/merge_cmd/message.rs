//! Naming merge parents and formatting the merge message.

use crate::error::message;
use crate::fmt_merge_msg::{self, Options as FmtOptions};
use crate::object::ObjectKind;
use crate::odb::Notices;
use crate::oid::Oid;
use crate::revwalk::Walk;
use crate::{Error, Result};

use super::Session;

/// One parent named on the command line.
#[derive(Clone, Debug)]
pub(crate) struct Remote {
    /// The object id the name resolves to, before peeling.
    pub given: Oid,
    /// The commit merged, after peeling tags.
    pub commit: Oid,
    /// The argument as written, used for messages and conflict labels.
    pub name: Vec<u8>,
    /// The tag object id when the named object is an annotated tag.
    pub tag: Option<Oid>,
    /// The tag name from the tag object.
    pub tag_name: Option<Vec<u8>>,
}

fn object_kind(odb: &crate::odb::Odb, oid: &Oid) -> Result<Option<ObjectKind>> {
    Ok(odb.info(oid)?.map(|info| info.kind))
}

fn tag_name_of(odb: &crate::odb::Odb, oid: &Oid) -> Result<Option<Vec<u8>>> {
    let Some(object) = odb.read(oid)? else { return Ok(None) };
    if object.kind != ObjectKind::Tag {
        return Ok(None);
    }
    let mut rest: &[u8] = &object.data;
    while !rest.is_empty() {
        let end = rest.iter().position(|&byte| byte == b'\n').unwrap_or(rest.len());
        let line = &rest[..end];
        if line.is_empty() {
            break;
        }
        if let Some(name) = line.strip_prefix(b"tag ") {
            return Ok(Some(name.to_vec()));
        }
        rest = if end < rest.len() { &rest[end + 1..] } else { &[] };
    }
    Ok(None)
}

pub(crate) fn resolve_remote(session: &Session<'_, '_>, spec: &[u8]) -> Result<Option<Remote>> {
    let answer = session.names.resolve(
        spec,
        &crate::object_name::Options {
            hint: crate::object_name::Hint::Any,
            ..crate::object_name::Options::default()
        },
    )?;
    let crate::object_name::Answer::Found(named) = answer else { return Ok(None) };
    let given = named.oid;
    let Some(kind) = object_kind(session.odb, &given)? else { return Ok(None) };
    let commit = match kind {
        ObjectKind::Commit => given,
        ObjectKind::Tag => match session.odb.read_peeled(&given, ObjectKind::Commit)? {
            Some((commit, _)) => commit,
            None => return Ok(None),
        },
        _ => return Ok(None),
    };
    let (tag, tag_name) = if kind == ObjectKind::Tag {
        (Some(given), tag_name_of(session.odb, &given)?)
    } else {
        (None, None)
    };
    Ok(Some(Remote { given, commit, name: spec.to_vec(), tag, tag_name }))
}

pub(crate) fn write_unknown_ref(session: &mut Session<'_, '_>, reference: &[u8]) -> Result<()> {
    let mut line = b"merge: ".to_vec();
    line.extend_from_slice(reference);
    line.extend_from_slice(b" - not something we can merge\n");
    session.write_err(&line)?;
    let mut suggestions: Vec<Vec<u8>> = Vec::new();
    for listed in session.refs.list(b"refs/remotes/")? {
        let base = listed.name.rsplit(|&byte| byte == b'/').next().unwrap_or_default();
        if base == reference {
            suggestions.push(session.refs.shorten(&listed.name, true)?);
        }
    }
    if !suggestions.is_empty() {
        let header: &[u8] = if suggestions.len() == 1 {
            b"\nDid you mean this?\n"
        } else {
            b"\nDid you mean one of these?\n"
        };
        session.write_err(header)?;
        for suggestion in suggestions {
            let mut item = b"\t".to_vec();
            item.extend_from_slice(&suggestion);
            item.push(b'\n');
            session.write_err(&item)?;
        }
    }
    Err(Error::Status(1))
}

/// Upstream `merge_name`: one line describing a parent for `fmt-merge-msg`.
fn merge_name(session: &Session<'_, '_>, remote_spec: &[u8], out: &mut Vec<u8>) -> Result<()> {
    let remote_name = crate::object_name::copy_branchname(
        session.refs,
        session.repository,
        remote_spec,
        crate::object_name::BranchKind::Any,
    )?;
    let Some(remote) = resolve_remote(session, &remote_name)? else {
        let text = message([
            &"'" as _,
            &remote_name as _,
            &"' does not point to a commit" as _,
        ]);
        return Err(Error::Fatal(text));
    };
    let found = session.names.dwim_ref(&remote_name)?;
    if let Some((refname, ref_oid)) = found.first() {
        let prefix_and_kind: Option<&[u8]> = if refname.starts_with(b"refs/heads/") {
            Some(b"branch")
        } else if refname.starts_with(b"refs/tags/") {
            Some(b"tag")
        } else if refname.starts_with(b"refs/remotes/") {
            Some(b"remote-tracking branch")
        } else {
            None
        };
        if let Some(kind) = prefix_and_kind {
            out.extend_from_slice(ref_oid.to_string().as_bytes());
            out.extend_from_slice(b"\t\t");
            out.extend_from_slice(kind);
            out.extend_from_slice(b" '");
            out.extend_from_slice(&remote_name);
            out.extend_from_slice(b"' of .\n");
            return Ok(());
        }
    }

    // <name>^^^.. or <name>~<number>
    let mut trailing_len = 0usize;
    let mut ptr = remote_name.len();
    while ptr > 0 && remote_name[ptr - 1] == b'^' {
        ptr -= 1;
        trailing_len += 1;
    }
    let mut early = false;
    if trailing_len > 0 {
        early = true;
    } else if let Some(tilde) = remote_name.iter().rposition(|&byte| byte == b'~') {
        let mut seen_nonzero = false;
        let mut at = tilde + 1;
        trailing_len += 1;
        while at < remote_name.len() && remote_name[at].is_ascii_digit() {
            seen_nonzero |= remote_name[at] != b'0';
            trailing_len += 1;
            at += 1;
        }
        if at != remote_name.len() {
            trailing_len = 0;
        } else if seen_nonzero || trailing_len == 1 {
            early = true;
        }
    }
    if trailing_len > 0 {
        let mut truname = b"refs/heads/".to_vec();
        truname.extend_from_slice(&remote_name);
        truname.truncate(truname.len() - trailing_len);
        if matches!(session.refs.read(&truname)?, Some(_)) {
            out.extend_from_slice(remote.commit.to_string().as_bytes());
            out.extend_from_slice(b"\t\tbranch '");
            out.extend_from_slice(&truname[b"refs/heads/".len()..]);
            out.push(b'\'');
            if early {
                out.extend_from_slice(b" (early part)");
            }
            out.extend_from_slice(b" of .\n");
            return Ok(());
        }
    }
    if let Some(tag_oid) = remote.tag {
        let _ = tag_oid;
        out.extend_from_slice(remote.given.to_string().as_bytes());
        out.extend_from_slice(b"\t\ttag '");
        out.extend_from_slice(&remote_name);
        out.extend_from_slice(b"'\n");
        return Ok(());
    }
    out.extend_from_slice(remote.commit.to_string().as_bytes());
    out.extend_from_slice(b"\t\tcommit '");
    out.extend_from_slice(&remote_name);
    out.extend_from_slice(b"'\n");
    Ok(())
}

fn reduce_parents(
    session: &Session<'_, '_>,
    head: Option<Oid>,
    mut remotes: Vec<Remote>,
) -> Result<(Vec<Remote>, bool)> {
    let mut all: Vec<Oid> = Vec::new();
    if let Some(head) = head {
        all.push(head);
    }
    for remote in &remotes {
        all.push(remote.commit);
    }
    let mut walk = Walk::new(session.odb, session.repository, session.environment, session.directory);
    let reduced = walk.reduce_heads(&all)?;
    let mut head_subsumed = true;
    let mut kept_ids: Vec<Oid> = Vec::new();
    for oid in reduced {
        if Some(oid) == head {
            head_subsumed = false;
        } else {
            kept_ids.push(oid);
        }
    }
    let mut kept = Vec::new();
    for oid in kept_ids {
        if let Some(index) = remotes.iter().position(|remote| remote.commit == oid) {
            kept.push(remotes.remove(index));
        }
    }
    Ok((kept, head_subsumed))
}

/// Upstream `handle_fetch_head`.
fn handle_fetch_head(
    session: &Session<'_, '_>,
    remotes: &mut Vec<Remote>,
    merge_names: Option<&mut Vec<u8>>,
) -> Result<()> {
    let path = session.repository.git_dir.join("FETCH_HEAD");
    let data = std::fs::read(&path).map_err(|error| Error::io("could not read", &path, &error))?;
    if let Some(merge_names) = merge_names {
        merge_names.extend_from_slice(&data);
    }
    let hexsz = session.hash.hex_len();
    let mut pos = 0usize;
    while pos < data.len() {
        let line_end = data[pos..].iter().position(|&byte| byte == b'\n').map_or(data.len(), |at| pos + at + 1);
        let line = &data[pos..line_end];
        pos = line_end;
        if line.len() < hexsz + 2 {
            let bad = line.strip_suffix(b"\n").unwrap_or(line);
            let text = message([
                &"not something we can merge in " as _,
                &path.as_os_str().as_encoded_bytes() as _,
                &": " as _,
                &bad as _,
            ]);
            return Err(Error::Fatal(text));
        }
        let Some(_oid) = Oid::from_hex(session.hash, &line[..hexsz]) else {
            let bad = line.strip_suffix(b"\n").unwrap_or(line);
            let text = message([
                &"not something we can merge in " as _,
                &path.as_os_str().as_encoded_bytes() as _,
                &": " as _,
                &bad as _,
            ]);
            return Err(Error::Fatal(text));
        };
        if &line[hexsz..hexsz + 2] != b"\t\t" {
            continue;
        }
        let Some(remote) = resolve_remote(session, &line[..hexsz])? else {
            let bad = line.strip_suffix(b"\n").unwrap_or(line);
            let text = message([
                &"not something we can merge in " as _,
                &path.as_os_str().as_encoded_bytes() as _,
                &": " as _,
                &bad as _,
            ]);
            return Err(Error::Fatal(text));
        };
        remotes.push(remote);
    }
    Ok(())
}

/// Upstream `prepare_merge_message`.
fn prepare_merge_message(session: &mut Session<'_, '_>, merge_names: &[u8]) -> Result<()> {
    let options = FmtOptions {
        add_title: !session.options.have_message,
        credit_people: session.options.option_edit > 0,
        shortlog_len: session.options.shortlog_len,
        into_name: session.options.into_name.as_deref(),
    };
    let workspace = crate::reffilter::Workspace::open(session.repository, session.environment, session.directory)?;
    let mut message = std::mem::take(&mut session.merge_msg);
    let result = fmt_merge_msg::fmt_merge_msg(&workspace, merge_names, &options, &session.settings.fmt, &mut message);
    session.merge_msg = message;
    let mut buffer = Vec::new();
    let _ = workspace.write_messages(&mut buffer);
    if !buffer.is_empty() {
        session.write_err(&buffer)?;
    }
    result?;
    if !session.merge_msg.is_empty() {
        session.merge_msg.truncate(session.merge_msg.len() - 1);
    }
    Ok(())
}

/// Upstream `collect_parents`. Returns the reduced parents, whether HEAD was subsumed, and
/// the generated message lines piece.
pub(crate) fn collect_parents(
    session: &mut Session<'_, '_>,
    head: Option<Oid>,
    arguments: &[Vec<u8>],
    want_message: bool,
) -> Result<(Vec<Remote>, bool)> {
    let mut remotes: Vec<Remote> = Vec::new();
    let mut merge_names = Vec::new();
    let autogen = want_message && (!session.options.have_message || session.options.shortlog_len > 0);
    if let Some(head) = head {
        remotes.push(Remote {
            given: head,
            commit: head,
            name: b"HEAD".to_vec(),
            tag: None,
            tag_name: None,
        });
    }
    if arguments.len() == 1 && arguments[0] == b"FETCH_HEAD" {
        handle_fetch_head(session, &mut remotes, if autogen { Some(&mut merge_names) } else { None })?;
        let (reduced, head_subsumed) = reduce_parents(session, head, remotes)?;
        if want_message && autogen {
            prepare_merge_message(session, &merge_names)?;
        }
        return Ok((reduced, head_subsumed));
    }
    for argument in arguments {
        let Some(remote) = resolve_remote(session, argument)? else {
            write_unknown_ref(session, argument)?;
            return Ok((Vec::new(), true));
        };
        remotes.push(remote);
    }
    let (reduced, head_subsumed) = reduce_parents(session, head, remotes)?;
    if autogen {
        for remote in &reduced {
            merge_name(session, &remote.name, &mut merge_names)?;
        }
    }
    if want_message && autogen {
        prepare_merge_message(session, &merge_names)?;
    }
    Ok((reduced, head_subsumed))
}

/// Upstream `merging_a_throwaway_tag`.
pub(crate) fn merging_a_throwaway_tag(session: &Session<'_, '_>, remote: &Remote) -> Result<bool> {
    let Some(tag_oid) = remote.tag else { return Ok(false) };
    let Some(tag_name) = &remote.tag_name else { return Ok(false) };
    let mut tag_ref = b"refs/tags/".to_vec();
    tag_ref.extend_from_slice(tag_name);
    let exists = matches!(session.refs.read(&tag_ref)?, Some(crate::refs::Target::Oid(oid)) if oid == tag_oid);
    Ok(!exists)
}

/// Upstream `verify_merge_signature`.
pub(crate) fn verify_merge_signature(
    session: &mut Session<'_, '_>,
    remote: &Remote,
    check_trust_level: bool,
) -> Result<()> {
    let Some(object) = session.odb.read(&remote.commit)? else {
        return Ok(());
    };
    let notices = Notices::default();
    let sigc = crate::gpg::check_commit_signature(
        &object.data,
        session.hash,
        &session.repository.config,
        session.environment,
        &notices,
    )?;
    let mut notice_buffer = Vec::new();
    let _ = notices.write_to(&mut notice_buffer);
    if !notice_buffer.is_empty() {
        session.write_err(&notice_buffer)?;
    }
    let abbreviated = session.names.abbreviate(&remote.commit, Some(crate::diff::DEFAULT_ABBREV))?;
    let signer = sigc.signer.clone().unwrap_or_default();
    let settings = crate::gpg::Settings::from_config(&session.repository.config, session.environment)?;
    let below_config = sigc.trust_level < settings.min_trust_level();
    match sigc.result {
        b'G' => {
            let untrusted = below_config
                || (check_trust_level && sigc.trust_level < crate::gpg::TrustLevel::Marginal);
            if untrusted {
                return Err(Error::fatal(message([
                    &"Commit " as _,
                    &abbreviated as _,
                    &" has an untrusted GPG signature, allegedly by " as _,
                    &signer as _,
                    &"." as _,
                ])));
            }
        }
        b'B' => {
            return Err(Error::fatal(message([
                &"Commit " as _,
                &abbreviated as _,
                &" has a bad GPG signature allegedly by " as _,
                &signer as _,
                &"." as _,
            ])));
        }
        _ => {
            return Err(Error::fatal(message([
                &"Commit " as _,
                &abbreviated as _,
                &" does not have a GPG signature." as _,
            ])));
        }
    }
    if session.options.verbosity >= 0 {
        let mut line = b"Commit ".to_vec();
        line.extend_from_slice(&abbreviated);
        line.extend_from_slice(b" has a good GPG signature by ");
        line.extend_from_slice(&signer);
        line.push(b'\n');
        session.write_out(&line)?;
    }
    Ok(())
}
