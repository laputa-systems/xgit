//! Converting a repository's ref storage between `files` and `reftable`. Upstream
//! `repo_migrate_ref_storage_format` in `refs.c`.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{ErrorKind, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};

use crate::config::{Change, Config, NOTHING_SET, Pattern, Scope, WriteOptions, set_multivar};
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::odb::Notices;
use crate::oid::{HashKind, Oid};
use crate::permissions::Sharing;
use crate::reflog::ReflogEntry;
use crate::refs::{Refs, Target};
use crate::reftable::{
    LogRecord, LogUpdate, LogValue, Record as _, RefRecord, RefValue, Stack, WriteOptions as TableOptions,
};
use crate::repository::{Format, RefFormat, Repository, needs_version_1};
use crate::{Error, Result};

/// What a migration changes and whether it writes anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    pub format: RefFormat,
    pub dry_run: bool,
    pub skip_reflog: bool,
}

/// Everything the old store holds, read before anything is changed.
struct Snapshot {
    refs: BTreeMap<Vec<u8>, Target>,
    reflogs: Vec<(Vec<u8>, Vec<ReflogEntry>)>,
}

/// Moves the repository to `options.format` and returns the kept temporary directory on a
/// dry run. Upstream `repo_migrate_ref_storage_format`.
pub fn migrate(repository: &Repository, environment: &Environment, options: Options) -> Result<Option<PathBuf>> {
    if repository.format.refs == options.format {
        return Err(Error::failed("current and new ref storage format are equal"));
    }
    if has_worktrees(repository)? {
        return Err(Error::failed("migrating repositories with worktrees is not supported yet"));
    }
    let (git_dir, common_dir) = repository.ref_directories()?;
    let snapshot = read_snapshot(repository, &git_dir, &common_dir, options.skip_reflog)?;
    let temporary = create_migration_directory(&git_dir)?;
    if let Err(error) = write_new_store(repository, &temporary, options.format, &snapshot) {
        let _ = fs::remove_dir_all(&temporary);
        return Err(error);
    }
    if options.dry_run {
        return Ok(Some(temporary));
    }
    let result = apply_migration(repository, environment, &temporary, &git_dir, options.format);
    if let Err(error) = result {
        return Err(Error::failed(message([
            &"unable to finish migrating refs, migrated refs can be found at '" as _,
            &temporary.as_path() as _,
            &"': " as _,
            &error_text(&error) as _,
        ])));
    }
    Ok(None)
}

fn apply_migration(
    repository: &Repository,
    environment: &Environment,
    temporary: &Path,
    git_dir: &Path,
    format: RefFormat,
) -> Result<()> {
    remove_old_store(repository, git_dir)?;
    move_files(temporary, git_dir)?;
    update_config(repository, environment, format)
}

fn error_text(error: &Error) -> Vec<u8> {
    match error {
        Error::Fatal(text) | Error::Unsupported(text) => text.clone(),
        Error::Failed { message, .. } => message.clone(),
        Error::Usage { text, .. } => text.clone(),
        Error::Status(status) => format!("status {status}").into_bytes(),
        Error::ClosedOutput => b"closed output".to_vec(),
    }
}

fn reftable_error(failure: crate::reftable::Failure) -> Error {
    Error::failed(format!("reftable: {failure}"))
}

fn has_worktrees(repository: &Repository) -> Result<bool> {
    let directory = repository.common_dir.join("worktrees");
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => return Ok(false),
        Err(error) => return Err(Error::io("unable to read", &directory, &error)),
    };
    for entry in entries {
        let entry = entry.map_err(|error| Error::io("unable to read", &directory, &error))?;
        let name = entry.file_name();
        if name.as_bytes().first() != Some(&b'.') {
            return Ok(true);
        }
    }
    Ok(false)
}

