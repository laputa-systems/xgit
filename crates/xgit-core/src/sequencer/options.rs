//! Replay options, their defaults from configuration, and the sequencer `opts` file.

use crate::commit::{CleanupMode, cleanup_mode};
use crate::config::{self, Change, Config, Pattern, Scope, WriteOptions};
use crate::environment::Environment;
use crate::odb::Notices;
use crate::oid::Oid;
use crate::repository::Repository;
use crate::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Pick,
    Revert,
    Rebase,
}

impl Action {
    pub fn name(self) -> &'static [u8] {
        match self {
            Self::Pick => b"cherry-pick",
            Self::Revert => b"revert",
            Self::Rebase => b"rebase",
        }
    }

    pub fn is_rebase(self) -> bool {
        self == Self::Rebase
    }
}

#[derive(Clone, Debug)]
pub struct ReplayOptions {
    pub action: Action,
    /// `-1` when neither `-e` nor `--no-edit` was given.
    pub edit: i32,
    pub record_origin: bool,
    pub no_commit: bool,
    pub signoff: bool,
    pub allow_ff: bool,
    /// `None` reads `rerere.autoupdate`; `Some` is the command line choice.
    pub allow_rerere_auto: Option<bool>,
    pub allow_empty: bool,
    pub allow_empty_message: bool,
    pub drop_redundant_commits: bool,
    pub keep_redundant_commits: bool,
    pub mainline: i32,
    pub gpg_sign: Option<Vec<u8>>,
    pub default_msg_cleanup: CleanupMode,
    pub explicit_cleanup: bool,
    pub default_strategy: Option<Vec<u8>>,
    pub strategy: Option<Vec<u8>>,
    pub xopts: Vec<Vec<u8>>,
    pub commit_use_reference: bool,
    pub quiet: bool,
    pub verbose: bool,
    pub reschedule_failed_exec: bool,
    pub committer_date_is_author_date: bool,
    pub ignore_date: bool,
    pub reflog_action: Option<Vec<u8>>,
    pub squash_onto: Option<Oid>,
    pub trailer_args: Vec<Vec<u8>>,
    /// `--whitespace` action for rebase's apply backend, applied to each picked patch.
    pub whitespace: Option<Vec<u8>>,
    /// `--ignore-whitespace` for rebase's apply backend, applied to each picked patch.
    pub apply_ignore_whitespace: bool,
}

impl ReplayOptions {
    pub fn new(action: Action) -> Self {
        Self {
            action,
            edit: -1,
            record_origin: false,
            no_commit: false,
            signoff: false,
            allow_ff: false,
            allow_rerere_auto: None,
            allow_empty: false,
            allow_empty_message: false,
            drop_redundant_commits: false,
            keep_redundant_commits: false,
            mainline: 0,
            gpg_sign: None,
            default_msg_cleanup: CleanupMode::None,
            explicit_cleanup: false,
            default_strategy: None,
            strategy: None,
            xopts: Vec::new(),
            commit_use_reference: false,
            quiet: false,
            verbose: false,
            reschedule_failed_exec: false,
            committer_date_is_author_date: false,
            ignore_date: false,
            reflog_action: None,
            squash_onto: None,
            trailer_args: Vec::new(),
            whitespace: None,
            apply_ignore_whitespace: false,
        }
    }

