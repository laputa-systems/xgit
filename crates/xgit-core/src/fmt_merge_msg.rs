//! Merge commit message formatting: `git fmt-merge-msg`.
//!
//! Ported from upstream Git `fmt-merge-msg.c`.

use crate::commit::complete_line;
use crate::config::{Config, parse_bool, parse_integer};
use crate::ctype;
use crate::error::message;
use crate::gpg::{self, PayloadType, SignatureCheck};
use crate::object::ObjectKind;
use crate::oid::{HashKind, Oid};
use crate::pretty::{self, CommitFormat, PrettyCommit, PrettyContext};
use crate::reffilter::Workspace;
use crate::refs::Resolution;
use crate::revwalk::{Revision, UNINTERESTING, Walk};
use crate::stripspace;
use crate::wildmatch;
use crate::{Error, Result};

/// Upstream `DEFAULT_MERGE_LOG_LEN`.
pub const DEFAULT_MERGE_LOG_LEN: i64 = 20;

/// Settings read from `merge.log`, `merge.summary`, `merge.branchDesc` and
/// `merge.suppressDest`. Upstream `fmt_merge_msg_config` fills static variables.
#[derive(Clone, Debug, Default)]
pub struct Settings {
    merge_log: i64,
    use_branch_desc: bool,
    suppress_dest_patterns: Vec<Vec<u8>>,
    suppress_dest_seen: bool,
}

impl Settings {
    /// Reads the settings in configuration order, as upstream `repo_config` does.
    pub fn load(config: &Config) -> Result<Self> {
        let mut settings = Self { merge_log: -1, ..Self::default() };
        for entry in config.entries() {
            match entry.key.as_slice() {
                b"merge.log" | b"merge.summary" => {
                    let (value, is_bool) = match entry.value.as_deref() {
                        None => (1, true),
                        Some(text) if parse_integer(text).is_some() => (entry.small_integer()?, false),
                        Some(text) => match parse_bool(text) {
                            Some(flag) => (i64::from(flag), true),
                            None => (entry.small_integer()?, false),
                        },
                    };
                    if !is_bool && value < 0 {
                        let raw = entry.value.as_deref().unwrap_or_default();
                        let text = message([
                            &entry.key as _,
                            &": negative length " as _,
                            &raw as _,
                            &"\nfatal: " as _,
                            &entry.refusal() as _,
                        ]);
                        return Err(Error::Failed { message: text, status: 128 });
                    }
                    settings.merge_log =
                        if is_bool && value != 0 { DEFAULT_MERGE_LOG_LEN } else { value };
                }
                b"merge.branchdesc" => settings.use_branch_desc = entry.flag()?,
                b"merge.suppressdest" => {
                    let value = entry.string()?;
                    if value.is_empty() {
                        settings.suppress_dest_patterns.clear();
                    } else {
                        settings.suppress_dest_patterns.push(value.to_vec());
                    }
                    settings.suppress_dest_seen = true;
                }
                _ => {}
            }
        }
        Ok(settings)
    }

    /// The `merge.log` value before command-line options: 20 for true, 0 for false,
    /// or the configured number, or -1 when unset. Upstream `merge_log_config`.
    pub fn merge_log_length(&self) -> i64 {
        self.merge_log
    }
}

/// Options of one formatting call. Upstream `struct fmt_merge_msg_opts`.
#[derive(Clone, Copy, Debug)]
pub struct Options<'a> {
    pub add_title: bool,
    pub credit_people: bool,
    pub shortlog_len: i64,
    pub into_name: Option<&'a [u8]>,
}

#[derive(Clone, Debug)]
struct SourceData {
    branch: Vec<Vec<u8>>,
    tag: Vec<Vec<u8>>,
    r_branch: Vec<Vec<u8>>,
    generic: Vec<Vec<u8>>,
    head_status: u8,
}

impl SourceData {
    fn new() -> Self {
        Self {
            branch: Vec::new(),
            tag: Vec::new(),
            r_branch: Vec::new(),
            generic: Vec::new(),
            head_status: 0,
        }
    }
}

#[derive(Clone, Debug)]
struct Source {
    name: Vec<u8>,
    data: SourceData,
}

#[derive(Clone, Debug)]
struct OriginData {
    oid: Oid,
    is_local_branch: bool,
}

