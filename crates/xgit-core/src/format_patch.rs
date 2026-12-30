//! `git format-patch`: prepare patches for e-mail submission.
//!
//! Ported from upstream Git `builtin/log.c`, `log-tree.c`, `pretty.c` and the mail parts of
//! `revision.c`, `diff.c`, `notes.c` and `trailer.c`.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::{IsTerminal as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::attributes::{Attributes, Direction};
use crate::config::Config;
use crate::date::{self, DateMode};
use crate::diff::{self, DiffEnv, Options as DiffOptions};
use crate::diffcore;
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::graph::{Graph, GraphCommit, GraphOptions};
use crate::grep::{self, GrepOptions, HeaderField, PatternToken};
use crate::ident::{self, IdentFlags, IdentSettings};
use crate::index::Index;
use crate::log_tree::{self, LogTree, LogTreeOptions, PatchMailOptions, PatchNaming};
use crate::mailmap::Mailmap;
use crate::notes::{self, DisplayOptions, Notes};
use crate::object::ObjectKind;
use crate::object_name::{Hint, ObjectNames, Options as NameOptions};
use crate::odb::Odb;
use crate::oid::Oid;
use crate::patch_id::{self, Scanner};
use crate::pathspec::{self, Magic, ParseOptions, Pathspec};
use crate::pretty::{self, CommitFormat, OwnedIdent, PrettyCommit};
use crate::range_diff::{self, NoteArg, ShowOptions};
use crate::refs::{Refs, Target};
use crate::repository::Repository;
use crate::revwalk::{self, RevCommit, Revision, BOUNDARY, UNINTERESTING};
use crate::shortlog;
use crate::{Error, Result};

const MAIL_DEFAULT_WRAP: usize = 72;
const COVER_FROM_AUTO_MAX_SUBJECT_LEN: usize = 100;
const FORMAT_PATCH_NAME_MAX_DEFAULT: i64 = 64;

