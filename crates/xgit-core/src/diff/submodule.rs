//! Submodule diff output, ported from upstream `submodule.c` (`show_submodule_header`,
//! `show_submodule_diff_summary`, `show_submodule_inline_diff`) and `diff.c`.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::attributes::{Attributes, Sources};
use crate::config::{self, Config};
use crate::diff_lib::{self, DiffIndexOptions};
use crate::diffcore;
use crate::environment::Environment;
use crate::index::Index;
use crate::object::{self, ObjectKind};
use crate::odb::{Odb, ReadError};
use crate::oid::Oid;
use crate::refs::Refs;
use crate::repository::{Discovery, Repository};
use crate::revwalk::{
    Revision, Walk, BOUNDARY, PATCHSAME, SYMMETRIC_LEFT, UNINTERESTING,
};
use crate::system::Iconv;
use crate::commit_object::is_utf8_encoding;
use crate::wt_status::{DIRTY_SUBMODULE_MODIFIED, DIRTY_SUBMODULE_UNTRACKED};
use crate::{Error, Result};

use super::patch::{emit_line, S_IFMT, GITLINK};
use super::{
    DiffEnv, FilePair, Options, DIFF_FORMAT_PATCH, SLOT_NEW, SLOT_OLD,
};

struct Submodule {
    repository: Repository,
    refs: Refs,
    odb: Odb,
    environment: Environment,
    directory: PathBuf,
}

struct HeaderInfo {
    left: Option<Oid>,
    right: Option<Oid>,
    merge_bases: Vec<Oid>,
    fast_forward: bool,
    fast_backward: bool,
    equal: bool,
}

fn submodule_env(environment: &Environment) -> Environment {
    let mut env = environment.clone();
    for name in [
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CONFIG",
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
    ] {
        env.remove(name);
    }
    env
}

fn modules_name_in(text: &[u8], path: &[u8]) -> Option<Vec<u8>> {
    let (entries, _) = config::parse_text(text);
    for entry in entries {
        let Some(key) = entry.key.strip_prefix(b"submodule.") else { continue };
        let Some(dot) = key.iter().rposition(|&byte| byte == b'.') else { continue };
        if &key[dot + 1..] == b"path" && entry.value.as_deref() == Some(path) {
            return Some(key[..dot].to_vec());
        }
    }
    None
}

fn modules_name(repository: &Repository, odb: &Odb, environment: &Environment, directory: &Path, path: &[u8]) -> Option<Vec<u8>> {
    let root = repository.work_tree.as_deref().unwrap_or(directory);
    if let Ok(text) = fs::read(root.join(".gitmodules"))
        && let Some(name) = modules_name_in(&text, path)
    {
        return Some(name);
    }
    let index_path = Index::path(repository, environment, directory);
    if let Ok(index) = Index::read(&index_path, repository.format.hash, odb.notices())
        && let Ok(stages) = index.stages(b".gitmodules")
        && let Some(entry) = stages.iter().find(|entry| entry.stage == crate::index::Stage::Merged)
        && let Ok(Some(object)) = odb.read(&entry.oid)
        && object.kind == ObjectKind::Blob
        && let Some(name) = modules_name_in(&object.data, path)
    {
        return Some(name);
    }
    let mut head = None;
    if let crate::refs::Resolution::Found { oid, .. } = Refs::open(repository).ok()?.resolve(b"HEAD").ok()?
        && let Ok(Some(headers)) = odb.commit(&oid)
    {
        head = Some(headers.tree);
    }
    let tree_oid = head?;
    let (root_oid, root_object) = odb.read_peeled(&tree_oid, ObjectKind::Tree).ok()??;
    let _ = root_oid;
    let tree = crate::tree::entries(&root_object.data, repository.format.hash);
    for entry in tree {
        let Ok(entry) = entry else { continue };
        if entry.name == b".gitmodules"
            && entry.mode == crate::tree::Mode::FILE
            && let Ok(Some(object)) = odb.read(&entry.oid)
            && object.kind == ObjectKind::Blob
            && let Some(name) = modules_name_in(&object.data, path)
        {
            return Some(name);
        }
    }
    None
}

