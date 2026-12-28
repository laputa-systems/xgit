//! The files a clone creates outside the worktree: cleanup after failure, alternates,
//! copying or hardlinking the object directory, and opening the new repository.

use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use crate::config::{Config, Scope};
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::permissions::Sharing;
use crate::repository::{Format, Repository, RepositoryView, SetupPaths, Verdict};
use crate::{Error, Result};

fn bytes_path(bytes: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(bytes))
}

/// Upstream `remove_dir_recursively`.
pub fn remove_tree(path: &Path, keep_toplevel: bool) {
    let Ok(metadata) = fs::symlink_metadata(path) else { return };
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        if !keep_toplevel {
            let _ = fs::remove_file(path);
        }
        return;
    }
    let Ok(entries) = fs::read_dir(path) else { return };
    for entry in entries.flatten() {
        remove_tree(&entry.path(), false);
    }
    if !keep_toplevel {
        let _ = fs::remove_dir(path);
    }
}

/// The directories and files a failed clone removes again.
pub struct Junk {
    pub git_dir: Option<(PathBuf, bool)>,
    pub work_tree: Option<(PathBuf, bool)>,
    active: bool,
}

impl Junk {
    pub fn new() -> Self {
        Self { git_dir: None, work_tree: None, active: true }
    }

    pub fn remove(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        if let Some((path, keep)) = self.git_dir.take() {
            remove_tree(&path, keep);
        }
        if let Some((path, keep)) = self.work_tree.take() {
            remove_tree(&path, keep);
        }
    }

    pub fn keep(&mut self) {
        self.active = false;
        self.git_dir = None;
        self.work_tree = None;
    }
}

impl Drop for Junk {
    fn drop(&mut self) {
        self.remove();
    }
}

pub fn mkdir_if_missing(path: &Path) -> Result<()> {
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            match fs::metadata(path) {
                Ok(metadata) if metadata.is_dir() => Ok(()),
                Ok(_) => Err(Error::fatal(message([&path as _, &" exists and is not a directory" as _]))),
                Err(error) => Err(Error::fatal(message([
                    &"failed to stat '" as _,
                    &path as _,
                    &"': " as _,
                    &errno_text(&error) as _,
                ]))),
            }
        }
        Err(error) => Err(Error::fatal(message([
            &"failed to create directory '" as _,
            &path as _,
            &"': " as _,
            &errno_text(&error) as _,
        ]))),
    }
}

/// Upstream `die_upon_dubious_ownership` for a local clone's source repository.
fn check_source_ownership(environment: &Environment, src_repo: &Path) -> Result<()> {
    let pretend_foreign = environment.flag("GIT_TEST_ASSUME_DIFFERENT_OWNER", false)?;
    let metadata = fs::symlink_metadata(src_repo).ok();
    let owned = metadata.as_ref().is_some_and(|metadata| {
        let user = rustix::process::geteuid();
        if user.is_root() && metadata.uid() != 0 {
            environment
                .get("SUDO_UID")
                .and_then(OsStr::to_str)
                .and_then(|uid| uid.parse::<u32>().ok())
                == Some(metadata.uid())
        } else {
            metadata.uid() == user.as_raw()
        }
    });
    if owned && !pretend_foreign {
        return Ok(());
    }
    let target = fs::canonicalize(src_repo).unwrap_or_else(|_| src_repo.to_owned());
    let config = Config::load_protected(environment)?;
    for entry in config.get_all("safe.directory") {
        let allowed = match entry.value.as_deref() {
            None | Some(b"") => false,
            Some(b"*") => true,
            Some(_) => entry
                .path(environment)?
                .is_some_and(|path| fs::canonicalize(path).is_ok_and(|path| path == target)),
        };
        if allowed {
            return Ok(());
        }
    }
    let mut word = Vec::new();
    crate::quote::shell_if_needed(target.as_os_str().as_bytes(), &mut word);
    Err(Error::Fatal(message([
        &"detected dubious ownership in repository at '" as _,
        &target.as_path() as _,
        &"'\nTo add an exception for this directory, call:\n\n\tgit config --global --add safe.directory " as _,
        &word as _,
    ])))
}