#[derive(Clone, Debug)]
struct Origin {
    name: Vec<u8>,
    data: OriginData,
}

#[derive(Clone, Debug)]
struct MergeParent {
    given: Oid,
    commit: Oid,
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|window| window == needle)
}

fn handle_line(
    hash: HashKind,
    line: &[u8],
    merge_parents: &[MergeParent],
    srcs: &mut Vec<Source>,
    origins: &mut Vec<Origin>,
) -> std::result::Result<(), u8> {
    let hexsz = hash.hex_len();
    let len = line.len();
    if len < hexsz + 3 || line[hexsz] != b'\t' {
        return Err(1);
    }
    if line[hexsz + 1..].starts_with(b"not-for-merge") {
        return Ok(());
    }
    if line[hexsz + 1] != b'\t' {
        return Err(2);
    }
    let Some(oid) = Oid::from_hex(hash, &line[..hexsz]) else {
        return Err(3);
    };
    if !merge_parents.iter().any(|parent| parent.given == oid) {
        return Ok(());
    }
    let mut note = &line[hexsz + 2..];
    if note.last() == Some(&b'\n') {
        note = &note[..note.len() - 1];
    }
    let (branch_part, src_bytes, pulling_head) = match find_subslice(note, b" of ") {
        Some(at) => (&note[..at], &note[at + 4..], false),
        None => (note, note, true),
    };
    let index = match srcs.iter().position(|source| source.name == src_bytes) {
        Some(index) => index,
        None => {
            srcs.push(Source { name: src_bytes.to_vec(), data: SourceData::new() });
            srcs.len() - 1
        }
    };
    let source = &mut srcs[index];
    let mut origin_data = OriginData { oid, is_local_branch: false };
    let origin: Vec<u8>;
    if pulling_head {
        origin = src_bytes.to_vec();
        source.data.head_status |= 1;
    } else if let Some(rest) = branch_part.strip_prefix(b"branch ") {
        origin_data.is_local_branch = true;
        source.data.branch.push(rest.to_vec());
        source.data.head_status |= 2;
        origin = rest.to_vec();
    } else if let Some(tag_name) = branch_part.strip_prefix(b"tag ") {
        source.data.tag.push(tag_name.to_vec());
        source.data.head_status |= 2;
        origin = branch_part.to_vec();
    } else if let Some(rest) = branch_part.strip_prefix(b"remote-tracking branch ") {
        source.data.r_branch.push(rest.to_vec());
        source.data.head_status |= 2;
        origin = rest.to_vec();
    } else {
        source.data.generic.push(branch_part.to_vec());
        source.data.head_status |= 2;
        origin = src_bytes.to_vec();
    }
    let origin_name = if src_bytes == b"." || src_bytes == origin.as_slice() {
        if origin.len() >= 2 && origin[0] == b'\'' && origin[origin.len() - 1] == b'\'' {
            origin[1..origin.len() - 1].to_vec()
        } else {
            origin.to_vec()
        }
    } else {
        let mut name = origin.to_vec();
        name.extend_from_slice(b" of ");
        name.extend_from_slice(src_bytes);
        name
    };
    if src_bytes != b"." {
        origin_data.is_local_branch = false;
    }
    origins.push(Origin { name: origin_name, data: origin_data });
    Ok(())
}

fn find_merge_parents(workspace: &Workspace<'_>, input: &[u8], head: Oid) -> Result<Vec<MergeParent>> {
    let odb = workspace.odb();
    let hash = odb.hash();
    let hexsz = hash.hex_len();
    let mut all = Vec::new();
    let mut commits = Vec::new();
    let mut pos = 0usize;
    while pos < input.len() {
        let start = pos;
        let newline = input[pos..].iter().position(|&byte| byte == b'\n');
        let len = newline.unwrap_or(input.len() - pos);
        pos += len + usize::from(newline.is_some());
        let line = &input[start..start + len];
        if line.len() < hexsz + 2 || line[hexsz] != b'\t' || line[hexsz + 1] != b'\t' {
            continue;
        }
        let Some(oid) = Oid::from_hex(hash, &line[..hexsz]) else {
            continue;
        };
        let Some((commit_oid, _)) = odb.read_peeled(&oid, ObjectKind::Commit).map_err(Error::from)?
        else {
            continue;
        };
        if !all.iter().any(|parent: &MergeParent| parent.given == oid && parent.commit == commit_oid) {
            all.push(MergeParent { given: oid, commit: commit_oid });
        }
        commits.push(commit_oid);
    }
    commits.push(head);
    let mut walk = Walk::new(odb, workspace.repository, workspace.environment, workspace.directory);
    let reduced = walk.reduce(&commits)?;
    let mut used = vec![false; all.len()];
    for oid in reduced {
        for (index, parent) in all.iter().enumerate() {
            if parent.commit == oid {
                used[index] = true;
            }
        }
    }
    Ok(all.into_iter().zip(used).filter_map(|(parent, used)| used.then_some(parent)).collect())
}