fn create_migration_directory(git_dir: &Path) -> Result<PathBuf> {
    let mut last = std::io::Error::from(ErrorKind::AlreadyExists);
    for _ in 0..100 {
        let mut bytes = git_dir.as_os_str().as_bytes().to_vec();
        bytes.extend_from_slice(b"/ref_migration.");
        bytes.extend_from_slice(crate::tempfile::random_suffix().as_bytes());
        let path = PathBuf::from(OsString::from_vec(bytes));
        match fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => last = error,
            Err(error) => {
                return Err(Error::failed(format!("cannot create migration directory: {}", errno_text(&error))));
            }
        }
    }
    Err(Error::failed(format!("cannot create migration directory: {}", errno_text(&last))))
}

fn read_snapshot(
    repository: &Repository,
    git_dir: &Path,
    common_dir: &Path,
    skip_reflog: bool,
) -> Result<Snapshot> {
    let hash = repository.format.hash;
    let refs = Refs::open(repository)?;
    let mut targets: BTreeMap<Vec<u8>, Target> = BTreeMap::new();
    match repository.format.refs {
        RefFormat::Reftable => {
            let stack = Stack::open(&common_dir.join("reftable"), hash).map_err(reftable_error)?;
            let mut iter = stack.merged().refs_from(b"").map_err(reftable_error)?;
            while let Some(record) = iter.read_next().map_err(reftable_error)? {
                let target = match record.value {
                    RefValue::Deletion => continue,
                    RefValue::Oid(oid) => Target::Oid(oid),
                    RefValue::Peeled { value, .. } => Target::Oid(value),
                    RefValue::Symbolic(target) => Target::Symbolic(target),
                };
                targets.insert(record.name, target);
            }
        }
        RefFormat::Files => {
            let mut names: Vec<Vec<u8>> = Vec::new();
            for entry in refs.list_all(b"refs/")? {
                match entry {
                    Ok(reference) => names.push(reference.name),
                    Err(unresolved) => names.push(unresolved.name),
                }
            }
            let entries = match fs::read_dir(git_dir) {
                Ok(entries) => Some(entries),
                Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => None,
                Err(error) => return Err(Error::io("unable to read", git_dir, &error)),
            };
            if let Some(entries) = entries {
                for entry in entries {
                    let entry = entry.map_err(|error| Error::io("unable to read", git_dir, &error))?;
                    let file_name = entry.file_name();
                    let name = file_name.as_bytes();
                    if name.first() == Some(&b'.') || name.ends_with(b".lock") {
                        continue;
                    }
                    if !crate::reflog::write::is_root_ref(name) || !entry.path().is_file() {
                        continue;
                    }
                    names.push(name.to_vec());
                }
            }
            names.sort();
            names.dedup();
            for name in names {
                match refs.read(&name)? {
                    Some(target) => {
                        targets.insert(name, target);
                    }
                    None => {
                        let path = git_dir.join(OsStr::from_bytes(&name));
                        if let Ok(text) = fs::read(&path)
                            && let Some(target) = parse_loose(&text, hash)
                        {
                            targets.insert(name, target);
                        }
                    }
                }
            }
        }
    }
    let mut reflogs = Vec::new();
    if !skip_reflog {
        for name in refs.reflog_names()? {
            if let Some(log) = refs.reflog(&name)?
                && !log.entries.is_empty()
            {
                reflogs.push((name, log.entries));
            }
        }
    }
    drop(refs);
    Ok(Snapshot { refs: targets, reflogs })
}

fn parse_loose(text: &[u8], hash: HashKind) -> Option<Target> {
    let text = crate::ctype::trim_end(text);
    if let Some(rest) = text.strip_prefix(b"ref:") {
        return Some(Target::Symbolic(crate::ctype::trim_start(rest).to_vec()));
    }
    let (hex, rest) = text.split_at(text.len().min(hash.hex_len()));
    match Oid::from_hex(hash, hex) {
        Some(oid) if rest.first().is_none_or(|&byte| crate::ctype::is_space(byte)) => Some(Target::Oid(oid)),
        _ => Some(Target::Broken),
    }
}