/// Upstream `copy_file_with_time`: a new file with the mode `0666` (or `0777` when the
/// source is executable) under the umask, widened by `core.sharedRepository`, with the
/// source's timestamps.
fn copy_file_with_time(dest: &Path, src: &Path, sharing: Sharing) -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    let times = fs::metadata(src)?;
    let mode = if times.mode() & 0o111 != 0 { 0o777 } else { 0o666 };
    let mut input = fs::File::open(src)?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true).mode(mode);
    let mut output = options.open(dest)?;
    std::io::copy(&mut input, &mut output)?;
    drop(output);
    sharing.apply(dest)?;
    let file = fs::OpenOptions::new().write(true).open(dest)?;
    let mut file_times = fs::FileTimes::new();
    if let Ok(accessed) = times.accessed() {
        file_times = file_times.set_accessed(accessed);
    }
    file_times = file_times.set_modified(times.modified()?);
    file.set_times(file_times)?;
    Ok(())
}

fn copy_directory(
    src: &Path,
    dest: &Path,
    root: &Path,
    no_hardlinks: &mut bool,
    option_local: Option<bool>,
    sharing: Sharing,
) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(src)
        .map_err(|error| Error::fatal(message([
            &"failed to start iterator over '" as _,
            &src as _,
            &"': " as _,
            &errno_text(&error) as _,
        ])))?
        .flatten()
        .collect();
    entries.sort_by(|left, right| left.file_name().as_bytes().cmp(right.file_name().as_bytes()));
    for entry in entries {
        let name = entry.file_name();
        let src_path = entry.path();
        let relative: Vec<u8> = src_path
            .strip_prefix(root)
            .map(|path| path.as_os_str().as_bytes().to_vec())
            .unwrap_or_else(|_| name.as_bytes().to_vec());
        let metadata = fs::symlink_metadata(&src_path).map_err(|error| {
            Error::fatal(message([
                &"failed to stat '" as _,
                &src_path.as_path() as _,
                &"': " as _,
                &errno_text(&error) as _,
            ]))
        })?;
        if metadata.file_type().is_symlink() {
            let shown = bytes_path(&relative);
            return Err(Error::fatal(message([
                &"symlink '" as _,
                &shown as _,
                &"' exists, refusing to clone with --local" as _,
            ])));
        }
        let dest_path = dest.join(&name);
        if metadata.is_dir() {
            mkdir_if_missing(&dest_path)?;
            copy_directory(&src_path, &dest_path, root, no_hardlinks, option_local, sharing)?;
            continue;
        }
        if relative.as_slice() == b"info/alternates" {
            continue;
        }
        if let Err(error) = fs::remove_file(&dest_path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(Error::fatal(message([
                &"failed to unlink '" as _,
                &dest_path.as_path() as _,
                &"': " as _,
                &errno_text(&error) as _,
            ])));
        }
        if !*no_hardlinks {
            match fs::hard_link(&src_path, &dest_path) {
                Ok(()) => {
                    let linked = fs::symlink_metadata(&dest_path).map_err(|_| {
                        Error::fatal(message([
                            &"hardlink cannot be checked at '" as _,
                            &dest_path.as_path() as _,
                            &"'" as _,
                        ]))
                    })?;
                    if linked.mode() != metadata.mode()
                        || linked.ino() != metadata.ino()
                        || linked.dev() != metadata.dev()
                        || linked.len() != metadata.len()
                        || linked.uid() != metadata.uid()
                        || linked.gid() != metadata.gid()
                    {
                        return Err(Error::fatal(message([
                            &"hardlink different from source at '" as _,
                            &dest_path.as_path() as _,
                            &"'" as _,
                        ])));
                    }
                    continue;
                }
                Err(error) => {
                    if option_local == Some(true) {
                        return Err(Error::fatal(message([
                            &"failed to create link '" as _,
                            &dest_path.as_path() as _,
                            &"': " as _,
                            &errno_text(&error) as _,
                        ])));
                    }
                    *no_hardlinks = true;
                }
            }
        }
        copy_file_with_time(&dest_path, &src_path, sharing).map_err(|error| {
            Error::fatal(message([
                &"failed to copy file to '" as _,
                &dest_path.as_path() as _,
                &"': " as _,
                &errno_text(&error) as _,
            ]))
        })?;
    }
    Ok(())
}

