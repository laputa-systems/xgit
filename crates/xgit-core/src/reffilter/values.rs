//! Filling atom values for one ref item, following upstream `populate_value`.
use crate::commit_object::Commit as ParsedCommit;
use crate::date::{self, DateMode};
use crate::object::ObjectKind;
use crate::odb::{ReadError, Tag};
use crate::oid::Oid;
use crate::{Error, Result};

use super::atom::{
    AtomType, ContentsOption, Format, OidOption, OidSpec, RawOption, RefnameSpec, SignatureOption,
    Source, Spec, UsedAtom,
};
use super::track;
use super::worktree;
use super::{AtomValue, Peeled, RefItem, Workspace, REF_ISSYMREF};

fn empty_value() -> AtomValue {
    AtomValue::default()
}

fn text_value(bytes: Vec<u8>) -> AtomValue {
    AtomValue { bytes, size: None, value: 0 }
}

fn numeric_value(value: u64) -> AtomValue {
    AtomValue { bytes: value.to_string().into_bytes(), size: None, value }
}

fn refname_spec_of(atom: &UsedAtom) -> RefnameSpec {
    match &atom.spec {
        Spec::Refname(spec) => *spec,
        _ => RefnameSpec::default(),
    }
}

fn oid_abbrev(workspace: &Workspace, oid: &Oid, spec: &OidSpec) -> Vec<u8> {
    let hex = format!("{oid}");
    match spec.option {
        OidOption::Full => hex.into_bytes(),
        OidOption::Short => {
            let least = workspace.odb().default_digits().unwrap_or(7);
            abbreviate(&hex, workspace, oid, least)
        }
        OidOption::Length(length) => abbreviate(&hex, workspace, oid, length),
    }
}

fn abbreviate(hex: &str, workspace: &Workspace, oid: &Oid, least: usize) -> Vec<u8> {
    if least >= hex.len() {
        return hex.as_bytes().to_vec();
    }
    let digits = workspace
        .odb()
        .unique_digits(oid, least)
        .unwrap_or(least)
        .clamp(least, hex.len());
    hex.as_bytes()[..digits].to_vec()
}

fn grab_oid(workspace: &Workspace, spec: &OidSpec, oid: &Oid) -> Vec<u8> {
    oid_abbrev(workspace, oid, spec)
}

fn get_refname(workspace: &Workspace, atom: &UsedAtom, item: &RefItem) -> Vec<u8> {
    if item.kind & super::FILTER_REFS_DETACHED_HEAD != 0 {
        return worktree::head_description(workspace);
    }
    track::show_ref(workspace, &refname_spec_of(atom), &item.refname)
}

fn get_symref(workspace: &Workspace, atom: &UsedAtom, item: &RefItem) -> Vec<u8> {
    match &item.symref {
        Some(target) => track::show_ref(workspace, &refname_spec_of(atom), target),
        None => Vec::new(),
    }
}


pub fn ensure_values(workspace: &Workspace, format: &Format, item: &mut RefItem) -> Result<()> {
    if item.values.is_some() {
        return Ok(());
    }
    populate(workspace, format, item)
}

