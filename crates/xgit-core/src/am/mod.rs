//! `git am`: apply patches from a mailbox. Ported from upstream `builtin/am.c`.

mod flow;
mod git;
mod mail;
mod patch;
mod state;

use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::advice::Advice;
use crate::config::Config;
use crate::environment::Environment;
use crate::error::errno_text;
use crate::ident::IdentSettings;
use crate::mailinfo::QuotedCr;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::repository::Repository;
use crate::{Error, Result};

use git::Git;
pub use mail::PatchFormat;

/// What `--keep` asks mailinfo to keep.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keep {
    False,
    True,
    NonPatch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signoff {
    False,
    True,
    Explicit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scissors {
    Unset,
    False,
    True,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmptyAction {
    Stop,
    Drop,
    Keep,
}

/// A resume or query mode; the command runs exactly one of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resume {
    False,
    Apply,
    Resolved,
    Skip,
    Abort,
    Quit,
    ShowPatchRaw,
    ShowPatchDiff,
    AllowEmpty,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignCommit {
    Off,
    DefaultKey,
    Key(Vec<u8>),
}

/// Options from the command line. `None` fields were not given and keep the loaded or
/// configured value.
#[derive(Clone, Debug)]
pub struct Options {
    pub interactive: bool,
    pub no_verify: bool,
    pub binary: bool,
    pub threeway: Option<bool>,
    pub quiet: Option<bool>,
    pub signoff: Option<Signoff>,
    pub utf8: Option<bool>,
    pub keep: Option<Keep>,
    pub message_id: Option<bool>,
    pub keep_cr: Option<bool>,
    pub scissors: Option<bool>,
    pub quoted_cr: Option<QuotedCr>,
    pub apply_opts: Vec<Vec<u8>>,
    pub patch_format: PatchFormat,
    pub resolvemsg: Option<Vec<u8>>,
    pub resume: Resume,
    pub committer_date_is_author_date: bool,
    pub ignore_date: bool,
    pub rerere_autoupdate: Option<bool>,
    pub sign_commit: Option<SignCommit>,
    pub empty: EmptyAction,
    pub rebasing: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            interactive: false,
            no_verify: false,
            binary: false,
            threeway: None,
            quiet: None,
            signoff: None,
            utf8: None,
            keep: None,
            message_id: None,
            keep_cr: None,
            scissors: None,
            quoted_cr: None,
            apply_opts: Vec::new(),
            patch_format: PatchFormat::Unknown,
            resolvemsg: None,
            resume: Resume::False,
            committer_date_is_author_date: false,
            ignore_date: false,
            rerere_autoupdate: None,
            sign_commit: None,
            empty: EmptyAction::Stop,
            rebasing: false,
        }
    }
}

/// Everything one invocation of `am` uses.
pub struct Run<'a> {
    pub environment: &'a Environment,
    pub repository: &'a Repository,
    pub odb: &'a Odb,
    pub directory: &'a Path,
    pub prefix: &'a [u8],
    pub stdin: &'a mut dyn Read,
    pub stdout: &'a mut dyn Write,
    pub stderr: &'a mut dyn Write,
    pub stdin_is_terminal: bool,
    pub options: Options,
    pub arguments: Vec<Vec<u8>>,
}

pub(crate) struct State {
    pub dir: PathBuf,
    pub cur: i32,
    pub last: i32,
    pub author_name: Option<Vec<u8>>,
    pub author_email: Option<Vec<u8>>,
    pub author_date: Option<Vec<u8>>,
    pub msg: Option<Vec<u8>>,
    pub orig_commit: Option<Oid>,
    pub prec: usize,
    pub threeway: bool,
    pub quiet: bool,
    pub signoff: Signoff,
    pub utf8: bool,
    pub keep: Keep,
    pub message_id: bool,
    pub scissors: Scissors,
    pub quoted_cr: Option<QuotedCr>,
    pub apply_opts: Vec<Vec<u8>>,
    pub rerere_autoupdate: Option<bool>,
    pub rebasing: bool,
}