fn open_directory(
    repository: Repository,
    environment: Environment,
    directory: PathBuf,
) -> Result<Submodule> {
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &environment, &directory, &refs)?;
    Ok(Submodule { repository, refs, odb, environment, directory })
}

fn open_submodule(
    options: &Options,
    env: &DiffEnv<'_>,
    path: &[u8],
) -> Result<Option<Submodule>> {
    let Some(runtime) = options.runtime() else { return Ok(None) };
    let Some(superproject) = runtime.repository.as_ref() else { return Ok(None) };
    let root = match &superproject.work_tree {
        Some(root) => root.clone(),
        None => env.sources.repository.and_then(|repo| repo.work_tree.clone()).unwrap_or_default(),
    };
    let directory = if root.as_os_str().is_empty() {
        PathBuf::from(OsStr::from_bytes(path))
    } else {
        root.join(OsStr::from_bytes(path))
    };
    let clean = submodule_env(&runtime.environment);
    let dot_git = directory.join(".git");
    if fs::symlink_metadata(&dot_git).is_ok() {
        match crate::submodule::discover_submodule(&clean, &directory)? {
            Discovery::Found(repository) => {
                return open_directory(repository, clean, directory).map(Some);
            }
            Discovery::NotFound(error) => {
                if dot_git.is_dir() {
                    return Err(Error::Fatal(crate::error::message([
                        &"'" as _,
                        &dot_git.as_os_str().as_bytes() as _,
                        &"' not recognized as a git repository" as _,
                    ])));
                }
                let _ = error;
            }
        }
    }
    if root.as_os_str().is_empty() {
        return Ok(None);
    }
    let lookup_directory = if root.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        root.clone()
    };
    let Some(name) = modules_name(
        superproject,
        env.odb,
        &runtime.environment,
        &lookup_directory,
        path,
    ) else {
        return Ok(None);
    };
    let gitdir = superproject
        .common_dir
        .join("modules")
        .join(OsStr::from_bytes(&name));
    if !gitdir.is_dir() {
        return Ok(None);
    }
    let mut inner = clean;
    inner.set("GIT_DIR", gitdir.as_os_str());
    inner.set("GIT_WORK_TREE", gitdir.as_os_str());
    match Repository::discover(&inner, &gitdir)? {
        Discovery::Found(repository) => {
            open_directory(repository, inner, gitdir).map(Some)
        }
        Discovery::NotFound(_) => Ok(None),
    }
}