fn populate(workspace: &Workspace, format: &Format, item: &mut RefItem) -> Result<()> {
    let atoms = &format.atoms;
    let mut vals: Vec<Option<AtomValue>> = vec![None; atoms.len()];

    if format.need_symref && item.symref.is_none() && item.flag & REF_ISSYMREF != 0 {
        let target = match workspace.refs().read(&item.refname)? {
            Some(crate::refs::Target::Symbolic(target)) => Some(target),
            _ => None,
        };
        item.symref = Some(target.unwrap_or_default());
    }

    let mut ahead_behind_index = 0usize;
    let mut is_base_index = 0usize;
    for (index, atom) in atoms.iter().enumerate() {
        let deref = atom.deref;
        let plain = atom.plain_name();
        let mut set = |value: AtomValue| vals[index] = Some(value);
        match atom.kind {
            AtomType::Refname => {
                let mut name = get_refname(workspace, atom, item);
                if deref {
                    name.extend_from_slice(b"^{}");
                }
                set(text_value(name));
            }
            AtomType::WorktreePath => {
                let path = worktree::worktree_path(workspace, &item.refname, item.kind);
                set(text_value(path));
            }
            AtomType::Symref => {
                let mut name = get_symref(workspace, atom, item);
                if deref {
                    name.extend_from_slice(b"^{}");
                }
                set(text_value(name));
            }
            AtomType::Upstream => {
                let Some(branch_name) = item.refname.strip_prefix(b"refs/heads/") else {
                    set(text_value(Vec::new()));
                    continue;
                };
                let model = track::model(workspace);
                let upstream = track::upstream_for(workspace, &model, branch_name);
                let value = match upstream {
                    Some(refname) => {
                        let spec = match &atom.spec {
                            Spec::RemoteRef(spec) => spec,
                            _ => unreachable!("remote spec"),
                        };
                        let mut name = Some(refname);
                        track::fill_remote_ref_details(workspace, &model, spec, &mut name, branch_name)
                            .unwrap_or_default()
                    }
                    None => Vec::new(),
                };
                set(text_value(value));
            }
            AtomType::Push => {
                let push = matches!(&atom.spec, Spec::RemoteRef(spec) if spec.push);
                if !push {
                    continue;
                }
                set(text_value(Vec::new()));
                let Some(branch_name) = item.refname.strip_prefix(b"refs/heads/") else {
                    continue;
                };
                let spec = match &atom.spec {
                    Spec::RemoteRef(spec) => spec,
                    _ => unreachable!("remote spec"),
                };
                let model = track::model(workspace);
                let mut refname = if spec.push_remote {
                    None
                } else {
                    match track::push_for(workspace, &model, branch_name) {
                        Some(name) => Some(name),
                        None => continue,
                    }
                };
                let value = track::fill_remote_ref_details(
                    workspace,
                    &model,
                    spec,
                    &mut refname,
                    branch_name,
                )
                .unwrap_or_default();
                set(text_value(value));
            }
            AtomType::Color => {
                let bytes = match &atom.spec {
                    Spec::Color(bytes) => bytes.clone(),
                    _ => Vec::new(),
                };
                set(text_value(bytes));
            }
            AtomType::Flag => {
                let mut flags = Vec::new();
                if item.flag & REF_ISSYMREF != 0 {
                    flags.extend_from_slice(b",symref");
                }
                if item.flag & super::REF_ISPACKED != 0 {
                    flags.extend_from_slice(b",packed");
                }
                if flags.first() == Some(&b',') {
                    flags.remove(0);
                }
                set(text_value(flags));
            }
            AtomType::ObjectName if !deref => {
                let spec = match &atom.spec {
                    Spec::Oid(spec) => spec,
                    _ => unreachable!("oid spec"),
                };
                set(text_value(grab_oid(workspace, spec, &item.objectname)));
            }
            AtomType::Head => {
                let head = match &atom.spec {
                    Spec::Head(head) => head.as_deref(),
                    _ => None,
                };
                let text = if head.is_some_and(|head| head == item.refname.as_slice()) { "*" } else { " " };
                set(text_value(text.as_bytes().to_vec()));
            }
            AtomType::Align | AtomType::End | AtomType::Then | AtomType::Else => {
                set(empty_value());
            }
            AtomType::If => {
                let text = plain.strip_prefix(b"if:").unwrap_or_default().to_vec();
                set(text_value(text));
            }
            AtomType::Rest => {
                set(text_value(item.rest.clone().unwrap_or_default()));
            }
            AtomType::AheadBehind => {
                if let Some(counts) = &item.counts {
                    if let Some(count) = counts.get(ahead_behind_index) {
                        ahead_behind_index += 1;
                        set(text_value(format!("{} {}", count.ahead, count.behind).into_bytes()));
                    } else {
                        set(text_value(Vec::new()));
                    }
                } else {
                    set(text_value(Vec::new()));
                }
            }
            AtomType::IsBase => {
                let value = item
                    .is_base
                    .as_ref()
                    .and_then(|values| values.get(is_base_index))
                    .and_then(Option::as_ref)
                    .map(|name| [b"(".as_slice(), name.as_slice(), b")"].concat())
                    .unwrap_or_default();
                is_base_index += 1;
                set(text_value(value));
            }
            _ => {}
        }
    }

    for (index, atom) in atoms.iter().enumerate() {
        if vals[index].is_none() && atom.source == Source::None {
            return Err(Error::fatal(format!(
                "missing object {} for {}",
                item.objectname,
                String::from_utf8_lossy(&item.refname)
            )));
        }
    }

    let mut oi_info = false;
    let mut oi_content = false;
    let mut oi_deref_info = false;
    let mut oi_deref_content = false;
    for atom in atoms {
        match atom.kind {
            AtomType::ObjectType | AtomType::ObjectSize | AtomType::DeltaBase => {
                if atom.deref {
                    oi_deref_info = true;
                } else {
                    oi_info = true;
                }
            }
            _ => {}
        }
        if atom.source == Source::Obj {
            if atom.deref {
                oi_deref_content = true;
            } else {
                oi_content = true;
            }
        }
    }
    if format.need_tagged {
        oi_content = true;
    }

    if !oi_info && !oi_content && !oi_deref_info && !oi_deref_content {
        item.values = Some(fill_missing(vals));
        return Ok(());
    }

    let refname_text = String::from_utf8_lossy(&item.refname).into_owned();
    let missing = |oid: &Oid| {
        Error::fatal(format!("missing object {oid} for {refname_text}"))
    };
    let info = match workspace.odb().info(&item.objectname) {
        Ok(Some(info)) => info,
        Ok(None) => return Err(missing(&item.objectname)),
        Err(ReadError::Failed(error)) => return Err(error),
        Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
    };
    let (disk_size, delta_base) = if oi_info {
        let (disk, delta) = object_storage(workspace, &item.objectname)?;
        (disk, delta)
    } else {
        (0, Oid::null(workspace.hash()))
    };
    if oi_info {
        fill_common(workspace, atoms, &mut vals, false, &info, info.size, disk_size, &delta_base, &item.objectname);
    }
    if oi_content {
        let object = match workspace.odb().read(&item.objectname) {
            Ok(Some(object)) => object,
            Ok(None) => return Err(missing(&item.objectname)),
            Err(ReadError::Failed(error)) => return Err(error),
            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
        };
        grab_values(
            workspace,
            atoms,
            &mut vals,
            format,
            false,
            &object.kind,
            &object.data,
            item,
            &item.objectname.clone(),
        )?;
    }
    if !format.need_tagged || info.kind != ObjectKind::Tag {
        item.values = Some(fill_missing(vals));
        return Ok(());
    }

    let deref_oid = if !item.peeled_oid.is_null() {
        item.peeled_oid
    } else {
        match workspace.peel_tags(item.objectname)? {
            Peeled::Object(oid, kind) => {
                debug_assert_ne!(kind, ObjectKind::Tag);
                oid
            }
            Peeled::Mismatch { tag, target, actual, declared } => {
                let _ = (tag, target, actual, declared);
                return Err(Error::fatal("bad tag"));
            }
            Peeled::Missing | Peeled::Malformed => return Err(Error::fatal("bad tag")),
        }
    };
    let info = match workspace.odb().info(&deref_oid) {
        Ok(Some(info)) => info,
        Ok(None) => return Err(missing(&deref_oid)),
        Err(ReadError::Failed(error)) => return Err(error),
        Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
    };
    let (disk_size, delta_base) = if oi_deref_info {
        object_storage(workspace, &deref_oid)?
    } else {
        (0, Oid::null(workspace.hash()))
    };
    if oi_deref_info {
        fill_common(workspace, atoms, &mut vals, true, &info, info.size, disk_size, &delta_base, &deref_oid);
    }
    for (index, atom) in atoms.iter().enumerate() {
        if atom.deref && atom.kind == AtomType::ObjectName {
            let spec = match &atom.spec {
                Spec::Oid(spec) => spec,
                _ => unreachable!("oid spec"),
            };
            vals[index] = Some(text_value(grab_oid(workspace, spec, &deref_oid)));
        }
    }
    if oi_deref_content {
        let object = match workspace.odb().read(&deref_oid) {
            Ok(Some(object)) => object,
            Ok(None) => return Err(missing(&deref_oid)),
            Err(ReadError::Failed(error)) => return Err(error),
            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
        };
        grab_values(
            workspace,
            atoms,
            &mut vals,
            format,
            true,
            &object.kind,
            &object.data,
            item,
            &deref_oid,
        )?;
    }
    item.values = Some(fill_missing(vals));
    Ok(())
}

