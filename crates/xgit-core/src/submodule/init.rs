//! `git submodule init` and the submodule registration helper.

use crate::{Error, Result};

use super::{RepoState, UpdateStrategy};

#[derive(Clone, Debug, Default)]
pub struct InitOptions {
    pub quiet: bool,
    pub paths: Vec<Vec<u8>>,
}

pub fn module_init(
    state: &RepoState<'_>,
    options: &InitOptions,
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    let modules = state.modules(&options.paths, err)?;
    let modules = if options.paths.is_empty() && state.config_has_key(b"submodule.active") {
        state.modules_active(modules)?
    } else {
        modules
    };
    for module in &modules {
        init_submodule(
            state,
            &module.path,
            options.quiet,
            state.super_prefix.as_deref(),
            err,
        )?;
    }
    Ok(0)
}

pub fn init_submodule(
    state: &RepoState<'_>,
    path: &[u8],
    quiet: bool,
    super_prefix: Option<&[u8]>,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    let fresh = super::repository_with_fresh_config(state)?;
    let fresh_state = RepoState {
        repository: &fresh,
        environment: state.environment,
        refs: state.refs,
        odb: state.odb,
        index: state.index,
        work_tree: state.work_tree.clone(),
        prefix: state.prefix.clone(),
        super_prefix: state.super_prefix.clone(),
    };
    let state = &fresh_state;
    let displaypath = super::display_path(path, Some(&state.prefix), super_prefix);
    let Some(module) = state.submodule_for_path(path)? else {
        return Err(Error::Fatal(super::bytes(&[
            b"No url found for submodule path '",
            &displaypath,
            b"' in .gitmodules",
        ])));
    };
    if !state.is_active(path)? {
        let key = super::config_key(&module.name, b"active");
        super::set_config(state.repository, state.environment, &key, b"true")?;
    }
    let url_key = super::config_key(&module.name, b"url");
    if super::config_value(&state.repository.config, &module.name, b"url").is_none() {
        let Some(raw_url) = module.url.clone() else {
            return Err(Error::Fatal(super::bytes(&[
                b"No url found for submodule path '",
                &displaypath,
                b"' in .gitmodules",
            ])));
        };
        let url = if super::starts_with_dot_dot_slash(&raw_url) || super::starts_with_dot_slash(&raw_url) {
            super::resolve_relative_url(
                state.repository,
                state.environment,
                state.refs,
                &raw_url,
                None,
                false,
                err,
            )?
        } else {
            raw_url
        };
        super::set_config(state.repository, state.environment, &url_key, &url).map_err(|_| {
            Error::Fatal(super::bytes(&[
                b"Failed to register url for submodule path '",
                &displaypath,
                b"'",
            ]))
        })?;
        if !quiet {
            let mut line = b"Submodule '".to_vec();
            line.extend_from_slice(&module.name);
            line.extend_from_slice(b"' (");
            line.extend_from_slice(&url);
            line.extend_from_slice(b") registered for path '");
            line.extend_from_slice(&displaypath);
            line.extend_from_slice(b"'\n");
            err.write_all(&line).map_err(|error| Error::fatal(format!("write error: {error}")))?;
        }
    }
    let update_key = super::config_key(&module.name, b"update");
    if super::config_value(&state.repository.config, &module.name, b"update").is_none()
        && module.update != UpdateStrategy::Unspecified
    {
        let upd: &[u8] = match &module.update {
            UpdateStrategy::Command(_) => {
                let mut line = b"warning: command update mode suggested for submodule '".to_vec();
                line.extend_from_slice(&module.name);
                line.extend_from_slice(b"'\n");
                err.write_all(&line).map_err(|error| Error::fatal(format!("write error: {error}")))?;
                b"none"
            }
            other => other.type_name().unwrap_or(b""),
        };
        super::set_config(state.repository, state.environment, &update_key, upd).map_err(|_| {
            Error::Fatal(super::bytes(&[
                b"Failed to register update mode for submodule path '",
                &displaypath,
                b"'",
            ]))
        })?;
    }
    if state.repository.format.submodule_path_config {
        super::create_default_gitdir_config(state.repository, state.environment, &module.name)?;
    }
    Ok(())
}