pub(crate) struct Session<'a> {
    pub environment: &'a Environment,
    pub repository: &'a Repository,
    pub odb: &'a Odb,
    pub config: &'a Config,
    pub directory: &'a Path,
    pub prefix: &'a [u8],
    pub stdin: &'a mut dyn Read,
    pub stdout: &'a mut dyn Write,
    pub stderr: &'a mut dyn Write,
    pub git: Git<'a>,
    pub state: State,
    pub interactive: bool,
    pub no_verify: bool,
    pub committer_date_is_author_date: bool,
    pub ignore_date: bool,
    pub resolvemsg: Option<Vec<u8>>,
    pub patch_format: PatchFormat,
    pub keep_cr: Option<bool>,
    pub empty_type: EmptyAction,
    pub advice: Advice,
    pub ident_settings: IdentSettings,
}

impl<'a> Session<'a> {
    pub fn say_out_line(&mut self, text: &[u8]) {
        if !self.state.quiet {
            let _ = self.stdout.write_all(text);
            let _ = self.stdout.write_all(b"\n");
        }
    }

    pub fn say_err_line(&mut self, text: &[u8]) {
        if !self.state.quiet {
            let _ = self.stderr.write_all(text);
            let _ = self.stderr.write_all(b"\n");
        }
    }

    pub fn out_line(&mut self, text: &[u8]) {
        let _ = self.stdout.write_all(text);
        let _ = self.stdout.write_all(b"\n");
    }

    pub fn err_line(&mut self, text: &[u8]) {
        let _ = self.stderr.write_all(text);
        let _ = self.stderr.write_all(b"\n");
    }

    pub fn state_path(&self, name: &str) -> PathBuf {
        state::path(&self.state.dir, name)
    }

    pub fn msgnum(&self) -> String {
        format!("{:0width$}", self.state.cur, width = self.state.prec)
    }

    pub fn append_signoff(&mut self) -> Result<()> {
        let Some(msg) = self.state.msg.as_mut() else { return Ok(()) };
        let ident = crate::commit::committer_name(self.environment, &self.ident_settings)?;
        let comment = crate::stripspace::comment_marker(self.config)?;
        crate::trailer::append_signoff(
            msg,
            0,
            false,
            self.config,
            self.environment,
            &comment,
            &ident,
        )
    }
}