/// The pieces of one invocation that format-patch reads.
pub struct Request<'a> {
    pub repository: &'a Repository,
    pub environment: &'a Environment,
    pub directory: &'a Path,
    pub refs: &'a Refs,
    pub odb: &'a Odb,
    pub names: &'a ObjectNames<'a>,
    pub config: &'a Config,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoverFromDescription {
    None,
    Message,
    Subject,
    Auto,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoverSetting {
    Unset,
    Off,
    On,
    Auto,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoBase {
    Never,
    Always,
    WhenAble,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadLevel {
    Unset,
    Shallow,
    Deep,
}

fn parse_cover_from_description(arg: Option<&[u8]>) -> Result<CoverFromDescription> {
    match arg {
        None | Some(b"default") | Some(b"message") => Ok(CoverFromDescription::Message),
        Some(b"none") => Ok(CoverFromDescription::None),
        Some(b"subject") => Ok(CoverFromDescription::Subject),
        Some(b"auto") => Ok(CoverFromDescription::Auto),
        Some(other) => {
            let mut text = other.to_vec();
            text.extend_from_slice(b": invalid cover from description mode");
            Err(Error::Fatal(text))
        }
    }
}

fn long_value(argv: &[Vec<u8>], i: &mut usize, name: &str, arg: &[u8]) -> Result<Option<Vec<u8>>> {
    let plain = format!("--{name}");
    if arg == plain.as_bytes() {
        *i += 1;
        let Some(value) = argv.get(*i) else {
            return Err(Error::Failed {
                message: format!("error: option `--{name}' requires a value").into_bytes(),
                status: 129,
            });
        };
        return Ok(Some(value.clone()));
    }
    let with_eq = format!("--{name}=");
    if let Some(value) = arg.strip_prefix(with_eq.as_bytes()) {
        return Ok(Some(value.to_vec()));
    }
    Ok(None)
}

fn parse_number(text: &[u8], what: &str) -> Result<i64> {
    let rendered = String::from_utf8_lossy(text);
    rendered
        .parse::<i64>()
        .map_err(|_| Error::fatal(format!("'{rendered}': not an integer")))
        .map(|value| {
            let _ = what;
            value
        })
}

fn is_absolute_path(path: &[u8]) -> bool {
    path.first() == Some(&b'/')
}

fn add_header(cfg: &mut FormatConfig, value: &[u8]) {
    let mut len = value.len();
    while len > 0 && value[len - 1] == b'\n' {
        len -= 1;
    }
    let text = &value[..len];
    if text.len() >= 4 && text[..4].eq_ignore_ascii_case(b"to: ") {
        cfg.extra_to.push(text[4..].to_vec());
    } else if text.len() >= 4 && text[..4].eq_ignore_ascii_case(b"cc: ") {
        cfg.extra_cc.push(text[4..].to_vec());
    } else {
        cfg.extra_hdr.push(text.to_vec());
    }
}

/// The `format.*` and mail-related `log.*` settings of upstream `git_format_config`.
#[derive(Clone, Debug)]
pub struct FormatConfig {
    pub extra_hdr: Vec<Vec<u8>>,
    pub extra_to: Vec<Vec<u8>>,
    pub extra_cc: Vec<Vec<u8>>,
    pub suffix: Vec<u8>,
    pub numbered: bool,
    pub auto_number: bool,
    pub numbered_cmdline: bool,
    pub thread: ThreadLevel,
    pub keep_subject: bool,
    pub subject_prefix: bool,
    pub sprefix: Vec<u8>,
    pub do_signoff: bool,
    pub auto_base: AutoBase,
    pub base_commit: Option<Vec<u8>>,
    pub from: Option<Vec<u8>>,
    pub signature: Option<Vec<u8>>,
    pub signature_file: Option<Vec<u8>>,
    pub config_cover_letter: CoverSetting,
    pub fmt_cover_letter_commit_list: Option<Vec<u8>>,
    pub config_output_directory: Option<Vec<u8>>,
    pub cover_from_description: CoverFromDescription,
    pub show_notes: bool,
    pub notes: DisplayOptions,
    pub default_attach: Option<Vec<u8>>,
    pub encode_email_headers: bool,
    pub fmt_patch_name_max: i64,
    pub subject_prefix_config: Vec<u8>,
    pub force_in_body_from: bool,
    pub mboxrd: bool,
    pub no_prefix: Option<bool>,
    pub use_mailmap: bool,
}

impl FormatConfig {
    fn new() -> Self {
        Self {
            extra_hdr: Vec::new(),
            extra_to: Vec::new(),
            extra_cc: Vec::new(),
            suffix: b".patch".to_vec(),
            numbered: false,
            auto_number: true,
            numbered_cmdline: false,
            thread: ThreadLevel::Unset,
            keep_subject: false,
            subject_prefix: false,
            sprefix: Vec::new(),
            do_signoff: false,
            auto_base: AutoBase::Never,
            base_commit: None,
            from: None,
            signature: None,
            signature_file: None,
            config_cover_letter: CoverSetting::Unset,
            fmt_cover_letter_commit_list: None,
            config_output_directory: None,
            cover_from_description: CoverFromDescription::Message,
            show_notes: false,
            notes: DisplayOptions::new(),
            default_attach: None,
            encode_email_headers: true,
            fmt_patch_name_max: FORMAT_PATCH_NAME_MAX_DEFAULT,
            subject_prefix_config: b"PATCH".to_vec(),
            force_in_body_from: false,
            mboxrd: false,
            no_prefix: None,
            use_mailmap: true,
        }
    }
}

fn committer_ident_no_date(request: &Request<'_>) -> Result<Vec<u8>> {
    let settings = IdentSettings::from_config(request.config)?;
    crate::commit::committer_name(request.environment, &settings)
}

/// Reads the configuration the way upstream `repo_config(..., git_format_config, &cfg)` does.
pub fn read_config(request: &Request<'_>) -> Result<FormatConfig> {
    let config = request.config;
    let mut cfg = FormatConfig::new();
    for entry in config.entries() {
        let key = entry.key.as_slice();
        match key {
            b"format.headers" => {
                let Some(value) = entry.value.as_deref() else {
                    return Err(Error::fatal("format.headers without value"));
                };
                add_header(&mut cfg, value);
            }
            b"format.suffix" => cfg.suffix = entry.string()?.to_vec(),
            b"format.to" => cfg.extra_to.push(entry.string()?.to_vec()),
            b"format.cc" => cfg.extra_cc.push(entry.string()?.to_vec()),
            b"format.numbered" => {
                if entry
                    .value
                    .as_deref()
                    .is_some_and(|value| value.eq_ignore_ascii_case(b"auto"))
                {
                    cfg.auto_number = true;
                } else {
                    cfg.numbered = entry.flag()?;
                    cfg.auto_number = cfg.auto_number && cfg.numbered;
                }
            }
            b"format.attach" => {
                cfg.default_attach = match entry.value.as_deref() {
                    Some([]) => None,
                    Some(value) => Some(value.to_vec()),
                    None => Some(crate::VERSION.as_bytes().to_vec()),
                };
            }
            b"format.thread" => {
                cfg.thread = match entry.value.as_deref() {
                    Some(value) if value.eq_ignore_ascii_case(b"deep") => ThreadLevel::Deep,
                    Some(value) if value.eq_ignore_ascii_case(b"shallow") => ThreadLevel::Shallow,
                    _ => {
                        if entry.flag()? {
                            ThreadLevel::Shallow
                        } else {
                            ThreadLevel::Unset
                        }
                    }
                };
            }
            b"format.signoff" => cfg.do_signoff = entry.flag()?,
            b"format.signature" => cfg.signature = Some(entry.string()?.to_vec()),
            b"format.signaturefile" => cfg.signature_file = Some(entry.string()?.to_vec()),
            b"format.coverletter" => {
                if entry
                    .value
                    .as_deref()
                    .is_some_and(|value| value.eq_ignore_ascii_case(b"auto"))
                {
                    cfg.config_cover_letter = CoverSetting::Auto;
                } else {
                    cfg.config_cover_letter =
                        if entry.flag()? { CoverSetting::On } else { CoverSetting::Off };
                }
            }
            b"format.commitlistformat" => {
                cfg.fmt_cover_letter_commit_list = Some(entry.string()?.to_vec())
            }
            b"format.outputdirectory" => {
                cfg.config_output_directory = Some(entry.string()?.to_vec())
            }
            b"format.useautobase" => {
                if entry
                    .value
                    .as_deref()
                    .is_some_and(|value| value.eq_ignore_ascii_case(b"whenAble"))
                {
                    cfg.auto_base = AutoBase::WhenAble;
                } else {
                    cfg.auto_base =
                        if entry.flag()? { AutoBase::Always } else { AutoBase::Never };
                }
            }
            b"format.from" => {
                let parsed = entry.value.as_deref().and_then(crate::config::parse_bool);
                cfg.from = match parsed {
                    Some(false) => None,
                    Some(true) => Some(committer_ident_no_date(request)?),
                    None => entry.value.clone(),
                };
            }
            b"format.forceinbodyfrom" => cfg.force_in_body_from = entry.flag()?,
            b"format.notes" => {
                let parsed = entry.value.as_deref().and_then(crate::config::parse_bool);
                match parsed {
                    Some(true) => cfg.notes.enable_default(&mut cfg.show_notes),
                    Some(false) => cfg.notes.disable(&mut cfg.show_notes),
                    None => {
                        if let Some(value) = entry.value.as_deref() {
                            cfg.notes.enable_ref(&mut cfg.show_notes, value);
                        }
                    }
                }
            }
            b"format.coverfromdescription" => {
                cfg.cover_from_description = parse_cover_from_description(entry.value.as_deref())?
            }
            b"format.mboxrd" => cfg.mboxrd = entry.flag()?,
            b"format.noprefix" => {
                let Some(value) = entry.value.as_deref() else {
                    cfg.no_prefix = Some(true);
                    continue;
                };
                let Some(flag) = crate::config::parse_bool(value) else {
                    let mut text = b"bad boolean config value '".to_vec();
                    text.extend_from_slice(value);
                    text.extend_from_slice(b"' for 'format.noprefix'\nhint: 'format.noprefix' used to accept any value and treat that as 'true'.\nhint: Now it only accepts boolean values, like what 'diff.noprefix' does.");
                    return Err(Error::Fatal(text));
                };
                cfg.no_prefix = Some(flag);
            }
            b"diff.noprefix" => {}
            b"format.encodeemailheaders" => cfg.encode_email_headers = entry.flag()?,
            b"format.subjectprefix" => cfg.subject_prefix_config = entry.string()?.to_vec(),
            b"format.filenamemaxlength" => cfg.fmt_patch_name_max = entry.integer()?,
            b"log.mailmap" => cfg.use_mailmap = entry.flag()?,
            _ => {}
        }
    }
    Ok(cfg)
}

// --- helpers -------------------------------------------------------------

#[derive(Clone, Debug)]
struct PendingRev {
    oid: Oid,
    name: Vec<u8>,
    negative: bool,
}

fn resolve_name(request: &Request<'_>, revision: &Revision<'_>, name: &[u8]) -> Result<Option<Oid>> {
    match request.names.resolve(
        name,
        &NameOptions { hint: Hint::Any, ..NameOptions::default() },
    )? {
        crate::object_name::Answer::Found(named) => Ok(Some(named.oid)),
        _ => {
            let _ = revision;
            Ok(None)
        }
    }
}

fn record_revision_arg(
    request: &Request<'_>,
    revision: &Revision<'_>,
    arg: &[u8],
) -> Result<Vec<PendingRev>> {
    if let Some(at) = arg.windows(2).position(|window| window == b"..") {
        let symmetric = arg.get(at + 2) == Some(&b'.');
        let mut right = &arg[at + 2..];
        if symmetric {
            right = &right[1..];
        }
        let left = if at == 0 { b"HEAD".as_slice() } else { &arg[..at] };
        let right = if right.is_empty() { b"HEAD".as_slice() } else { right };
        let left_oid = revision
            .resolve_committish(left)?
            .ok_or_else(|| Error::fatal([b"bad revision '".as_slice(), arg, b"'"].concat()))?;
        let right_oid = revision
            .resolve_committish(right)?
            .ok_or_else(|| Error::fatal([b"bad revision '".as_slice(), arg, b"'"].concat()))?;
        return Ok(vec![
            PendingRev { oid: left_oid, name: left.to_vec(), negative: true },
            PendingRev { oid: right_oid, name: right.to_vec(), negative: false },
        ]);
    }
    let (negative, name) = match arg.strip_prefix(b"^") {
        Some(rest) => (true, rest),
        None => (false, arg),
    };
    let Some(oid) = resolve_name(request, revision, name)? else {
        return Ok(Vec::new());
    };
    Ok(vec![PendingRev { oid, name: name.to_vec(), negative }])
}

fn commit_tree_of(odb: &Odb, oid: Oid) -> Result<Oid> {
    let Some((_, object)) = odb.read_peeled(&oid, ObjectKind::Commit)? else {
        return Err(Error::fatal(format!("could not parse commit {oid}")));
    };
    let headers = crate::commit_object::Headers::parse(&oid, &object.data)?;
    Ok(headers.tree)
}

fn patch_id_of_commit(request: &Request<'_>, oid: Oid) -> Result<Option<Oid>> {
    let commit = PrettyCommit::load(request.odb, oid, 0)?;
    if commit.parents.len() > 1 {
        return Ok(None);
    }
    let old_tree = match commit.parents.first() {
        Some(parent) => Some(commit_tree_of(request.odb, *parent)?),
        None => None,
    };
    let mut options = DiffOptions::new();
    options.recursive = true;
    options.detect_rename = 0;
    options.context = 3;
    options.finalize(request.odb.hash(), request.config)?;
    let mut pairs = Vec::new();
    let depth = options.max_depth.unwrap_or(diff::DEFAULT_MAX_TREE_DEPTH as i64);
    diff::diff_trees(
        request.odb,
        &mut pairs,
        old_tree,
        Some(commit.tree),
        b"",
        &mut options,
        depth,
    )?;
    diffcore::standard(&mut options, &mut pairs, request.odb)?;
    options.output_format = diff::DIFF_FORMAT_PATCH;
    let mut attributes = Attributes::load(
        request.environment,
        request.config,
        request.repository.work_tree.as_deref(),
        Some(&request.repository.common_dir),
    )?;
    if request.repository.work_tree.is_none()
        && !request.config.flag("core.bare")?.unwrap_or(false)
    {
        attributes.set_direction(Direction::Index);
    }
    let index = Index::read(
        &Index::path(request.repository, request.environment, request.directory),
        request.odb.hash(),
        request.odb.notices(),
    )?;
    let env = DiffEnv {
        odb: request.odb,
        config: request.config,
        attributes: Some(&attributes),
        sources: crate::attributes::Sources {
            repository: Some(request.repository),
            odb: Some(request.odb),
            index: Some(&index),
        },
        quote_path: request.config.flag("core.quotepath")?.unwrap_or(true),
        ellipsis: false,
    };
    let mut patch = Vec::new();
    diff::flush(&mut options, &pairs, &env, &mut patch)?;
    if patch.is_empty() {
        return Ok(Some(Oid::null(request.odb.hash())));
    }
    let mut scanner = Scanner::new(request.odb.hash(), patch_id::Mode::Stable);
    let mut result = None;
    for line in patch.split_inclusive(|&byte| byte == b'\n') {
        if let Some((id, _)) = scanner.push_line(line)? {
            result = Some(id);
        }
    }
    if let Some((id, _)) = scanner.finish()? {
        result = Some(id);
    }
    Ok(Some(result.unwrap_or_else(|| Oid::null(request.odb.hash()))))
}

fn patch_ids_for_range(
    request: &Request<'_>,
    start: Oid,
    exclude: Oid,
) -> Result<HashSet<Oid>> {
    let mut revision = Revision::new(
        request.odb,
        request.repository,
        request.environment,
        request.directory,
        request.refs,
        request.config,
    );
    revision.options_mut().max_parents = 1;
    revision.set_object_flags(exclude, UNINTERESTING);
    revision.add_revision_arg(start.to_string().as_bytes(), 0)?;
    revision.add_revision_arg(exclude.to_string().as_bytes(), 0)?;
    revision.prepare()?;
    let mut ids = HashSet::new();
    while let Some(commit) = revision.next_commit()? {
        if let Some(id) = patch_id_of_commit(request, commit.oid)? {
            ids.insert(id);
        }
    }
    Ok(ids)
}

fn peel_to_commit(odb: &Odb, oid: Oid) -> Result<Oid> {
    match odb.peel_tags(&oid)? {
        Some((peeled, object)) if object.kind == ObjectKind::Commit => Ok(peeled),
        _ => Ok(oid),
    }
}


fn upstream_ref_of_current_branch(request: &Request<'_>) -> Result<Option<Vec<u8>>> {
    let mut err = Vec::new();
    let mut state = crate::remote::State::load(request.environment, request.repository, &mut err)?;
    let Some(branch) = state.branch_get(
        None,
        request.environment,
        request.repository,
        request.refs,
        request.odb,
        request.directory,
        request.odb.hash(),
        &mut err,
    )? else {
        return Ok(None);
    };
    Ok(branch.merge.first().and_then(|item| item.dst.clone()))
}

struct BaseInfo {
    base_commit: Option<Oid>,
    patch_ids: Vec<Oid>,
}

impl BaseInfo {
    fn print(&mut self, out: &mut Vec<u8>) {
        let Some(base) = self.base_commit.take() else { return };
        out.extend_from_slice(b"\nbase-commit: ");
        out.extend_from_slice(base.to_string().as_bytes());
        out.push(b'\n');
        for id in self.patch_ids.iter().rev() {
            out.extend_from_slice(b"prerequisite-patch-id: ");
            out.extend_from_slice(id.to_string().as_bytes());
            out.push(b'\n');
        }
        self.patch_ids.clear();
    }
}

fn get_base_commit(
    request: &Request<'_>,
    cfg: &FormatConfig,
    list: &[Oid],
) -> Result<Option<Oid>> {
    let (auto_select, die_on_failure) = match cfg.auto_base {
        AutoBase::Never => {
            if cfg.base_commit.is_some() {
                (false, true)
            } else {
                return Ok(None);
            }
        }
        AutoBase::Always => (true, true),
        AutoBase::WhenAble => (true, false),
    };
    let mut walk = revwalk::Walk::new(
        request.odb,
        request.repository,
        request.environment,
        request.directory,
    );
    let base = if !auto_select {
        let name = cfg.base_commit.clone().unwrap_or_default();
        let revision = Revision::new(
            request.odb,
            request.repository,
            request.environment,
            request.directory,
            request.refs,
            request.config,
        );
        let resolved = revision.resolve_committish(&name)?;
        let commit = match resolved {
            Some(oid) => peel_to_commit(request.odb, oid)?,
            None => {
                return Err(Error::fatal(message([
                    &"unknown commit " as _,
                    &name as _,
                ])))
            }
        };
        match request.odb.info(&commit)? {
            Some(info) if info.kind == ObjectKind::Commit => {}
            _ => {
                return Err(Error::fatal(message([
                    &"unknown commit " as _,
                    &name as _,
                ])))
            }
        }
        commit
    } else {
        let upstream = upstream_ref_of_current_branch(request)?;
        let Some(upstream) = upstream else {
            if die_on_failure {
                return Err(Error::Fatal(b"failed to get upstream, if you want to record base commit automatically,\nplease use git branch --set-upstream-to to track a remote branch.\nOr you could specify base commit by --base=<base-commit-id> manually".to_vec()));
            }
            return Ok(None);
        };
        let revision = Revision::new(
            request.odb,
            request.repository,
            request.environment,
            request.directory,
            request.refs,
            request.config,
        );
        let resolved = revision.resolve_committish(&upstream)?;
        let Some(oid) = resolved else {
            if die_on_failure {
                let mut text = b"failed to resolve '".to_vec();
                text.extend_from_slice(&upstream);
                text.extend_from_slice(b"' as a valid ref");
                return Err(Error::Fatal(text));
            }
            return Ok(None);
        };
        let commit = peel_to_commit(request.odb, oid)?;
        match request.odb.info(&commit)? {
            Some(info) if info.kind == ObjectKind::Commit => {}
            _ => {
                if die_on_failure {
                    let mut text = b"failed to resolve '".to_vec();
                    text.extend_from_slice(&upstream);
                    text.extend_from_slice(b"' as a valid ref");
                    return Err(Error::Fatal(text));
                }
                return Ok(None);
            }
        }
        let bases = walk.merge_bases_many(commit, list)?;
        if bases.len() != 1 {
            if die_on_failure {
                return Err(Error::fatal("could not find exact merge base"));
            }
            return Ok(None);
        }
        bases[0]
    };
    let mut rev: Vec<Oid> = list.to_vec();
    while rev.len() > 1 {
        let half = rev.len() / 2;
        let mut next = Vec::new();
        for i in 0..half {
            let bases = walk.merge_bases(rev[2 * i], rev[2 * i + 1])?;
            if bases.len() != 1 {
                if die_on_failure {
                    return Err(Error::fatal("failed to find exact merge base"));
                }
                return Ok(None);
            }
            next.push(bases[0]);
        }
        if rev.len() % 2 == 1 {
            next.push(rev[2 * half]);
        }
        rev = next;
    }
    let reduced = rev[0];
    if !walk.is_ancestor(base, reduced)? {
        if die_on_failure {
            return Err(Error::fatal("base commit should be the ancestor of revision list"));
        }
        return Ok(None);
    }
    if list.contains(&base) {
        if die_on_failure {
            return Err(Error::fatal("base commit shouldn't be in revision list"));
        }
        return Ok(None);
    }
    Ok(Some(base))
}

fn prepare_bases(request: &Request<'_>, base: Oid, list: &[Oid]) -> Result<Vec<Oid>> {
    let mut revision = Revision::new(
        request.odb,
        request.repository,
        request.environment,
        request.directory,
        request.refs,
        request.config,
    );
    revision.options_mut().max_parents = 1;
    revision.options_mut().topo_order = true;
    let in_list: HashSet<Oid> = list.iter().copied().collect();
    for oid in list {
        revision.add_revision_arg(oid.to_string().as_bytes(), 0)?;
    }
    revision.set_object_flags(base, UNINTERESTING);
    revision.add_revision_arg(base.to_string().as_bytes(), 0)?;
    revision.prepare()?;
    let mut patch_ids = Vec::new();
    while let Some(commit) = revision.next_commit()? {
        if in_list.contains(&commit.oid) {
            continue;
        }
        match patch_id_of_commit(request, commit.oid)? {
            Some(id) => patch_ids.push(id),
            None => return Err(Error::fatal("cannot get patch id")),
        }
    }
    Ok(patch_ids)
}

fn clean_message_id(input: &[u8]) -> Result<Vec<u8>> {
    let is_space = crate::ctype::is_space;
    let mut at = 0usize;
    while at < input.len() && (is_space(input[at]) || input[at] == b'<') {
        at += 1;
    }
    let start = at;
    let mut end = None;
    while at < input.len() {
        if !is_space(input[at]) && input[at] != b'>' {
            end = Some(at);
        }
        at += 1;
    }
    let Some(end) = end else {
        let mut text = b"insane in-reply-to: ".to_vec();
        text.extend_from_slice(input);
        return Err(Error::Fatal(text));
    };
    Ok(input[start..=end].to_vec())
}

fn gen_message_id(request: &Request<'_>, base: &[u8], now: i64) -> Result<Vec<u8>> {
    let settings = IdentSettings::from_config(request.config)?;
    let ident = ident::committer_info(
        request.environment,
        &settings,
        IdentFlags::STRICT.no_name().no_date(),
    )
    .map_err(ident::report_failure)?;
    let mut id = base.to_vec();
    id.push(b'.');
    id.extend_from_slice(now.to_string().as_bytes());
    id.extend_from_slice(b".git.");
    id.extend_from_slice(&ident);
    Ok(id)
}

fn print_signature(signature: Option<&[u8]>, out: &mut Vec<u8>) {
    let Some(signature) = signature else { return };
    if signature.is_empty() {
        return;
    }
    out.extend_from_slice(b"-- \n");
    out.extend_from_slice(signature);
    if signature.last() != Some(&b'\n') {
        out.push(b'\n');
    }
    out.push(b'\n');
}

fn diff_title(reroll_count: Option<&[u8]>, generic: &[u8], rerolled: &str) -> Vec<u8> {
    if let Some(count) = reroll_count
        && let Ok(text) = std::str::from_utf8(count)
        && let Ok(value) = text.parse::<i64>()
        && value >= 1
    {
        return format!("{rerolled}").replace("%d", &(value - 1).to_string()).into_bytes();
    }
    generic.to_vec()
}

struct RangeDiffPlan {
    range1: Vec<u8>,
    range2: Vec<u8>,
    creation_factor: i64,
    notes: Vec<NoteArg>,
    title: Vec<u8>,
}

fn render_range_diff(request: &Request<'_>, plan: &RangeDiffPlan) -> Result<Vec<u8>> {
    let rd_request = range_diff::Request {
        repository: request.repository,
        environment: request.environment,
        directory: request.directory,
        refs: request.refs,
        odb: request.odb,
        names: request.names,
        config: request.config,
    };
    let diff = range_diff::new_format_patch_diff(&rd_request)?;
    let options = ShowOptions {
        creation_factor: plan.creation_factor,
        dual_color: true,
        left_only: false,
        right_only: false,
        max_memory: range_diff::MAX_MEMORY_DEFAULT,
        use_color: false,
        diff,
        notes: &plan.notes,
        diff_merges: None,
        paths: &[],
        extra_revisions: &[],
    };
    range_diff::show_range_diff(&rd_request, &plan.range1, &plan.range2, &options)
}

fn build_extra_headers(cfg: &FormatConfig) -> Vec<u8> {
    let mut extra = Vec::new();
    for header in &cfg.extra_hdr {
        extra.extend_from_slice(header);
        extra.push(b'\n');
    }
    if !cfg.extra_to.is_empty() {
        extra.extend_from_slice(b"To: ");
    }
    for (index, item) in cfg.extra_to.iter().enumerate() {
        if index > 0 {
            extra.extend_from_slice(b"    ");
        }
        extra.extend_from_slice(item);
        if index + 1 < cfg.extra_to.len() {
            extra.push(b',');
        }
        extra.push(b'\n');
    }
    if !cfg.extra_cc.is_empty() {
        extra.extend_from_slice(b"Cc: ");
    }
    for (index, item) in cfg.extra_cc.iter().enumerate() {
        if index > 0 {
            extra.extend_from_slice(b"    ");
        }
        extra.extend_from_slice(item);
        if index + 1 < cfg.extra_cc.len() {
            extra.push(b',');
        }
        extra.push(b'\n');
    }
    extra
}

fn generate_commit_list_cover(
    request: &Request<'_>,
    mailmap: Option<&Mailmap>,
    list: &[RevCommit],
    format: &[u8],
    subject_prefix: &[u8],
    output_encoding: &[u8],
    out: &mut Vec<u8>,
) -> Result<()> {
    let total = list.len();
    let now = date::now(request.environment);
    for index in 1..=total {
        let rev = &list[total - index];
        let commit = PrettyCommit::load(request.odb, rev.oid, 0)?;
        let context = pretty::PrettyContext {
            format: CommitFormat::Medium,
            user_format: b"",
            date_mode: DateMode::default(),
            date_mode_explicit: false,
            abbrev: -1,
            use_color: false,
            expand_tabs_in_log: 0,
            output_encoding: output_encoding.to_vec(),
            graph_width: 0,
            mailmap,
            decorations: None,
            decoration_full: false,
            sources: None,
            grep: None,
            config: request.config,
            repository: request.repository,
            environment: request.environment,
            directory: request.directory,
            odb: request.odb,
            refs: request.refs,
            names: request.names,
            now,
            rev_nr: Some((index, total)),
            subject_prefix: subject_prefix.to_vec(),
        };
        let mut line = Vec::new();
        pretty::format_commit_message(&context, &commit, format, &mut line)?;
        out.extend_from_slice(&line);
        out.push(b'\n');
    }
    out.push(b'\n');
    Ok(())
}

fn branch_description(request: &Request<'_>, branch_name: &[u8]) -> Result<Vec<u8>> {
    let mut key = b"branch.".to_vec();
    key.extend_from_slice(branch_name);
    key.extend_from_slice(b".description");
    for entry in request.config.entries().iter().rev() {
        if entry.key == key {
            return Ok(entry.value.clone().unwrap_or_default());
        }
    }
    Ok(Vec::new())
}

fn prepare_cover_text(
    request: &Request<'_>,
    cfg: &FormatConfig,
    description_file: Option<&[u8]>,
    branch_name: Option<&[u8]>,
) -> Result<(Vec<u8>, Vec<u8>)> {
    let subject_placeholder = b"*** SUBJECT HERE ***".to_vec();
    let body_placeholder = b"*** BLURB HERE ***".to_vec();
    if cfg.cover_from_description == CoverFromDescription::None {
        return Ok((subject_placeholder, body_placeholder));
    }
    let description = if let Some(path) = description_file.filter(|path| !path.is_empty()) {
        let path = Path::new(OsStr::from_bytes(path));
        std::fs::read(path).map_err(|error| Error::io("unable to read branch description file", path, &error))?
    } else if let Some(branch) = branch_name.filter(|name| !name.is_empty()) {
        branch_description(request, branch)?
    } else {
        Vec::new()
    };
    if description.is_empty() {
        return Ok((subject_placeholder, body_placeholder));
    }
    let mut subject = subject_placeholder;
    let mut body = body_placeholder;
    let mut subject_sb = Vec::new();
    if matches!(cfg.cover_from_description, CoverFromDescription::Subject | CoverFromDescription::Auto) {
        let consumed = pretty::format_subject(&mut subject_sb, &description, b" ");
        body = description[consumed.min(description.len())..].to_vec();
    }
    if cfg.cover_from_description == CoverFromDescription::Message
        || (cfg.cover_from_description == CoverFromDescription::Auto
            && subject_sb.len() > COVER_FROM_AUTO_MAX_SUBJECT_LEN)
    {
        body = description;
    } else {
        subject = subject_sb;
    }
    Ok((subject, body))
}

fn find_branch_name(
    request: &Request<'_>,
    pending: &[PendingRev],
) -> Result<Option<Vec<u8>>> {
    let positive: Vec<&PendingRev> = pending.iter().filter(|entry| !entry.negative).collect();
    if positive.len() != 1 {
        return Ok(None);
    }
    let entry = positive[0];
    let found = request.names.dwim_ref(&entry.name)?;
    if found.len() != 1 {
        return Ok(None);
    }
    let (full_ref, oid) = &found[0];
    if oid != &entry.oid {
        return Ok(None);
    }
    Ok(full_ref.strip_prefix(b"refs/heads/").map(|name| name.to_vec()))
}

fn write_cover_envelope(
    out: &mut Vec<u8>,
    from_oid: Oid,
    message_id: Option<&[u8]>,
    ref_message_ids: &[Vec<u8>],
) {
    out.extend_from_slice(b"From ");
    out.extend_from_slice(from_oid.to_string().as_bytes());
    out.extend_from_slice(b" Mon Sep 17 00:00:00 2001\n");
    if let Some(id) = message_id {
        out.extend_from_slice(b"Message-ID: <");
        out.extend_from_slice(id);
        out.extend_from_slice(b">\n");
    }
    if let Some(last) = ref_message_ids.last() {
        out.extend_from_slice(b"In-Reply-To: <");
        out.extend_from_slice(last);
        out.extend_from_slice(b">\n");
        for (index, id) in ref_message_ids.iter().enumerate() {
            if index > 0 {
                out.push(b'\t');
            } else {
                out.extend_from_slice(b"References: ");
            }
            out.push(b'<');
            out.extend_from_slice(id);
            out.extend_from_slice(b">\n");
        }
    }
}

fn diff_environment<'a>(
    request: &'a Request<'a>,
    attributes: &'a Attributes,
    index: &'a Index,
) -> Result<DiffEnv<'a>> {
    Ok(DiffEnv {
        odb: request.odb,
        config: request.config,
        attributes: Some(attributes),
        sources: crate::attributes::Sources {
            repository: Some(request.repository),
            odb: Some(request.odb),
            index: Some(index),
        },
        quote_path: request.config.flag("core.quotepath")?.unwrap_or(true),
        ellipsis: false,
    })
}