fn fill_missing(vals: Vec<Option<AtomValue>>) -> Vec<AtomValue> {
    vals.into_iter().map(|value| value.unwrap_or_default()).collect()
}

fn object_storage(workspace: &Workspace, oid: &Oid) -> Result<(u64, Oid)> {
    nested_storage(workspace, oid)
}

fn nested_storage(workspace: &Workspace, oid: &Oid) -> Result<(u64, Oid)> {
    match workspace.odb().storage(oid) {
        Ok(Some(storage)) => Ok((storage.size, storage.delta_base.unwrap_or_else(|| Oid::null(workspace.hash())))),
        Ok(None) => Ok((0, Oid::null(workspace.hash()))),
        Err(ReadError::Failed(error)) => Err(error),
        Err(ReadError::Corrupt(_)) => Ok((0, Oid::null(workspace.hash()))),
    }
}

#[expect(clippy::too_many_arguments, reason = "mirrors upstream arguments")]
fn fill_common(
    workspace: &Workspace,
    atoms: &[UsedAtom],
    vals: &mut [Option<AtomValue>],
    deref: bool,
    info: &crate::odb::Info,
    size: u64,
    disk_size: u64,
    delta_base: &Oid,
    oid: &Oid,
) {
    for (index, atom) in atoms.iter().enumerate() {
        if atom.deref != deref {
            continue;
        }
        match atom.kind {
            AtomType::ObjectType => {
                vals[index] = Some(text_value(info.kind.name().as_bytes().to_vec()));
            }
            AtomType::ObjectSize => {
                let disk = matches!(atom.spec, Spec::ObjectSize { disk: true });
                let value = if disk { disk_size } else { size };
                vals[index] = Some(numeric_value(value));
            }
            AtomType::DeltaBase => {
                vals[index] = Some(text_value(delta_base.to_string().into_bytes()));
            }
            AtomType::ObjectName if deref => {
                let spec = match &atom.spec {
                    Spec::Oid(spec) => spec,
                    _ => unreachable!("oid spec"),
                };
                vals[index] = Some(text_value(grab_oid(workspace, spec, oid)));
            }
            _ => {}
        }
    }
}