fn print_joined(singular: &[u8], plural: &[u8], list: &[Vec<u8>], out: &mut Vec<u8>) {
    if list.is_empty() {
        return;
    }
    if list.len() == 1 {
        out.extend_from_slice(singular);
        out.extend_from_slice(&list[0]);
    } else {
        out.extend_from_slice(plural);
        for (index, item) in list.iter().enumerate().take(list.len() - 1) {
            if index > 0 {
                out.extend_from_slice(b", ");
            }
            out.extend_from_slice(item);
        }
        out.extend_from_slice(b" and ");
        out.extend_from_slice(&list[list.len() - 1]);
    }
}

fn dest_suppressed(patterns: &[Vec<u8>], dest_branch: &[u8]) -> bool {
    patterns.iter().any(|pattern| {
        wildmatch::matches(pattern, dest_branch, wildmatch::Flags { pathname: true, ..Default::default() })
    })
}

fn fmt_merge_msg_title(
    out: &mut Vec<u8>,
    current_branch: &[u8],
    srcs: &[Source],
    suppress_patterns: &[Vec<u8>],
) {
    out.extend_from_slice(b"Merge ");
    for (index, source) in srcs.iter().enumerate() {
        if index > 0 {
            out.extend_from_slice(b"; ");
        }
        let mut subsep: &[u8] = b"";
        if source.data.head_status == 1 {
            out.extend_from_slice(&source.name);
            continue;
        }
        if source.data.head_status == 3 {
            subsep = b", ";
            out.extend_from_slice(b"HEAD");
        }
        if !source.data.branch.is_empty() {
            out.extend_from_slice(subsep);
            subsep = b", ";
            print_joined(b"branch ", b"branches ", &source.data.branch, out);
        }
        if !source.data.r_branch.is_empty() {
            out.extend_from_slice(subsep);
            subsep = b", ";
            print_joined(
                b"remote-tracking branch ",
                b"remote-tracking branches ",
                &source.data.r_branch,
                out,
            );
        }
        if !source.data.tag.is_empty() {
            out.extend_from_slice(subsep);
            subsep = b", ";
            print_joined(b"tag ", b"tags ", &source.data.tag, out);
        }
        if !source.data.generic.is_empty() {
            out.extend_from_slice(subsep);
            print_joined(b"commit ", b"commits ", &source.data.generic, out);
        }
        if source.name != b"." {
            out.extend_from_slice(b" of ");
            out.extend_from_slice(&source.name);
        }
    }
    if !dest_suppressed(suppress_patterns, current_branch) {
        out.extend_from_slice(b" into ");
        out.extend_from_slice(current_branch);
    }
    out.push(b'\n');
}

fn add_commented_lines(out: &mut Vec<u8>, text: &[u8], marker: &[u8]) {
    let commented = stripspace::comment(text, marker);
    out.extend_from_slice(&commented);
    complete_line(out);
}

fn fmt_tag_signature(tagbuf: &mut Vec<u8>, sig: &[u8], buf: &[u8], marker: &[u8]) {
    if let Some(at) = find_subslice(buf, b"\n\n") {
        tagbuf.extend_from_slice(&buf[at + 2..]);
    }
    complete_line(tagbuf);
    if !sig.is_empty() {
        tagbuf.push(b'\n');
        add_commented_lines(tagbuf, sig, marker);
    }
}