fn write_new_store(
    repository: &Repository,
    root: &Path,
    format: RefFormat,
    snapshot: &Snapshot,
) -> Result<()> {
    let sharing = Sharing::from_config(&repository.config)?;
    let notices = Notices::default();
    let target = Repository {
        git_dir: root.to_owned(),
        common_dir: root.to_owned(),
        work_tree: repository.work_tree.clone(),
        worktree_config_is_bogus: false,
        format: Format { refs: format, ref_location: None, ..repository.format.clone() },
        config: repository.config.clone(),
        setup: repository.setup.clone(),
    };
    if format == RefFormat::Reftable && repository.format.ref_location.is_some() {
        fs::create_dir_all(root.join("reftable"))
            .map_err(|error| Error::io("unable to create directory", &root.join("reftable"), &error))?;
    } else {
        crate::refs::create_storage(&target, &notices)?;
    }
    match format {
        RefFormat::Reftable => write_reftable(repository, root, snapshot),
        RefFormat::Files => write_files(root, snapshot, sharing),
    }
}

fn write_reftable(repository: &Repository, root: &Path, snapshot: &Snapshot) -> Result<()> {
    let hash = repository.format.hash;
    let mut stack = Stack::open(&root.join("reftable"), hash).map_err(reftable_error)?;
    let ts = stack.next_update_index().map_err(reftable_error)?;
    let refs: Vec<RefRecord> = snapshot
        .refs
        .iter()
        .map(|(name, target)| RefRecord {
            name: name.clone(),
            update_index: ts,
            value: match target {
                Target::Oid(oid) => RefValue::Oid(*oid),
                Target::Symbolic(target) => RefValue::Symbolic(target.clone()),
                Target::Broken => RefValue::Oid(Oid::null(hash)),
            },
        })
        .collect();
    let mut logs = Vec::new();
    let mut index = 0_u64;
    for (name, entries) in &snapshot.reflogs {
        for entry in entries {
            let split = crate::ident::split_ident_line(&entry.committer).ok_or_else(|| {
                Error::failed(message([&"malformed committer identity '" as _, &entry.committer as _, &"'" as _]))
            })?;
            let time = u64::try_from(entry.time)
                .map_err(|_| Error::failed("reflog entry has a negative timestamp"))?;
            let offset = zone_to_offset(entry.zone)?;
            logs.push(LogRecord {
                name: name.clone(),
                update_index: ts + index,
                value: LogValue::Update(LogUpdate {
                    old: entry.old,
                    new: entry.new,
                    name: split.name.to_vec(),
                    email: split.mail.to_vec(),
                    time,
                    offset,
                    message: entry.message.clone(),
                }),
            });
            index += 1;
        }
    }
    logs.sort_by_cached_key(LogRecord::key);
    let max_index = index.saturating_sub(1);
    let options = TableOptions {
        auto_compact: false,
        sharing: Sharing::from_config(&repository.config)?,
        ..TableOptions::default()
    };
    let mut addition = stack.begin(options).map_err(reftable_error)?;
    addition
        .add(|writer| {
            writer.set_limits(ts, ts + max_index)?;
            for record in &refs {
                writer.add_ref(record)?;
            }
            for record in &logs {
                writer.add_log(record)?;
            }
            Ok(())
        })
        .map_err(reftable_error)?;
    stack.commit(addition).map_err(reftable_error)
}

fn zone_to_offset(zone: i32) -> Result<i16> {
    let sign = if zone < 0 { -1_i32 } else { 1_i32 };
    let magnitude = zone.unsigned_abs();
    let minutes = (magnitude / 100) * 60 + magnitude % 100;
    let offset = sign * i32::try_from(minutes).unwrap_or(i32::MAX);
    i16::try_from(offset).map_err(|_| Error::failed("reflog entry has an invalid time zone"))
}

