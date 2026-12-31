//! `git merge`: joining histories with the ort strategy, fast-forwards and commits.
//!
//! Ported from upstream Git `builtin/merge.c`, `merge-ort-wrappers.c` and `merge.c`.

mod commit;
mod flow;
pub(crate) mod match_trees;
mod message;
mod state;
mod strategy;

use std::path::{Path, PathBuf};

use crate::advice::{Advice, Topic};
use crate::config::{parse_bool, Config};
use crate::environment::Environment;
use crate::error::message;
use crate::fmt_merge_msg;
use crate::ident::IdentSettings;
use crate::index::Index;
use crate::loose;
use crate::object::ObjectKind;
use crate::object_name::ObjectNames;
use crate::odb::Odb;
use crate::oid::{HashKind, Oid};
use crate::refs::Refs;
use crate::repository::Repository;
use crate::stripspace;
use crate::{Error, Result};

/// Upstream `enum ff_type`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum FastForward {
    #[default]
    Allow,
    No,
    Only,
}

/// The options of `git merge` as data.
#[derive(Clone, Debug)]
pub struct Options {
    /// `0` none, `1` diffstat with summary, `2` compact summary.
    pub show_diffstat: u8,
    /// `-1` when no `--log` and no configuration decided.
    pub shortlog_len: i64,
    pub squash: bool,
    /// `-1` when unspecified.
    pub option_commit: i32,
    /// `-1` when unspecified.
    pub option_edit: i32,
    pub cleanup_arg: Option<Vec<u8>>,
    pub fast_forward: FastForward,
    /// `Some(value)` is an explicit `--[no-]rerere-autoupdate`.
    pub allow_rerere_auto: Option<bool>,
    pub verify_signatures: bool,
    pub strategies: Vec<Vec<u8>>,
    pub xopts: Vec<Vec<u8>>,
    pub merge_msg: Vec<u8>,
    pub have_message: bool,
    pub into_name: Option<Vec<u8>>,
    pub verbosity: i32,
    pub abort: bool,
    pub quit: bool,
    pub cont: bool,
    pub allow_unrelated: bool,
    /// `-1` automatic, `0` off, `1` on.
    pub show_progress: i32,
    /// `Some(key)` when `-S` or `commit.gpgSign` asked for a signature.
    pub sign_commit: Option<Vec<u8>>,
    pub autostash: bool,
    pub overwrite_ignore: bool,
    pub signoff: bool,
    pub no_verify: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            show_diffstat: 1,
            shortlog_len: -1,
            squash: false,
            option_commit: -1,
            option_edit: -1,
            cleanup_arg: None,
            fast_forward: FastForward::Allow,
            allow_rerere_auto: None,
            verify_signatures: false,
            strategies: Vec::new(),
            xopts: Vec::new(),
            merge_msg: Vec::new(),
            have_message: false,
            into_name: None,
            verbosity: 0,
            abort: false,
            quit: false,
            cont: false,
            allow_unrelated: false,
            show_progress: -1,
            sign_commit: None,
            autostash: false,
            overwrite_ignore: true,
            signoff: false,
            no_verify: false,
        }
    }
}

/// Settings from configuration that fill the defaults of [`Options`].
#[derive(Clone, Debug)]
pub struct Settings {
    pub fmt: fmt_merge_msg::Settings,
    pub show_diffstat: u8,
    pub verify_signatures: bool,
    pub pull_twohead: Option<Vec<u8>>,
    pub pull_octopus: Option<Vec<u8>>,
    pub cleanup_arg: Option<Vec<u8>>,
    pub fast_forward: FastForward,
    pub default_to_upstream: bool,
    pub sign_commit: Option<Vec<u8>>,
    pub check_trust_level: bool,
    pub autostash: bool,
    pub branch_mergeoptions: Option<Vec<u8>>,
}