#[expect(clippy::too_many_arguments, reason = "mirrors upstream grab_values arguments")]
fn grab_values(
    workspace: &Workspace,
    atoms: &[UsedAtom],
    vals: &mut [Option<AtomValue>],
    format: &Format,
    deref: bool,
    kind: &ObjectKind,
    data: &[u8],
    item: &RefItem,
    oid: &Oid,
) -> Result<()> {
    match kind {
        ObjectKind::Tag => {
            let tag = match Tag::parse(oid, data) {
                Ok(Some(tag)) => tag,
                Ok(None) => {
                    return Err(Error::fatal(format!(
                        "parse_object_buffer failed on {oid} for {}",
                        String::from_utf8_lossy(&item.refname)
                    )));
                }
                Err(error) => return Err(error),
            };
            for (index, atom) in atoms.iter().enumerate() {
                if atom.deref != deref {
                    continue;
                }
                match atom.kind {
                    AtomType::Tag => vals[index] = Some(text_value(tag.name.clone())),
                    AtomType::Type => {
                        vals[index] = Some(text_value(tag.kind.name().as_bytes().to_vec()));
                    }
                    AtomType::Object => {
                        vals[index] = Some(text_value(tag.target.to_string().into_bytes()));
                    }
                    _ => {}
                }
            }
            grab_sub_body_contents(atoms, vals, deref, kind, data);
            grab_person(workspace, atoms, vals, deref, b"tagger", data)?;
            grab_describe_values(workspace, atoms, vals, deref, oid);
        }
        ObjectKind::Commit => {
            let commit = match ParsedCommit::parse(data, workspace.hash()) {
                Ok(commit) => commit,
                Err(_) => {
                    return Err(Error::fatal(format!(
                        "parse_object_buffer failed on {oid} for {}",
                        String::from_utf8_lossy(&item.refname)
                    )));
                }
            };
            for (index, atom) in atoms.iter().enumerate() {
                if atom.deref != deref {
                    continue;
                }
                match atom.kind {
                    AtomType::Tree => {
                        let spec = match &atom.spec {
                            Spec::Oid(spec) => spec,
                            _ => unreachable!("oid spec"),
                        };
                        vals[index] = Some(text_value(oid_abbrev(workspace, &commit.tree, spec)));
                    }
                    AtomType::NumParent => {
                        vals[index] = Some(numeric_value(commit.parents.len() as u64));
                    }
                    AtomType::Parent => {
                        let spec = match &atom.spec {
                            Spec::Oid(spec) => spec,
                            _ => unreachable!("oid spec"),
                        };
                        let mut out = Vec::new();
                        for (position, parent) in commit.parents.iter().enumerate() {
                            if position > 0 {
                                out.push(b' ');
                            }
                            out.extend_from_slice(&oid_abbrev(workspace, parent, spec));
                        }
                        vals[index] = Some(text_value(out));
                    }
                    _ => {}
                }
            }
            grab_sub_body_contents(atoms, vals, deref, kind, data);
            grab_person(workspace, atoms, vals, deref, b"author", data)?;
            grab_person(workspace, atoms, vals, deref, b"committer", data)?;
            grab_signature(workspace, atoms, vals, deref, data);
            grab_describe_values(workspace, atoms, vals, deref, oid);
        }
        ObjectKind::Tree | ObjectKind::Blob => {
            grab_sub_body_contents(atoms, vals, deref, kind, data);
        }
    }
    let _ = format;
    Ok(())
}

