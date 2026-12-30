//! Cloning a submodule's git directory: the `clone` helper and its use by `add` and `update`.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::config::{Config, Scope};
use crate::environment::Environment;
use crate::repository::{Discovery, Repository};
use crate::{Error, Result};

use super::RepoState;

#[derive(Clone, Debug)]
pub struct CloneOptions {
    pub path: Vec<u8>,
    pub name: Vec<u8>,
    pub url: Vec<u8>,
    pub depth: i64,
    pub filter: Option<Vec<u8>>,
    pub quiet: bool,
    pub progress: bool,
    pub dissociate: bool,
    pub require_init: bool,
    pub single_branch: Option<bool>,
    pub references: Vec<Vec<u8>>,
    pub ref_storage_format: Option<Vec<u8>>,
    pub object_storage_format: Option<Vec<u8>>,
}

impl CloneOptions {
    pub fn new(path: &[u8], name: &[u8], url: &[u8]) -> Self {
        Self {
            path: path.to_vec(),
            name: name.to_vec(),
            url: url.to_vec(),
            depth: 0,
            filter: None,
            quiet: false,
            progress: false,
            dissociate: false,
            require_init: false,
            single_branch: None,
            references: Vec::new(),
            ref_storage_format: None,
            object_storage_format: None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct CloneHelperOptions {
    pub prefix: Option<Vec<u8>>,
    pub path: Option<Vec<u8>>,
    pub name: Option<Vec<u8>>,
    pub url: Option<Vec<u8>>,
    pub reference: Vec<Vec<u8>>,
    pub ref_storage_format: Option<Vec<u8>>,
    pub object_storage_format: Option<Vec<u8>>,
    pub dissociate: bool,
    pub depth: i64,
    pub quiet: bool,
    pub progress: bool,
    pub require_init: bool,
    pub single_branch: bool,
    pub single_branch_set: bool,
    pub filter: Option<Vec<u8>>,
}

pub fn module_clone(
    state: &RepoState<'_>,
    options: &CloneHelperOptions,
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    let Some(url) = options.url.clone() else {
        return Err(Error::Usage {
            text: usage_text(),
            requested: false,
        });
    };
    let Some(path) = options.path.clone().filter(|path| !path.is_empty()) else {
        return Err(Error::Usage { text: usage_text(), requested: false });
    };
    let _ = options.prefix;
    let Some(name) = options.name.clone() else {
        return Err(Error::Usage { text: usage_text(), requested: false });
    };
    if let Some(format) = &options.ref_storage_format
        && crate::repository::ref_storage(format).is_none()
    {
        return Err(Error::Fatal(super::bytes(&[b"unknown ref storage format '", format, b"'"])));
    }
    if let Some(format) = &options.object_storage_format
        && crate::repository::object_storage_by_name(format).is_none()
    {
        return Err(Error::Fatal(super::bytes(&[b"unknown object storage format '", format, b"'"])));
    }
    let mut clone = CloneOptions::new(&path, &name, &url);
    clone.depth = options.depth;
    clone.filter = options.filter.clone();
    clone.quiet = options.quiet;
    clone.progress = options.progress;
    clone.dissociate = options.dissociate;
    clone.require_init = options.require_init;
    clone.single_branch = options.single_branch_set.then_some(options.single_branch);
    clone.references = options.reference.clone();
    clone.ref_storage_format = options.ref_storage_format.clone();
    clone.object_storage_format = options.object_storage_format.clone();
    clone_submodule(state, &clone, err)?;
    Ok(0)
}

fn usage_text() -> Vec<u8> {
    b"usage: git submodule--helper clone [--prefix=<path>] [--quiet] \
      [--reference <repository>] [--name <name>] [--depth <depth>] \
      [--single-branch] [--filter <filter-spec>] --url <url> --path <path>\n"
        .to_vec()
}

pub fn clone_submodule(
    state: &RepoState<'_>,
    options: &CloneOptions,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    super::validate_submodule_path(&state.work_tree, &options.path)?;
    let mut clone_data_path = PathBuf::from(OsStr::from_bytes(&options.path));
    if clone_data_path.as_os_str().as_bytes().first() != Some(&b'/') {
        clone_data_path = state.work_tree.join(&clone_data_path);
    }
    let sm_gitdir = super::submodule_name_to_gitdir(state.repository, &options.name)?;
    if !super::path_exists(&sm_gitdir) {
        if options.require_init
            && clone_data_path.exists()
            && !super::is_empty_directory(&clone_data_path)
        {
            return Err(Error::Fatal(super::bytes(&[
                b"directory not empty: '",
                clone_data_path.as_os_str().as_bytes(),
                b"'",
            ])));
        }
        if let Some(parent) = sm_gitdir.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| Error::io("could not create directory", parent, &error))?;
        }
        let mut references = options.references.clone();
        prepare_possible_alternates(state, &options.name, &mut references, err)?;
        let env = super::submodule_env(state.environment);
        let mut clone_options = crate::clone::Options {
            no_checkout: true,
            separate_git_dir: Some(OsString::from(OsStr::from_bytes(sm_gitdir.as_os_str().as_bytes()))),
            ..crate::clone::Options::default()
        };
        if options.quiet {
            clone_options.verbosity = -1;
        }
        if options.progress {
            clone_options.progress = Some(true);
        }
        if options.depth > 0 {
            clone_options.depth = Some(options.depth.to_string().into_bytes());
        }
        clone_options.references = references;
        if let Some(format) = &options.ref_storage_format {
            clone_options.ref_storage_format = Some(OsString::from(OsStr::from_bytes(format)));
        }
        if let Some(format) = &options.object_storage_format {
            clone_options.object_storage_format = Some(OsString::from(OsStr::from_bytes(format)));
        }
        if options.dissociate {
            clone_options.dissociate = true;
        }
        if let Some(filter) = &options.filter {
            clone_options.filter = Some(filter.clone());
        }
        if let Some(single_branch) = options.single_branch {
            clone_options.single_branch = Some(single_branch);
        }
        let arguments = vec![
            OsString::from(OsStr::from_bytes(&options.url)),
            OsString::from(clone_data_path.as_os_str()),
        ];
        let mut discard_out = Vec::new();
        let mut clone_err = Vec::new();
        let status = crate::clone::run(
            &env,
            &state.work_tree,
            clone_options,
            &arguments,
            &mut discard_out,
            &mut clone_err,
        );
        let status = match status {
            Ok(status) => status,
            Err(error) => {
                let _ = err.write_all(&clone_err);
                return Err(error);
            }
        };
        let _ = err.write_all(&clone_err);
        if status != 0 {
            return Err(Error::Fatal(super::bytes(&[
                b"clone of '",
                &options.url,
                b"' into submodule path '",
                clone_data_path.as_os_str().as_bytes(),
                b"' failed",
            ])));
        }
        let _ = discard_out;
        if options.require_init
            && clone_data_path.exists()
            && !dir_contains_only_dotgit(&clone_data_path)
        {
            let dot_git = clone_data_path.join(".git");
            let _ = fs::remove_file(&dot_git);
            return Err(Error::Fatal(super::bytes(&[
                b"directory not empty: '",
                clone_data_path.as_os_str().as_bytes(),
                b"'",
            ])));
        }
    } else {
        if options.require_init
            && clone_data_path.exists()
            && !super::is_empty_directory(&clone_data_path)
        {
            return Err(Error::Fatal(super::bytes(&[
                b"directory not empty: '",
                clone_data_path.as_os_str().as_bytes(),
                b"'",
            ])));
        }
        if let Some(parent) = clone_data_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| Error::io("could not create directory", parent, &error))?;
        }
        fs::create_dir_all(&clone_data_path)
            .map_err(|error| Error::io("could not create directory", &clone_data_path, &error))?;
        let index = sm_gitdir.join("index");
        let _ = fs::remove_file(&index);
    }
    if !super::is_git_directory_path(&sm_gitdir) {
        return Err(Error::Fatal(super::bytes(&[
            b"refusing to create/use '",
            sm_gitdir.as_os_str().as_bytes(),
            b"' in another submodule's git dir. Enabling extensions.submodulePathConfig should fix this.",
        ])));
    }
    super::connect_work_tree_and_git_dir(
        state.repository,
        state.environment,
        &clone_data_path,
        &sm_gitdir,
        false,
    )?;
    let config_path = sm_gitdir.join("config");
    for key in [b"submodule.alternatelocation".as_slice(), b"submodule.alternateerrorstrategy"] {
        if let Some(value) = state.repository.config.entries().iter().rev().find(|entry| entry.key == key).and_then(|entry| entry.value.clone()) {
            let config = Config::from_file(state.environment, &config_path, Scope::Local)?;
            super::set_config_file(&config_path, &config, state.environment, key, &value)?;
        }
    }
    Ok(())
}