fn write_files(root: &Path, snapshot: &Snapshot, _sharing: Sharing) -> Result<()> {
    let mut packed = Vec::new();
    for (name, target) in &snapshot.refs {
        let is_root = crate::reflog::write::is_root_ref(name);
        match target {
            Target::Symbolic(target) => write_loose(root, name, b"ref: ", target)?,
            Target::Oid(oid) if is_root => {
                let text = oid.to_string().into_bytes();
                write_loose(root, name, b"", &text)?;
            }
            Target::Oid(oid) => packed.push((name.clone(), *oid)),
            Target::Broken => {
                let mut text = b"cannot migrate broken reference '".to_vec();
                text.extend_from_slice(name);
                text.push(b'\'');
                return Err(Error::failed(text));
            }
        }
    }
    packed.sort_by(|a, b| a.0.cmp(&b.0));
    let mut packed_refs = b"# pack-refs with: peeled fully-peeled sorted \n".to_vec();
    for (name, oid) in packed {
        packed_refs.extend_from_slice(oid.to_string().as_bytes());
        packed_refs.push(b' ');
        packed_refs.extend_from_slice(&name);
        packed_refs.push(b'\n');
    }
    write_file(&root.join("packed-refs"), &packed_refs)?;
    for (name, entries) in &snapshot.reflogs {
        let mut text = Vec::new();
        for entry in entries {
            entry.write_to(&mut text);
        }
        let path = root.join("logs").join(OsStr::from_bytes(name));
        create_parents(&path)?;
        write_file(&path, &text)?;
    }
    Ok(())
}

fn write_loose(root: &Path, name: &[u8], prefix: &[u8], value: &[u8]) -> Result<()> {
    let path = root.join(OsStr::from_bytes(name));
    create_parents(&path)?;
    let mut text = prefix.to_vec();
    text.extend_from_slice(value);
    text.push(b'\n');
    write_file(&path, &text)
}

fn create_parents(path: &Path) -> Result<()> {
    let Some(parent) = path.parent() else { return Ok(()) };
    fs::create_dir_all(parent).map_err(|error| Error::io("unable to create directory", parent, &error))
}

fn write_file(path: &Path, text: &[u8]) -> Result<()> {
    let mut file = fs::File::create(path).map_err(|error| Error::io("unable to write", path, &error))?;
    file.write_all(text).map_err(|error| Error::io("unable to write", path, &error))
}

fn remove_old_store(repository: &Repository, git_dir: &Path) -> Result<()> {
    match repository.format.refs {
        RefFormat::Files => {
            for directory in ["refs", "logs"] {
                let path = git_dir.join(directory);
                match fs::remove_dir_all(&path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(Error::failed(message([
                            &format!("could not delete {directory}: ") as _,
                            &errno_text(&error) as _,
                        ])));
                    }
                }
            }
            let entries = match fs::read_dir(git_dir) {
                Ok(entries) => entries,
                Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                    return remove_packed_refs(git_dir);
                }
                Err(error) => return Err(Error::io("unable to read", git_dir, &error)),
            };
            let mut roots = Vec::new();
            for entry in entries {
                let entry = entry.map_err(|error| Error::io("unable to read", git_dir, &error))?;
                let name = entry.file_name();
                let bytes = name.as_bytes();
                if bytes.first() == Some(&b'.') || bytes.ends_with(b".lock") || !crate::reflog::write::is_root_ref(bytes) {
                    continue;
                }
                let metadata = fs::symlink_metadata(entry.path())
                    .map_err(|error| Error::io("unable to stat", &entry.path(), &error))?;
                if metadata.is_file() || metadata.file_type().is_symlink() {
                    roots.push(name);
                }
            }
            for name in roots {
                let path = git_dir.join(&name);
                fs::remove_file(&path).map_err(|error| {
                    Error::failed(message([&"could not delete " as _, &name.as_bytes() as _, &": " as _, &errno_text(&error) as _]))
                })?;
            }
            remove_packed_refs(git_dir)
        }
        RefFormat::Reftable => {
            let directory = git_dir.join("reftable");
            match fs::remove_dir_all(&directory) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(Error::failed(message([
                        &"could not delete reftables: " as _,
                        &errno_text(&error) as _,
                    ])));
                }
            }
            let head = git_dir.join("HEAD");
            match fs::remove_file(&head) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(Error::failed(message([
                        &"could not delete stub HEAD: " as _,
                        &errno_text(&error) as _,
                    ])));
                }
            }
            let heads = git_dir.join("refs/heads");
            match fs::remove_file(&heads) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(Error::failed(message([
                        &"could not delete stub heads: " as _,
                        &errno_text(&error) as _,
                    ])));
                }
            }
            let refs = git_dir.join("refs");
            match fs::remove_dir(&refs) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(Error::failed(message([
                        &"could not delete refs directory: " as _,
                        &errno_text(&error) as _,
                    ])));
                }
            }
            Ok(())
        }
    }
}