struct SubPos {
    sub: usize,
    sublen: usize,
    body: usize,
    bodylen: usize,
    nonsiglen: usize,
    sig: usize,
    siglen: usize,
}

const SIGNATURE_HEADERS: [&[u8]; 4] = [
    b"-----BEGIN PGP SIGNATURE-----",
    b"-----BEGIN PGP MESSAGE-----",
    b"-----BEGIN SIGNED MESSAGE-----",
    b"-----BEGIN SSH SIGNATURE-----",
];

fn parse_signed_buffer(buf: &[u8]) -> usize {
    let mut len = 0usize;
    let mut matched = buf.len();
    while len < buf.len() {
        if SIGNATURE_HEADERS.iter().any(|header| buf[len..].starts_with(header)) {
            matched = len;
        }
        match buf[len..].iter().position(|&byte| byte == b'\n') {
            Some(offset) => len += offset + 1,
            None => break,
        }
    }
    matched
}

fn find_subpos(data: &[u8]) -> SubPos {
    let len = data.len();
    let mut buf = 0usize;
    while buf < len && data[buf] != b'\n' {
        match data[buf..].iter().position(|&byte| byte == b'\n') {
            Some(offset) => buf += offset + 1,
            None => buf = len,
        }
    }
    while buf < len && data[buf] == b'\n' {
        buf += 1;
    }
    let end = data[buf..].iter().position(|&byte| byte == 0).map_or(len, |offset| buf + offset);
    let sig = buf + parse_signed_buffer(&data[buf..end]);
    let siglen = end.saturating_sub(sig);
    let sub = buf;
    let find_twice = |needle: &[u8], from: usize| -> Option<usize> {
        if needle.is_empty() || from + needle.len() > end {
            return None;
        }
        data[from..end]
            .windows(needle.len())
            .position(|window| window == needle)
            .map(|offset| from + offset)
    };
    let mut eol = find_twice(b"\n\n", sub)
        .or_else(|| find_twice(b"\r\n\r\n", sub))
        .map_or(sig, |found| found.min(sig));
    if eol < sub {
        eol = sub;
    }
    let mut sublen = eol - sub;
    while sublen > 0 && matches!(data[sub + sublen - 1], b'\n' | b'\r') {
        sublen -= 1;
    }
    let mut body = eol;
    while body < len && matches!(data[body], b'\n' | b'\r') {
        body += 1;
    }
    let bodylen = end.saturating_sub(body);
    let nonsiglen = sig.saturating_sub(body);
    SubPos { sub, sublen, body, bodylen, nonsiglen, sig, siglen }
}

fn copy_subject(data: &[u8], start: usize, len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let slice = &data[start..start + len];
    let mut at = 0usize;
    while at < slice.len() {
        if slice[at] == b'\r' && at + 1 < slice.len() && slice[at + 1] == b'\n' {
            at += 1;
            continue;
        }
        if slice[at] == b'\n' {
            out.push(b' ');
        } else {
            out.push(slice[at]);
        }
        at += 1;
    }
    out
}

fn format_sanitized_subject(data: &[u8], start: usize, len: usize) -> Vec<u8> {
    let slice = &data[start..start + len];
    let is_title = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'_';
    let mut out = Vec::new();
    let mut space = 2u8;
    let mut at = 0usize;
    while at < slice.len() {
        let byte = slice[at];
        if is_title(byte) {
            if space == 1 {
                out.push(b'-');
            }
            space = 0;
            out.push(byte);
            if byte == b'.' {
                while slice.get(at + 1) == Some(&b'.') {
                    at += 1;
                }
            }
        } else {
            space |= 1;
        }
        at += 1;
    }
    while out.last().is_some_and(|&byte| byte == b'.' || byte == b'-') {
        out.pop();
    }
    out
}