fn fmt_merge_msg_sigs(
    workspace: &Workspace<'_>,
    origins: &[Origin],
    marker: &[u8],
    out: &mut Vec<u8>,
) -> Result<()> {
    let odb = workspace.odb();
    let config = &workspace.repository.config;
    let environment = workspace.environment;
    let mut tagbuf = Vec::new();
    let mut tag_number = 0usize;
    let mut first_tag = 0usize;
    for (index, origin) in origins.iter().enumerate() {
        let object = match odb.read(&origin.data.oid) {
            Ok(Some(object)) => object,
            Ok(None) => continue,
            Err(error) => return Err(error.into()),
        };
        if object.kind != ObjectKind::Tag {
            continue;
        }
        let mut buf = object.data;
        let mut sig = Vec::new();
        if let Some((payload, signature)) = gpg::parse_signature(&buf) {
            sig = signature;
            let mut sigc = SignatureCheck {
                payload: Some(payload.clone()),
                payload_type: PayloadType::Tag,
                ..SignatureCheck::default()
            };
            let settings = gpg::Settings::from_config(config, environment)?;
            let verified = gpg::check_signature(
                &mut sigc,
                &sig,
                &settings,
                environment,
                odb.notices(),
            )?;
            if verified && sigc.output.is_none() {
                sig.extend_from_slice(b"gpg verification failed.\n");
            } else if let Some(output) = &sigc.output {
                sig.extend_from_slice(output);
            }
            buf = payload;
        }
        if tag_number == 0 {
            fmt_tag_signature(&mut tagbuf, &sig, &buf, marker);
            first_tag = index;
        } else {
            if tag_number == 1 {
                let mut tagline = vec![b'\n'];
                add_commented_lines(&mut tagline, &origins[first_tag].name, marker);
                let mut combined = tagline;
                combined.extend_from_slice(&tagbuf);
                tagbuf = combined;
            }
            tagbuf.push(b'\n');
            add_commented_lines(&mut tagbuf, &origin.name, marker);
            fmt_tag_signature(&mut tagbuf, &sig, &buf, marker);
        }
        tag_number += 1;
    }
    if !tagbuf.is_empty() {
        out.push(b'\n');
        out.extend_from_slice(&tagbuf);
    }
    Ok(())
}

fn record_person(which: u8, people: &mut Vec<(Vec<u8>, i64)>, buffer: &[u8]) {
    let field: &[u8] = match which {
        b'a' => b"\nauthor ",
        _ => b"\ncommitter ",
    };
    let Some(at) = find_subslice(buffer, field) else {
        return;
    };
    let name = &buffer[at + field.len()..];
    let Some(lt) = name.iter().position(|&byte| byte == b'<') else {
        return;
    };
    let mut end = lt;
    while end > 0 && ctype::is_space(name[end - 1]) {
        end -= 1;
    }
    if end == 0 {
        return;
    }
    let person = &name[..end];
    if let Some(entry) = people.iter_mut().find(|(name, _)| name.as_slice() == person) {
        entry.1 += 1;
    } else {
        let position = people.partition_point(|(name, _)| name.as_slice() < person);
        people.insert(position, (person.to_vec(), 1));
    }
}

fn add_people_count(out: &mut Vec<u8>, people: &[(Vec<u8>, i64)]) {
    if people.len() == 1 {
        out.extend_from_slice(&people[0].0);
    } else if people.len() == 2 {
        let first = &people[0];
        let second = &people[1];
        out.extend_from_slice(&message([
            &first.0 as _,
            &" (" as _,
            &first.1.to_string() as _,
            &") and " as _,
            &second.0 as _,
            &" (" as _,
            &second.1.to_string() as _,
            &")" as _,
        ]));
    } else if !people.is_empty() {
        let first = &people[0];
        out.extend_from_slice(&message([
            &first.0 as _,
            &" (" as _,
            &first.1.to_string() as _,
            &") and others" as _,
        ]));
    }
}

