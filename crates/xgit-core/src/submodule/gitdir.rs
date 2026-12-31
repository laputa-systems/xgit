//! Submodule git directories: plain `modules/<name>` paths and the
//! `extensions.submodulePathConfig` encoded layout.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::environment::Environment;
use crate::error::message;
use crate::object::hash_object;
use crate::object::ObjectKind;
use crate::path::relative_path;
use crate::repository::Repository;
use crate::{Error, Result};

use super::{is_git_directory_path, set_config, set_config_file};

/// Upstream `check_submodule_name`: a non-empty name with no `..` path component.
pub fn check_name(name: &[u8]) -> bool {
    if name.is_empty() {
        return false;
    }
    let mut at_component = true;
    for at in 0..name.len() {
        if at_component && name[at..].starts_with(b"..") {
            let after = name.get(at + 2).copied();
            if after.is_none() || after == Some(b'/') || after == Some(b'\\') {
                return false;
            }
        }
        at_component = name[at] == b'/' || name[at] == b'\\';
    }
    true
}

pub fn submodule_path_config_enabled(repository: &Repository) -> bool {
    repository.format.submodule_path_config
}

fn read_gitdir_from(path: &Path, name: &[u8]) -> Option<Vec<u8>> {
    let data = fs::read(path).ok()?;
    let (entries, _) = crate::config::parse_text(&data);
    let key = super::config_key(name, b"gitdir");
    entries.into_iter().rev().find(|entry| entry.key == key).and_then(|entry| entry.value)
}

/// The `submodule.<name>.gitdir` setting as the configuration files hold it now, which may
/// differ from the snapshot the repository was opened with after this process wrote it.
fn fresh_gitdir_value(repository: &Repository, name: &[u8]) -> Option<Vec<u8>> {
    read_gitdir_from(&repository.git_dir.join("config.worktree"), name)
        .or_else(|| read_gitdir_from(&repository.common_dir.join("config"), name))
}

/// Resolves a configured `submodule.<name>.gitdir` path against the worktree root.
pub fn resolve_gitdir_value(repository: &Repository, value: &[u8]) -> PathBuf {
    let path = PathBuf::from(OsStr::from_bytes(value));
    if path.is_absolute() {
        return path;
    }
    if let Some(work_tree) = repository.work_tree.as_deref() {
        return canonical_simplified_join(work_tree, &path);
    }
    canonical_simplified_join(&repository.git_dir, &path)
}

fn canonical_simplified_join(base: &Path, path: &Path) -> PathBuf {
    let joined = base.join(path);
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn absolute_gitdir(repository: &Repository, name: &[u8]) -> Result<PathBuf> {
    if !submodule_path_config_enabled(repository) {
        return Ok(repository.git_dir.join("modules").join(OsStr::from_bytes(name)));
    }
    let Some(value) = fresh_gitdir_value(repository, name) else {
        let name_text = String::from_utf8_lossy(name);
        let text = format!(
            "the 'submodule.{name_text}.gitdir' config does not exist for module '{name_text}'. \
             Please ensure it is set, for example by running something like: \
             'git config submodule.{name_text}.gitdir .git/modules/{name_text}'. For details \
             see the extensions.submodulePathConfig documentation."
        );
        return Err(Error::Fatal(text.into_bytes()));
    };
    Ok(resolve_gitdir_value(repository, &value))
}

/// Upstream `submodule_name_to_gitdir`: the path of the submodule's git directory.
pub fn submodule_name_to_gitdir(repository: &Repository, name: &[u8]) -> Result<PathBuf> {
    let path = absolute_gitdir(repository, name)?;
    let _ = validate_git_dir(repository, &path, name)?;
    Ok(path)
}

/// Same as [`submodule_name_to_gitdir`], as a string for `git submodule--helper gitdir`.
pub fn gitdir_for_name(repository: &Repository, name: &[u8]) -> Result<PathBuf> {
    submodule_name_to_gitdir(repository, name)
}

fn local_gitdir_entries(repository: &Repository) -> Vec<(Vec<u8>, Vec<u8>)> {
    let Ok(data) = fs::read(repository.common_dir.join("config")) else { return Vec::new() };
    let (entries, _) = crate::config::parse_text(&data);
    let mut found = Vec::new();
    for entry in entries {
        let Some(rest) = entry.key.strip_prefix(b"submodule.") else { continue };
        let Some(dot) = rest.iter().rposition(|&byte| byte == b'.') else { continue };
        if &rest[dot + 1..] != b"gitdir" {
            continue;
        }
        if let Some(value) = entry.value {
            found.push((rest[..dot].to_vec(), value));
        }
    }
    found
}

fn conflicts_with_existing(
    repository: &Repository,
    candidate: &Path,
    name: &[u8],
) -> bool {
    let candidate = normalize_abs(candidate);
    for (other, value) in local_gitdir_entries(repository) {
        if other == name {
            continue;
        }
        if normalize_abs(&resolve_gitdir_value(repository, &value)) == candidate {
            return true;
        }
    }
    false
}

fn normalize_abs(path: &Path) -> PathBuf {
    match fs::canonicalize(path) {
        Ok(path) => path,
        Err(_) => canonical_simplified_join(path, Path::new("")),
    }
}

fn last_modules_segment(path: &Path) -> Option<Vec<u8>> {
    let bytes = path.as_os_str().as_bytes();
    let marker = b"/modules/";
    let mut search = 0usize;
    let mut last: Option<usize> = None;
    while let Some(at) = find_bytes(&bytes[search..], marker) {
        let start = search + at + marker.len();
        last = Some(start);
        search = start;
    }
    last.map(|start| bytes[start..].to_vec())
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|window| window == needle)
}