fn show_diffstat(
    request: &Request<'_>,
    attributes: &Attributes,
    index: &Index,
    diff: &DiffOptions,
    origin_tree: Oid,
    head_tree: Oid,
    out: &mut Vec<u8>,
) -> Result<()> {
    let mut options = diff.clone();
    options.output_format = diff::DIFF_FORMAT_SUMMARY | diff::DIFF_FORMAT_DIFFSTAT;
    options.recursive = true;
    let mut pairs = Vec::new();
    let depth = options.max_depth.unwrap_or(diff::DEFAULT_MAX_TREE_DEPTH as i64);
    diff::diff_trees(
        request.odb,
        &mut pairs,
        Some(origin_tree),
        Some(head_tree),
        b"",
        &mut options,
        depth,
    )?;
    diffcore::standard(&mut options, &mut pairs, request.odb)?;
    let env = diff_environment(request, attributes, index)?;
    diff::flush(&mut options, &pairs, &env, out)?;
    out.push(b'\n');
    Ok(())
}

fn show_interdiff(
    request: &Request<'_>,
    attributes: &Attributes,
    index: &Index,
    diff: &DiffOptions,
    old_tree: Oid,
    new_tree: Oid,
    indent: usize,
    out: &mut Vec<u8>,
) -> Result<()> {
    let mut options = diff.clone();
    options.output_format = diff::DIFF_FORMAT_PATCH;
    options.line_prefix = std::iter::repeat_n(b' ', indent).collect();
    options.recursive = true;
    let mut pairs = Vec::new();
    let depth = options.max_depth.unwrap_or(diff::DEFAULT_MAX_TREE_DEPTH as i64);
    diff::diff_trees(
        request.odb,
        &mut pairs,
        Some(old_tree),
        Some(new_tree),
        b"",
        &mut options,
        depth,
    )?;
    diffcore::standard(&mut options, &mut pairs, request.odb)?;
    let env = diff_environment(request, attributes, index)?;
    diff::flush(&mut options, &pairs, &env, out)?;
    Ok(())
}