/// Upstream `copy_or_link_directory`, copying the object directory of a local clone.
pub fn copy_or_link_directory(
    environment: &Environment,
    src_repo: &Path,
    src: &Path,
    dest: &Path,
    no_hardlinks: &mut bool,
    option_local: Option<bool>,
    sharing: Sharing,
) -> Result<()> {
    check_source_ownership(environment, src_repo)?;
    if let Ok(metadata) = fs::symlink_metadata(src)
        && metadata.file_type().is_symlink()
    {
        return Err(Error::fatal(message([
            &"'" as _,
            &src as _,
            &"' is a symlink, refusing to clone with --local" as _,
        ])));
    }
    mkdir_if_missing(dest)?;
    copy_directory(src, dest, src, no_hardlinks, option_local, sharing)?;
    Ok(())
}

/// Upstream `compute_alternate_path`: the directory whose `objects` a reference adds.
pub fn compute_alternate_path(
    environment: &Environment,
    path: &[u8],
) -> std::result::Result<PathBuf, Vec<u8>> {
    let shown = bytes_path(path);
    let mut ref_git = match fs::canonicalize(shown) {
        Ok(path) => path,
        Err(_) => return Err(message([&"path '" as _, &shown as _, &"' does not exist" as _])),
    };
    let mut repo = false;
    if let Some(target) = crate::clone::urls::read_gitfile(environment, &ref_git).map_err(|error| {
        match error {
            Error::Fatal(text) | Error::Unsupported(text) => text,
            Error::Failed { message, .. } => message,
            _ => Vec::new(),
        }
    })? {
        ref_git = target;
        repo = true;
    } else if let Some(target) = crate::clone::urls::read_gitfile(environment, &ref_git.join(".git"))
        .map_err(|error| match error {
            Error::Fatal(text) | Error::Unsupported(text) => text,
            Error::Failed { message, .. } => message,
            _ => Vec::new(),
        })?
    {
        ref_git = target;
        repo = true;
    }
    if !repo && ref_git.join(".git/objects").is_dir() {
        ref_git = ref_git.join(".git");
    } else if !ref_git.join("objects").is_dir() {
        if environment.get("GIT_COMMON_DIR").is_some() || ref_git.join("commondir").exists() {
            return Err(message([
                &"reference repository '" as _,
                &shown as _,
                &"' as a linked checkout is not supported yet." as _,
            ]));
        }
        return Err(message([
            &"reference repository '" as _,
            &shown as _,
            &"' is not a local repository." as _,
        ]));
    }
    if ref_git.join("shallow").exists() {
        return Err(message([&"reference repository '" as _, &shown as _, &"' is shallow" as _]));
    }
    if ref_git.join("info/grafts").exists() {
        return Err(message([&"reference repository '" as _, &shown as _, &"' is grafted" as _]));
    }
    Ok(ref_git)
}

fn read_alternates_file(
    environment: &Environment,
    alternates: &mut Vec<Vec<u8>>,
    src_common: &Path,
) -> Result<()> {
    let path = src_common.join("objects/info/alternates");
    let data = match fs::read(&path) {
        Ok(data) => data,
        Err(error) if errors::is_missing(&error) => return Ok(()),
        Err(error) => {
            return Err(Error::fatal(message([
                &"could not read alternates file '" as _,
                &path.as_path() as _,
                &"': " as _,
                &errno_text(&error) as _,
            ])));
        }
    };
    for raw in data.split(|&byte| byte == b'\n') {
        let line = raw.strip_suffix(b"\r").unwrap_or(raw);
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        if line[0] == b'/' {
            alternates.push(line.to_vec());
            continue;
        }
        let mut joined = src_common.as_os_str().as_bytes().to_vec();
        joined.extend_from_slice(b"/objects/");
        joined.extend_from_slice(line);
        let normalized = crate::config::normalize_path(bytes_path(&joined));
        if normalized.as_os_str().is_empty() {
            let _ = environment;
            let mut text = b"warning: skipping invalid relative alternate: ".to_vec();
            text.extend_from_slice(src_common.as_os_str().as_bytes());
            text.push(b'/');
            text.extend_from_slice(line);
            let _ = writeln!(std::io::stderr().lock(), "{}", String::from_utf8_lossy(&text));
        } else {
            alternates.push(normalized.as_os_str().as_bytes().to_vec());
        }
    }
    Ok(())
}