fn casefolding_conflict(
    candidate: &Path,
    name: &[u8],
    suffixes_match: bool,
) -> bool {
    if !suffixes_match && !is_git_directory_path(candidate) {
        return false;
    }
    let Some(parent) = candidate.parent() else { return false };
    if !parent.is_dir() {
        return false;
    }
    let name_text = String::from_utf8_lossy(name).to_ascii_lowercase();
    let Ok(entries) = fs::read_dir(parent) else { return false };
    for entry in entries.flatten() {
        let entry_name = entry.file_name();
        let entry_bytes = entry_name.as_bytes();
        if entry_bytes == name {
            continue;
        }
        if (suffixes_match || is_git_directory_path(candidate))
            && String::from_utf8_lossy(entry_bytes).to_ascii_lowercase() == name_text
        {
            return true;
        }
    }
    false
}

fn ignore_case(repository: &Repository) -> bool {
    repository.config.flag("core.ignorecase").ok().flatten().unwrap_or(false)
}

/// Upstream `validate_submodule_encoded_git_dir`.
fn validate_encoded_git_dir(repository: &Repository, gitdir: &Path, name: &[u8]) -> Result<()> {
    let Some(last) = last_modules_segment(gitdir) else {
        return Err(Error::Failed {
            message: b"invalid submodule git dir".to_vec(),
            status: 128,
        });
    };
    if last.contains(&b'/') {
        return Err(Error::Failed {
            message: b"invalid submodule git dir".to_vec(),
            status: 128,
        });
    }
    if is_git_directory_path(gitdir) && conflicts_with_existing(repository, gitdir, name) {
        return Err(Error::Failed {
            message: b"invalid submodule git dir".to_vec(),
            status: 128,
        });
    }
    if ignore_case(repository) {
        let suffixes_match = last == name;
        if casefolding_conflict(gitdir, name, suffixes_match) {
            return Err(Error::Failed {
                message: b"invalid submodule git dir".to_vec(),
                status: 128,
            });
        }
    }
    Ok(())
}

/// Upstream `validate_submodule_legacy_git_dir`.
fn validate_legacy_git_dir(repository: &Repository, gitdir: &Path, name: &[u8]) -> Result<()> {
    let bytes = gitdir.as_os_str().as_bytes();
    if !bytes.ends_with(name) {
        return Ok(());
    }
    if bytes.len() <= name.len() || bytes[bytes.len() - name.len() - 1] != b'/' {
        return Ok(());
    }
    let suffix_start = bytes.len() - name.len();
    for at in suffix_start..bytes.len() {
        if bytes[at] != b'/' {
            continue;
        }
        let prefix_bytes = &bytes[..at];
        let prefix = Path::new(OsStr::from_bytes(prefix_bytes));
        let prefix = if prefix.is_absolute() {
            prefix.to_path_buf()
        } else {
            repository.work_tree.as_deref().map_or_else(|| prefix.to_path_buf(), |wt| wt.join(prefix))
        };
        if is_git_directory_path(&prefix) {
            let full = String::from_utf8_lossy(gitdir.as_os_str().as_bytes()).into_owned();
            let inside = String::from_utf8_lossy(prefix_bytes).into_owned();
            return Err(Error::Failed {
                message: format!("submodule git dir '{full}' is inside git dir '{inside}'").into_bytes(),
                status: 1,
            });
        }
    }
    Ok(())
}

fn validate_git_dir(repository: &Repository, gitdir: &Path, name: &[u8]) -> Result<()> {
    if submodule_path_config_enabled(repository) {
        validate_encoded_git_dir(repository, gitdir, name)
    } else {
        validate_legacy_git_dir(repository, gitdir, name)
    }
}