fn credit_people(
    out: &mut Vec<u8>,
    them: &mut Vec<(Vec<u8>, i64)>,
    kind: u8,
    workspace: &Workspace<'_>,
    marker: &[u8],
) -> Result<()> {
    if them.is_empty() {
        return Ok(());
    }
    them.sort_by(|a, b| b.1.cmp(&a.1));
    if them.len() == 1 {
        let settings = crate::ident::IdentSettings::from_config(&workspace.repository.config)?;
        let flags = crate::ident::IdentFlags::NONE.no_date();
        let me = if kind == b'a' {
            crate::ident::author_info(workspace.environment, &settings, flags)
        } else {
            crate::ident::committer_info(workspace.environment, &settings, flags)
        }
        .map_err(crate::ident::report_failure)?;
        let name = &them[0].0;
        if me.starts_with(name) && me[name.len()..].starts_with(b" <") {
            return Ok(());
        }
    }
    let label: &[u8] = if kind == b'a' { b"By" } else { b"Via" };
    out.push(b'\n');
    out.extend_from_slice(marker);
    out.push(b' ');
    out.extend_from_slice(label);
    out.push(b' ');
    add_people_count(out, them);
    Ok(())
}

fn add_people_info(
    out: &mut Vec<u8>,
    authors: &mut Vec<(Vec<u8>, i64)>,
    committers: &mut Vec<(Vec<u8>, i64)>,
    workspace: &Workspace<'_>,
    marker: &[u8],
) -> Result<()> {
    credit_people(out, authors, b'a', workspace, marker)?;
    credit_people(out, committers, b'c', workspace, marker)
}

fn branch_description<'a>(config: &'a Config, name: &[u8]) -> Result<Option<&'a [u8]>> {
    let mut key = b"branch.".to_vec();
    key.extend_from_slice(name);
    key.extend_from_slice(b".description");
    let Some(entry) = config.entries().iter().rev().find(|entry| entry.key == key) else {
        return Ok(None);
    };
    Ok(Some(entry.string()?))
}