impl Settings {
    /// Reads the configuration in order, as upstream `git_merge_config` does.
    pub fn load(config: &Config, branch: Option<&[u8]>) -> Result<Self> {
        let mut settings = Self {
            fmt: fmt_merge_msg::Settings::load(config)?,
            show_diffstat: 1,
            verify_signatures: false,
            pull_twohead: None,
            pull_octopus: None,
            cleanup_arg: None,
            fast_forward: FastForward::Allow,
            default_to_upstream: true,
            sign_commit: None,
            check_trust_level: true,
            autostash: false,
            branch_mergeoptions: None,
        };
        let mut branch_key = branch.map(|name| {
            let mut key = b"branch.".to_vec();
            key.extend_from_slice(name);
            key.extend_from_slice(b".mergeoptions");
            key
        });
        for entry in config.entries() {
            if let Some(key) = &branch_key
                && entry.key == *key
            {
                settings.branch_mergeoptions = Some(entry.string()?.to_vec());
                branch_key = None;
                continue;
            }
            match entry.key.as_slice() {
                b"merge.diffstat" | b"merge.stat" => {
                    let text = entry.value.as_deref();
                    settings.show_diffstat = match Some(text.unwrap_or(b"true")) {
                        Some(raw) if raw == b"compact" => 2,
                        Some(raw) => i32::from(parse_bool(raw).unwrap_or(true)) as u8,
                        None => 1,
                    };
                }
                b"merge.verifysignatures" => settings.verify_signatures = entry.flag()?,
                b"pull.twohead" => settings.pull_twohead = Some(entry.string()?.to_vec()),
                b"pull.octopus" => settings.pull_octopus = Some(entry.string()?.to_vec()),
                b"commit.cleanup" => settings.cleanup_arg = Some(entry.string()?.to_vec()),
                b"merge.ff" => {
                    let text = entry.value.as_deref();
                    if let Some(flag) = parse_bool(text.unwrap_or(b"true")) {
                        settings.fast_forward = if flag { FastForward::Allow } else { FastForward::No };
                    } else if text == Some(b"only") {
                        settings.fast_forward = FastForward::Only;
                    }
                }
                b"merge.defaulttoupstream" => settings.default_to_upstream = entry.flag()?,
                b"commit.gpgsign" => {
                    settings.sign_commit = if entry.flag()? { Some(Vec::new()) } else { None };
                }
                b"gpg.mintrustlevel" => settings.check_trust_level = false,
                b"merge.autostash" => settings.autostash = entry.flag()?,
                _ => {}
            }
        }
        Ok(settings)
    }
}

impl Options {
    pub fn apply_settings(&mut self, settings: &Settings) {
        self.show_diffstat = settings.show_diffstat;
        self.fast_forward = settings.fast_forward;
        self.verify_signatures = settings.verify_signatures;
        self.cleanup_arg = settings.cleanup_arg.clone();
        self.sign_commit = settings.sign_commit.clone();
        self.autostash = settings.autostash;
    }

    /// Applies the defaults that depend on all options and the environment.
    pub fn finalize(&mut self, settings: &Settings, environment: &Environment) -> Result<()> {
        if self.shortlog_len < 0 {
            let configured = settings.fmt.merge_log_length();
            self.shortlog_len = if configured > 0 { configured } else { 0 };
        }
        if self.verbosity < 0 && self.show_progress == -1 {
            self.show_progress = 0;
        }
        if self.option_edit < 0 {
            self.option_edit = i32::from(default_edit_option(self.have_message, environment)?);
        }
        if self.verbosity < 0 {
            self.show_diffstat = 0;
        }
        if self.squash {
            if self.fast_forward == FastForward::No {
                return Err(Error::fatal("options '--squash' and '--no-ff.' cannot be used together"));
            }
            if self.option_commit > 0 {
                return Err(Error::fatal(
                    "options '--squash' and '--commit.' cannot be used together",
                ));
            }
            self.option_commit = 0;
        }
        if self.option_commit < 0 {
            self.option_commit = 1;
        }
        Ok(())
    }
}

/// Upstream `default_edit_option`.
fn default_edit_option(have_message: bool, environment: &Environment) -> Result<bool> {
    if have_message {
        return Ok(false);
    }
    if let Some(value) = environment.get("GIT_MERGE_AUTOEDIT") {
        let bytes = std::os::unix::ffi::OsStrExt::as_bytes(value);
        let Some(flag) = parse_bool(bytes) else {
            return Err(Error::fatal(message([
                &"Bad value '" as _,
                &bytes as _,
                &"' in environment 'GIT_MERGE_AUTOEDIT'" as _,
            ])));
        };
        return Ok(flag);
    }
    Ok(std::io::IsTerminal::is_terminal(&std::io::stdin())
        && std::io::IsTerminal::is_terminal(&std::io::stdout()))
}