fn load_state(dir: &Path, hash: crate::oid::HashKind, state: &mut State) -> Result<()> {
    state.cur = state::read_count(dir, "next")?
        .ok_or_else(|| Error::Fatal(b"state file 'next' does not exist".to_vec()))?;
    state.last = state::read_count(dir, "last")?
        .ok_or_else(|| Error::Fatal(b"state file 'last' does not exist".to_vec()))?;
    match state::read_author_script(dir)? {
        state::AuthorScript::Missing => {}
        state::AuthorScript::Fields { name, email, date } => {
            state.author_name = Some(name);
            state.author_email = Some(email);
            state.author_date = Some(date);
        }
    }
    state.msg = match std::fs::read(state::path(dir, "final-commit")) {
        Ok(data) => Some(data),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            let target = state::path(dir, "final-commit");
            return Err(Error::io("could not read", &target, &error));
        }
    };
    state.orig_commit = match state::read_trimmed(dir, "original-commit")? {
        Some(text) if !text.is_empty() => {
            let target = state::path(dir, "original-commit");
            Some(Oid::from_hex(hash, &text).ok_or_else(|| {
                let mut message = b"could not parse ".to_vec();
                message.extend_from_slice(target.as_os_str().as_bytes());
                Error::Fatal(message)
            })?)
        }
        _ => None,
    };
    state.threeway = state::read_trimmed(dir, "threeway")?.as_deref() == Some(b"t");
    state.quiet = state::read_trimmed(dir, "quiet")?.as_deref() == Some(b"t");
    state.signoff = if state::read_trimmed(dir, "sign")?.as_deref() == Some(b"t") {
        Signoff::True
    } else {
        Signoff::False
    };
    state.utf8 = state::read_trimmed(dir, "utf8")?.as_deref() == Some(b"t");
    state.rerere_autoupdate = if state::exists(&state::path(dir, "rerere-autoupdate")) {
        Some(state::read_trimmed(dir, "rerere-autoupdate")?.as_deref() == Some(b"t"))
    } else {
        None
    };
    state.keep = match state::read_trimmed(dir, "keep")?.as_deref() {
        Some(b"t") => Keep::True,
        Some(b"b") => Keep::NonPatch,
        _ => Keep::False,
    };
    state.message_id = state::read_trimmed(dir, "messageid")?.as_deref() == Some(b"t");
    state.scissors = match state::read_trimmed(dir, "scissors")?.as_deref() {
        Some(b"t") => Scissors::True,
        Some(b"f") => Scissors::False,
        _ => Scissors::Unset,
    };
    state.quoted_cr = match state::read_trimmed(dir, "quoted-cr")? {
        Some(text) if !text.is_empty() => {
            let parsed = QuotedCr::parse(&text).ok_or_else(|| {
                let target = state::path(dir, "quoted-cr");
                let mut message = b"could not parse ".to_vec();
                message.extend_from_slice(target.as_os_str().as_bytes());
                Error::Fatal(message)
            })?;
            Some(parsed)
        }
        _ => None,
    };
    state.apply_opts = match state::read_trimmed(dir, "apply-opt")? {
        Some(text) if !text.is_empty() => {
            state::dequote_argv(&text).ok_or_else(|| {
                let target = state::path(dir, "apply-opt");
                let mut message = b"could not parse ".to_vec();
                message.extend_from_slice(target.as_os_str().as_bytes());
                Error::Fatal(message)
            })?
        }
        _ => Vec::new(),
    };
    state.rebasing = state::exists(&state::path(dir, "rebasing"));
    Ok(())
}