#[derive(Clone, Debug)]
enum SignatureChoice {
    Default,
    None,
    Text(Vec<u8>),
}

struct State<'a> {
    request: &'a Request<'a>,
    cfg: FormatConfig,
    diff: DiffOptions,
    format: CommitFormat,
    revision: Revision<'a>,
    grep: GrepOptions,
    pending: Vec<PendingRev>,
    pending_unknown: bool,
    rev_input_given: bool,
    root_given: bool,
    path_arguments: Vec<Vec<u8>>,
    use_stdout: bool,
    output_directory: Option<Vec<u8>>,
    cover_letter: Option<bool>,
    cover_letter_fmt: Option<Vec<u8>>,
    just_numbers: bool,
    cli_suffix: Option<Vec<u8>>,
    start_number: i64,
    reroll_count: Option<Vec<u8>>,
    quiet: bool,
    ignore_if_in_upstream: bool,
    show_progress: bool,
    zero_commit: bool,
    no_binary_diff: bool,
    use_patch_format: bool,
    in_reply_to: Option<Vec<u8>>,
    signature: SignatureChoice,
    signature_file_arg: Option<Vec<u8>>,
    cover_from_description_arg: Option<Vec<u8>>,
    description_file: Option<Vec<u8>>,
    rfc: Option<Vec<u8>>,
    mime_boundary: Option<Vec<u8>>,
    no_inline: bool,
    creation_factor: Option<i64>,
    interdiff: Option<Vec<u8>>,
    range_diff: Option<Vec<u8>>,
    range_diff_notes: Option<Vec<Vec<u8>>>,
    max_count_given: bool,
    encoding_explicit: Option<Vec<u8>>,
    graph: bool,
    separate_merges: bool,
}

impl<'a> State<'a> {
    fn new(request: &'a Request<'a>) -> Result<Self> {
        let cfg = read_config(request)?;
        let mut diff = DiffOptions::new();
        diff.read_config(request.config, request.environment)?;
        diff.color = false;
        // Upstream `git_format_config` ignores diff.submodule so patches keep the short format.
        diff.submodule_log = false;
        diff.submodule_diff = false;
        diff.set_default_prefix();
        if let Some(prefix) = request.repository.prefix(request.directory)
            && !prefix.is_empty()
        {
            diff.prefix = Some(prefix.as_os_str().as_bytes().to_vec());
        }
        if cfg.no_prefix == Some(true) {
            diff.set_no_prefix();
        }
        diff.recursive = true;
        diff.allow_textconv = true;
        diff.set_runtime(request.environment, request.repository, request.odb.notices())?;
        let mut revision = Revision::new(
            request.odb,
            request.repository,
            request.environment,
            request.directory,
            request.refs,
            request.config,
        );
        revision.options_mut().max_parents = 1;
        let mut grep = GrepOptions::new(request.environment)?;
        grep.apply_config(request.config)?;
        let mut sprefix = cfg.sprefix.clone();
        sprefix.extend_from_slice(&cfg.subject_prefix_config);
        let mut cfg = cfg;
        cfg.sprefix = sprefix;
        let mime_boundary = cfg.default_attach.clone();
        let no_inline = mime_boundary.is_some();
        Ok(Self {
            request,
            cfg,
            diff,
            format: CommitFormat::Email,
            revision,
            grep,
            pending: Vec::new(),
            pending_unknown: false,
            rev_input_given: false,
            root_given: false,
            path_arguments: Vec::new(),
            use_stdout: false,
            output_directory: None,
            cover_letter: None,
            cover_letter_fmt: None,
            just_numbers: false,
            cli_suffix: None,
            start_number: -1,
            reroll_count: None,
            quiet: false,
            ignore_if_in_upstream: false,
            show_progress: false,
            zero_commit: false,
            no_binary_diff: false,
            use_patch_format: false,
            in_reply_to: None,
            signature: SignatureChoice::Default,
            signature_file_arg: None,
            cover_from_description_arg: None,
            description_file: None,
            rfc: None,
            mime_boundary,
            no_inline,
            creation_factor: None,
            interdiff: None,
            range_diff: None,
            range_diff_notes: None,
            max_count_given: false,
            encoding_explicit: None,
            graph: false,
            separate_merges: false,
        })
    }

    fn add_revision_word(&mut self, arg: &[u8]) -> Result<bool> {
        let accepted = self.revision.add_revision_arg(arg, 0)?;
        if !accepted {
            return Ok(false);
        }
        for entry in record_revision_arg(self.request, &self.revision, arg)? {
            self.pending.push(entry);
        }
        self.rev_input_given = true;
        Ok(true)
    }

    fn set_output_directory(&mut self, value: Vec<u8>) -> Result<()> {
        if self.output_directory.is_some() {
            return Err(Error::fatal("two output directories?"));
        }
        self.output_directory = Some(value);
        Ok(())
    }

    fn set_reroll(&mut self, value: Vec<u8>) {
        self.reroll_count = Some(value);
    }

    fn long_format_option(
        &mut self,
        args: &[Vec<u8>],
        i: &mut usize,
        arg: &[u8],
    ) -> Result<bool> {
        if arg == b"--stdout" {
            self.use_stdout = true;
            return Ok(true);
        }
        if arg == b"--no-stdout" {
            self.use_stdout = false;
            return Ok(true);
        }
        if arg == b"--cover-letter" {
            self.cover_letter = Some(true);
            return Ok(true);
        }
        if arg == b"--no-cover-letter" {
            self.cover_letter = Some(false);
            return Ok(true);
        }
        if let Some(value) = long_value(args, i, "commit-list-format", arg)? {
            self.cover_letter_fmt = Some(value);
            return Ok(true);
        }
        if arg == b"--numbered-files" {
            self.just_numbers = true;
            return Ok(true);
        }
        if arg == b"--no-numbered-files" {
            self.just_numbers = false;
            return Ok(true);
        }
        if let Some(value) = long_value(args, i, "suffix", arg)? {
            self.cli_suffix = Some(value);
            return Ok(true);
        }
        if let Some(value) = long_value(args, i, "start-number", arg)? {
            self.start_number = parse_number(&value, "start-number")?;
            return Ok(true);
        }
        if let Some(value) = long_value(args, i, "reroll-count", arg)? {
            self.set_reroll(value);
            return Ok(true);
        }
        if let Some(value) = long_value(args, i, "filename-max-length", arg)? {
            self.cfg.fmt_patch_name_max = parse_number(&value, "filename-max-length")?;
            return Ok(true);
        }
        if arg == b"--rfc" {
            self.rfc = Some(b"RFC".to_vec());
            return Ok(true);
        }
        if let Some(value) = arg.strip_prefix(b"--rfc=") {
            self.rfc = Some(value.to_vec());
            return Ok(true);
        }
        if arg == b"--no-rfc" {
            self.rfc = None;
            return Ok(true);
        }
        if let Some(value) = long_value(args, i, "cover-from-description", arg)? {
            self.cover_from_description_arg = Some(value);
            return Ok(true);
        }
        if let Some(value) = long_value(args, i, "description-file", arg)? {
            self.description_file = Some(value);
            return Ok(true);
        }
        if let Some(value) = long_value(args, i, "subject-prefix", arg)? {
            self.cfg.subject_prefix = true;
            self.cfg.sprefix = value;
            return Ok(true);
        }
        if let Some(value) = long_value(args, i, "output-directory", arg)? {
            self.set_output_directory(value)?;
            return Ok(true);
        }
        if arg == b"--keep-subject" {
            self.cfg.keep_subject = true;
            return Ok(true);
        }
        if arg == b"--no-keep-subject" {
            self.cfg.keep_subject = false;
            return Ok(true);
        }
        if arg == b"--no-binary" {
            self.no_binary_diff = true;
            return Ok(true);
        }
        if arg == b"--binary" {
            self.no_binary_diff = false;
            return Ok(true);
        }
        if arg == b"--zero-commit" {
            self.zero_commit = true;
            return Ok(true);
        }
        if arg == b"--no-zero-commit" {
            self.zero_commit = false;
            return Ok(true);
        }
        if arg == b"--ignore-if-in-upstream" {
            self.ignore_if_in_upstream = true;
            return Ok(true);
        }
        if arg == b"--no-ignore-if-in-upstream" {
            self.ignore_if_in_upstream = false;
            return Ok(true);
        }
        if arg == b"--no-stat" {
            self.use_patch_format = true;
            return Ok(true);
        }
        if let Some(value) = long_value(args, i, "add-header", arg)? {
            add_header(&mut self.cfg, &value);
            return Ok(true);
        }
        if arg == b"--no-add-header" {
            self.cfg.extra_hdr.clear();
            self.cfg.extra_to.clear();
            self.cfg.extra_cc.clear();
            return Ok(true);
        }
        if let Some(value) = long_value(args, i, "to", arg)? {
            self.cfg.extra_to.push(value);
            return Ok(true);
        }
        if arg == b"--no-to" {
            self.cfg.extra_to.clear();
            return Ok(true);
        }
        if let Some(value) = long_value(args, i, "cc", arg)? {
            self.cfg.extra_cc.push(value);
            return Ok(true);
        }
        if arg == b"--no-cc" {
            self.cfg.extra_cc.clear();
            return Ok(true);
        }
        if arg == b"--from" {
            self.cfg.from = Some(committer_ident_no_date(self.request)?);
            return Ok(true);
        }
        if let Some(value) = arg.strip_prefix(b"--from=") {
            self.cfg.from = Some(value.to_vec());
            return Ok(true);
        }
        if arg == b"--no-from" {
            self.cfg.from = None;
            return Ok(true);
        }
        if let Some(value) = long_value(args, i, "in-reply-to", arg)? {
            self.in_reply_to = Some(value);
            return Ok(true);
        }
        if arg == b"--attach" {
            self.mime_boundary = Some(crate::VERSION.as_bytes().to_vec());
            self.no_inline = true;
            return Ok(true);
        }
        if let Some(value) = arg.strip_prefix(b"--attach=") {
            self.mime_boundary = Some(value.to_vec());
            self.no_inline = true;
            return Ok(true);
        }
        if arg == b"--no-attach" {
            self.mime_boundary = None;
            self.no_inline = false;
            return Ok(true);
        }
        if arg == b"--inline" {
            self.mime_boundary = Some(crate::VERSION.as_bytes().to_vec());
            self.no_inline = false;
            return Ok(true);
        }
        if let Some(value) = arg.strip_prefix(b"--inline=") {
            self.mime_boundary = Some(value.to_vec());
            self.no_inline = false;
            return Ok(true);
        }
        if arg == b"--thread" {
            self.cfg.thread = ThreadLevel::Shallow;
            return Ok(true);
        }
        if let Some(value) = arg.strip_prefix(b"--thread=") {
            self.cfg.thread = match value {
                b"shallow" => ThreadLevel::Shallow,
                b"deep" => ThreadLevel::Deep,
                _ => {
                    let mut text = b"unknown thread style: '".to_vec();
                    text.extend_from_slice(value);
                    text.push(b'\'');
                    return Err(Error::Fatal(text));
                }
            };
            return Ok(true);
        }
        if arg == b"--no-thread" {
            self.cfg.thread = ThreadLevel::Unset;
            return Ok(true);
        }
        if let Some(value) = long_value(args, i, "signature", arg)? {
            self.signature = SignatureChoice::Text(value);
            return Ok(true);
        }
        if arg == b"--no-signature" {
            self.signature = SignatureChoice::None;
            return Ok(true);
        }
        if let Some(value) = long_value(args, i, "signature-file", arg)? {
            self.signature_file_arg = Some(value);
            return Ok(true);
        }
        if arg == b"--base" {
            *i += 1;
            let Some(value) = args.get(*i).cloned() else {
                return Err(Error::Failed {
                    message: b"error: option `--base' requires a value".to_vec(),
                    status: 129,
                });
            };
            self.set_base(&value);
            return Ok(true);
        }
        if let Some(value) = arg.strip_prefix(b"--base=") {
            self.set_base(value);
            return Ok(true);
        }
        if arg == b"--no-base" {
            self.cfg.auto_base = AutoBase::Never;
            self.cfg.base_commit = None;
            return Ok(true);
        }
        if arg == b"--quiet" || arg == b"--no-quiet" {
            self.quiet = arg == b"--quiet";
            return Ok(true);
        }
        if arg == b"--progress" || arg == b"--no-progress" {
            self.show_progress = arg == b"--progress";
            return Ok(true);
        }
        if let Some(value) = long_value(args, i, "interdiff", arg)? {
            self.interdiff = Some(value);
            return Ok(true);
        }
        if let Some(value) = long_value(args, i, "range-diff", arg)? {
            self.range_diff = Some(value);
            return Ok(true);
        }
        if arg == b"--range-diff-notes" {
            *i += 1;
            let Some(value) = args.get(*i).cloned() else {
                return Err(Error::Failed {
                    message: b"option `range-diff-notes' requires a value".to_vec(),
                    status: 129,
                });
            };
            self.range_diff_notes.get_or_insert_with(Vec::new).push(value);
            return Ok(true);
        }
        if let Some(value) = arg.strip_prefix(b"--range-diff-notes=") {
            self.range_diff_notes.get_or_insert_with(Vec::new).push(value.to_vec());
            return Ok(true);
        }
        if arg == b"--no-range-diff-notes" {
            self.range_diff_notes = Some(Vec::new());
            return Ok(true);
        }
        if let Some(value) = long_value(args, i, "creation-factor", arg)? {
            self.creation_factor = Some(parse_number(&value, "creation-factor")?);
            return Ok(true);
        }
        if arg == b"--force-in-body-from" {
            self.cfg.force_in_body_from = true;
            return Ok(true);
        }
        if arg == b"--no-force-in-body-from" {
            self.cfg.force_in_body_from = false;
            return Ok(true);
        }
        if arg == b"--encode-email-headers" {
            self.cfg.encode_email_headers = true;
            return Ok(true);
        }
        if arg == b"--no-encode-email-headers" {
            self.cfg.encode_email_headers = false;
            return Ok(true);
        }
        if arg == b"--no-notes" || arg == b"--no-show-notes" {
            self.cfg.notes.disable(&mut self.cfg.show_notes);
            return Ok(true);
        }
        if arg == b"--notes" || arg == b"--show-notes" {
            self.cfg.notes.enable_default(&mut self.cfg.show_notes);
            return Ok(true);
        }
        if let Some(reference) = arg.strip_prefix(b"--notes=") {
            self.cfg.notes.enable_ref(&mut self.cfg.show_notes, reference);
            return Ok(true);
        }
        Ok(false)
    }

