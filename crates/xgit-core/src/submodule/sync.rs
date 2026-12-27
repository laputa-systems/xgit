//! `git submodule sync`: copies `.gitmodules` URLs into the configuration.

use std::os::unix::ffi::OsStrExt as _;

use crate::config::Config;
use crate::{Error, Result};

use super::{RepoState, SubRepo};

#[derive(Clone, Debug, Default)]
pub struct SyncOptions {
    pub quiet: bool,
    pub recursive: bool,
    pub super_prefix: Option<Vec<u8>>,
    pub paths: Vec<Vec<u8>>,
}

pub fn module_sync(
    state: &RepoState<'_>,
    options: &SyncOptions,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    let modules = state.modules(&options.paths, err)?;
    for module in &modules {
        sync_submodule(state, &module.path, options, out, err)?;
    }
    Ok(0)
}

pub(crate) fn sync_submodule(
    state: &RepoState<'_>,
    path: &[u8],
    options: &SyncOptions,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    if !state.is_active(path)? {
        return Ok(());
    }
    super::validate_submodule_path(&state.work_tree, path)?;
    let Some(module) = state.submodule_for_path(path)? else {
        return Ok(());
    };
    let super_prefix = options.super_prefix.as_deref().or(state.super_prefix.as_deref());
    let displaypath = super::display_path(path, Some(&state.prefix), super_prefix);
    let (sub_origin_url, super_config_url) = match module.url.as_deref() {
        Some(url) if super::starts_with_dot_dot_slash(url) || super::starts_with_dot_slash(url) => {
            let up = super::up_path(path);
            let origin = super::resolve_relative_url(
                state.repository,
                state.environment,
                state.refs,
                url,
                Some(&up),
                true,
                err,
            )?;
            let config_url = super::resolve_relative_url(
                state.repository,
                state.environment,
                state.refs,
                url,
                None,
                true,
                err,
            )?;
            (origin, config_url)
        }
        Some(url) => (url.to_vec(), url.to_vec()),
        None => (Vec::new(), Vec::new()),
    };
    if !options.quiet {
        out.write_all(b"Synchronizing submodule url for '")
            .map_err(|error| Error::fatal(format!("write error: {error}")))?;
        out.write_all(&displaypath).map_err(|error| Error::fatal(format!("write error: {error}")))?;
        out.write_all(b"'\n").map_err(|error| Error::fatal(format!("write error: {error}")))?;
    }
    let url_key = super::config_key(&module.name, b"url");
    super::set_config(state.repository, state.environment, &url_key, &super_config_url).map_err(|_| {
        Error::Fatal(super::bytes(&[
            b"failed to register url for submodule path '",
            &displaypath,
            b"'",
        ]))
    })?;
    if super::is_submodule_populated(&state.work_tree, path) {
        let remote = super::default_remote_for_submodule(state, path, err)?;
        let remote_key = [b"remote.".as_slice(), &remote, b".url".as_slice()].concat();
        let gitdir = super::submodule_to_gitdir(state.repository, state.odb, state.refs, state.index, path)?
            .unwrap_or_else(|| state.work_tree.join(std::ffi::OsStr::from_bytes(path)));
        let config_path = gitdir.join("config");
        let config = Config::load(state.environment, Some(state.repository.into()))?;
        super::set_config_file(&config_path, &config, state.environment, &remote_key, &sub_origin_url).map_err(|_| {
            Error::Fatal(super::bytes(&[
                b"failed to update remote for submodule '",
                path,
                b"'",
            ]))
        })?;
        if options.recursive {
            let mut super_prefix_child = displaypath.clone();
            super_prefix_child.push(b'/');
            let Some(sub) = SubRepo::open(state.environment, &state.work_tree, path, Some(super_prefix_child.clone()))? else {
                return Err(Error::Fatal(super::bytes(&[
                    b"failed to recurse into submodule '",
                    path,
                    b"'",
                ])));
            };
            let child = sub.state();
            let child_options = SyncOptions {
                quiet: options.quiet,
                recursive: true,
                super_prefix: Some(super_prefix_child),
                paths: Vec::new(),
            };
            module_sync(&child, &child_options, out, err).map_err(|_| {
                Error::Fatal(super::bytes(&[
                    b"failed to recurse into submodule '",
                    path,
                    b"'",
                ]))
            })?;
        }
    }
    Ok(())
}