fn append_lines(out: &mut Vec<u8>, data: &[u8], start: usize, size: usize, lines: u32) {
    let end = start + size;
    let mut sp = start;
    let mut line = 0u32;
    while line < lines && sp < end {
        if line > 0 {
            out.extend_from_slice(b"\n    ");
        }
        let eol = data[sp..end].iter().position(|&byte| byte == b'\n').map(|offset| sp + offset);
        let stop = eol.unwrap_or(end);
        out.extend_from_slice(&data[sp..stop]);
        match eol {
            Some(eol) => sp = eol + 1,
            None => break,
        }
        line += 1;
    }
}

fn c_string_end(data: &[u8], start: usize) -> usize {
    data[start..].iter().position(|&byte| byte == 0).map_or(data.len(), |offset| start + offset)
}

fn grab_sub_body_contents(
    atoms: &[UsedAtom],
    vals: &mut [Option<AtomValue>],
    deref: bool,
    kind: &ObjectKind,
    data: &[u8],
) {
    let mut positions: Option<SubPos> = None;
    for (index, atom) in atoms.iter().enumerate() {
        if atom.deref != deref {
            continue;
        }
        let plain = atom.plain_name();
        if atom.kind == AtomType::Raw {
            let option = match &atom.spec {
                Spec::Raw(option) => *option,
                _ => RawOption::Bare,
            };
            match option {
                RawOption::Bare => {
                    vals[index] = Some(AtomValue {
                        bytes: data.to_vec(),
                        size: Some(data.len()),
                        value: 0,
                    });
                }
                RawOption::Length => {
                    vals[index] = Some(numeric_value(data.len() as u64));
                }
            }
            continue;
        }
        let is_body = plain == b"body";
        let is_subject = plain.starts_with(b"subject");
        let is_trailers = plain.starts_with(b"trailers");
        let is_contents = plain.starts_with(b"contents");
        if !matches!(kind, ObjectKind::Tag | ObjectKind::Commit)
            || !(is_body || is_subject || is_trailers || is_contents)
        {
            continue;
        }
        let pos = positions.get_or_insert_with(|| find_subpos(data));
        let contents = match &atom.spec {
            Spec::Contents(contents) => Some(contents),
            _ => None,
        };
        let Some(contents) = contents else { continue };
        match &contents.option {
            ContentsOption::Sub => {
                vals[index] = Some(text_value(copy_subject(data, pos.sub, pos.sublen)));
            }
            ContentsOption::SubSanitize => {
                vals[index] = Some(text_value(format_sanitized_subject(data, pos.sub, pos.sublen)));
            }
            ContentsOption::BodyDep => {
                vals[index] = Some(text_value(data[pos.body..pos.body + pos.bodylen].to_vec()));
            }
            ContentsOption::Length => {
                let length = c_string_end(data, pos.sub).saturating_sub(pos.sub) as u64;
                vals[index] = Some(numeric_value(length));
            }
            ContentsOption::Body => {
                vals[index] = Some(text_value(data[pos.body..pos.body + pos.nonsiglen].to_vec()));
            }
            ContentsOption::Sig => {
                vals[index] = Some(text_value(data[pos.sig..pos.sig + pos.siglen].to_vec()));
            }
            ContentsOption::Lines(lines) => {
                let end = pos.body + pos.nonsiglen;
                let size = end.saturating_sub(pos.sub);
                let mut out = Vec::new();
                append_lines(&mut out, data, pos.sub, size, *lines);
                vals[index] = Some(text_value(out));
            }
            ContentsOption::Trailers => {
                let message = if pos.siglen > 0 {
                    &data[pos.sub..pos.sig]
                } else {
                    let end = c_string_end(data, pos.sub);
                    &data[pos.sub..end]
                };
                let options = contents.trailer.clone().unwrap_or_default();
                vals[index] = Some(text_value(super::trailer::format_trailers_from_commit(&options, message)));
            }
            ContentsOption::Bare => {
                let end = c_string_end(data, pos.sub);
                vals[index] = Some(text_value(data[pos.sub..end].to_vec()));
            }
        }
    }
}

fn grab_describe_values(
    workspace: &Workspace,
    atoms: &[UsedAtom],
    vals: &mut [Option<AtomValue>],
    deref: bool,
    oid: &Oid,
) {
    for (index, atom) in atoms.iter().enumerate() {
        if atom.deref != deref || atom.kind != AtomType::Describe {
            continue;
        }
        let args = match &atom.spec {
            Spec::Describe(args) => args,
            _ => continue,
        };
        let value = super::describe::describe(workspace, *oid, args).unwrap_or_default();
        vals[index] = Some(text_value(value));
    }
}