fn show_header(
    options: &Options,
    env: &DiffEnv<'_>,
    path: &[u8],
    one: &Oid,
    two: &Oid,
    dirty: u8,
    out: &mut Vec<u8>,
) -> Result<(HeaderInfo, Option<Submodule>)> {
    if dirty & DIRTY_SUBMODULE_UNTRACKED != 0 {
        out.extend_from_slice(&options.line_prefix);
        out.extend_from_slice(b"Submodule ");
        out.extend_from_slice(path);
        out.extend_from_slice(b" contains untracked content\n");
    }
    if dirty & DIRTY_SUBMODULE_MODIFIED != 0 {
        out.extend_from_slice(&options.line_prefix);
        out.extend_from_slice(b"Submodule ");
        out.extend_from_slice(path);
        out.extend_from_slice(b" contains modified content\n");
    }
    let null_one = one.is_null();
    let null_two = two.is_null();
    let mut message: Option<&'static [u8]> = if null_one {
        Some(b"(new submodule)")
    } else if null_two {
        Some(b"(submodule deleted)")
    } else {
        None
    };
    let mut info = HeaderInfo {
        left: None,
        right: None,
        merge_bases: Vec::new(),
        fast_forward: false,
        fast_backward: false,
        equal: *one == *two,
    };
    let sub = open_submodule(options, env, path)?;
    let Some(sub) = sub else {
        if message.is_none() {
            message = Some(b"(commits not present)");
        }
        emit_header(options, env, None, path, one, two, &info, message, out)?;
        return Ok((info, None));
    };
    info.left = peel_commit(options, &sub, one)?;
    info.right = peel_commit(options, &sub, two)?;
    if (!null_one && info.left.is_none()) || (!null_two && info.right.is_none()) {
        message = Some(b"(commits not present)");
    }
    let mut corrupt = false;
    if let (Some(left), Some(right)) = (info.left, info.right) {
        let mut walk = Walk::new(&sub.odb, &sub.repository, &sub.environment, &sub.directory);
        match walk.merge_bases(left, right) {
            Ok(bases) => {
                if let Some(&first) = bases.first() {
                    if first == left {
                        info.fast_forward = true;
                    } else if first == right {
                        info.fast_backward = true;
                    }
                }
                info.merge_bases = bases;
            }
            Err(_) => {
                corrupt = true;
                message = Some(b"(corrupt repository)");
            }
        }
    }
    if info.equal && !corrupt {
        return Ok((info, Some(sub)));
    }
    emit_header(options, env, Some(&sub), path, one, two, &info, message, out)?;
    Ok((info, Some(sub)))
}

fn emit_header(
    options: &Options,
    env: &DiffEnv<'_>,
    sub: Option<&Submodule>,
    path: &[u8],
    one: &Oid,
    two: &Oid,
    info: &HeaderInfo,
    message: Option<&'static [u8]>,
    out: &mut Vec<u8>,
) -> Result<()> {
    let odb = match sub {
        Some(sub) => &sub.odb,
        None => env.odb,
    };
    let mut line = b"Submodule ".to_vec();
    line.extend_from_slice(path);
    line.push(b' ');
    line.extend_from_slice(&abbreviate(env.config, odb, one)?);
    if info.fast_forward || info.fast_backward {
        line.extend_from_slice(b"..");
    } else {
        line.extend_from_slice(b"...");
    }
    line.extend_from_slice(&abbreviate(env.config, odb, two)?);
    if let Some(message) = message {
        line.push(b' ');
        line.extend_from_slice(message);
        line.push(b'\n');
    } else {
        if info.fast_backward {
            line.extend_from_slice(b" (rewind)");
        }
        line.extend_from_slice(b":\n");
    }
    emit_line(options, out, b"", b"", &line);
    Ok(())
}

fn core_abbrev_number(config: &Config, hash: crate::oid::HashKind) -> Result<Option<usize>> {
    let hex_len = hash.hex_len();
    let Some(entry) = config.get("core.abbrev") else { return Ok(None) };
    let value = entry.string()?;
    if value.eq_ignore_ascii_case(b"auto") {
        return Ok(None);
    }
    if crate::config::parse_bool(value) == Some(false) {
        return Ok(Some(hex_len));
    }
    let number = entry.integer()?;
    if number < 4 {
        return Err(Error::fatal(format!("abbrev length out of range: {number}")));
    }
    Ok(Some(number as usize))
}

fn abbreviate(config: &Config, odb: &Odb, oid: &Oid) -> Result<Vec<u8>> {
    let least = match core_abbrev_number(config, oid.kind())? {
        Some(least) => least,
        None => odb.default_digits()?,
    };
    let digits = odb.unique_digits(oid, least).map_err(Error::from)?;
    let text = oid.to_string();
    Ok(text.as_bytes()[..digits.min(text.len())].to_vec())
}