fn remove_packed_refs(git_dir: &Path) -> Result<()> {
    let path = git_dir.join("packed-refs");
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(Error::failed(message([
            &"could not delete packed-refs: " as _,
            &errno_text(&error) as _,
        ]))),
    }
}

fn move_files(from: &Path, to: &Path) -> Result<()> {
    let entries = fs::read_dir(from).map_err(|error| {
        Error::failed(message([
            &"could not open source directory '" as _,
            &from as _,
            &"': " as _,
            &errno_text(&error) as _,
        ]))
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            Error::failed(message([
                &"could not read entry from directory '" as _,
                &from as _,
                &"': " as _,
                &errno_text(&error) as _,
            ]))
        })?;
        let name = entry.file_name();
        let source = entry.path();
        let destination = to.join(&name);
        fs::rename(&source, &destination).map_err(|error| {
            Error::failed(message([
                &"could not link file '" as _,
                &source.as_path() as _,
                &"' to '" as _,
                &destination.as_path() as _,
                &"': " as _,
                &errno_text(&error) as _,
            ]))
        })?;
    }
    let _ = fs::remove_dir(from);
    Ok(())
}

fn update_config(repository: &Repository, environment: &Environment, target: RefFormat) -> Result<()> {
    let options = WriteOptions::new(environment, &repository.config)?;
    let path = repository.common_dir.join("config");
    let notices = Notices::default();
    let set = |key: &str, value: Option<&[u8]>| -> Result<()> {
        let change = Change {
            key: key.as_bytes(),
            value,
            pattern: Pattern::Any,
            comment: None,
            replace_all: true,
        };
        match set_multivar(&path, &path, &change, options, &notices) {
            Ok(()) => Ok(()),
            Err(Error::Status(status)) if status == NOTHING_SET => Ok(()),
            Err(error) => Err(error),
        }
    };
    let hash = repository.format.hash;
    if hash != HashKind::Sha1 {
        set("extensions.objectformat", Some(hash.name().as_bytes()))?;
    } else {
        set("extensions.objectformat", None)?;
    }
    if let Some(location) = &repository.format.ref_location {
        let mut value = target.name().as_bytes().to_vec();
        value.extend_from_slice(b"://");
        value.extend_from_slice(location.as_os_str().as_bytes());
        set("extensions.refstorage", Some(&value))?;
    } else if target != RefFormat::Files {
        set("extensions.refstorage", Some(target.name().as_bytes()))?;
    } else {
        set("extensions.refstorage", None)?;
    }
    if let Some(location) = &repository.format.object_location {
        let value = message([&"files://" as _, &location.as_path() as _]);
        set("extensions.objectstorage", Some(&value))?;
    } else {
        set("extensions.objectstorage", None)?;
    }
    let mut version = if hash != HashKind::Sha1
        || target != RefFormat::Files
        || repository.format.ref_location.is_some()
        || repository.format.object_location.is_some()
    {
        "1"
    } else {
        "0"
    };
    if repository.config.flag("init.defaultsubmodulepathconfig")?.unwrap_or(false) {
        version = "1";
        set("extensions.submodulepathconfig", Some(b"true"))?;
    }
    let file = Config::from_file(environment, &path, Scope::Local)?;
    if needs_version_1(&file)? {
        version = "1";
    }
    set("core.repositoryformatversion", Some(version.as_bytes()))
}