fn add_branch_desc(out: &mut Vec<u8>, config: &Config, name: &[u8]) -> Result<()> {
    let Some(desc) = branch_description(config, name)? else {
        return Ok(());
    };
    let mut at = 0usize;
    while at < desc.len() {
        let end = desc[at..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(desc.len(), |offset| at + offset + 1);
        out.extend_from_slice(b"  : ");
        out.extend_from_slice(&desc[at..end]);
        at = end;
    }
    complete_line(out);
    Ok(())
}

fn shortlog(
    workspace: &Workspace<'_>,
    settings: &Settings,
    options: &Options<'_>,
    head: Oid,
    marker: &[u8],
    origin: &Origin,
    out: &mut Vec<u8>,
) -> Result<()> {
    let odb = workspace.odb();
    let refs = workspace.refs();
    let config = &workspace.repository.config;
    let environment = workspace.environment;
    let directory = workspace.directory;
    let repository = workspace.repository;
    let Some((branch_oid, _)) = odb.read_peeled(&origin.data.oid, ObjectKind::Commit).map_err(Error::from)?
    else {
        return Ok(());
    };
    let mut revision = Revision::new(odb, repository, environment, directory, refs, config);
    revision.options_mut().limited = true;
    let branch_hex = branch_oid.to_string();
    if !revision.add_revision_arg(branch_hex.as_bytes(), 0)? {
        return Ok(());
    }
    let head_hex = head.to_string();
    let _ = revision.add_revision_arg(head_hex.as_bytes(), UNINTERESTING)?;
    revision.prepare()?;
    let limit = options.shortlog_len;
    let mut count = 0i64;
    let mut subjects: Vec<Vec<u8>> = Vec::new();
    let mut authors: Vec<(Vec<u8>, i64)> = Vec::new();
    let mut committers: Vec<(Vec<u8>, i64)> = Vec::new();
    let names = crate::object_name::ObjectNames::new(repository, environment, directory, refs, odb);
    let now = crate::date::now(environment);
    while let Some(commit) = revision.next_commit()? {
        let pretty_commit = PrettyCommit::load(odb, commit.oid, commit.flags)?;
        if commit.parents.len() > 1 {
            if options.credit_people {
                record_person(b'c', &mut committers, &pretty_commit.raw);
            }
            continue;
        }
        if count == 0 && options.credit_people {
            record_person(b'c', &mut committers, &pretty_commit.raw);
        }
        if options.credit_people {
            record_person(b'a', &mut authors, &pretty_commit.raw);
        }
        count += 1;
        if subjects.len() as i64 > limit {
            continue;
        }
        let context = PrettyContext {
            format: CommitFormat::Oneline,
            user_format: b"",
            date_mode: crate::date::DateMode::default(),
            date_mode_explicit: false,
            abbrev: -1,
            use_color: false,
            expand_tabs_in_log: 0,
            output_encoding: Vec::new(),
            graph_width: 0,
            mailmap: None,
            decorations: None,
            decoration_full: false,
            sources: None,
            grep: None,
            config,
            repository,
            environment,
            directory,
            odb,
            refs,
            names: &names,
            now,
            rev_nr: None,
            subject_prefix: Vec::new(),
        };
        let mut subject = Vec::new();
        pretty::format_commit_message(&context, &pretty_commit, b"%s", &mut subject)?;
        let trimmed = ctype::trim_start(&subject);
        let subject = if trimmed.is_empty() {
            commit.oid.to_string().into_bytes()
        } else {
            trimmed.to_vec()
        };
        subjects.push(subject);
    }
    if options.credit_people {
        add_people_info(out, &mut authors, &mut committers, workspace, marker)?;
    }
    out.extend_from_slice(b"\n* ");
    out.extend_from_slice(&origin.name);
    if count > limit {
        out.extend_from_slice(&message([
            &": (" as _,
            &count.to_string() as _,
            &" commits)\n" as _,
        ]));
    } else {
        out.extend_from_slice(b":\n");
    }
    if origin.data.is_local_branch && settings.use_branch_desc {
        add_branch_desc(out, config, &origin.name)?;
    }
    for (index, subject) in subjects.iter().enumerate() {
        if index as i64 >= limit {
            out.extend_from_slice(b"  ...\n");
        } else {
            out.extend_from_slice(b"  ");
            out.extend_from_slice(subject);
            out.push(b'\n');
        }
    }
    Ok(())
}

/// Formats merge information into a merge commit message, appending to `out`.
/// Upstream `fmt_merge_msg`.
pub fn fmt_merge_msg(
    workspace: &Workspace<'_>,
    input: &[u8],
    options: &Options<'_>,
    settings: &Settings,
    out: &mut Vec<u8>,
) -> Result<()> {
    let mut suppress_patterns = settings.suppress_dest_patterns.clone();
    if !settings.suppress_dest_seen {
        suppress_patterns.push(b"main".to_vec());
        suppress_patterns.push(b"master".to_vec());
    }
    let refs = workspace.refs();
    let odb = workspace.odb();
    let config = &workspace.repository.config;
    let marker = stripspace::comment_marker(config)?;
    let (mut current_branch, head_oid) = match refs.resolve(b"HEAD")? {
        Resolution::Found { name, oid } if !oid.is_null() => (name, oid),
        _ => return Err(Error::fatal("No current branch")),
    };
    if let Some(into_name) = options.into_name {
        current_branch = into_name.to_vec();
    } else if let Some(rest) = current_branch.strip_prefix(b"refs/heads/") {
        current_branch = rest.to_vec();
    }
    let merge_parents = find_merge_parents(workspace, input, head_oid)?;
    let mut srcs = Vec::new();
    let mut origins = Vec::new();
    let hash = odb.hash();
    let mut pos = 0usize;
    let mut line_number = 0usize;
    while pos < input.len() {
        let start = pos;
        let newline = input[pos..].iter().position(|&byte| byte == b'\n');
        let len = newline.unwrap_or(input.len() - pos);
        pos += len + usize::from(newline.is_some());
        line_number += 1;
        let line = &input[start..start + len];
        if handle_line(hash, line, &merge_parents, &mut srcs, &mut origins).is_err() {
            let mut text = format!("error in line {line_number}: ").into_bytes();
            text.extend_from_slice(&ctype::without_controls(line));
            return Err(Error::Fatal(text));
        }
    }
    if options.add_title && !srcs.is_empty() {
        fmt_merge_msg_title(out, &current_branch, &srcs, &suppress_patterns);
    }
    if !origins.is_empty() {
        fmt_merge_msg_sigs(workspace, &origins, &marker, out)?;
    }
    if options.shortlog_len != 0 {
        complete_line(out);
        for origin in &origins {
            shortlog(workspace, settings, options, head_oid, &marker, origin, out)?;
        }
    }
    complete_line(out);
    Ok(())
}