fn is_rfc3986_unreserved(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~')
}

fn is_casefolding_rfc3986_unreserved(byte: u8) -> bool {
    matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~')
}

fn percent_encode(input: &[u8], allowed: fn(u8) -> bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    for &byte in input {
        if allowed(byte) {
            out.push(byte);
        } else {
            out.extend_from_slice(format!("%{byte:02x}").as_bytes());
        }
    }
    out
}

fn relative_gitdir_value(repository: &Repository, path: &Path) -> Vec<u8> {
    if let Some(work_tree) = repository.work_tree.as_deref() {
        let candidates = [
            (work_tree.to_path_buf(), path.to_path_buf()),
            (
                fs::canonicalize(work_tree).unwrap_or_else(|_| work_tree.to_path_buf()),
                fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()),
            ),
        ];
        for (base, target) in candidates {
            if let Ok(stripped) = target.strip_prefix(&base) {
                return stripped.as_os_str().as_bytes().to_vec();
            }
            let base_bytes = base.as_os_str().as_bytes();
            let target_bytes = target.as_os_str().as_bytes();
            if target_bytes.starts_with(base_bytes)
                && target_bytes.get(base_bytes.len()) == Some(&b'/')
            {
                return target_bytes[base_bytes.len() + 1..].to_vec();
            }
        }
        let work_bytes = work_tree.as_os_str().as_bytes();
        let mut prefix = work_bytes.to_vec();
        if !prefix.ends_with(b"/") {
            prefix.push(b'/');
        }
        if path.is_absolute() && work_tree.is_absolute() {
            return relative_path(path.as_os_str().as_bytes(), &prefix);
        }
    }
    path.as_os_str().as_bytes().to_vec()
}

fn set_gitdir_if_absent(
    repository: &Repository,
    environment: &Environment,
    gitdir: &Path,
    name: &[u8],
) -> Result<()> {
    validate_git_dir(repository, gitdir, name).map_err(|_| {
        Error::Failed {
            message: b"invalid submodule git dir".to_vec(),
            status: 1,
        }
    })?;
    let key = super::config_key(name, b"gitdir");
    let config = Config::load(environment, Some(repository.into()))?;
    if config.entries().iter().rev().any(|entry| entry.key == key && entry.value.is_some()) {
        return Ok(());
    }
    let value = relative_gitdir_value(repository, gitdir);
    set_config(repository, environment, &key, &value)
}

/// Upstream `create_default_gitdir_config`: chooses and stores `submodule.<name>.gitdir`.
pub fn create_default_gitdir_config(
    repository: &Repository,
    environment: &Environment,
    name: &[u8],
) -> Result<()> {
    let modules = repository.git_dir.join("modules");
    let plain = modules.join(OsStr::from_bytes(name));
    if set_gitdir_if_absent(repository, environment, &plain, name).is_ok() {
        return Ok(());
    }
    let encoded = modules.join(OsStr::from_bytes(&percent_encode(name, is_rfc3986_unreserved)));
    if set_gitdir_if_absent(repository, environment, &encoded, name).is_ok() {
        return Ok(());
    }
    let casefolded = modules.join(OsStr::from_bytes(&percent_encode(
        name,
        is_casefolding_rfc3986_unreserved,
    )));
    if set_gitdir_if_absent(repository, environment, &casefolded, name).is_ok() {
        return Ok(());
    }
    let encoded_name = percent_encode(name, is_rfc3986_unreserved);
    let casefolded_name = percent_encode(name, is_casefolding_rfc3986_unreserved);
    for digit in b'0'..=b'9' {
        for base in [&encoded_name, &casefolded_name] {
            let mut component = base.clone();
            component.push(digit);
            let candidate = modules.join(OsStr::from_bytes(&component));
            if set_gitdir_if_absent(repository, environment, &candidate, name).is_ok() {
                return Ok(());
            }
        }
    }
    let oid = hash_object(repository.format.hash, ObjectKind::Blob, name)?;
    let hex = oid.to_string();
    let candidate = modules.join(&hex);
    if set_gitdir_if_absent(repository, environment, &candidate, name).is_ok() {
        return Ok(());
    }
    let name_text = String::from_utf8_lossy(name).into_owned();
    Err(Error::Fatal(
        format!(
            "failed to set a valid default config for 'submodule.{name_text}.gitdir'. \
             Please ensure it is set, for example by running something like: \
             'git config submodule.{name_text}.gitdir .git/modules/{name_text}'"
        )
        .into_bytes(),
    ))
}

