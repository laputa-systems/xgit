//! Where configuration files are, and the paths that settings name.

use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};

use rustix::fs::Access;
use rustix::io::Errno;

use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::odb::Notices;
use crate::{Error, Result, system};

/// What to do with a file that exists but may not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Denied {
    Skip,
    Die,
}

/// The system configuration path, honoring `GIT_CONFIG_SYSTEM`.
pub fn system_config_path(environment: &Environment) -> PathBuf {
    match environment.get("GIT_CONFIG_SYSTEM") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from("/etc/gitconfig"),
    }
}

/// `GIT_CONFIG_GLOBAL` if set, otherwise `$XDG_CONFIG_HOME/git/config` and
/// `$HOME/.gitconfig`. Order is from lowest to highest precedence, as config reads them.
pub fn global_config_paths(environment: &Environment) -> Vec<PathBuf> {
    if let Some(path) = environment.get("GIT_CONFIG_GLOBAL") {
        return if path.is_empty() {
            Vec::new()
        } else {
            vec![PathBuf::from(path)]
        };
    }
    let xdg = xdg_config_home(environment, b"config");
    let user = environment.get("HOME").map(|home| {
        let mut path = home.as_bytes().to_vec();
        path.extend_from_slice(b"/.gitconfig");
        PathBuf::from(OsString::from_vec(path))
    });
    xdg.into_iter().chain(user).collect()
}

/// `$XDG_CONFIG_HOME/git/<name>`, falling back to `$HOME/.config/git/<name>`.
pub fn xdg_config_home(environment: &Environment, name: &[u8]) -> Option<PathBuf> {
    let mut path = match environment.get("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
        Some(config) => config.as_bytes().to_vec(),
        None => {
            let mut home = environment.get("HOME")?.as_bytes().to_vec();
            home.extend_from_slice(b"/.config");
            home
        }
    };
    path.extend_from_slice(b"/git/");
    path.extend_from_slice(name);
    Some(PathBuf::from(OsString::from_vec(path)))
}

/// Lexical path normalization matching upstream `normalize_path_copy`: duplicate slashes,
/// `.` components and resolvable `..` components disappear, without touching the filesystem.
/// Config files are opened with the paths as given; this is for display.
pub fn normalize_path(path: &Path) -> PathBuf {
    let bytes = path.as_os_str().as_bytes();
    if bytes.is_empty() {
        return PathBuf::new();
    }
    let absolute = bytes[0] == b'/';
    let mut parts: Vec<&[u8]> = Vec::new();
    for part in bytes.split(|&byte| byte == b'/') {
        match part {
            b"" | b"." => {}
            b".." => {
                if parts.last().is_some_and(|last| *last != b"..") {
                    parts.pop();
                } else if !absolute {
                    parts.push(part);
                }
            }
            _ => parts.push(part),
        }
    }
    let mut out = Vec::new();
    if absolute {
        out.push(b'/');
    }
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            out.push(b'/');
        }
        out.extend_from_slice(part);
    }
    PathBuf::from(OsString::from_vec(out))
}

/// The one file that `git config --global` reads and writes, or `None` without a home
/// directory. Upstream `git_global_config`.
pub fn global_config_file(environment: &Environment, notices: &Notices) -> Option<PathBuf> {
    let readable = |path: &Path| match access(path) {
        Ok(()) => true,
        Err(error) => {
            if !is_missing(error) {
                notices.warning(inaccessible(path, &error.into()));
            }
            false
        }
    };
    if let Some(path) = environment.get("GIT_CONFIG_GLOBAL") {
        let path = PathBuf::from(path);
        readable(&path);
        return Some(path);
    }
    let mut path = environment.get("HOME")?.as_bytes().to_vec();
    path.extend_from_slice(b"/.gitconfig");
    let user = PathBuf::from(OsString::from_vec(path));
    if readable(&user) {
        return Some(user);
    }
    Some(xdg_config_home(environment, b"config").filter(|xdg| readable(xdg)).unwrap_or(user))
}

fn access(path: &Path) -> Result<(), Errno> {
    rustix::fs::access(path, Access::READ_OK)
}

fn is_missing(error: Errno) -> bool {
    matches!(error, Errno::NOENT | Errno::NOTDIR)
}

pub(super) fn inaccessible(name: &Path, error: &std::io::Error) -> Vec<u8> {
    message([&"unable to access '" as _, &name as _, &"': " as _, &errno_text(error) as _])
}

/// Upstream `access_or_die`: whether `name`, relative to `directory`, can be read.
pub(super) fn is_readable(directory: &Path, name: &Path, denied: Denied) -> Result<bool> {
    if name.as_os_str().is_empty() {
        return Ok(false);
    }
    match access(&directory.join(name)) {
        Ok(()) => Ok(true),
        Err(error) if is_missing(error) || (error == Errno::ACCESS && denied == Denied::Skip) => Ok(false),
        Err(error) => Err(Error::Fatal(inaccessible(name, &error.into()))),
    }
}

