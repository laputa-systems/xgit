//! Collecting ignored paths for status in the traditional and matching modes.

use std::fs;
use std::os::unix::ffi::OsStrExt as _;

use crate::attributes::{Attributes, Sources};
use crate::convert::Precompose;
use crate::dir::Dir;
use crate::error::{errno_text, message};
use crate::ignore::Dtype;
use crate::index::Index;
use crate::pathspec::{AttrLookup, Match, Pathspec};
use crate::tree::Mode;
use crate::Result;

use super::{ShowIgnored, ShowUntracked, Status};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Treatment {
    None,
    Recurse,
    Excluded,
    Untracked,
}

struct Walker<'a, 'b> {
    status: &'a Status<'b>,
    index: &'a Index,
    dir: Dir<'a>,
    attributes: Attributes,
    show_other: bool,
    hide_empty: bool,
    matching: bool,
    pathspec: Pathspec,
    ignored: Vec<Vec<u8>>,
    work_tree: std::path::PathBuf,
    git_dir: std::path::PathBuf,
    precompose: Precompose,
}

pub fn collect(status: &Status<'_>, index: &Index) -> Result<Vec<Vec<u8>>> {
    let Some(work_tree) = status.repository.work_tree.clone() else { return Ok(Vec::new()) };
    let mut dir = Dir::new(status.environment, status.repository, index, Some(status.odb), status.odb.notices())?;
    dir.setup_standard_excludes()?;
    let attributes = Attributes::load(
        status.environment,
        &status.repository.config,
        status.repository.work_tree.as_deref(),
        Some(status.repository.common_dir.as_path()),
    )?;
    let show_other = status.show_untracked_files != ShowUntracked::All;
    let mut walker = Walker {
        status,
        index,
        dir,
        attributes,
        show_other,
        hide_empty: show_other,
        matching: status.show_ignored_mode == ShowIgnored::Matching,
        pathspec: status.pathspec.clone(),
        ignored: Vec::new(),
        work_tree,
        git_dir: status.repository.git_dir.clone(),
        precompose: Precompose::from_config(&status.repository.config)?,
    };
    // The common prefix speeds up the walk without changing its result.
    let prefix = walker.pathspec.common_prefix().map(<[u8]>::to_vec);
    let prefix = prefix.unwrap_or_default();
    let mut path = prefix;
    if path.last() == Some(&b'/') {
        path.pop();
    }
    if walker.has_symlink_leading(&path) {
        return Ok(Vec::new());
    }
    walker.read_directory(&path)?;
    walker.ignored.sort();
    Ok(walker.ignored)
}