fn peel_commit(
    options: &Options,
    sub: &Submodule,
    oid: &Oid,
) -> Result<Option<Oid>> {
    if oid.is_null() {
        return Ok(None);
    }
    match sub.odb.peel_tags(oid) {
        Ok(Some((peeled, object))) if object.kind == ObjectKind::Commit => Ok(Some(peeled)),
        Ok(Some((_, object))) => {
            if let Some(runtime) = options.runtime() {
                let text = crate::error::message([
                    &"object " as _,
                    &oid.to_string() as _,
                    &" is a " as _,
                    &object.kind.name() as _,
                    &", not a commit" as _,
                ]);
                runtime.notices.error(text);
            }
            Ok(None)
        }
        Ok(None) => Ok(None),
        Err(ReadError::Failed(error)) => Err(error.into()),
        Err(ReadError::Corrupt(_)) => Ok(None),
    }
}

fn log_output_encoding(config: &Config) -> Result<Vec<u8>> {
    if let Some(value) = config.string("i18n.logoutputencoding")? {
        return Ok(value.to_vec());
    }
    if let Some(value) = config.string("i18n.commitencoding")? {
        return Ok(value.to_vec());
    }
    Ok(b"UTF-8".to_vec())
}

fn same_encoding(a: &[u8], b: &[u8]) -> bool {
    if is_utf8_encoding(Some(a)) && is_utf8_encoding(Some(b)) {
        return true;
    }
    a.eq_ignore_ascii_case(b)
}

fn reencode(data: &[u8], from: &[u8], to: &[u8]) -> Option<Vec<u8>> {
    let mut converter = Iconv::open(from, to).or_else(|| {
        let official = |name: &[u8]| -> Vec<u8> {
            let mut text = String::from_utf8_lossy(name).to_uppercase();
            if text.starts_with("ISO") && !text.starts_with("ISO-") {
                text.insert(3, '-');
            }
            text.into_bytes()
        };
        Iconv::open(&official(from), &official(to))
    })?;
    converter.convert(data)
}

fn commit_subject(odb: &Odb, oid: &Oid, target: &[u8]) -> Result<Vec<u8>> {
    let object = match odb.read(oid)? {
        Some(object) => object,
        None => return Ok(Vec::new()),
    };
    let end = object.data.windows(2).position(|pair| pair == b"\n\n");
    let (headers, message) = match end {
        Some(at) => (&object.data[..at], &object.data[at + 2..]),
        None => (object.data.as_slice(), b"".as_slice()),
    };
    let mut encoding: Option<&[u8]> = None;
    for line in headers.split(|&byte| byte == b'\n') {
        if let Some(value) = line.strip_prefix(b"encoding ") {
            encoding = Some(value);
        }
    }
    let source = encoding.unwrap_or(b"UTF-8");
    let converted = if same_encoding(source, target) {
        message.to_vec()
    } else {
        reencode(message, source, target).unwrap_or_else(|| message.to_vec())
    };
    Ok(crate::userdiff::subject_of_message(&converted))
}

fn emit_error(options: &Options, out: &mut Vec<u8>, line: &[u8]) {
    emit_line(options, out, b"", b"", line);
}

pub(super) fn is_submodule_pair(options: &Options, pair: &FilePair) -> bool {
    let _ = options;
    let gitlink_side = |mode: u16| mode == 0 || mode & S_IFMT == GITLINK;
    (pair.one.is_valid() || pair.two.is_valid())
        && gitlink_side(pair.one.mode)
        && gitlink_side(pair.two.mode)
}

fn pair_path<'a>(pair: &'a FilePair) -> &'a [u8] {
    if pair.one.is_valid() { &pair.one.path } else { &pair.two.path }
}

