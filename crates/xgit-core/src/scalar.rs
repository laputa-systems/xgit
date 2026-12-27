//! `git scalar`: recommended configuration and enlistment bookkeeping for large repositories.
//!
//! Ported from upstream Git `scalar.c` in Git 2.98.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Component, Path, PathBuf};

use crate::config::{self, Change, Config, Pattern, WriteOptions, set_multivar};
use crate::environment::Environment;
use crate::odb::Notices;
use crate::repository::Repository;
use crate::{Error, Result, trace2};

/// One setting Scalar recommends for a repository.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Recommended {
    /// Spelled as Scalar writes it into the file.
    pub key: &'static str,
    pub value: &'static str,
    /// Written again by `scalar reconfigure`, replacing an older value.
    pub overwrite_on_reconfigure: bool,
}

const fn setting(key: &'static str, value: &'static str) -> Recommended {
    Recommended { key, value, overwrite_on_reconfigure: false }
}

/// Upstream `set_recommended_config`: the settings, in the order they are written.
pub const RECOMMENDED: &[Recommended] = &[
    setting("am.keepCR", "true"),
    setting("commitGraph.changedPaths", "true"),
    setting("commitGraph.generationVersion", "1"),
    setting("core.autoCRLF", "false"),
    setting("core.logAllRefUpdates", "true"),
    setting("core.safeCRLF", "false"),
    setting("credential.https://dev.azure.com.useHttpPath", "true"),
    setting("feature.experimental", "false"),
    setting("feature.manyFiles", "false"),
    setting("fetch.showForcedUpdates", "false"),
    setting("fetch.unpackLimit", "1"),
    setting("fetch.writeCommitGraph", "false"),
    setting("gc.auto", "0"),
    setting("gui.GCWarning", "false"),
    Recommended { key: "index.skipHash", value: "true", overwrite_on_reconfigure: true },
    setting("index.threads", "true"),
    setting("index.version", "4"),
    setting("merge.renames", "true"),
    setting("merge.stat", "false"),
    setting("pack.useBitmaps", "false"),
    setting("pack.usePathWalk", "true"),
    setting("receive.autoGC", "false"),
    setting("status.aheadBehind", "false"),
    setting("core.untrackedCache", "true"),
];

/// The setting Scalar adds when the built-in file system monitor can run.
pub const FSMONITOR: Recommended = setting("core.fsmonitor", "true");

/// The one setting that keeps several values.
pub const LOG_EXCLUDE_DECORATION: Recommended = setting("log.excludeDecoration", "refs/prefetch/*");

/// One task of `scalar run`, with the maintenance task it runs as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunTask {
    pub name: &'static str,
    /// `None` for the `config` task, which Scalar itself performs.
    pub maintenance: Option<&'static str>,
}

/// Upstream `cmd_run`'s task table.
pub const RUN_TASKS: &[RunTask] = &[
    RunTask { name: "config", maintenance: None },
    RunTask { name: "commit-graph", maintenance: Some("commit-graph") },
    RunTask { name: "fetch", maintenance: Some("prefetch") },
    RunTask { name: "loose-objects", maintenance: Some("loose-objects") },
    RunTask { name: "pack-files", maintenance: Some("incremental-repack") },
];

/// Upstream `scalar clone`'s derived enlistment name: the last path component of the URL,
/// without trailing slashes or a `.git` suffix.
pub fn enlistment_from_url(url: &[u8]) -> Option<Vec<u8>> {
    let mut end = url.len();
    while end > 0 && url[end - 1] == b'/' {
        end -= 1;
    }
    let mut trimmed = &url[..end];
    if let Some(stripped) = trimmed.strip_suffix(b".git") {
        trimmed = stripped;
    }
    let slash = trimmed.iter().rposition(|&byte| byte == b'/')?;
    Some(trimmed[slash + 1..].to_vec())
}

/// The directory above an enlistment, as upstream `delete_enlistment` computes it from bytes.
pub fn parent_of_enlistment(enlistment: &Path) -> PathBuf {
    let bytes = enlistment.as_os_str().as_bytes();
    let offset = usize::from(bytes.first() == Some(&b'/'));
    let cut = match bytes[offset..].iter().rposition(|&byte| byte == b'/') {
        Some(at) => offset + at,
        None => offset,
    };
    PathBuf::from(OsString::from_vec(bytes[..cut].to_vec()))
}

/// Whether `path` is `root` or below it, compared component by component.
pub fn path_is_inside(path: &Path, root: &Path) -> bool {
    path.starts_with(root)
}