    fn set_base(&mut self, value: &[u8]) {
        if value == b"auto" {
            self.cfg.auto_base = AutoBase::Always;
            self.cfg.base_commit = None;
        } else {
            self.cfg.auto_base = AutoBase::Never;
            self.cfg.base_commit = Some(value.to_vec());
        }
    }

    fn parse_revision_or_diff_long(
        &mut self,
        args: &[Vec<u8>],
        i: &mut usize,
        arg: &[u8],
    ) -> Result<bool> {
        if self.long_format_option(args, i, arg)? {
            return Ok(true);
        }
        if arg == b"--numbered" || arg == b"-n" {
            self.cfg.numbered = true;
            self.cfg.numbered_cmdline = true;
            return Ok(true);
        }
        if arg == b"--no-numbered" || arg == b"-N" {
            self.cfg.numbered = false;
            self.cfg.numbered_cmdline = true;
            self.cfg.auto_number = false;
            return Ok(true);
        }
        if arg == b"--signoff" {
            self.cfg.do_signoff = true;
            return Ok(true);
        }
        if arg == b"--no-signoff" {
            self.cfg.do_signoff = false;
            return Ok(true);
        }
        if arg == b"--root" {
            self.root_given = true;
            return Ok(true);
        }
        // Upstream `setup_revisions` accepts `--always`; format-patch sets
        // `always_show_header` for every commit regardless, so this is a no-op here.
        if arg == b"--always" {
            return Ok(true);
        }
        if arg == b"--graph" {
            self.graph = true;
            return Ok(true);
        }
        if arg == b"--no-graph" {
            self.graph = false;
            return Ok(true);
        }
        if arg == b"--all" {
            self.revision.add_all_refs(0)?;
            self.rev_input_given = true;
            self.pending_unknown = true;
            return Ok(true);
        }
        if arg == b"--branches" {
            self.revision.add_branch_refs(None, 0)?;
            self.rev_input_given = true;
            self.pending_unknown = true;
            return Ok(true);
        }
        if let Some(pattern) = arg.strip_prefix(b"--branches=") {
            self.revision.add_branch_refs(Some(pattern), 0)?;
            self.rev_input_given = true;
            self.pending_unknown = true;
            return Ok(true);
        }
        if arg == b"--tags" {
            self.revision.add_tag_refs(None, 0)?;
            self.rev_input_given = true;
            self.pending_unknown = true;
            return Ok(true);
        }
        if let Some(pattern) = arg.strip_prefix(b"--tags=") {
            self.revision.add_tag_refs(Some(pattern), 0)?;
            self.rev_input_given = true;
            self.pending_unknown = true;
            return Ok(true);
        }
        if arg == b"--remotes" {
            self.revision.add_remote_refs(None, 0)?;
            self.rev_input_given = true;
            self.pending_unknown = true;
            return Ok(true);
        }
        if let Some(pattern) = arg.strip_prefix(b"--remotes=") {
            self.revision.add_remote_refs(Some(pattern), 0)?;
            self.rev_input_given = true;
            self.pending_unknown = true;
            return Ok(true);
        }
        if let Some(value) = long_value(args, i, "glob", arg)? {
            self.revision.add_glob_refs(&value, 0)?;
            self.rev_input_given = true;
            self.pending_unknown = true;
            return Ok(true);
        }
        if arg == b"--no-merges" {
            self.revision.options_mut().max_parents = 1;
            return Ok(true);
        }
        if arg == b"--merges" {
            self.revision.options_mut().min_parents = 2;
            return Ok(true);
        }
        if arg == b"--first-parent" {
            self.revision.options_mut().first_parent_only = true;
            return Ok(true);
        }
        if arg == b"--reverse" {
            let current = self.revision.options().reverse;
            self.revision.options_mut().reverse = !current;
            return Ok(true);
        }
        if let Some(value) = long_value(args, i, "max-count", arg)? {
            self.revision.options_mut().max_count = parse_number(&value, "max-count")?;
            self.max_count_given = true;
            return Ok(true);
        }
        if let Some(value) = long_value(args, i, "skip", arg)? {
            self.revision.options_mut().skip_count = parse_number(&value, "skip")?;
            return Ok(true);
        }
        if let Some(value) = long_value(args, i, "encoding", arg)? {
            self.encoding_explicit = Some(if value == b"none" { Vec::new() } else { value });
            return Ok(true);
        }
        if arg == b"-i" || arg == b"--regexp-ignore-case" {
            self.grep.ignore_case = true;
            self.diff.pickaxe_ignore_case = true;
            return Ok(true);
        }
        if arg == b"-E" || arg == b"--extended-regexp" {
            self.grep.pattern_type = grep::PatternType::Ere;
            return Ok(true);
        }
        if arg == b"-F" || arg == b"--fixed-strings" {
            self.grep.pattern_type = grep::PatternType::Fixed;
            return Ok(true);
        }
        if arg == b"-P" || arg == b"--perl-regexp" {
            self.grep.pattern_type = grep::PatternType::Pcre;
            return Ok(true);
        }
        if arg == b"--basic-regexp" {
            self.grep.pattern_type = grep::PatternType::Bre;
            return Ok(true);
        }
        if arg == b"--all-match" {
            self.grep.all_match = true;
            return Ok(true);
        }
        if arg == b"--invert-grep" {
            self.grep.no_body_match = true;
            return Ok(true);
        }
        for name in ["grep", "author", "committer"] {
            if let Some(value) = long_value(args, i, name, arg)? {
                match name {
                    "grep" => grep::append_pattern(
                        &mut self.grep,
                        &value,
                        Some(b"command line"),
                        0,
                        PatternToken::PatternBody,
                    ),
                    "author" => grep::append_header_pattern(&mut self.grep, HeaderField::Author, &value),
                    "committer" => {
                        grep::append_header_pattern(&mut self.grep, HeaderField::Committer, &value)
                    }
                    _ => {}
                }
                return Ok(true);
            }
        }
        if let Some(value) = arg.strip_prefix(b"--pretty=").or_else(|| arg.strip_prefix(b"--format=")) {
            match value {
                b"email" => self.format = CommitFormat::Email,
                b"mboxrd" => self.format = CommitFormat::Mboxrd,
                _ => {
                    return Err(Error::Unsupported(
                        [b"format-patch --pretty=".as_slice(), value].concat(),
                    ))
                }
            }
            return Ok(true);
        }
        if arg.starts_with(b"--") {
            let (name, value) = match arg.iter().position(|&byte| byte == b'=') {
                Some(at) => (&arg[2..at], Some(&arg[at + 1..])),
                None => (&arg[2..], None),
            };
            let next = args.get(*i + 1).map(Vec::as_slice);
            if let Some(consumed) =
                diff::options::parse_long(&mut self.diff, name, value, next)?
            {
                if consumed {
                    *i += 1;
                }
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn parse_short_option(&mut self, args: &[Vec<u8>], i: &mut usize, arg: &[u8]) -> Result<bool> {
        let bundle = &arg[1..];
        if bundle.iter().all(u8::is_ascii_digit) && !bundle.is_empty() {
            let text = std::str::from_utf8(bundle).unwrap_or("");
            let count = text
                .parse::<i64>()
                .map_err(|_| Error::fatal(format!("'{text}': not an integer")))?;
            self.revision.options_mut().max_count = count;
            self.max_count_given = true;
            return Ok(true);
        }
        let mut at = 0usize;
        while at < bundle.len() {
            let ch = bundle[at] as char;
            let rest = &bundle[at + 1..];
            match ch {
                'n' => {
                    self.cfg.numbered = true;
                    self.cfg.numbered_cmdline = true;
                    at += 1;
                }
                'N' => {
                    self.cfg.numbered = false;
                    self.cfg.numbered_cmdline = true;
                    self.cfg.auto_number = false;
                    at += 1;
                }
                's' => {
                    self.cfg.do_signoff = true;
                    at += 1;
                }
                'k' => {
                    self.cfg.keep_subject = true;
                    at += 1;
                }
                'm' => {
                    self.separate_merges = true;
                    self.revision.options_mut().simplify_history = false;
                    at += 1;
                }
                'p' => {
                    self.use_patch_format = true;
                    at += 1;
                }
                'q' => {
                    self.quiet = true;
                    at += 1;
                }
                'i' => {
                    self.grep.ignore_case = true;
                    self.diff.pickaxe_ignore_case = true;
                    at += 1;
                }
                'E' => {
                    self.grep.pattern_type = grep::PatternType::Ere;
                    at += 1;
                }
                'F' => {
                    self.grep.pattern_type = grep::PatternType::Fixed;
                    at += 1;
                }
                'P' => {
                    self.grep.pattern_type = grep::PatternType::Pcre;
                    at += 1;
                }
                'o' => {
                    let value = if rest.is_empty() {
                        *i += 1;
                        args.get(*i).cloned().ok_or_else(|| Error::Failed {
                            message: b"error: switch `o' requires a value".to_vec(),
                            status: 129,
                        })?
                    } else {
                        rest.to_vec()
                    };
                    self.set_output_directory(value)?;
                    break;
                }
                'v' => {
                    let value = if rest.is_empty() {
                        *i += 1;
                        args.get(*i).cloned().ok_or_else(|| Error::Failed {
                            message: b"error: switch `v' requires a value".to_vec(),
                            status: 129,
                        })?
                    } else {
                        rest.to_vec()
                    };
                    self.set_reroll(value);
                    break;
                }
                _ => {
                    let next = args.get(*i + 1).map(Vec::as_slice);
                    match diff::options::parse_short(&mut self.diff, ch, rest, next)? {
                        Some(diff::options::ShortOutcome::Consumed { took_rest, consumed_next }) => {
                            if consumed_next {
                                *i += 1;
                            }
                            if took_rest || consumed_next {
                                break;
                            }
                            at += 1;
                        }
                        None => {
                            let mut text = b"unrecognized argument: ".to_vec();
                            text.extend_from_slice(arg);
                            return Err(Error::Fatal(text));
                        }
                    }
                }
            }
        }
        Ok(true)
    }

    fn parse_arguments(&mut self, args: &[Vec<u8>]) -> Result<()> {
        let mut i = 0usize;
        let mut end_of_options = false;
        while i < args.len() {
            let arg = args[i].clone();
            if !end_of_options && arg == b"--" {
                end_of_options = true;
                i += 1;
                continue;
            }
            if !end_of_options && arg == b"--end-of-options" {
                end_of_options = true;
                i += 1;
                continue;
            }
            if !end_of_options && arg.starts_with(b"-") && arg.len() > 1 {
                let handled = if arg.starts_with(b"--") {
                    self.parse_revision_or_diff_long(args, &mut i, &arg)?
                } else {
                    self.parse_short_option(args, &mut i, &arg)?
                };
                if !handled {
                    let mut text = b"unrecognized argument: ".to_vec();
                    text.extend_from_slice(&arg);
                    return Err(Error::Fatal(text));
                }
                i += 1;
                continue;
            }
            if end_of_options {
                self.path_arguments.push(arg);
                i += 1;
                continue;
            }
            if self.add_revision_word(&arg)? {
                i += 1;
                continue;
            }
            let path = Path::new(OsStr::from_bytes(&arg));
            if std::fs::symlink_metadata(path).is_err() {
                let mut text = b"ambiguous argument '".to_vec();
                text.extend_from_slice(&arg);
                text.extend_from_slice(
                    b"': unknown revision or path not in the working tree.\nUse '--' to separate paths from revisions, like this:\n'git <command> [<revision>...] -- [<file>...]'",
                );
                return Err(Error::Fatal(text));
            }
            self.path_arguments.push(arg);
            i += 1;
        }
        Ok(())
    }

    fn finish(self) -> Result<Vec<u8>> {
        let State {
            request,
            mut cfg,
            mut diff,
            format,
            mut revision,
            mut grep,
            mut pending,
            pending_unknown,
            rev_input_given,
            root_given,
            path_arguments,
            use_stdout,
            output_directory,
            cover_letter,
            cover_letter_fmt,
            just_numbers,
            cli_suffix,
            start_number,
            reroll_count,
            quiet,
            ignore_if_in_upstream,
            show_progress,
            zero_commit,
            no_binary_diff,
            use_patch_format,
            in_reply_to,
            signature,
            signature_file_arg,
            cover_from_description_arg,
            description_file,
            rfc,
            mime_boundary,
            no_inline,
            creation_factor,
            interdiff,
            range_diff,
            range_diff_notes,
            max_count_given,
            encoding_explicit,
            graph,
            separate_merges,
        } = self;
        let _ = max_count_given;

        let suffix = cli_suffix.unwrap_or_else(|| cfg.suffix.clone());
        let minimum_max = (b"0000-".len() + suffix.len()) as i64;
        if cfg.fmt_patch_name_max <= minimum_max {
            cfg.fmt_patch_name_max = minimum_max;
        }
        if let Some(arg) = cover_from_description_arg {
            cfg.cover_from_description = parse_cover_from_description(Some(&arg))?;
        }
        if let Some(rfc) = rfc
            && !rfc.is_empty()
        {
            cfg.subject_prefix = true;
            if rfc[0] == b'-' {
                cfg.sprefix.push(b' ');
                cfg.sprefix.extend_from_slice(&rfc[1..]);
            } else {
                let mut text = rfc;
                text.push(b' ');
                text.extend_from_slice(&cfg.sprefix);
                cfg.sprefix = text;
            }
        }
        if let Some(reroll) = &reroll_count {
            cfg.sprefix.extend_from_slice(b" v");
            cfg.sprefix.extend_from_slice(reroll);
        }
        let extra_headers = build_extra_headers(&cfg);
        let mut from_ident = None;
        if let Some(from) = &cfg.from {
            let line_end = from.iter().position(|&byte| byte == b'\n').unwrap_or(from.len());
            let Some(split) = ident::split_ident_line(&from[..line_end]) else {
                let mut text = b"invalid ident line: ".to_vec();
                text.extend_from_slice(from);
                return Err(Error::Fatal(text));
            };
            from_ident = Some(OwnedIdent { name: split.name.to_vec(), mail: split.mail.to_vec() });
        }
        let initial_start_number = if start_number < 0 { 1 } else { start_number };
        if cfg.numbered && cfg.keep_subject && !cfg.numbered_cmdline {
            cfg.numbered = false;
        }
        if cfg.numbered && cfg.keep_subject {
            return Err(Error::fatal("options '-n' and '-k' cannot be used together"));
        }
        if cfg.keep_subject && cfg.subject_prefix {
            return Err(Error::fatal(
                "options '--subject-prefix/--rfc' and '-k' cannot be used together",
            ));
        }
        let signature: Option<Vec<u8>> = match signature {
            SignatureChoice::None => None,
            SignatureChoice::Text(value) => Some(value),
            SignatureChoice::Default => {
                if let Some(file) = signature_file_arg.as_deref() {
                    let path = Path::new(OsStr::from_bytes(file));
                    Some(
                        std::fs::read(path)
                            .map_err(|error| Error::io("unable to read signature file", path, &error))?,
                    )
                } else if cfg.signature_file.is_some() && cfg.signature.is_none() {
                    let file = cfg.signature_file.clone().unwrap_or_default();
                    let path = Path::new(OsStr::from_bytes(&file));
                    Some(
                        std::fs::read(path)
                            .map_err(|error| Error::io("unable to read signature file", path, &error))?,
                    )
                } else if let Some(value) = &cfg.signature {
                    Some(value.clone())
                } else {
                    Some(crate::VERSION.as_bytes().to_vec())
                }
            }
        };

        if diff.output_format & diff::DIFF_FORMAT_NAME != 0 {
            return Err(Error::fatal("--name-only does not make sense"));
        }
        if diff.output_format & diff::DIFF_FORMAT_NAME_STATUS != 0 {
            return Err(Error::fatal("--name-status does not make sense"));
        }
        if diff.output_format & diff::DIFF_FORMAT_CHECKDIFF != 0 {
            return Err(Error::fatal("--check does not make sense"));
        }
        if !use_patch_format
            && (diff.output_format == 0 || diff.output_format == diff::DIFF_FORMAT_PATCH)
        {
            diff.output_format = diff::DIFF_FORMAT_DIFFSTAT | diff::DIFF_FORMAT_SUMMARY;
        }
        diff.output_format |= diff::DIFF_FORMAT_PATCH;
        diff.recursive = true;
        if diff.stat_width.is_none() {
            diff.stat_width = Some(MAIL_DEFAULT_WRAP);
        }
        diff.binary = !diff.text && !no_binary_diff;
        diff.finalize(request.odb.hash(), request.config)?;
        if use_stdout && diff.output_file.is_some() {
            return Err(Error::fatal("options '--stdout' and '--output' cannot be used together"));
        }
        if use_stdout && output_directory.is_some() {
            return Err(Error::fatal(
                "options '--stdout' and '--output-directory' cannot be used together",
            ));
        }
        if diff.output_file.is_some() && output_directory.is_some() {
            return Err(Error::fatal(
                "options '--output' and '--output-directory' cannot be used together",
            ));
        }
        let output_file_spec = diff.output_file.clone();

        let prefix_bytes = request
            .repository
            .prefix(request.directory)
            .map(|prefix| prefix.as_os_str().as_bytes().to_vec())
            .unwrap_or_default();
        if !path_arguments.is_empty() {
            let parse_options = ParseOptions {
                flags: pathspec::ParseFlags::default(),
                globals: pathspec::Global::from_environment(request.environment)?,
                prefix: if prefix_bytes.is_empty() { None } else { Some(prefix_bytes.as_slice()) },
                work_tree: request.repository.work_tree.as_deref(),
                git_dir: Some(request.repository.git_dir.as_path()),
            };
            let references: Vec<&[u8]> = path_arguments.iter().map(Vec::as_slice).collect();
            let mut pathspec = Pathspec::parse(&parse_options, Magic::NONE, &references)?;
            pathspec.recursive = true;
            if !pathspec.items.is_empty() {
                diff.pathspec = pathspec.clone();
                revision.options_mut().prune = true;
                revision.set_prune_data(pathspec);
            }
        }

        if !rev_input_given && !pending_unknown {
            let accepted = revision.add_revision_arg(b"HEAD", 0)?;
            if !accepted {
                return Err(Error::fatal(
                    "ambiguous argument 'HEAD': unknown revision or path not in the working tree.",
                ));
            }
            for entry in record_revision_arg(request, &revision, b"HEAD")? {
                pending.push(entry);
            }
        }
        let mut check_head = false;
        if !pending_unknown
            && pending.len() == 1
            && revision.options().max_count < 0
            && !root_given
        {
            let oid = pending[0].oid;
            revision.set_object_flags(oid, UNINTERESTING);
            let accepted = revision.add_revision_arg(b"HEAD", 0)?;
            if !accepted {
                return Err(Error::fatal(
                    "ambiguous argument 'HEAD': unknown revision or path not in the working tree.",
                ));
            }
            for entry in record_revision_arg(request, &revision, b"HEAD")? {
                pending.push(entry);
            }
            check_head = true;
        }
        if pending.first().is_some_and(|entry| entry.name == b"HEAD") {
            check_head = true;
        }
        let branch_name: Option<Vec<u8>> = if check_head {
            match request.refs.read(b"HEAD")? {
                Some(Target::Symbolic(target)) if target.starts_with(b"refs/heads/") => {
                    Some(target[11..].to_vec())
                }
                _ => Some(Vec::new()),
            }
        } else {
            None
        };

        let mut ignore_ids: Option<HashSet<Oid>> = None;
        if ignore_if_in_upstream {
            if pending.len() == 2 && pending[0].oid == pending[1].oid {
                return Ok(Vec::new());
            }
            if pending.len() != 2 {
                return Err(Error::fatal("need exactly one range"));
            }
            if pending[0].negative == pending[1].negative {
                return Err(Error::fatal("not a range"));
            }
            let (start_entry, exclude_entry) = if pending[0].negative {
                (&pending[0], &pending[1])
            } else {
                (&pending[1], &pending[0])
            };
            let start = peel_to_commit(request.odb, start_entry.oid)?;
            let exclude = peel_to_commit(request.odb, exclude_entry.oid)?;
            ignore_ids = Some(patch_ids_for_range(request, start, exclude)?);
        }

        grep::compile_patterns(&mut grep)?;
        let now = date::now(request.environment);
        let mut attributes = Attributes::load(
            request.environment,
            request.config,
            request.repository.work_tree.as_deref(),
            Some(&request.repository.common_dir),
        )?;
        if request.repository.work_tree.is_none()
            && !request.config.flag("core.bare")?.unwrap_or(false)
        {
            attributes.set_direction(Direction::Index);
        }
        let index = Index::read(
            &Index::path(request.repository, request.environment, request.directory),
            request.odb.hash(),
            request.odb.notices(),
        )?;
        let mailmap = if cfg.use_mailmap {
            Some(Mailmap::load(
                request.repository,
                request.environment,
                request.directory,
                request.odb,
                request.names,
            )?)
        } else {
            None
        };
        let notes = if cfg.show_notes {
            Some(Notes::new(
                request.repository,
                request.environment,
                request.refs,
                request.odb,
                request.directory,
            )?)
        } else {
            None
        };
        let display_notes = match notes.as_ref() {
            Some(notes) => Some(notes::load_display_notes(notes, Some(&cfg.notes))?),
            None => None,
        };
        let output_encoding = pretty::output_encoding(request.config, encoding_explicit.as_deref())?;
        let naming = PatchNaming {
            suffix: suffix.clone(),
            patch_name_max: cfg.fmt_patch_name_max,
            reroll_count: reroll_count.clone(),
        };
        let graph_indent = request.config.flag("log.graphindent")?.unwrap_or(true);
        let log_options = LogTreeOptions {
            format: if use_stdout && cfg.mboxrd { CommitFormat::Mboxrd } else { format },
            verbose_header: true,
            diff: diff.clone(),
            diff_enabled: true,
            always_show_header: true,
            separate_merges,
            show_root_diff: true,
            show_notes: cfg.show_notes,
            output_encoding: output_encoding.clone(),
            subject_prefix: cfg.sprefix.clone(),
            line_termination: diff.line_termination,
            expand_tabs_in_log: 0,
            use_color: false,
            date_mode: DateMode::default(),
            graph,
            graph_indent,
            ..LogTreeOptions::default()
        };
        let mut tree = LogTree::new(
            log_options,
            request.repository,
            request.environment,
            request.directory,
            request.refs,
            request.odb,
            request.names,
            request.config,
            mailmap.as_ref(),
            None,
            None,
            Some(&grep),
            notes.as_ref(),
            display_notes,
            &attributes,
            Some(&index),
            now,
        )?;
        let grep_active = !grep.patterns.is_empty() || !grep.header_patterns.is_empty();
        revision.options_mut().boundary = 1;
        revision.prepare()?;
        let mut commits: Vec<RevCommit> = Vec::new();
        let mut walk: Vec<GraphCommit> = Vec::new();
        let mut origin: Option<Oid> = None;
        let mut boundary_count = 0usize;
        while let Some(commit) = revision.next_commit()? {
            if commit.flags & BOUNDARY == 0
                && grep_active
                && !tree.commit_matches(&commit.oid, None, &output_encoding)?
            {
                continue;
            }
            if graph {
                walk.push(GraphCommit {
                    oid: commit.oid,
                    date: commit.date,
                    author_date: 0,
                    flags: commit.flags,
                    parents: commit.parents.clone(),
                });
            }
            if commit.flags & BOUNDARY != 0 {
                boundary_count += 1;
                if boundary_count == 1 {
                    origin = Some(commit.oid);
                }
                continue;
            }
            if let Some(ids) = &ignore_ids
                && let Some(id) = patch_id_of_commit(request, commit.oid)?
                && ids.contains(&id)
            {
                continue;
            }
            commits.push(commit);
        }
        if commits.is_empty() {
            return Ok(Vec::new());
        }
        let original_total = commits.len();
        let mut cover = match cover_letter {
            Some(value) => value,
            None => match cfg.config_cover_letter {
                CoverSetting::Auto => original_total > 1,
                other => {
                    if (interdiff.is_some() || range_diff.is_some()) && original_total > 1 {
                        other != CoverSetting::Off
                    } else {
                        other == CoverSetting::On
                    }
                }
            },
        };
        let mut cover_format = cover_letter_fmt.or_else(|| cfg.fmt_cover_letter_commit_list.clone());
        if cover_format.is_some() && cover_letter.is_none() {
            cover = true;
        }
        if cover_format.is_none() {
            cover_format = Some(b"shortlog".to_vec());
        }
        if !cfg.keep_subject && cfg.auto_number && (original_total > 1 || cover) {
            cfg.numbered = true;
        }
        let rev_total: i64 = if cfg.numbered {
            original_total as i64 + initial_start_number - 1
        } else {
            0
        };
        if creation_factor.is_some() && range_diff.is_none() {
            return Err(Error::fatal("the option '--creation-factor' requires '--range-diff'"));
        }
        let list_oids: Vec<Oid> = commits.iter().map(|commit| commit.oid).collect();
        let mut idiff_old_tree: Option<Oid> = None;
        let mut idiff_new_tree: Option<Oid> = None;
        let mut idiff_title = Vec::new();
        if let Some(spec) = &interdiff {
            if !cover && original_total != 1 {
                return Err(Error::fatal("--interdiff requires --cover-letter or single patch"));
            }
            let repair = Revision::new(
                request.odb,
                request.repository,
                request.environment,
                request.directory,
                request.refs,
                request.config,
            );
            let Some(oid) = repair.resolve_committish(spec)? else {
                return Err(Error::fatal("bad --interdiff revision"));
            };
            let commit = peel_to_commit(request.odb, oid)?;
            idiff_old_tree = Some(commit_tree_of(request.odb, commit)?);
            idiff_new_tree = Some(commit_tree_of(request.odb, commits[0].oid)?);
            idiff_title = diff_title(
                reroll_count.as_deref(),
                b"Interdiff:",
                "Interdiff against v%d:",
            );
        }
        let mut range_diff_plan: Option<RangeDiffPlan> = None;
        if let Some(spec) = &range_diff {
            if !cover && original_total != 1 {
                return Err(Error::fatal("--range-diff requires --cover-letter or single patch"));
            }
            let rd_request = range_diff::Request {
                repository: request.repository,
                environment: request.environment,
                directory: request.directory,
                refs: request.refs,
                odb: request.odb,
                names: request.names,
                config: request.config,
            };
            let factor = match creation_factor {
                Some(value) if value >= 0 => value,
                _ => 999,
            };
            let head = commits[0].oid;
            let head_text = head.to_string();
            let prev_is_range = range_diff::is_range_diff_range(&rd_request, spec)?;
            let range1 = if prev_is_range {
                spec.clone()
            } else {
                let mut range = head_text.clone().into_bytes();
                range.extend_from_slice(b"..");
                range.extend_from_slice(spec);
                range
            };
            let range2 = if let Some(origin_oid) = origin {
                let mut range = origin_oid.to_string().into_bytes();
                range.extend_from_slice(b"..");
                range.extend_from_slice(head_text.as_bytes());
                range
            } else if prev_is_range {
                return Err(Error::fatal("failed to infer range-diff origin of current series"));
            } else {
                crate::notes::warning(&[
                    b"using '".as_slice(),
                    spec,
                    b"' as range-diff origin of current series",
                ]
                .concat());
                let mut range = spec.clone();
                range.extend_from_slice(b"..");
                range.extend_from_slice(head_text.as_bytes());
                range
            };
            let notes: Vec<NoteArg> = match &range_diff_notes {
                Some(refs) if refs.is_empty() => vec![NoteArg::NoNotes],
                Some(refs) => refs.iter().map(|reference| NoteArg::Ref(reference.clone())).collect(),
                None => range_diff::notes_args_from_display(cfg.show_notes, &cfg.notes),
            };
            let title = diff_title(
                reroll_count.as_deref(),
                b"Range-diff:",
                "Range-diff against v%d:",
            );
            range_diff_plan = Some(RangeDiffPlan {
                range1,
                range2,
                creation_factor: factor,
                notes,
                title,
            });
        }
        let base_commit = get_base_commit(request, &cfg, &list_oids)?;
        let mut bases = BaseInfo {
            base_commit,
            patch_ids: match base_commit {
                Some(base) => prepare_bases(request, base, &list_oids)?,
                None => Vec::new(),
            },
        };

        let mut ref_message_ids: Vec<Vec<u8>> = Vec::new();
        if in_reply_to.is_some() || cfg.thread != ThreadLevel::Unset || cover {
            if let Some(reply) = &in_reply_to {
                ref_message_ids.push(clean_message_id(reply)?);
            }
        }
        let mut message_id: Option<Vec<u8>> = None;

        let output_files_mode = !use_stdout && output_file_spec.is_none();
        let mut outdir: Option<Vec<u8>> = None;
        let mut outdir_offset = 0usize;
        if output_files_mode {
            let chosen = output_directory.or_else(|| cfg.config_output_directory.clone());
            match chosen {
                Some(dir) if is_absolute_path(&dir) => {
                    outdir = Some(dir);
                }
                Some(dir) => {
                    outdir = Some(dir);
                }
                None => {
                    outdir = Some(b"./".to_vec());
                    outdir_offset = 2;
                }
            }
            let dir_bytes = outdir.clone().unwrap_or_default();
            let dir_path = Path::new(OsStr::from_bytes(&dir_bytes));
            if let Some(parent) = dir_path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent).map_err(|_| {
                    let mut text = b"could not create leading directories of '".to_vec();
                    text.extend_from_slice(&dir_bytes);
                    text.push(b'\'');
                    Error::Fatal(text)
                })?;
            }
            match std::fs::create_dir(dir_path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(Error::io("could not create directory", dir_path, &error)),
            }
        }

        if graph {
            let mut interesting: HashSet<Oid> = walk.iter().map(|commit| commit.oid).collect();
            for commit in &walk {
                for parent in &commit.parents {
                    if revision.node_flags(parent) & UNINTERESTING == 0 {
                        interesting.insert(*parent);
                    }
                }
            }
            let mut child_shown = HashSet::new();
            if revision.options().boundary != 0 {
                for commit in &commits {
                    if commit.flags & BOUNDARY != 0 {
                        continue;
                    }
                    for parent in &commit.parents {
                        child_shown.insert(*parent);
                    }
                }
            }
            let graph_options = GraphOptions::from_config(
                request.config,
                false,
                revision.options().left_right,
                revision.options().cherry_mark,
                revision.options().boundary != 0,
                revision.options().first_parent_only,
                0,
                graph_indent,
            );
            let mut graph_state = Graph::new(graph_options, interesting, child_shown);
            for index in 0..walk.len() {
                let lookahead = walk[index + 1..walk.len().min(index + 3)].to_vec();
                graph_state.update(&walk[index], &lookahead);
            }
            tree.graph = Some(graph_state);
        }
        let settings = IdentSettings::from_config(request.config)?;
        let (signoff_ident, signoff_needs_8bit) = if cfg.do_signoff {
            let ident = crate::commit::committer_name(request.environment, &settings)?;
            let needs = pretty::has_non_ascii(&ident);
            (ident, needs)
        } else {
            (Vec::new(), false)
        };
        let comment_line = crate::stripspace::comment_marker(request.config)?;
        let mail_entry = PatchMailOptions {
            extra_headers: if extra_headers.is_empty() {
                None
            } else {
                Some(extra_headers.clone())
            },
            message_id: None,
            ref_message_ids: Vec::new(),
            mime_boundary: mime_boundary.clone(),
            no_inline,
            zero_commit,
            from_ident: from_ident.clone(),
            force_in_body_from: cfg.force_in_body_from,
            preserve_subject: cfg.keep_subject,
            encode_email_headers: cfg.encode_email_headers,
            need_8bit_cte: if signoff_needs_8bit { 1 } else { 0 },
            add_signoff: cfg.do_signoff,
            signoff_ident: signoff_ident.clone(),
            comment_line: comment_line.clone(),
            naming: naming.clone(),
            numbered_files: just_numbers,
            mime_part: None,
        };
        tree.mail = Some(mail_entry);

        let mut printed: Vec<u8> = Vec::new();
        let mut stream: Vec<u8> = Vec::new();

        if cover {
            if cfg.thread != ThreadLevel::Unset {
                message_id = Some(gen_message_id(request, b"cover", now)?);
            }
            let mut cover_file: Option<std::fs::File> = None;
            if output_files_mode {
                let dir = outdir.clone().unwrap_or_default();
                let mut path = dir;
                if path.last() != Some(&b'/') {
                    path.push(b'/');
                }
                if just_numbers {
                    path.extend_from_slice(b"0");
                } else {
                    log_tree::fmt_output_subject(&mut path, b"cover-letter", 0, &naming);
                }
                if !quiet {
                    printed.extend_from_slice(&path[outdir_offset.min(path.len())..]);
                    printed.push(b'\n');
                }
                cover_file = Some(
                    std::fs::File::create(Path::new(OsStr::from_bytes(&path)))
                        .map_err(|_| Error::fatal("failed to create cover-letter file"))?,
                );
            }
            let mut cover_out = Vec::new();
            let from_oid = if zero_commit {
                Oid::null(request.odb.hash())
            } else {
                commits[0].oid
            };
            write_cover_envelope(
                &mut cover_out,
                from_oid,
                message_id.as_deref(),
                &ref_message_ids,
            );
            let mut cover_needs_8bit = 0i32;
            for rev in &commits {
                if let Some(object) = request.odb.read(&rev.oid)?
                    && pretty::has_non_ascii(&object.data)
                {
                    cover_needs_8bit = 1;
                    break;
                }
            }
            let from_line = match &cfg.from {
                Some(value) => value.clone(),
                None => ident::committer_info(
                    request.environment,
                    &settings,
                    IdentFlags::NONE,
                )
                .map_err(ident::report_failure)?,
            };
            let cover_branch = match &branch_name {
                Some(value) => Some(value.clone()),
                None => find_branch_name(request, &pending)?,
            };
            let (cover_subject, cover_body) = prepare_cover_text(
                request,
                &cfg,
                description_file.as_deref(),
                cover_branch.as_deref(),
            )?;
            let cover_rev_total = if cfg.numbered { rev_total.max(0) as usize } else { 0 };
            let cover_context = pretty::PrettyContext {
                format: CommitFormat::Email,
                user_format: b"",
                date_mode: DateMode::default(),
                date_mode_explicit: false,
                abbrev: -1,
                use_color: false,
                expand_tabs_in_log: 0,
                output_encoding: output_encoding.clone(),
                graph_width: 0,
                mailmap: mailmap.as_ref(),
                decorations: None,
                decoration_full: false,
                sources: None,
                grep: None,
                config: request.config,
                repository: request.repository,
                environment: request.environment,
                directory: request.directory,
                odb: request.odb,
                refs: request.refs,
                names: request.names,
                now,
                rev_nr: Some((0, cover_rev_total)),
                subject_prefix: cfg.sprefix.clone(),
            };
            let cover_mail = pretty::MailRenderOptions {
                after_subject: if extra_headers.is_empty() {
                    None
                } else {
                    Some(extra_headers.clone())
                },
                preserve_subject: cfg.keep_subject,
                encode_email_headers: cfg.encode_email_headers,
                from_ident: None,
                force_in_body_from: false,
                need_8bit_cte: cover_needs_8bit,
            };
            pretty::render_cover_letter(
                &cover_context,
                &from_line,
                &cover_subject,
                &cover_body,
                &cover_mail,
                &mut cover_out,
            )?;
            let fmt = cover_format.take().unwrap_or_default();
            if let Some(rest) = fmt.strip_prefix(b"log:") {
                generate_commit_list_cover(
                    request,
                    mailmap.as_ref(),
                    &commits,
                    rest,
                    &cfg.sprefix,
                    &output_encoding,
                    &mut cover_out,
                )?;
            } else if fmt == b"shortlog" {
                let oids: Vec<Oid> = commits.iter().map(|rev| rev.oid).collect();
                shortlog::shortlog_cover(
                    request.repository,
                    request.environment,
                    request.directory,
                    request.refs,
                    request.odb,
                    request.names,
                    request.config,
                    mailmap.as_ref(),
                    &oids,
                    &mut cover_out,
                )?;
            } else if fmt == b"modern" {
                generate_commit_list_cover(
                    request,
                    mailmap.as_ref(),
                    &commits,
                    b"%w(72)[%(count)/%(total)] %s",
                    &cfg.sprefix,
                    &output_encoding,
                    &mut cover_out,
                )?;
            } else if fmt.contains(&b'%') {
                generate_commit_list_cover(
                    request,
                    mailmap.as_ref(),
                    &commits,
                    &fmt,
                    &cfg.sprefix,
                    &output_encoding,
                    &mut cover_out,
                )?;
            } else {
                let mut text = b"'".to_vec();
                text.extend_from_slice(&fmt);
                text.extend_from_slice(b"' is not a valid format string");
                return Err(Error::Fatal(text));
            }
            if let Some(origin_oid) = origin {
                let origin_tree = commit_tree_of(request.odb, origin_oid)?;
                let head_tree = commit_tree_of(request.odb, commits[0].oid)?;
                show_diffstat(
                    request,
                    &attributes,
                    &index,
                    &diff,
                    origin_tree,
                    head_tree,
                    &mut cover_out,
                )?;
            }
            if let (Some(old), Some(new)) = (idiff_old_tree, idiff_new_tree) {
                cover_out.extend_from_slice(&idiff_title);
                cover_out.push(b'\n');
                show_interdiff(
                    request,
                    &attributes,
                    &index,
                    &diff,
                    old,
                    new,
                    0,
                    &mut cover_out,
                )?;
            }
            if let Some(plan) = &range_diff_plan {
                cover_out.extend_from_slice(&plan.title);
                cover_out.push(b'\n');
                cover_out.extend_from_slice(&render_range_diff(request, plan)?);
            }
            bases.print(&mut cover_out);
            print_signature(signature.as_deref(), &mut cover_out);
            if let Some(file) = cover_file.as_mut() {
                file.write_all(&cover_out)
                    .map_err(|error| Error::fatal(format!("failed to write cover-letter: {}", errno_text(&error))))?;
            } else {
                stream.extend_from_slice(&cover_out);
            }
            idiff_old_tree = None;
            idiff_new_tree = None;
            range_diff_plan = None;
        }

        let count = commits.len();
        for step in 0..count {
            let rev = &commits[count - 1 - step];
            let nr = step as i64 + initial_start_number;
            if show_progress && std::io::stderr().is_terminal() {
                let _ = write!(std::io::stderr(), "Generating patches: {}/{}\r", step + 1, count);
            }
            if cfg.thread != ThreadLevel::Unset {
                if let Some(previous) = message_id.take() {
                    let shallow_free = cfg.thread == ThreadLevel::Shallow
                        && !ref_message_ids.is_empty()
                        && (!cover || nr > 1);
                    if !shallow_free {
                        ref_message_ids.push(previous);
                    }
                }
                message_id =
                    Some(gen_message_id(request, rev.oid.to_string().as_bytes(), now)?);
            }
            let mut commit = PrettyCommit::load(request.odb, rev.oid, rev.flags)?;
            commit.parents = rev.parents.clone();
            commit.tree = rev.tree;
            let mut patch_file: Option<std::fs::File> = None;
            if output_files_mode {
                let dir = outdir.clone().unwrap_or_default();
                let mut path = dir;
                if path.last() != Some(&b'/') {
                    path.push(b'/');
                }
                if just_numbers {
                    path.extend_from_slice(nr.to_string().as_bytes());
                } else {
                    log_tree::fmt_output_commit(&mut path, &commit, nr as usize, &naming)?;
                }
                if !quiet {
                    printed.extend_from_slice(&path[outdir_offset.min(path.len())..]);
                    printed.push(b'\n');
                }
                patch_file = Some(
                    std::fs::File::create(Path::new(OsStr::from_bytes(&path)))
                        .map_err(|_| Error::fatal("failed to create output files"))?,
                );
            }
            tree.rev_nr = nr as usize;
            tree.rev_total = rev_total.max(0) as usize;
            if let Some(mail) = tree.mail.as_mut() {
                mail.message_id = message_id.clone();
                mail.ref_message_ids = ref_message_ids.clone();
                mail.mime_part = None;
                mail.naming = naming.clone();
                mail.zero_commit = zero_commit;
                mail.from_ident = from_ident.clone();
                mail.force_in_body_from = cfg.force_in_body_from;
                mail.preserve_subject = cfg.keep_subject;
                mail.encode_email_headers = cfg.encode_email_headers;
                mail.add_signoff = cfg.do_signoff;
                mail.signoff_ident = signoff_ident.clone();
                mail.comment_line = comment_line.clone();
                mail.extra_headers = if extra_headers.is_empty() {
                    None
                } else {
                    Some(extra_headers.clone())
                };
                mail.need_8bit_cte = if signoff_needs_8bit { 1 } else { 0 };
            }
            let mut patch_out = Vec::new();
            let shown = tree.show_commit(&commit, &mut patch_out)?;
            if output_files_mode {
                tree.shown_one = false;
            }
            if shown {
                if let (Some(old), Some(new)) = (idiff_old_tree, idiff_new_tree) {
                    patch_out.push(b'\n');
                    patch_out.extend_from_slice(&idiff_title);
                    patch_out.push(b'\n');
                    show_interdiff(
                        request,
                        &attributes,
                        &index,
                        &diff,
                        old,
                        new,
                        2,
                        &mut patch_out,
                    )?;
                }
                if let Some(plan) = &range_diff_plan {
                    patch_out.push(b'\n');
                    patch_out.extend_from_slice(&plan.title);
                    patch_out.push(b'\n');
                    patch_out.extend_from_slice(&render_range_diff(request, plan)?);
                }
                bases.print(&mut patch_out);
                if let Some(boundary) = &mime_boundary {
                    patch_out.extend_from_slice(b"\n--");
                    patch_out.extend_from_slice(b"------------");
                    patch_out.extend_from_slice(boundary);
                    patch_out.extend_from_slice(b"--\n\n\n");
                } else {
                    print_signature(signature.as_deref(), &mut patch_out);
                }
            }
            if let Some(file) = patch_file.as_mut() {
                file.write_all(&patch_out)
                    .map_err(|error| Error::fatal(format!("failed to write patch: {}", errno_text(&error))))?;
            } else {
                stream.extend_from_slice(&patch_out);
            }
        }
        if show_progress && std::io::stderr().is_terminal() {
            let _ = write!(std::io::stderr(), "\n");
        }
        if let Some(spec) = output_file_spec {
            let path = Path::new(OsStr::from_bytes(&spec));
            std::fs::write(path, &stream)
                .map_err(|error| Error::io("cannot open", path, &error))?;
            return Ok(Vec::new());
        }
        if output_files_mode {
            return Ok(printed);
        }
        Ok(stream)
    }
}

/// Runs `git format-patch` and returns what goes to standard output.
pub fn run<'a>(request: &'a Request<'a>, arguments: &[Vec<u8>]) -> Result<Vec<u8>> {
    let mut state = State::new(request)?;
    state.parse_arguments(arguments)?;
    state.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cover_from_description_accepts_documented_modes() {
        assert_eq!(parse_cover_from_description(None).unwrap(), CoverFromDescription::Message);
        assert_eq!(
            parse_cover_from_description(Some(b"default")).unwrap(),
            CoverFromDescription::Message
        );
        assert_eq!(
            parse_cover_from_description(Some(b"none")).unwrap(),
            CoverFromDescription::None
        );
        assert_eq!(
            parse_cover_from_description(Some(b"subject")).unwrap(),
            CoverFromDescription::Subject
        );
        assert_eq!(parse_cover_from_description(Some(b"auto")).unwrap(), CoverFromDescription::Auto);
        assert!(parse_cover_from_description(Some(b"garbage")).is_err());
    }