impl Walker<'_, '_> {
    fn attr_lookup(&self) -> AttrLookup<'_> {
        AttrLookup {
            attributes: &self.attributes,
            sources: Sources {
                repository: Some(self.status.repository),
                odb: Some(self.status.odb),
                index: Some(self.index),
            },
        }
    }

    fn has_symlink_leading(&self, path: &[u8]) -> bool {
        for (at, _) in path.iter().enumerate().filter(|&(at, &byte)| at > 0 && byte == b'/') {
            match fs::symlink_metadata(self.work_tree.join(std::ffi::OsStr::from_bytes(&path[..at]))) {
                Ok(meta) if meta.is_dir() => {}
                Ok(meta) => return meta.is_symlink(),
                Err(_) => return false,
            }
        }
        false
    }

    fn index_file_exists(&self, path: &[u8]) -> Option<&crate::index::Entry> {
        let ignore_case = self.status.repository.config.flag("core.ignorecase").ok().flatten().unwrap_or(false);
        self.index.entries().iter().find(|entry| {
            if ignore_case { entry.path.eq_ignore_ascii_case(path) } else { entry.path == path }
        })
    }

    fn index_dir_exists(&self, path: &[u8]) -> bool {
        self.index.entries().iter().any(|entry| {
            entry.path.len() > path.len()
                && entry.path.get(path.len()) == Some(&b'/')
                && entry.path[..path.len()].eq_ignore_ascii_case(path)
        })
    }

    fn add_result(&mut self, path: &[u8], state: Treatment) {
        if state != Treatment::Excluded {
            return;
        }
        if self.index_file_exists(path.strip_suffix(b"/").unwrap_or(path)).is_some() {
            return;
        }
        self.ignored.push(path.to_vec());
    }

    fn read_directory(&mut self, base: &[u8]) -> Result<Treatment> {
        let mut dir_state = Treatment::None;
        let fs_path = if base.is_empty() {
            self.work_tree.clone()
        } else {
            self.work_tree.join(std::ffi::OsStr::from_bytes(base))
        };
        let base_path = base.to_vec();
        let baselen = if base_path.is_empty() || base_path.ends_with(b"/") {
            base_path.len()
        } else {
            base_path.len() + 1
        };
        let listing = match fs::read_dir(&fs_path) {
            Ok(listing) => listing,
            Err(error) => {
                let shown = if base.is_empty() { b".".to_vec() } else { base.to_vec() };
                let reason = errno_text(&error);
                self.status.odb.notices().warning(message([
                    &"could not open directory '" as _,
                    &shown as _,
                    &format!("': {reason}") as _,
                ]));
                return Ok(dir_state);
            }
        };
        let mut entries = Vec::new();
        for entry in listing {
            let Ok(entry) = entry else { continue };
            let name = self.precompose.bytes(entry.file_name().as_bytes());
            if name == b"." || name == b".." || name == b".git" {
                continue;
            }
            let raw_dtype = match entry.file_type() {
                Ok(kind) if kind.is_dir() => Dtype::Dir,
                Ok(kind) if kind.is_file() => Dtype::File,
                Ok(kind) if kind.is_symlink() => Dtype::Symlink,
                _ => Dtype::Unknown,
            };
            entries.push((name, raw_dtype));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, raw_dtype) in entries {
            let mut path = base_path.clone();
            if !path.is_empty() && !path.ends_with(b"/") {
                path.push(b'/');
            }
            path.extend_from_slice(&name);
            if !self.pathspec.items.is_empty() {
                if raw_dtype == Dtype::Dir {
                    let mut with_slash = path.clone();
                    with_slash.push(b'/');
                    if !self
                        .pathspec
                        .match_leading_pathspec_with_attrs(
                            &with_slash,
                            0,
                            None,
                            false,
                            Some(self.attr_lookup()),
                        )?
                        .is_matched()
                    {
                        continue;
                    }
                } else if !self
                    .pathspec
                    .match_pathspec_with_attrs(
                        &path,
                        0,
                        None,
                        false,
                        Some(self.attr_lookup()),
                    )?
                    .is_matched()
                {
                    continue;
                }
            }
            let has_path_in_index = self.index_file_exists(&path).is_some();
            if raw_dtype != Dtype::Dir && has_path_in_index {
                continue;
            }
            let excluded = self.dir.is_excluded(&path, raw_dtype)?;
            let (mut state, result_path) = match raw_dtype {
                Dtype::Dir => {
                    let mut dirname = path.clone();
                    dirname.push(b'/');
                    (self.treat_directory(&dirname, excluded)?, dirname)
                }
                Dtype::File | Dtype::Symlink => {
                    if excluded {
                        (Treatment::Excluded, path)
                    } else {
                        (Treatment::Untracked, path)
                    }
                }
                Dtype::Unknown => (Treatment::None, path),
            };
            if state > dir_state {
                dir_state = state;
            }
            if state == Treatment::Recurse {
                let sub = self.read_directory(&result_path)?;
                if sub > dir_state {
                    dir_state = sub;
                }
                if !self.pathspec.items.is_empty()
                    && !self
                        .pathspec
                        .match_pathspec_with_attrs(
                            &result_path,
                            0,
                            None,
                            false,
                            Some(self.attr_lookup()),
                        )?
                        .is_matched()
                {
                    state = Treatment::None;
                }
            }
            self.add_result(&result_path, state);
        }
        let _ = baselen;
        Ok(dir_state)
    }

    fn treat_directory(&mut self, dirname: &[u8], excluded: bool) -> Result<Treatment> {
        let path = dirname.strip_suffix(b"/").unwrap_or(dirname);
        if self.index_dir_exists(path) {
            return Ok(Treatment::Recurse);
        }
        if let Some(entry) = self.index_file_exists(path)
            && entry.mode == Mode::GITLINK
        {
            return Ok(Treatment::None);
        }
        let matches_how = if self.pathspec.items.is_empty() {
            Match::NONE
        } else {
            self.pathspec.match_leading_pathspec_with_attrs(
                dirname,
                0,
                None,
                false,
                Some(self.attr_lookup()),
            )?
        };
        if self.pathspec.items.is_empty() {
        } else if !excluded && !matches_how.is_matched() {
            return Ok(Treatment::None);
        }
        if self.is_nested_repo(&self.work_tree.join(std::ffi::OsStr::from_bytes(dirname.strip_suffix(b"/").unwrap_or(dirname)))) {
            if self.pathspec.items.is_empty() || matches_how.is_matched() {
                if matches_how == Match::RECURSIVELY_LEADING_PATHSPEC {
                    return Ok(Treatment::None);
                }
                return Ok(if excluded { Treatment::Excluded } else { Treatment::Untracked });
            }
            return Ok(Treatment::None);
        }
        if !self.show_other {
            if excluded && self.matching {
                if !self.hide_empty {
                    return Ok(Treatment::Excluded);
                }
                let sub = self.read_directory(dirname)?;
                return Ok(if sub == Treatment::Excluded { Treatment::Excluded } else { Treatment::None });
            }
            return Ok(Treatment::Recurse);
        }
        if matches_how == Match::RECURSIVELY_LEADING_PATHSPEC {
            return Ok(Treatment::Recurse);
        }
        if excluded {
            if !self.hide_empty {
                return Ok(Treatment::Excluded);
            }
            if self.matching {
                return Ok(Treatment::Excluded);
            }
        }
        let old_ignored = self.ignored.len();
        let mut state = self.read_directory(dirname)?;
        if state == Treatment::Excluded {
            if self.matching {
                state = Treatment::None;
            } else {
                self.ignored.truncate(old_ignored);
            }
        }
        if state == Treatment::None && !self.hide_empty {
            state = if excluded { Treatment::Excluded } else { Treatment::Untracked };
        }
        Ok(state)
    }

    fn is_nested_repo(&self, directory: &std::path::Path) -> bool {
        let dot_git = directory.join(".git");
        if fs::symlink_metadata(&dot_git).is_err() {
            return false;
        }
        let Ok(real) = fs::canonicalize(&dot_git) else { return false };
        real != self.git_dir
    }
}