fn clean_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component);
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Upstream `strbuf_realpath_forgiving`: the real path, resolving the part that exists and
/// keeping the rest as written.
pub fn realpath_forgiving(base: &Path, path: &Path) -> PathBuf {
    let joined = if path.is_absolute() { path.to_owned() } else { base.join(path) };
    if let Ok(real) = fs::canonicalize(&joined) {
        return real;
    }
    let mut suffix: Vec<OsString> = Vec::new();
    let mut current = joined.clone();
    loop {
        if let Ok(real) = fs::canonicalize(&current) {
            let mut out = real;
            for part in suffix.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (current.parent(), current.file_name()) {
            (Some(parent), Some(name)) => {
                suffix.push(name.to_os_string());
                current = parent.to_owned();
            }
            _ => return clean_lexical(&joined),
        }
    }
}

/// Upstream `remove_dir_recursively`: removes `path` and everything below it without following
/// symbolic links.
pub fn remove_dir_recursively(path: &Path) -> io::Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if !metadata.is_dir() {
        return fs::remove_file(path);
    }
    for entry in fs::read_dir(path)? {
        remove_dir_recursively(&entry?.path())?;
    }
    fs::remove_dir(path)
}

/// Whether a directory holds a non-bare repository, as upstream `is_nonbare_repository_dir`.
pub fn is_nonbare_repository_dir(path: &Path) -> bool {
    fs::metadata(path.join(".git")).is_ok()
}

fn single_string(config: &Config, key: &str) -> bool {
    let Ok(canonical) = config::canonical_key(key.as_bytes()) else { return false };
    let mut entries = config.entries().iter().filter(|entry| entry.key == canonical);
    let Some(first) = entries.next() else { return false };
    entries.next().is_none() && first.value.is_some()
}

fn write_local(
    environment: &Environment,
    repository: &Repository,
    key: &[u8],
    value: Option<&[u8]>,
    comment: Option<&[u8]>,
    notices: &Notices,
) -> Result<()> {
    let options = WriteOptions::new(environment, &repository.config)?;
    let path = repository.common_dir.join("config");
    let change = Change { key, value, pattern: Pattern::Any, comment, replace_all: false };
    set_multivar(&path, Path::new("config"), &change, options, notices)
}

/// Upstream `repo_config_set_gently` on the repository's configuration file.
pub fn set_config(
    environment: &Environment,
    repository: &Repository,
    key: &[u8],
    value: Option<&[u8]>,
    notices: &Notices,
) -> Result<()> {
    write_local(environment, repository, key, value, None, notices)
}

/// Upstream `set_scalar_config`: marks the value with Scalar's comment.
pub fn set_scalar_config(
    environment: &Environment,
    repository: &Repository,
    key: &[u8],
    value: &[u8],
    notices: &Notices,
) -> Result<()> {
    let comment = config::prepare_comment(b"set by scalar")?;
    write_local(environment, repository, key, Some(value), Some(&comment), notices)
}

fn configure_failure(setting: Recommended, notices: &Notices) -> Error {
    let mut text = b"could not configure ".to_vec();
    text.extend_from_slice(setting.key.as_bytes());
    text.push(b'=');
    text.extend_from_slice(setting.value.as_bytes());
    notices.error(text);
    Error::Status(1)
}