    /// Upstream `sequencer_init_config`: configuration defaults before the command line.
    pub fn init_config(
        &mut self,
        _environment: &Environment,
        repository: &Repository,
        notices: &Notices,
    ) -> Result<()> {
        let config = &repository.config;
        for entry in config.entries() {
            match entry.key.as_slice() {
                b"commit.cleanup" => {
                    let value = entry.string()?;
                    self.default_msg_cleanup = match value {
                        b"verbatim" => CleanupMode::None,
                        b"whitespace" => CleanupMode::Space,
                        b"strip" => CleanupMode::All,
                        b"scissors" => CleanupMode::Scissors,
                        other => {
                            notices.warning(crate::error::message([
                                &"invalid commit message cleanup mode '" as _,
                                &other as _,
                                &"'" as _,
                            ]));
                            continue;
                        }
                    };
                    self.explicit_cleanup = true;
                }
                b"commit.gpgsign" => {
                    self.gpg_sign = if entry.flag()? { Some(Vec::new()) } else { None };
                }
                b"pull.twohead" if self.default_strategy.is_none() => {
                    let value = entry.string()?;
                    let end = value.iter().position(|&byte| byte == b' ').unwrap_or(value.len());
                    self.default_strategy = Some(value[..end].to_vec());
                }
                b"revert.reference" if self.action == Action::Revert => {
                    self.commit_use_reference = entry.flag()?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub fn effective_strategy(&self) -> Option<&[u8]> {
        self.strategy.as_deref().or(self.default_strategy.as_deref())
    }

    pub fn effective_cleanup(&self) -> CleanupMode {
        self.default_msg_cleanup
    }

    pub fn set_cleanup_arg(&mut self, argument: &[u8]) -> Result<()> {
        self.default_msg_cleanup = cleanup_mode(Some(argument), true)?;
        self.explicit_cleanup = true;
        Ok(())
    }
}

fn opts_path(repository: &Repository) -> std::path::PathBuf {
    repository.git_dir.join("sequencer").join("opts")
}

fn set_option(
    environment: &Environment,
    repository: &Repository,
    path: &std::path::Path,
    key: &[u8],
    value: &[u8],
    pattern: Pattern<'_>,
    notices: &Notices,
) -> Result<()> {
    let change = Change { key, value: Some(value), pattern, comment: None, replace_all: false };
    let options = WriteOptions::new(environment, &repository.config)?;
    config::set_multivar(path, path, &change, options, notices)?;
    Ok(())
}

/// Upstream `save_opts`.
pub fn save(repository: &Repository, environment: &Environment, options: &ReplayOptions) -> Result<()> {
    let path = opts_path(repository);
    let notices = Notices::default();
    let set = |key: &[u8], value: &[u8]| -> Result<()> {
        set_option(environment, repository, &path, key, value, Pattern::Any, &notices)?;
        Ok(())
    };
    if options.no_commit {
        set(b"options.no-commit", b"true")?;
    }
    if options.edit >= 0 {
        set(b"options.edit", if options.edit != 0 { b"true" } else { b"false" })?;
    }
    if options.allow_empty {
        set(b"options.allow-empty", b"true")?;
    }
    if options.allow_empty_message {
        set(b"options.allow-empty-message", b"true")?;
    }
    if options.drop_redundant_commits {
        set(b"options.drop-redundant-commits", b"true")?;
    }
    if options.keep_redundant_commits {
        set(b"options.keep-redundant-commits", b"true")?;
    }
    if options.signoff {
        set(b"options.signoff", b"true")?;
    }
    if options.record_origin {
        set(b"options.record-origin", b"true")?;
    }
    if options.allow_ff {
        set(b"options.allow-ff", b"true")?;
    }
    if options.mainline != 0 {
        set(b"options.mainline", options.mainline.to_string().as_bytes())?;
    }
    if let Some(strategy) = &options.strategy {
        set(b"options.strategy", strategy)?;
    }
    if let Some(sign) = &options.gpg_sign {
        set(b"options.gpg-sign", sign)?;
    }
    for option in &options.xopts {
        set_option(
            environment,
            repository,
            &path,
            b"options.strategy-option",
            option,
            Pattern::Regex(b"^$"),
            &notices,
        )?;
    }
    if let Some(auto) = options.allow_rerere_auto {
        set(b"options.allow-rerere-auto", if auto { b"true" } else { b"false" })?;
    }
    if options.explicit_cleanup {
        let name: &[u8] = match options.default_msg_cleanup {
            CleanupMode::Space => b"whitespace",
            CleanupMode::None => b"verbatim",
            CleanupMode::Scissors => b"scissors",
            CleanupMode::All => b"strip",
        };
        set(b"options.default-msg-cleanup", name)?;
    }
    Ok(())
}

fn parse_bool_option(key: &[u8], value: Option<&[u8]>) -> Result<bool> {
    let Some(value) = value else {
        return Err(Error::Failed {
            message: crate::error::message([&"invalid value for '" as _, &key as _, &"': '(null)'" as _]),
            status: 1,
        });
    };
    match config::parse_bool(value) {
        Some(flag) => Ok(flag),
        None => {
            if let Some(number) = config::parse_integer(value) {
                return Ok(number != 0);
            }
            Err(Error::Failed {
                message: crate::error::message([&"invalid value for '" as _, &key as _, &"': '" as _, &value as _, &"'" as _]),
                status: 1,
            })
        }
    }
}

/// Upstream `read_populate_opts` for a pick or revert sequence.
pub fn load(
    repository: &Repository,
    environment: &Environment,
    options: &mut ReplayOptions,
) -> Result<()> {
    let path = opts_path(repository);
    if !path.exists() {
        return Ok(());
    }
    let config = match Config::from_file(environment, &path, Scope::Local) {
        Ok(config) => config,
        Err(_) => {
            return Err(Error::Failed {
                message: crate::error::message([&"malformed options sheet: '" as _, &path.as_path() as _, &"'" as _]),
                status: 1,
            });
        }
    };
    for entry in config.entries() {
        let value = entry.value.as_deref();
        match entry.key.as_slice() {
            b"options.no-commit" => options.no_commit = parse_bool_option(&entry.key, value)?,
            b"options.edit" => options.edit = i32::from(parse_bool_option(&entry.key, value)?),
            b"options.allow-empty" => options.allow_empty = parse_bool_option(&entry.key, value)?,
            b"options.allow-empty-message" => {
                options.allow_empty_message = parse_bool_option(&entry.key, value)?;
            }
            b"options.drop-redundant-commits" => {
                options.drop_redundant_commits = parse_bool_option(&entry.key, value)?;
            }
            b"options.keep-redundant-commits" => {
                options.keep_redundant_commits = parse_bool_option(&entry.key, value)?;
            }
            b"options.signoff" => options.signoff = parse_bool_option(&entry.key, value)?,
            b"options.record-origin" => options.record_origin = parse_bool_option(&entry.key, value)?,
            b"options.allow-ff" => options.allow_ff = parse_bool_option(&entry.key, value)?,
            b"options.mainline" => {
                let Some(value) = value else {
                    return Err(Error::Failed {
                        message: crate::error::message([&"invalid value for 'options.mainline': '(null)'" as _]),
                        status: 1,
                    });
                };
                options.mainline = config::parse_integer(value).ok_or_else(|| Error::Failed {
                    message: crate::error::message([&"invalid value for 'options.mainline': '" as _, &value as _, &"'" as _]),
                    status: 1,
                })? as i32;
            }
            b"options.strategy" => {
                let Some(value) = value else {
                    return Err(Error::Failed {
                        message: b"invalid value for 'options.strategy' without a value".to_vec(),
                        status: 1,
                    });
                };
                options.strategy = Some(value.to_vec());
            }
            b"options.gpg-sign" => {
                options.gpg_sign = Some(value.unwrap_or_default().to_vec());
            }
            b"options.strategy-option" => {
                if let Some(value) = value {
                    options.xopts.push(value.to_vec());
                }
            }
            b"options.allow-rerere-auto" => {
                options.allow_rerere_auto = Some(parse_bool_option(&entry.key, value)?);
            }
            b"options.default-msg-cleanup" => {
                options.explicit_cleanup = true;
                let Some(value) = value else {
                    return Err(Error::Failed {
                        message: b"invalid value for 'options.default-msg-cleanup'".to_vec(),
                        status: 1,
                    });
                };
                options.default_msg_cleanup = cleanup_mode(Some(value), true)?;
            }
            other => {
                return Err(Error::Failed {
                    message: crate::error::message([&"invalid key: " as _, &other as _]),
                    status: 1,
                });
            }
        }
    }
    Ok(())
}