fn grab_signature(
    workspace: &Workspace,
    atoms: &[UsedAtom],
    vals: &mut [Option<AtomValue>],
    deref: bool,
    data: &[u8],
) {
    let mut check: Option<super::signature::SignatureCheck> = None;
    for (index, atom) in atoms.iter().enumerate() {
        if atom.deref != deref || atom.kind != AtomType::Signature {
            continue;
        }
        let option = match &atom.spec {
            Spec::Signature(option) => *option,
            _ => SignatureOption::Bare,
        };
        let check = check.get_or_insert_with(|| super::signature::check_commit_signature(workspace, data));
        let value = match option {
            SignatureOption::Bare => check.output.clone(),
            SignatureOption::Grade => {
                let byte = match check.result {
                    b'G' if matches!(
                        check.trust_level,
                        super::signature::TrustLevel::Undefined | super::signature::TrustLevel::Never
                    ) => b'U',
                    b'G' | b'B' | b'E' | b'N' | b'X' | b'Y' | b'R' => check.result,
                    _ => b'N',
                };
                vec![byte]
            }
            SignatureOption::Signer => check.signer.clone().unwrap_or_default(),
            SignatureOption::Key => check.key.clone().unwrap_or_default(),
            SignatureOption::Fingerprint => check.fingerprint.clone().unwrap_or_default(),
            SignatureOption::PriKeyFp => Vec::new(),
            SignatureOption::TrustLevel => check.trust_level.name().as_bytes().to_vec(),
        };
        vals[index] = Some(text_value(value));
    }
}

fn find_wholine<'a>(who: &[u8], buf: &'a [u8]) -> &'a [u8] {
    let mut at = 0usize;
    while at < buf.len() {
        let line_end = buf[at..].iter().position(|&byte| byte == b'\n').map_or(buf.len(), |offset| at + offset);
        let line = &buf[at..line_end];
        if line.len() > who.len() && line.starts_with(who) && line[who.len()] == b' ' {
            return &line[who.len() + 1..];
        }
        if line_end >= buf.len() {
            return &buf[buf.len()..];
        }
        at = line_end + 1;
        if at >= buf.len() || buf[at] == b'\n' {
            return &buf[buf.len()..];
        }
    }
    &buf[buf.len()..]
}

fn copy_line(buf: &[u8]) -> Vec<u8> {
    let end = buf.iter().position(|&byte| byte == b'\n').unwrap_or(buf.len());
    buf[..end].to_vec()
}

fn copy_name(buf: &[u8]) -> Vec<u8> {
    let end = buf.iter().position(|&byte| byte == b'\n').unwrap_or(buf.len());
    let line = &buf[..end];
    if let Some(at) = line.windows(2).position(|window| window == b" <") {
        line[..at].to_vec()
    } else {
        Vec::new()
    }
}

fn copy_email(buf: &[u8], atom: &UsedAtom) -> Vec<u8> {
    let email_option = match &atom.spec {
        Spec::EmailOption { trim, localpart, mailmap } => (*trim, *localpart, *mailmap),
        _ => (false, false, false),
    };
    let (trim, localpart, _mailmap) = email_option;
    let Some(open) = buf.iter().position(|&byte| byte == b'<') else { return Vec::new() };
    let start = if localpart || trim { open + 1 } else { open };
    let rest = &buf[start..];
    if localpart {
        let end = rest
            .iter()
            .position(|&byte| byte == b'@')
            .or_else(|| rest.iter().position(|&byte| byte == b'>'));
        return match end {
            Some(end) => rest[..end].to_vec(),
            None => Vec::new(),
        };
    }
    if trim {
        return match rest.iter().position(|&byte| byte == b'>') {
            Some(end) => rest[..end].to_vec(),
            None => Vec::new(),
        };
    }
    match rest.iter().position(|&byte| byte == b'>') {
        Some(end) => rest[..end + 1].to_vec(),
        None => Vec::new(),
    }
}