/// Upstream `strbuf_realpath`: free of symlinks; only the last part may be missing.
pub(crate) fn real_path(path: &Path) -> Result<PathBuf> {
    let error = match fs::canonicalize(path) {
        Ok(path) => return Ok(path),
        Err(error) => error,
    };
    if error.kind() == std::io::ErrorKind::NotFound
        && let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(parent) = fs::canonicalize(if parent.as_os_str().is_empty() { Path::new(".") } else { parent })
    {
        return Ok(parent.join(name));
    }
    Err(Error::io("Invalid path", path, &error))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Home {
    AsNamed,
    Resolved,
}

/// Expands a leading `~`, `~user` or `%(prefix)/`. `None` when there is no such directory.
/// Upstream `interpolate_path`.
pub(super) fn interpolate(environment: &Environment, value: &[u8], home: Home) -> Result<Option<Vec<u8>>> {
    if let Some(rest) = value.strip_prefix(b"%(prefix)/") {
        return installation_path(rest).map(Some);
    }
    let Some(rest) = value.strip_prefix(b"~") else { return Ok(Some(value.to_vec())) };
    let (user, rest) = rest.split_at(rest.iter().position(|&byte| byte == b'/').unwrap_or(rest.len()));
    let directory = if user.is_empty() {
        match (environment.get("HOME"), home) {
            (None, _) => None,
            (Some(path), Home::AsNamed) => Some(path.as_bytes().to_vec()),
            (Some(path), Home::Resolved) => Some(real_path(Path::new(path))?.into_os_string().into_vec()),
        }
    } else {
        system::home_directory(user)
    };
    Ok(directory.map(|mut path| {
        path.extend_from_slice(rest);
        path
    }))
}

/// `rest` in the directory xgit is installed in: helpers live beside the binary in a
/// relocatable prefix, as `bin/git` and `libexec/git-core`.
pub(crate) fn installation_path(rest: &[u8]) -> Result<Vec<u8>> {
    if rest.starts_with(b"/") {
        return Ok(rest.to_vec());
    }
    let binary = std::env::current_exe().and_then(fs::canonicalize);
    let binary = binary.map_err(|e| Error::fatal(format!("cannot locate git: {}", errno_text(&e))))?;
    let directory = binary.parent().unwrap_or(Path::new("/"));
    let prefix = ["libexec/git-core", "bin"].iter().find(|suffix| directory.ends_with(suffix)).map_or(directory, |suffix| {
        directory.ancestors().nth(Path::new(suffix).components().count()).unwrap_or(directory)
    });
    let mut path = prefix.as_os_str().as_bytes().to_vec();
    path.push(b'/');
    path.extend_from_slice(rest);
    Ok(path)
}

/// The path a setting names. `None` when it is marked `:(optional)` and does not exist.
/// Upstream `git_config_pathname`.
pub(super) fn setting_path(environment: &Environment, value: &[u8]) -> Result<Option<PathBuf>> {
    let optional = value.strip_prefix(b":(optional)");
    let value = optional.unwrap_or(value);
    let path = interpolate(environment, value, Home::AsNamed)?.ok_or_else(|| {
        Error::Fatal(message([&"failed to expand user dir in: '" as _, &value as _, &"'" as _]))
    })?;
    let path = PathBuf::from(OsString::from_vec(path));
    if optional.is_some() && is_missing_file(&path)? {
        return Ok(None);
    }
    Ok(Some(path))
}

fn is_missing_file(path: &Path) -> Result<bool> {
    match rustix::fs::stat(path) {
        Ok(_) => Ok(false),
        Err(Errno::NOENT) => Ok(true),
        Err(error) => Err(Error::Fatal(message([
            &"could not stat " as _,
            &path as _,
            &": " as _,
            &errno_text(&error.into()) as _,
        ]))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_paths_are_returned_as_given() {
        let mut environment = Environment::default();
        environment.set("GIT_CONFIG_SYSTEM", "/etc/../mygitconfig");
        assert_eq!(system_config_path(&environment), PathBuf::from("/etc/../mygitconfig"));
        environment.set("GIT_CONFIG_GLOBAL", "/home/user/../gitconfig");
        assert_eq!(global_config_paths(&environment), vec![PathBuf::from("/home/user/../gitconfig")]);
    }

    #[test]
    fn home_directories_expand_for_any_account() {
        let mut environment = Environment::default();
        let expand = |environment: &Environment, value: &[u8]| {
            interpolate(environment, value, Home::AsNamed).unwrap().map(|path| String::from_utf8(path).unwrap())
        };
        assert_eq!(expand(&environment, b"~/x"), None);
        environment.set("HOME", "/somewhere/else");
        assert_eq!(expand(&environment, b"~/x").as_deref(), Some("/somewhere/else/x"));
        assert_eq!(expand(&environment, b"~").as_deref(), Some("/somewhere/else"));
        assert_eq!(expand(&environment, b"a~").as_deref(), Some("a~"));
        let account = system::account().unwrap().name;
        let home = String::from_utf8(system::home_directory(&account).unwrap()).unwrap();
        assert_eq!(expand(&environment, &[b"~", &account[..], b"/x"].concat()), Some(format!("{home}/x")));
        assert_eq!(
            setting_path(&environment, b"~no-such-account-xgit/x"),
            Err(Error::fatal("failed to expand user dir in: '~no-such-account-xgit/x'")),
        );
    }

    #[test]
    fn only_a_missing_optional_path_is_left_out() {
        let environment = Environment::default();
        assert_eq!(setting_path(&environment, b":(optional)/no/such/file"), Ok(None));
        assert_eq!(setting_path(&environment, b":(optional)/"), Ok(Some("/".into())));
        assert_eq!(setting_path(&environment, b"/no/such/file"), Ok(Some("/no/such/file".into())));
        assert!(setting_path(&environment, b":(optional)/dev/null/x").is_err());
    }
}