pub(crate) struct Session<'a, 'w> {
    pub repository: &'a Repository,
    pub environment: &'a Environment,
    pub child_environment: Environment,
    pub directory: &'a Path,
    pub refs: &'a Refs,
    pub odb: &'a Odb,
    pub names: ObjectNames<'a>,
    pub index_path: PathBuf,
    pub options: Options,
    pub settings: Settings,
    pub comment_line: Vec<u8>,
    pub ident_settings: IdentSettings,
    pub writer: loose::Writer<'a>,
    pub hash: HashKind,
    pub merge_msg: Vec<u8>,
    pub out: &'w mut dyn std::io::Write,
    pub err: &'w mut dyn std::io::Write,
}

impl<'a, 'w> Session<'a, 'w> {
    pub fn write_out(&mut self, bytes: &[u8]) -> Result<()> {
        self.out
            .write_all(bytes)
            .map_err(|error| Error::fatal(format!("write failure on standard output: {error}")))
    }

    pub fn write_err(&mut self, bytes: &[u8]) -> Result<()> {
        self.err
            .write_all(bytes)
            .map_err(|error| Error::fatal(format!("write failure on standard error: {error}")))
    }

    pub fn flush_messages(&mut self) -> Result<()> {
        let mut buffer = Vec::new();
        let _ = self.odb.notices().write_to(&mut buffer);
        let _ = self.refs.notices().write_to(&mut buffer);
        if !buffer.is_empty() {
            self.err
                .write_all(&buffer)
                .map_err(|error| Error::fatal(format!("write failure on standard error: {error}")))?;
        }
        Ok(())
    }

    pub fn tree_of_commit(&self, oid: &Oid) -> Result<Oid> {
        let Some(object) = self.odb.read(oid)? else {
            return Err(Error::fatal(message([&"Could not read " as _, &oid.to_string() as _])));
        };
        if object.kind != ObjectKind::Commit {
            return Err(Error::fatal(message([&"Could not read " as _, &oid.to_string() as _])));
        }
        let commit = crate::commit_object::Commit::parse(&object.data, self.hash)?;
        Ok(commit.tree)
    }

    pub fn empty_tree(&self) -> Result<Oid> {
        let oid = crate::object::hash_object(self.hash, ObjectKind::Tree, b"")?;
        if self.odb.read(&oid)?.is_none() {
            self.writer.write(ObjectKind::Tree, b"", || Error::fatal("failed to write empty tree"))?;
        }
        Ok(oid)
    }

    pub fn advice_enabled(&self, topic: Topic) -> bool {
        Advice::load(self.environment, &self.repository.config)
            .map(|advice| advice.is_enabled(topic))
            .unwrap_or(true)
    }

}

/// Entry point after option parsing and configuration defaults.
#[allow(clippy::too_many_arguments)]
pub fn run(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    refs: &Refs,
    odb: &Odb,
    options: Options,
    settings: Settings,
    arguments: &[Vec<u8>],
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    let comment_line = stripspace::comment_marker(&repository.config)?;
    let ident_settings = IdentSettings::from_config(&repository.config)?;
    let index_path = Index::path(repository, environment, directory);
    let names = ObjectNames::new(repository, environment, directory, refs, odb);
    let writer = loose::Writer::open(odb, &repository.config, environment)?;
    let merge_msg = options.merge_msg.clone();
    let mut session = Session {
        repository,
        environment,
        child_environment: environment.clone(),
        directory,
        refs,
        odb,
        names,
        index_path,
        options,
        settings,
        comment_line,
        ident_settings,
        writer,
        hash: repository.format.hash,
        merge_msg,
        out,
        err,
    };
    let result = flow::run(&mut session, arguments);
    let _ = session.flush_messages();
    result
}

/// Whether `HEAD` is symbolic on a branch, and the branch name.
pub fn current_branch(refs: &Refs) -> Result<Option<Vec<u8>>> {
    match refs.read(b"HEAD")? {
        Some(crate::refs::Target::Symbolic(name)) => {
            Ok(name.strip_prefix(b"refs/heads/").map(<[u8]>::to_vec))
        }
        _ => Ok(None),
    }
}

/// The pieces `git merge --continue` and `--abort` need from the command line layer.
pub mod helpers {
    use super::*;