/// Upstream `collect_alternates` plus the `create_object_database` alternates file.
#[allow(clippy::too_many_arguments)]
pub fn collect_alternates(
    environment: &Environment,
    err: &mut dyn Write,
    required: &[Vec<u8>],
    optional: &[Vec<u8>],
    shared: bool,
    local_source: Option<&Path>,
) -> Result<Vec<Vec<u8>>> {
    let mut alternates = Vec::new();
    for reference in required {
        match compute_alternate_path(environment, reference).map_err(Error::Fatal)? {
            ref_git => {
                let mut entry = ref_git.as_os_str().as_bytes().to_vec();
                entry.extend_from_slice(b"/objects");
                alternates.push(entry);
            }
        }
    }
    for reference in optional {
        match compute_alternate_path(environment, reference) {
            Ok(ref_git) => {
                let mut entry = ref_git.as_os_str().as_bytes().to_vec();
                entry.extend_from_slice(b"/objects");
                alternates.push(entry);
            }
            Err(error) => {
                let mut line = b"info: Could not add alternate for '".to_vec();
                line.extend_from_slice(reference);
                line.extend_from_slice(b"': ");
                line.extend_from_slice(&error);
                line.push(b'\n');
                let _ = err.write_all(&line);
            }
        }
    }
    if let Some(source) = local_source {
        let common = crate::repository::common_dir(environment, source)?;
        if shared {
            let mut entry = common.as_os_str().as_bytes().to_vec();
            entry.extend_from_slice(b"/objects");
            alternates.push(entry);
        } else {
            read_alternates_file(environment, &mut alternates, &common)?;
        }
    }
    let mut unique = Vec::new();
    for entry in alternates {
        if !unique.contains(&entry) {
            unique.push(entry);
        }
    }
    Ok(unique)
}

pub fn write_alternates(repository: &Repository, alternates: &[Vec<u8>]) -> Result<()> {
    if alternates.is_empty() {
        return Ok(());
    }
    let objects = object_directory(repository);
    let info = objects.join("info");
    fs::create_dir_all(&info).map_err(|error| Error::io("failed to create directory", &info, &error))?;
    let path = info.join("alternates");
    let mut data = Vec::new();
    for alternate in alternates {
        data.extend_from_slice(alternate);
        data.push(b'\n');
    }
    fs::write(&path, &data).map_err(|error| Error::io("could not write to", &path, &error))
}

pub fn object_directory(repository: &Repository) -> PathBuf {
    match &repository.format.object_location {
        Some(location) if location.is_absolute() => location.clone(),
        Some(location) => repository.common_dir.join(location),
        None => repository.common_dir.join("objects"),
    }
}

/// Upstream `is_using_default_object_storage_format`.
pub fn is_using_default_object_storage_format(environment: &Environment, git_dir: &Path) -> Result<bool> {
    let common = match crate::repository::common_dir(environment, git_dir) {
        Ok(common) => common,
        Err(_) => return Ok(true),
    };
    let config_path = common.join("config");
    if !config_path.exists() {
        return Ok(true);
    }
    let config = Config::from_file(environment, &config_path, Scope::Local)?;
    match Format::read(&config)? {
        Verdict::Unversioned => Ok(true),
        Verdict::Supported(format) => Ok(format.object_location.is_none()),
        Verdict::Unsupported { .. } | Verdict::Rejected(_) => Ok(false),
    }
}

/// Opens the repository `repo::create` just made, reading its format and configuration.
pub fn open_created_repository(
    environment: &Environment,
    directory: &Path,
    git_dir: PathBuf,
    work_tree: Option<PathBuf>,
) -> Result<Repository> {
    let common_dir = crate::repository::common_dir(environment, &git_dir)?;
    let config_path = common_dir.join("config");
    let local = Config::from_file(environment, &config_path, Scope::Local)?;
    let format = match Format::read(&local)? {
        Verdict::Unversioned => Format::UNVERSIONED,
        Verdict::Supported(format) => format,
        Verdict::Unsupported { reason, .. } => return Err(reason),
        Verdict::Rejected(reason) => return Err(Error::Fatal(reason)),
    };
    let setup = SetupPaths {
        directory: work_tree.clone().unwrap_or_else(|| directory.to_owned()),
        git_dir: git_dir.clone(),
        common_dir: common_dir.clone(),
    };
    let mut repository = Repository {
        git_dir,
        common_dir,
        work_tree,
        worktree_config_is_bogus: false,
        format,
        config: Config::default(),
        setup,
    };
    repository.config = Config::load(environment, Some(RepositoryView::from(&repository)))?;
    Ok(repository)
}

mod errors {
    pub fn is_missing(error: &std::io::Error) -> bool {
        matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory)
    }
}
