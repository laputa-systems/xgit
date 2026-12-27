//! `git submodule deinit`: unregisters submodules and clears their worktrees.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;

use crate::config;
use crate::index::{FullIndex, Index, Worktree};
use crate::odb::Odb;
use crate::refs::Refs;
use crate::repository::{Discovery, Repository};
use crate::wt_status::{Format, ShowUntracked, Status};
use crate::{Error, Result};

use super::RepoState;

#[derive(Clone, Debug, Default)]
pub struct DeinitOptions {
    pub quiet: bool,
    pub force: bool,
    pub all: bool,
    pub paths: Vec<Vec<u8>>,
}

pub fn module_deinit(
    state: &RepoState<'_>,
    options: &DeinitOptions,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    if options.all && !options.paths.is_empty() {
        let _ = err.write_all(b"error: pathspec and --all are incompatible\n");
        return Err(Error::Status(129));
    }
    if !options.all && options.paths.is_empty() {
        return Err(Error::Fatal(
            b"Use '--all' if you really want to deinitialize all submodules".to_vec(),
        ));
    }
    let modules = state.modules(&options.paths, err)?;
    for module in &modules {
        deinit_submodule(state, &module.path, options, out, err)?;
    }
    Ok(0)
}

fn deinit_submodule(
    state: &RepoState<'_>,
    path: &[u8],
    options: &DeinitOptions,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    super::validate_submodule_path(&state.work_tree, path)?;
    let Some(module) = state.submodule_for_path(path)? else {
        return Ok(());
    };
    let displaypath = super::display_path(path, Some(&state.prefix), None);
    let work = state.work_tree.join(OsStr::from_bytes(path));
    let dot_git = work.join(".git");
    if super::is_directory(&work) {
        if super::is_directory(&dot_git) {
            if !options.quiet {
                let mut line = b"warning: Submodule work tree '".to_vec();
                line.extend_from_slice(&displaypath);
                line.extend_from_slice(
                    b"' contains a .git directory. This will be replaced with a .git file by using absorbgitdirs.\n",
                );
                err.write_all(&line).map_err(|error| Error::fatal(format!("write error: {error}")))?;
            }
            super::misc::absorb_git_dir_into_superproject(state, path, None, err)?;
        }
        if !options.force && !submodule_clean_for_rm(state.environment, &work)? {
            return Err(Error::Fatal(super::bytes(&[
                b"Submodule work tree '",
                &displaypath,
                b"' contains local modifications; use '-f' to discard them",
            ])));
        }
        let removed = fs::remove_dir_all(&work).is_ok();
        if !options.quiet {
            let mut line = if removed {
                b"Cleared directory '".to_vec()
            } else {
                b"Could not remove submodule work tree '".to_vec()
            };
            line.extend_from_slice(&displaypath);
            line.extend_from_slice(b"'\n");
            out.write_all(&line).map_err(|error| Error::fatal(format!("write error: {error}")))?;
        }
        unset_core_worktree(state, &module.name, err);
    }
    if let Err(error) = fs::create_dir(&work) {
        let mut line = b"could not create empty submodule directory ".to_vec();
        line.extend_from_slice(&displaypath);
        line.extend_from_slice(format!(": {}\n", crate::error::errno_text(&error)).as_bytes());
        out.write_all(&line).map_err(|e| Error::fatal(format!("write error: {e}")))?;
    }
    let prefix = super::config_key(&module.name, b"");
    let has_entries = state.repository.config.entries().iter().any(|entry| {
        entry.key.starts_with(prefix.strip_suffix(b".").unwrap_or(&prefix))
            && entry.key.starts_with(b"submodule.")
            && {
                let rest = &entry.key[b"submodule.".len()..];
                rest.len() > module.name.len()
                    && rest.starts_with(&module.name)
                    && rest.get(module.name.len()) == Some(&b'.')
            }
    });
    if has_entries {
        let path_config = state.repository.common_dir.join("config");
        let options_write = config::WriteOptions::new(state.environment, &state.repository.config)?;
        let notices = crate::odb::Notices::default();
        let section = [b"submodule.".as_slice(), &module.name].concat();
        config::rename_section(&path_config, &path_config, &section, None, options_write, &notices)?;
        if !options.quiet {
            let mut line = b"Submodule '".to_vec();
            line.extend_from_slice(&module.name);
            line.extend_from_slice(b"' (");
            line.extend_from_slice(module.url.as_deref().unwrap_or(b""));
            line.extend_from_slice(b") unregistered for path '");
            line.extend_from_slice(&displaypath);
            line.extend_from_slice(b"'\n");
            out.write_all(&line).map_err(|error| Error::fatal(format!("write error: {error}")))?;
        }
    }
    Ok(())
}

fn unset_core_worktree(state: &RepoState<'_>, name: &[u8], _err: &mut dyn std::io::Write) {
    let Ok(gitdir) = super::submodule_name_to_gitdir(state.repository, name) else { return };
    let config_path = gitdir.join("config");
    let Ok(options) = config::WriteOptions::new(state.environment, &state.repository.config) else {
        return;
    };
    let notices = crate::odb::Notices::default();
    let change = config::Change {
        key: b"core.worktree",
        value: None,
        pattern: config::Pattern::Any,
        comment: None,
        replace_all: true,
    };
    let _ = config::set_multivar(&config_path, &config_path, &change, options, &notices);
}

fn submodule_clean_for_rm(environment: &crate::environment::Environment, work: &std::path::Path) -> Result<bool> {
    if super::read_gitfile(&work.join(".git")).is_none() && !super::is_git_directory_path(&work.join(".git")) {
        return Ok(false);
    }
    let env = super::submodule_env(environment);
    let repository = match Repository::discover(&env, work)? {
        Discovery::Found(repository) => repository,
        Discovery::NotFound(_) => return Ok(false),
    };
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &env, work, &refs)?;
    let index_path = Index::path(&repository, &env, work);
    let index = match Index::read_with_sparsity(&repository, &env, &odb, &index_path, FullIndex::NotRequired) {
        Ok(index) => index,
        Err(_) => return Ok(false),
    };
    let worktree = Worktree::open(&repository, &env, &odb)?;
    let mut status = Status::new(&repository, &env, &odb, &refs, b"")?;
    status.show_untracked_files = ShowUntracked::All;
    status.ignore_submodule_arg = Some(b"none".to_vec());
    status.status_format = Format::Porcelain;
    status.hints = false;
    status.detect_rename = 0;
    status.finalize_config();
    if status.collect(&index, &worktree).is_err() {
        return Ok(false);
    }
    let dirty = !status.untracked.is_empty()
        || status
            .change
            .values()
            .any(|data| data.worktree_status != 0 || data.index_status != 0 || data.stagemask != 0);
    Ok(!dirty)
}