pub(super) fn log(
    options: &Options,
    env: &DiffEnv<'_>,
    pair: &FilePair,
    out: &mut Vec<u8>,
) -> Result<()> {
    let path = pair_path(pair);
    let (info, sub) = show_header(
        options,
        env,
        path,
        &pair.one.oid,
        &pair.two.oid,
        pair.two_dirty_submodule,
        out,
    )?;
    let Some(sub) = sub else { return Ok(()) };
    let (Some(left), Some(right)) = (info.left, info.right) else { return Ok(()) };
    if info.equal {
        return Ok(());
    }
    let target = log_output_encoding(env.config)?;
    let mut revision = Revision::new(
        &sub.odb,
        &sub.repository,
        &sub.environment,
        &sub.directory,
        &sub.refs,
        &sub.repository.config,
    );
    revision.options_mut().left_right = true;
    revision.options_mut().first_parent_only = true;
    let range = format!("{left}...{right}");
    revision.add_revision_arg(range.as_bytes(), 0)?;
    if revision.prepare().is_err() {
        emit_error(options, out, b"(revision walker failed)\n");
        return Ok(());
    }
    let reset = options.reset();
    while let Some(commit) = revision.next_commit()? {
        let mark = if commit.flags & BOUNDARY != 0 {
            b'-'
        } else if commit.flags & UNINTERESTING != 0 {
            b'^'
        } else if commit.flags & PATCHSAME != 0 {
            b'='
        } else if commit.flags & SYMMETRIC_LEFT != 0 {
            b'<'
        } else {
            b'>'
        };
        let subject = commit_subject(&sub.odb, &commit.oid, &target)?;
        let mut line = b"  ".to_vec();
        line.push(mark);
        line.push(b' ');
        line.extend_from_slice(&subject);
        line.push(b'\n');
        if commit.flags & SYMMETRIC_LEFT != 0 {
            emit_line(options, out, options.slot(SLOT_OLD), reset, &line);
        } else {
            emit_line(options, out, options.slot(SLOT_NEW), reset, &line);
        }
    }
    Ok(())
}

fn collect_notices(options: &Options, sub: &Submodule) {
    let Some(runtime) = options.runtime() else { return };
    for notice in sub.odb.notices().take() {
        runtime.notices.push(notice);
    }
}

fn run_submodule_diff(
    sub: &Submodule,
    color: bool,
    src_prefix: &[u8],
    dst_prefix: &[u8],
    old_oid: Oid,
    new_oid: Option<Oid>,
) -> Result<Vec<u8>> {
    let hash = sub.odb.hash();
    let mut opts = Options::new();
    opts.output_format = DIFF_FORMAT_PATCH;
    let read = opts.read_config(&sub.repository.config, &sub.environment);
    opts.report_pending(sub.odb.notices());
    read?;
    opts.set_runtime(&sub.environment, &sub.repository, sub.odb.notices())?;
    opts.allow_external = true;
    opts.allow_textconv = true;
    opts.submodule_log = false;
    opts.submodule_diff = true;
    opts.color = color;
    opts.src_prefix = src_prefix.to_vec();
    opts.src_prefix_fixed = true;
    opts.dst_prefix = dst_prefix.to_vec();
    opts.dst_prefix_fixed = true;
    opts.mnemonic_prefix = false;
    opts.abbrev = match core_abbrev_number(&sub.repository.config, hash)? {
        Some(least) => least,
        None => sub.odb.default_digits()?,
    };
    opts.finalize(hash, &sub.repository.config)?;
    opts.recursive = true;
    opts.rotate_to_strict = true;
    let mut attributes = Attributes::load(
        &sub.environment,
        &sub.repository.config,
        sub.repository.work_tree.as_deref(),
        Some(&sub.repository.common_dir),
    )?;
    if sub.repository.work_tree.is_none()
        && !sub.repository.config.flag("core.bare")?.unwrap_or(false)
    {
        attributes.set_direction(crate::attributes::Direction::Index);
    }
    let quote_path = sub
        .repository
        .config
        .flag("core.quotepath")?
        .unwrap_or(true);
    let ellipsis = sub
        .environment
        .get("GIT_PRINT_SHA1_ELLIPSIS")
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"yes"));
    let mut out = Vec::new();
    match new_oid {
        None => {
            let index_path = Index::path(&sub.repository, &sub.environment, &sub.directory);
            let index = Index::read(&index_path, hash, sub.odb.notices())?;
            let env = DiffEnv {
                odb: &sub.odb,
                config: &sub.repository.config,
                attributes: Some(&attributes),
                sources: Sources {
                    repository: Some(&sub.repository),
                    odb: Some(&sub.odb),
                    index: Some(&index),
                },
                quote_path,
                ellipsis,
            };
            let flags = DiffIndexOptions {
                cached: false,
                match_missing: false,
                ita_invisible_in_index: true,
                combine_merges: false,
            };
            let label = old_oid.to_string().into_bytes();
            diff_lib::run_diff_index(
                &sub.repository,
                &sub.environment,
                &sub.odb,
                &index,
                &old_oid,
                &label,
                &flags,
                &mut opts,
                &env,
                &mut out,
            )?;
        }
        Some(new_oid) => {
            let max_depth = sub
                .repository
                .config
                .integer("core.maxtreedepth")?
                .unwrap_or(crate::diff::DEFAULT_MAX_TREE_DEPTH);
            let env = DiffEnv {
                odb: &sub.odb,
                config: &sub.repository.config,
                attributes: Some(&attributes),
                sources: Sources {
                    repository: Some(&sub.repository),
                    odb: Some(&sub.odb),
                    index: None,
                },
                quote_path,
                ellipsis,
            };
            let mut pairs = Vec::new();
            crate::diff::diff_trees(
                &sub.odb,
                &mut pairs,
                Some(old_oid),
                Some(new_oid),
                b"",
                &mut opts,
                max_depth,
            )?;
            diffcore::standard(&mut opts, &mut pairs, &sub.odb)?;
            crate::diff::flush(&mut opts, &pairs, &env, &mut out)?;
        }
    }
    Ok(out)
}