/// Upstream `set_recommended_config`: writes every setting that is missing, and those that a
/// reconfigure replaces, then the one multi-valued setting.
pub fn apply_recommended(
    environment: &Environment,
    repository: &Repository,
    reconfigure: bool,
    with_fsmonitor: bool,
    notices: &Notices,
) -> Result<()> {
    let repository_id = Some(trace2::RepositoryId::of(repository));
    let fsmonitor = with_fsmonitor.then_some(&FSMONITOR);
    for setting in RECOMMENDED.iter().chain(fsmonitor) {
        let exists = single_string(&repository.config, setting.key);
        if (reconfigure && setting.overwrite_on_reconfigure) || !exists {
            trace2::data("scalar", repository_id, setting.key, b"created");
            if set_scalar_config(environment, repository, setting.key.as_bytes(), setting.value.as_bytes(), notices).is_err() {
                return Err(configure_failure(*setting, notices));
            }
        } else {
            trace2::data("scalar", repository_id, setting.key, b"exists");
        }
    }
    if single_string(&repository.config, LOG_EXCLUDE_DECORATION.key) {
        trace2::data("scalar", repository_id, LOG_EXCLUDE_DECORATION.key, b"exists");
    } else {
        trace2::data("scalar", repository_id, LOG_EXCLUDE_DECORATION.key, b"created");
        let key = LOG_EXCLUDE_DECORATION;
        if set_scalar_config(environment, repository, key.key.as_bytes(), key.value.as_bytes(), notices).is_err() {
            return Err(configure_failure(key, notices));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recommended_settings_follow_upstream_order_and_values() {
        let keys: Vec<&str> = RECOMMENDED.iter().map(|setting| setting.key).collect();
        assert_eq!(
            keys,
            [
                "am.keepCR",
                "commitGraph.changedPaths",
                "commitGraph.generationVersion",
                "core.autoCRLF",
                "core.logAllRefUpdates",
                "core.safeCRLF",
                "credential.https://dev.azure.com.useHttpPath",
                "feature.experimental",
                "feature.manyFiles",
                "fetch.showForcedUpdates",
                "fetch.unpackLimit",
                "fetch.writeCommitGraph",
                "gc.auto",
                "gui.GCWarning",
                "index.skipHash",
                "index.threads",
                "index.version",
                "merge.renames",
                "merge.stat",
                "pack.useBitmaps",
                "pack.usePathWalk",
                "receive.autoGC",
                "status.aheadBehind",
                "core.untrackedCache",
            ]
        );
        let overwrite: Vec<&str> = RECOMMENDED
            .iter()
            .filter(|setting| setting.overwrite_on_reconfigure)
            .map(|setting| setting.key)
            .collect();
        assert_eq!(overwrite, ["index.skipHash"]);
        assert_eq!(FSMONITOR, Recommended { key: "core.fsmonitor", value: "true", overwrite_on_reconfigure: false });
        assert_eq!(LOG_EXCLUDE_DECORATION.key, "log.excludeDecoration");
        assert_eq!(LOG_EXCLUDE_DECORATION.value, "refs/prefetch/*");
    }

    #[test]
    fn run_tasks_map_to_maintenance_tasks() {
        let mapped: Vec<(&str, Option<&str>)> =
            RUN_TASKS.iter().map(|task| (task.name, task.maintenance)).collect();
        assert_eq!(
            mapped,
            [
                ("config", None),
                ("commit-graph", Some("commit-graph")),
                ("fetch", Some("prefetch")),
                ("loose-objects", Some("loose-objects")),
                ("pack-files", Some("incremental-repack")),
            ]
        );
    }

    #[test]
    fn enlistment_name_comes_from_the_url_tail() {
        assert_eq!(enlistment_from_url(b"https://example.com/repo.git").as_deref(), Some(&b"repo"[..]));
        assert_eq!(enlistment_from_url(b"file:///tmp/to-clone/").as_deref(), Some(&b"to-clone"[..]));
        assert_eq!(enlistment_from_url(b"/a/b.git/").as_deref(), Some(&b"b"[..]));
        assert_eq!(enlistment_from_url(b"repo"), None);
        assert_eq!(enlistment_from_url(b"/"), None);
        assert_eq!(enlistment_from_url(b".git"), None);
    }

    #[test]
    fn enlistment_parent_stays_inside_the_root() {
        assert_eq!(parent_of_enlistment(Path::new("/a/b")), PathBuf::from("/a"));
        assert_eq!(parent_of_enlistment(Path::new("/a/b/c")), PathBuf::from("/a/b"));
        assert_eq!(parent_of_enlistment(Path::new("/a")), PathBuf::from("/"));
        assert_eq!(parent_of_enlistment(Path::new("a/b")), PathBuf::from("a"));
    }

    #[test]
    fn inside_check_compares_components() {
        assert!(path_is_inside(Path::new("/a/b/c"), Path::new("/a/b")));
        assert!(path_is_inside(Path::new("/a/b"), Path::new("/a/b")));
        assert!(!path_is_inside(Path::new("/a/bc"), Path::new("/a/b")));
        assert!(!path_is_inside(Path::new("/a"), Path::new("/a/b")));
    }

    #[test]
    fn forgiving_realpath_resolves_the_existing_prefix() {
        let root = std::env::temp_dir().join(format!("xgit-scalar-real-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("here")).unwrap();
        assert_eq!(realpath_forgiving(&root, Path::new("here/../there")), {
            let mut expected = fs::canonicalize(&root).unwrap();
            expected.push("there");
            expected
        });
        let mut expected = fs::canonicalize(root.join("here")).unwrap();
        expected.extend(["gone", "deeper"]);
        assert_eq!(realpath_forgiving(&root, Path::new("here/gone/deeper")), expected);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn recursive_remove_leaves_symlink_targets() {
        let root = std::env::temp_dir().join(format!("xgit-scalar-remove-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let target = root.join("target");
        let victim = root.join("victim");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("keep"), b"x").unwrap();
        fs::create_dir_all(victim.join("nested")).unwrap();
        fs::write(victim.join("nested/file"), b"y").unwrap();
        std::os::unix::fs::symlink(&target, victim.join("link")).unwrap();
        remove_dir_recursively(&victim).unwrap();
        assert!(!victim.exists());
        assert!(target.join("keep").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn nonbare_detection_uses_the_git_link() {
        let root = std::env::temp_dir().join(format!("xgit-scalar-nonbare-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("plain")).unwrap();
        assert!(!is_nonbare_repository_dir(&root.join("plain")));
        fs::create_dir_all(root.join("work/.git")).unwrap();
        assert!(is_nonbare_repository_dir(&root.join("work")));
        fs::remove_dir_all(&root).unwrap();
    }
}