/// Upstream `migrate-gitdir-configs`: records `submodule.*.gitdir` for legacy module dirs
/// and enables `extensions.submodulePathConfig`.
pub fn migrate_gitdir_configs(repository: &Repository, environment: &Environment) -> Result<()> {
    let module_dir = repository.git_dir.join("modules");
    let entries = fs::read_dir(&module_dir).map_err(|error| {
        Error::Fatal(message([
            &"could not open '" as _,
            &module_dir.as_path() as _,
            &"'" as _,
            &format!(": {}", crate::error::errno_text(&error)) as _,
        ]))
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| Error::io("could not read", &module_dir, &error))?;
        let name = entry.file_name();
        if name == OsStr::new(".") || name == OsStr::new("..") {
            continue;
        }
        let path = module_dir.join(&name);
        if !is_git_directory_path(&path) {
            continue;
        }
        let name_bytes = name.as_bytes();
        let key = super::config_key(name_bytes, b"gitdir");
        let config = Config::load(environment, Some(repository.into()))?;
        if config.entries().iter().any(|entry| entry.key == key && entry.value.is_some()) {
            continue;
        }
        create_default_gitdir_config(repository, environment, name_bytes)?;
    }
    let config = Config::load(environment, Some(repository.into()))?;
    let version = config.integer("core.repositoryformatversion")?.unwrap_or(0);
    if version == 0 {
        set_config(repository, environment, b"core.repositoryformatversion", b"1").map_err(|_| {
            Error::Fatal(
                b"could not set core.repositoryformatversion to 1.\n\
                  Please set it for migration to work, for example:\n\
                  git config core.repositoryformatversion 1"
                    .to_vec(),
            )
        })?;
    }
    set_config(repository, environment, b"extensions.submodulepathconfig", b"true").map_err(|_| {
        Error::Fatal(
            b"could not enable submodulePathConfig extension. It is required\n\
              for migration to work. Please enable it in the root repo:\n\
              git config extensions.submodulePathConfig true"
                .to_vec(),
        )
    })?;
    Ok(())
}

/// Upstream `connect_work_tree_and_git_dir`: writes the submodule's `.git` file and its
/// `core.worktree` setting.
pub fn connect_work_tree_and_git_dir(
    repository: &Repository,
    environment: &Environment,
    work_tree_path: &Path,
    git_dir: &Path,
    recurse_into_nested: bool,
) -> Result<()> {
    if let Some(parent) = work_tree_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::create_dir_all(work_tree_path);
    let git_dir = fs::canonicalize(git_dir).unwrap_or_else(|_| git_dir.to_path_buf());
    let work_tree_abs = fs::canonicalize(work_tree_path).unwrap_or_else(|_| work_tree_path.to_path_buf());
    let gitfile = work_tree_abs.join(".git");
    if let Some(parent) = gitfile.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut content = b"gitdir: ".to_vec();
    let work_bytes = work_tree_abs.as_os_str().as_bytes();
    let mut prefix = work_bytes.to_vec();
    if !prefix.ends_with(b"/") {
        prefix.push(b'/');
    }
    let rel = relative_path(git_dir.as_os_str().as_bytes(), &prefix);
    content.extend_from_slice(&rel);
    content.push(b'\n');
    fs::write(&gitfile, content).map_err(|error| Error::io("could not write", &gitfile, &error))?;
    let config_path = git_dir.join("config");
    let mut prefix = git_dir.as_os_str().as_bytes().to_vec();
    if !prefix.ends_with(b"/") {
        prefix.push(b'/');
    }
    let rel_work = relative_path(work_tree_abs.as_os_str().as_bytes(), &prefix);
    let config = Config::load(environment, Some(repository.into()))?;
    set_config_file(&config_path, &config, environment, b"core.worktree", &rel_work)?;
    if recurse_into_nested {
        let _ = fs::read_dir(work_tree_abs.join("modules"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_reject_dotdot_components() {
        assert!(check_name(b"sub"));
        assert!(check_name(b"sub/dir"));
        assert!(check_name(b"a..b"));
        assert!(!check_name(b""));
        assert!(!check_name(b".."));
        assert!(!check_name(b"../sub"));
        assert!(!check_name(b"a/../b"));
        assert!(!check_name(b"a\\..\\b"));
    }

    #[test]
    fn percent_encoding_uses_the_two_sets() {
        assert_eq!(percent_encode(b"New Sub", is_rfc3986_unreserved), b"New%20Sub");
        assert_eq!(percent_encode(b"nested/sub", is_rfc3986_unreserved), b"nested%2fsub");
        assert_eq!(percent_encode(b"FoldinG", is_casefolding_rfc3986_unreserved), b"%46oldin%47");
    }
}