pub(super) fn inline_diff(
    options: &Options,
    env: &DiffEnv<'_>,
    pair: &FilePair,
    out: &mut Vec<u8>,
) -> Result<()> {
    let path = pair_path(pair);
    let (info, sub) = show_header(
        options,
        env,
        path,
        &pair.one.oid,
        &pair.two.oid,
        pair.two_dirty_submodule,
        out,
    )?;
    let Some(sub) = sub else { return Ok(()) };
    if !(info.left.is_some() || pair.one.oid.is_null())
        || !(info.right.is_some() || pair.two.oid.is_null())
    {
        return Ok(());
    }
    let hash = sub.odb.hash();
    let empty_tree = object::hash_object(hash, ObjectKind::Tree, b"")?;
    let old_oid = if info.left.is_some() { pair.one.oid } else { empty_tree };
    let new_oid = if info.right.is_some() { pair.two.oid } else { empty_tree };
    let modified = pair.two_dirty_submodule & DIRTY_SUBMODULE_MODIFIED != 0;
    let (a_prefix, b_prefix) = super::patch::prefixes(options);
    let mut src_prefix = a_prefix;
    src_prefix.extend_from_slice(path);
    src_prefix.push(b'/');
    let mut dst_prefix = b_prefix;
    dst_prefix.extend_from_slice(path);
    dst_prefix.push(b'/');
    let result = run_submodule_diff(
        &sub,
        options.want_color(),
        &src_prefix,
        &dst_prefix,
        old_oid,
        if modified { None } else { Some(new_oid) },
    );
    collect_notices(options, &sub);
    match result {
        Ok(child) => {
            for line in child.split_inclusive(|&byte| byte == b'\n') {
                emit_line(options, out, b"", b"", line);
            }
        }
        Err(Error::Unsupported(what)) => return Err(Error::Unsupported(what)),
        Err(error) => {
            if let Some(runtime) = options.runtime() {
                match error {
                    Error::Fatal(text) => runtime.notices.error(text),
                    Error::Failed { message, .. } => runtime.notices.error(message),
                    _ => {}
                }
            }
            emit_error(options, out, b"(diff failed)\n");
        }
    }
    Ok(())
}