fn parse_date_line(wholine: &[u8]) -> Option<(i64, i32)> {
    let at = wholine.windows(2).position(|window| window == b"> ")? + 2;
    let rest = &wholine[at..];
    let mut pos = 0usize;
    while rest.get(pos).is_some_and(|&byte| byte.is_ascii_whitespace()) {
        pos += 1;
    }
    if rest.get(pos) == Some(&b'+') {
        pos += 1;
    }
    let digits_start = pos;
    while rest.get(pos).is_some_and(u8::is_ascii_digit) {
        pos += 1;
    }
    if pos == digits_start {
        return None;
    }
    let timestamp: u64 = std::str::from_utf8(&rest[digits_start..pos]).ok()?.parse().ok()?;
    if timestamp == u64::MAX {
        return None;
    }
    let zone = &rest[pos..];
    let mut zpos = 0usize;
    while zone.get(zpos).is_some_and(|&byte| byte.is_ascii_whitespace()) {
        zpos += 1;
    }
    let mut negative = false;
    if zone.get(zpos) == Some(&b'-') {
        negative = true;
        zpos += 1;
    } else if zone.get(zpos) == Some(&b'+') {
        zpos += 1;
    }
    let zstart = zpos;
    while zone.get(zpos).is_some_and(u8::is_ascii_digit) {
        zpos += 1;
    }
    let mut tz: i64 = if zpos == zstart {
        0
    } else {
        std::str::from_utf8(&zone[zstart..zpos]).ok()?.parse().ok()?
    };
    if negative {
        tz = -tz;
    }
    let tz = i32::try_from(tz).ok()?;
    Some((timestamp as i64, tz))
}

fn grab_date(workspace: &Workspace, wholine: &[u8], value: &mut AtomValue, atomname: &[u8]) -> Result<()> {
    let mode = match atomname.iter().position(|&byte| byte == b':') {
        Some(at) => date::parse_date_format(&atomname[at + 1..], workspace.stdout_is_terminal)?,
        None => DateMode::default(),
    };
    let Some((timestamp, tz)) = parse_date_line(wholine) else {
        *value = AtomValue { bytes: Vec::new(), size: None, value: 0 };
        return Ok(());
    };
    let now = date::now(workspace.environment);
    let text = date::show_date(timestamp, tz, &mode, now)?;
    *value = AtomValue { bytes: text, size: None, value: timestamp as u64 };
    Ok(())
}

fn grab_person(
    workspace: &Workspace,
    atoms: &[UsedAtom],
    vals: &mut [Option<AtomValue>],
    deref: bool,
    who: &[u8],
    data: &[u8],
) -> Result<()> {
    let mut wholine: Option<Vec<u8>> = None;
    let mut mapped: Option<Vec<u8>> = None;
    for (index, atom) in atoms.iter().enumerate() {
        let atom_deref = atom.deref;
        if atom_deref != deref {
            continue;
        }
        let name = atom.plain_name();
        if !name.starts_with(who) {
            continue;
        }
        let rest = &name[who.len()..];
        if !(rest.is_empty() || rest.starts_with(b"name") || rest.starts_with(b"email") || rest.starts_with(b"date")) {
            continue;
        }
        let uses_mailmap = (rest.starts_with(b"name")
            && matches!(atom.spec, Spec::NameOption { mailmap: true }))
            || (rest.starts_with(b"email")
                && matches!(atom.spec, Spec::EmailOption { mailmap: true, .. }));
        let line = if uses_mailmap {
            if mapped.is_none() {
                mapped = Some(workspace.apply_mailmap(data, &[b"author ", b"committer ", b"tagger "]));
            }
            find_wholine(who, mapped.as_deref().unwrap_or(data))
        } else {
            find_wholine(who, data)
        };
        let line = line.to_vec();
        wholine = Some(line.clone());
        if line.is_empty() {
            vals[index] = Some(text_value(Vec::new()));
            continue;
        }
        if rest.is_empty() {
            vals[index] = Some(text_value(copy_line(&line)));
        } else if rest.starts_with(b"name") {
            vals[index] = Some(text_value(copy_name(&line)));
        } else if rest.starts_with(b"email") {
            vals[index] = Some(text_value(copy_email(&line, atom)));
        } else if rest.starts_with(b"date") {
            let mut value = AtomValue::default();
            grab_date(workspace, &line, &mut value, name)?;
            vals[index] = Some(value);
        }
    }
    if who != b"tagger" && who != b"committer" {
        return Ok(());
    }
    let line = match wholine {
        Some(line) if !line.is_empty() => line,
        _ => find_wholine(who, data).to_vec(),
    };
    for (index, atom) in atoms.iter().enumerate() {
        if atom.deref != deref {
            continue;
        }
        match atom.kind {
            AtomType::CreatorDate => {
                let mut value = AtomValue::default();
                grab_date(workspace, &line, &mut value, atom.plain_name())?;
                vals[index] = Some(value);
            }
            AtomType::Creator => {
                vals[index] = Some(text_value(copy_line(&line)));
            }
            _ => {}
        }
    }
    Ok(())
}