    /// Removes the merge state (`--quit`), storing any pending autostash in the stash.
    pub fn quit(
        repository: &Repository,
        environment: &Environment,
        directory: &Path,
        refs: &Refs,
        odb: &Odb,
        out: &mut dyn std::io::Write,
        err: &mut dyn std::io::Write,
    ) -> Result<()> {
        let mut session = open_session(repository, environment, directory, refs, odb, out, err)?;
        state::remove_merge_branch_state(&mut session, true)
    }

    /// Applies `MERGE_AUTOSTASH`, removing the ref; the equivalent of `apply_autostash_ref`.
    pub fn apply_merge_autostash(
        repository: &Repository,
        environment: &Environment,
        directory: &Path,
        refs: &Refs,
        odb: &Odb,
        out: &mut dyn std::io::Write,
        err: &mut dyn std::io::Write,
    ) -> Result<()> {
        let mut session = open_session(repository, environment, directory, refs, odb, out, err)?;
        state::apply_autostash_ref(&mut session)
    }

    /// Reads and deletes `MERGE_AUTOSTASH` before a reset that would otherwise see it.
    pub fn take_merge_autostash(
        repository: &Repository,
        environment: &Environment,
        odb: &Odb,
        refs: &Refs,
    ) -> Result<Option<Oid>> {
        match refs.resolve(b"MERGE_AUTOSTASH")? {
            crate::refs::Resolution::Found { oid, .. } => {
                let update = crate::refs::RefUpdate {
                    name: b"MERGE_AUTOSTASH".to_vec(),
                    new: Some(crate::refs::NewValue::Deleted),
                    old: None,
                    symbolic: crate::refs::SymbolicPolicy::Replace,
                    log: crate::refs::LogPolicy::Never,
                    message: Vec::new(),
                };
                let context = crate::refs::UpdateContext { repository, environment, odb };
                // Upstream ignores the deletion too; the oid is then applied and the ref removed.
                let _ = refs.update(vec![update], &context);
                Ok(Some(oid))
            }
            _ => Ok(None),
        }
    }

    /// Restores an autostash taken by [`take_merge_autostash`].
    pub fn restore_merge_autostash(
        repository: &Repository,
        environment: &Environment,
        directory: &Path,
        refs: &Refs,
        odb: &Odb,
        oid: Oid,
        out: &mut dyn std::io::Write,
        err: &mut dyn std::io::Write,
    ) -> Result<()> {
        let update = crate::refs::RefUpdate {
            name: b"MERGE_AUTOSTASH".to_vec(),
            new: Some(crate::refs::NewValue::Oid(oid)),
            old: None,
            symbolic: crate::refs::SymbolicPolicy::Replace,
            log: crate::refs::LogPolicy::Never,
            message: Vec::new(),
        };
        let context = crate::refs::UpdateContext { repository, environment, odb };
        refs.update(vec![update], &context)?;
        let mut session = open_session(repository, environment, directory, refs, odb, out, err)?;
        state::apply_autostash_ref(&mut session)
    }

    /// The `reset --merge` state: whether `MERGE_HEAD` exists.
    pub fn merge_head_exists(repository: &Repository) -> bool {
        std::fs::symlink_metadata(repository.git_dir.join("MERGE_HEAD")).is_ok()
    }

    fn open_session<'a, 'w>(
        repository: &'a Repository,
        environment: &'a Environment,
        directory: &'a Path,
        refs: &'a Refs,
        odb: &'a Odb,
        out: &'w mut dyn std::io::Write,
        err: &'w mut dyn std::io::Write,
    ) -> Result<Session<'a, 'w>> {
        let comment_line = stripspace::comment_marker(&repository.config)?;
        let ident_settings = IdentSettings::from_config(&repository.config)?;
        let index_path = Index::path(repository, environment, directory);
        let names = ObjectNames::new(repository, environment, directory, refs, odb);
        let writer = loose::Writer::open(odb, &repository.config, environment)?;
        Ok(Session {
            repository,
            environment,
            child_environment: environment.clone(),
            directory,
            refs,
            odb,
            names,
            index_path,
            options: Options::default(),
            settings: Settings::load(&repository.config, None)?,
            comment_line,
            ident_settings,
            writer,
            hash: repository.format.hash,
            merge_msg: Vec::new(),
            out,
            err,
        })
    }
}