fn dir_contains_only_dotgit(path: &Path) -> bool {
    let Ok(entries) = fs::read_dir(path) else { return false };
    let names: Vec<OsString> = entries.flatten().map(|entry| entry.file_name()).collect();
    match names.as_slice() {
        [only] => only == OsStr::new(".git"),
        _ => false,
    }
}

fn prepare_possible_alternates(
    state: &RepoState<'_>,
    name: &[u8],
    references: &mut Vec<Vec<u8>>,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    let Some(location) = state
        .repository
        .config
        .entries()
        .iter()
        .rev()
        .find(|entry| entry.key == b"submodule.alternatelocation")
        .and_then(|entry| entry.value.clone())
    else {
        return Ok(());
    };
    let strategy = state
        .repository
        .config
        .entries()
        .iter()
        .rev()
        .find(|entry| entry.key == b"submodule.alternateerrorstrategy")
        .and_then(|entry| entry.value.clone())
        .unwrap_or_else(|| b"die".to_vec());
    let error_mode = match strategy.as_slice() {
        b"die" => 0,
        b"info" => 1,
        b"ignore" => 2,
        other => {
            return Err(Error::Fatal(super::bytes(&[
                b"Value '",
                other,
                b"' for submodule.alternateErrorStrategy is not recognized",
            ])));
        }
    };
    if location == b"no" {
        return Ok(());
    }
    if location != b"superproject" {
        return Err(Error::Fatal(super::bytes(&[
            b"Value '",
            &location,
            b"' for submodule.alternateLocation is not recognized",
        ])));
    }
    for alternate in state.odb.alternates() {
        let bytes = alternate.as_os_str().as_bytes();
        let Some(prefix) = bytes.strip_suffix(b"/objects") else { continue };
        let gitdir = PathBuf::from(OsStr::from_bytes(prefix));
        let Some(alternate_repo) = open_repository_at_gitdir(state.environment, &gitdir) else {
            return Err(Error::Fatal(super::bytes(&[
                b"could not get a repository handle for gitdir '",
                prefix,
                b"'",
            ])));
        };
        let candidate = super::submodule_name_to_gitdir(&alternate_repo, name)?;
        let mut candidate_path = candidate.as_os_str().as_bytes().to_vec();
        candidate_path.push(b'/');
        match crate::clone::files::compute_alternate_path(state.environment, &candidate_path) {
            Ok(_) => references.push(candidate_path),
            Err(reason) => {
                let message = super::bytes(&[
                    b"submodule '",
                    name,
                    b"' cannot add alternate: ",
                    &reason,
                ]);
                match error_mode {
                    0 => {
                        let advice = crate::advice::Advice::load(
                            state.environment,
                            &state.repository.config,
                        )?;
                        if advice.is_enabled(crate::advice::Topic::SubmoduleAlternateErrorStrategyDie) {
                            let notices = crate::odb::Notices::default();
                            advice.advise(
                                b"An alternate computed from a superproject's alternate is invalid.\n\
                                  To allow Git to clone without an alternate in such a case, set\n\
                                  submodule.alternateErrorStrategy to 'info' or, equivalently, clone with\n\
                                  '--reference-if-able' instead of '--reference'.\n",
                                &notices,
                            );
                            let _ = notices.write_to(err);
                        }
                        return Err(Error::Fatal(message));
                    }
                    1 => {
                        let _ = err.write_all(&message);
                        let _ = err.write_all(b"\n");
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

fn open_repository_at_gitdir(environment: &Environment, gitdir: &Path) -> Option<Repository> {
    let mut env = super::submodule_env(environment);
    env.set("GIT_DIR", gitdir.as_os_str());
    match Repository::discover(&env, gitdir) {
        Ok(Discovery::Found(repository)) => Some(repository),
        _ => None,
    }
}