    #[test]
    fn message_ids_are_trimmed_to_the_angle_brackets() {
        assert_eq!(clean_message_id(b"<abc@example.com>").unwrap(), b"abc@example.com");
        assert_eq!(clean_message_id(b"  <abc@example.com> \n").unwrap(), b"abc@example.com");
        assert!(clean_message_id(b"  <>  ").is_err());
    }

    #[test]
    fn reroll_titles_use_the_previous_version() {
        assert_eq!(
            diff_title(Some(b"2"), b"Interdiff:", "Interdiff against v%d:"),
            b"Interdiff against v1:".to_vec()
        );
        assert_eq!(
            diff_title(Some(b"2.2"), b"Interdiff:", "Interdiff against v%d:"),
            b"Interdiff:".to_vec()
        );
    }

    #[test]
    fn headers_group_to_and_cc_like_upstream() {
        let mut cfg = FormatConfig::new();
        add_header(&mut cfg, b"Cc: One <one@example.com>\n");
        add_header(&mut cfg, b"cc: Two <two@example.com>");
        add_header(&mut cfg, b"X-Test: yes\n");
        let headers = build_extra_headers(&cfg);
        assert_eq!(
            headers,
            b"X-Test: yes\nCc: One <one@example.com>,\n    Two <two@example.com>\n".to_vec()
        );
    }
}