pub fn run(run: Run<'_>) -> Result<u8> {
    let Run {
        environment,
        repository,
        odb,
        directory,
        prefix,
        stdin,
        stdout,
        stderr,
        stdin_is_terminal,
        options,
        arguments,
    } = run;
    let config = &repository.config;
    let ident_settings = IdentSettings::from_config(config)?;
    let _ = crate::ident::committer_info(environment, &ident_settings, crate::ident::IdentFlags::STRICT)
        .map_err(crate::ident::report_failure)?;
    let git = Git::open(environment, repository, odb, directory)?;
    let dir = state::directory(repository);
    let in_progress = state::in_progress(&dir);
    let mut state = State {
        dir: dir.clone(),
        cur: 0,
        last: 0,
        author_name: None,
        author_email: None,
        author_date: None,
        msg: None,
        orig_commit: None,
        prec: 4,
        threeway: config.flag("am.threeway")?.unwrap_or(false),
        quiet: false,
        signoff: Signoff::False,
        utf8: true,
        keep: Keep::False,
        message_id: config.flag("am.messageid")?.unwrap_or(false),
        scissors: Scissors::Unset,
        quoted_cr: None,
        apply_opts: Vec::new(),
        rerere_autoupdate: None,
        rebasing: false,
    };
    if in_progress {
        load_state(&dir, repository.format.hash, &mut state)?;
    }
    if let Some(value) = options.threeway {
        state.threeway = value;
    }
    if let Some(value) = options.quiet {
        state.quiet = value;
    }
    if let Some(value) = options.signoff {
        state.signoff = value;
    }
    if let Some(value) = options.utf8 {
        state.utf8 = value;
    }
    if let Some(value) = options.keep {
        state.keep = value;
    }
    if let Some(value) = options.message_id {
        state.message_id = value;
    }
    if let Some(value) = options.scissors {
        state.scissors = if value { Scissors::True } else { Scissors::False };
    }
    if let Some(value) = options.quoted_cr {
        state.quoted_cr = Some(value);
    }
    if let Some(value) = options.rerere_autoupdate {
        state.rerere_autoupdate = Some(value);
    }
    state.apply_opts.extend(options.apply_opts.iter().cloned());
    if options.rebasing || state.rebasing {
        return Err(Error::unsupported("git am --rebasing"));
    }
    let configured_sign = match options.sign_commit {
        Some(SignCommit::Off) => None,
        Some(SignCommit::DefaultKey) => Some(Vec::new()),
        Some(SignCommit::Key(key)) => Some(key),
        None => {
            if config.flag("commit.gpgsign")?.unwrap_or(false) {
                Some(Vec::new())
            } else {
                None
            }
        }
    };
    if configured_sign.is_some() {
        return Err(Error::unsupported("signing commits with gpg"));
    }
    let advice = Advice::load(environment, config)?;
    let mut session = Session {
        environment,
        repository,
        odb,
        config,
        directory,
        prefix,
        stdin,
        stdout,
        stderr,
        git,
        state,
        interactive: options.interactive,
        no_verify: options.no_verify,
        committer_date_is_author_date: options.committer_date_is_author_date,
        ignore_date: options.ignore_date,
        resolvemsg: options.resolvemsg.clone(),
        patch_format: options.patch_format,
        keep_cr: options.keep_cr,
        empty_type: options.empty,
        advice,
        ident_settings,
    };
    if options.binary {
        let _ = session.stderr.write_all(
            b"The -b/--binary option has been a no-op for long time, and\n\
it will be removed. Please do not use it anymore.\n",
        );
    }
    let _ = session.git.load_index(&session.git.index_path())?;
    let mut resume = options.resume;
    if in_progress {
        if !arguments.is_empty() || (resume == Resume::False && !stdin_is_terminal) {
            let mut message = b"previous rebase directory ".to_vec();
            message.extend_from_slice(dir.as_os_str().as_bytes());
            message.extend_from_slice(b" still exists but mbox given.");
            return Err(Error::Fatal(message));
        }
        if resume == Resume::False {
            resume = Resume::Apply;
        }
        if options.signoff == Some(Signoff::Explicit) {
            session.append_signoff()?;
        }
    } else {
        if state::exists(&dir) && !session.state.rebasing {
            if matches!(resume, Resume::Abort | Resume::Quit) {
                state::remove_directory(&dir);
                return Ok(0);
            }
            let mut message = b"Stray ".to_vec();
            message.extend_from_slice(dir.as_os_str().as_bytes());
            message.extend_from_slice(b" directory found.\nUse \"git am --abort\" to remove it.");
            return Err(Error::Fatal(message));
        }
        if resume != Resume::False {
            return Err(Error::Fatal(
                b"Resolve operation not in progress, we are not resuming.".to_vec(),
            ));
        }
        let paths: Vec<Vec<u8>> = arguments
            .iter()
            .map(|argument| prefix_filename(prefix, argument))
            .collect();
        if session.interactive && paths.is_empty() {
            return Err(Error::Fatal(
                b"interactive mode requires patches on the command line".to_vec(),
            ));
        }
        flow::setup(&mut session, paths)?;
    }
    let result = flow::dispatch(&mut session, resume);
    let flush_out = session.stdout.flush();
    let _ = session.odb.notices().write_to(session.stderr);
    let _ = session.stderr.flush();
    let status = result?;
    if let Err(error) = flush_out
        && error.kind() != std::io::ErrorKind::BrokenPipe
    {
        return Err(Error::fatal(format!(
            "write failure on standard output: {}",
            errno_text(&error)
        )));
    }
    Ok(status)
}

pub fn prefix_filename(prefix: &[u8], argument: &[u8]) -> Vec<u8> {
    if prefix.is_empty() || argument.first() == Some(&b'/') {
        argument.to_vec()
    } else {
        let mut out = prefix.to_vec();
        out.extend_from_slice(argument);
        out
    }
}

pub fn path_bytes(path: &Path) -> &[u8] {
    path.as_os_str().as_bytes()
}
