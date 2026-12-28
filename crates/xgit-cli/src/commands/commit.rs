//! `git commit`: record changes to the repository.
//!
//! Behavior follows upstream `builtin/commit.c`.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use xgit_core::advice::{Advice, Topic};
use xgit_core::cache_tree::{self, Answer, WriteFlags};
use xgit_core::commit::{
    self, CleanupMode, SummaryFlags, append_cut_line, body, cleanup_message, cleanup_mode,
    committer_ident_sufficiently_given, committer_name, commit_subject_length, determine_author_info,
    first_subject_line, format_subject, ident_cmp, ignored_log_message_bytes, message_is_empty,
    show_ident_date, sign_commit, template_untouched,
};
use xgit_core::commit_object::{self, Commit};
use xgit_core::config::{Config, Origin, Scope};
use xgit_core::convert::Precompose;
use xgit_core::editor;
use xgit_core::environment::Environment;
use xgit_core::error::errno_text;
use xgit_core::hooks::{self, Hooks, Place, RunOptions};
use xgit_core::ident::{self, IdentFlags, IdentSettings};
use xgit_core::index::{
    AddOptions, Entry, FullIndex, Index, RefreshOptions, Stage, Storage, Worktree, WritePolicy,
};
use xgit_core::lockfile::Lock;
use xgit_core::wt_status::{Format, Status, Whence};
use xgit_core::loose;
use xgit_core::object::ObjectKind;
use xgit_core::object_name::{Answer as NameAnswer, Hint, ObjectNames, Options as NameOptions};
use xgit_core::odb::{Notices, Odb};
use xgit_core::oid::{HashKind, Oid};
use xgit_core::pathspec::{Global, Magic, Match, ParseFlags, ParseOptions, Pathspec};
use xgit_core::refs::{
    LogPolicy, NewValue, OldValue, RefUpdate, Refs, Resolution, SymbolicPolicy, UpdateContext,
};
use xgit_core::repository::Repository;
use xgit_core::revwalk::Walk;
use xgit_core::tempfile;
use xgit_core::trailer;
use xgit_core::tree::{self, Mode, Visit};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{self, Event, Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    GroupMessage,
    GroupContents,
    Quiet,
    Verbose,
    File,
    Author,
    Date,
    Message,
    ReeditMessage,
    ReuseMessage,
    Fixup,
    Squash,
    ResetAuthor,
    Trailer,
    Signoff,
    Template,
    Edit,
    Cleanup,
    Status,
    GpgSign,
    All,
    Include,
    Interactive,
    Patch,
    Unified,
    InterhunkContext,
    Only,
    NoVerify,
    DryRun,
    Short,
    Branch,
    AheadBehind,
    Porcelain,
    Long,
    Null,
    Amend,
    NoPostRewrite,
    UntrackedFiles,
    PathspecFromFile,
    PathspecFileNul,
    AllowEmpty,
    AllowEmptyMessage,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git commit [-a | --interactive | --patch] [-s] [-v] [-u[<mode>]] [--amend]\n\
              \x20          [--dry-run] [(-c | -C | --squash) <commit> | --fixup [(amend|reword):]<commit>]\n\
              \x20          [-F <file> | -m <msg>] [--reset-author] [--allow-empty]\n\
              \x20          [--allow-empty-message] [--no-verify] [-e] [--author=<author>]\n\
              \x20          [--date=<date>] [--cleanup=<mode>] [--[no-]status]\n\
              \x20          [-i | -o] [--pathspec-from-file=<file> [--pathspec-file-nul]]\n\
              \x20          [(--trailer <token>[(=|:)<value>])...] [-S[<keyid>]]\n\
              \x20          [--] [<pathspec>...]"],
    options: &[
        Opt::new(Id::Quiet, "q", "quiet", "suppress summary after successful commit"),
        Opt::new(Id::Verbose, "v", "verbose", "show diff in commit message template"),
        Opt::group(Id::GroupMessage, "Commit message options"),
        Opt::new(Id::File, "F", "file", "read message from file").takes("file"),
        Opt::new(Id::Author, "", "author", "override author for commit").takes("author"),
        Opt::new(Id::Date, "", "date", "override date for commit").takes("date"),
        Opt::new(Id::Message, "m", "message", "commit message").takes("message"),
        Opt::new(Id::ReeditMessage, "c", "reedit-message", "reuse and edit message from specified commit").takes("commit"),
        Opt::new(Id::ReuseMessage, "C", "reuse-message", "reuse message from specified commit").takes("commit"),
        Opt::new(Id::Fixup, "", "fixup", "use autosquash formatted message to fixup or amend/reword specified commit").takes("[(amend|reword):]commit"),
        Opt::new(Id::Squash, "", "squash", "use autosquash formatted message to squash specified commit").takes("commit"),
        Opt::new(Id::ResetAuthor, "", "reset-author", "the commit is authored by me now (used with -C/-c/--amend)"),
        Opt::new(Id::Trailer, "", "trailer", "add custom trailer(s)").takes("trailer"),
        Opt::new(Id::Signoff, "s", "signoff", "add a Signed-off-by trailer"),
        Opt::new(Id::Template, "t", "template", "use specified template file").takes("file"),
        Opt::new(Id::Edit, "e", "edit", "force edit of commit"),
        Opt::new(Id::Cleanup, "", "cleanup", "how to strip spaces and #comments from message").takes("mode"),
        Opt::new(Id::Status, "", "status", "include status in commit message template"),
        Opt::new(Id::GpgSign, "S", "gpg-sign", "GPG sign commit").may_take("key-id"),
        Opt::group(Id::GroupContents, "Commit contents options"),
        Opt::new(Id::All, "a", "all", "commit all changed files"),
        Opt::new(Id::Include, "i", "include", "add specified files to index for commit"),
        Opt::new(Id::Interactive, "", "interactive", "interactively add files"),
        Opt::new(Id::Patch, "p", "patch", "interactively add changes"),
        Opt::new(Id::Unified, "U", "unified", "generate diffs with <n> lines context").takes("n").no_negation(),
        Opt::new(Id::InterhunkContext, "", "inter-hunk-context", "show context between diff hunks up to the specified number of lines").takes("n").no_negation(),
        Opt::new(Id::Only, "o", "only", "commit only specified files"),
        Opt::new(Id::NoVerify, "n", "no-verify", "bypass pre-commit and commit-msg hooks"),
        Opt::new(Id::DryRun, "", "dry-run", "show what would be committed"),
        Opt::new(Id::Short, "", "short", "show status concisely"),
        Opt::new(Id::Branch, "", "branch", "show branch information"),
        Opt::new(Id::AheadBehind, "", "ahead-behind", "compute full ahead/behind values"),
        Opt::new(Id::Porcelain, "", "porcelain", "machine-readable output"),
        Opt::new(Id::Long, "", "long", "show status in long format (default)"),
        Opt::new(Id::Null, "z", "null", "terminate entries with NUL"),
        Opt::new(Id::Amend, "", "amend", "amend previous commit"),
        Opt::new(Id::NoPostRewrite, "", "no-post-rewrite", "bypass post-rewrite hook"),
        Opt::new(Id::UntrackedFiles, "u", "untracked-files", "show untracked files, optional modes: all, normal, no. (Default: all)").may_take("mode"),
        Opt::new(Id::PathspecFromFile, "", "pathspec-from-file", "read pathspec from file").takes("file"),
        Opt::new(Id::PathspecFileNul, "", "pathspec-file-nul", "with --pathspec-from-file, pathspec elements are separated with NUL character"),
        Opt::new(Id::AllowEmpty, "", "allow-empty", "ok to record an empty change").hidden(),
        Opt::new(Id::AllowEmptyMessage, "", "allow-empty-message", "ok to record a change with an empty message").hidden(),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

struct Cli {
    quiet: i64,
    verbose: i64,
    message: Vec<u8>,
    have_option_m: bool,
    logfile: Option<Vec<u8>>,
    author: Option<Vec<u8>>,
    date: Option<Vec<u8>>,
    edit_message: Option<Vec<u8>>,
    use_message: Option<Vec<u8>>,
    fixup_message: Option<Vec<u8>>,
    squash_message: Option<Vec<u8>>,
    reset_author: bool,
    trailers: Vec<Vec<u8>>,
    signoff: bool,
    template: Option<Vec<u8>>,
    edit_flag: i64,
    cleanup_arg: Option<Vec<u8>>,
    status_explicit: Option<bool>,
    gpg_sign_explicit: Option<Option<Vec<u8>>>,
    all: bool,
    include: bool,
    interactive: bool,
    patch: bool,
    unified: i32,
    interhunk_context: i32,
    only: bool,
    no_verify: bool,
    dry_run: bool,
    status_format: Format,
    branch: Option<bool>,
    ahead_behind: Option<bool>,
    null: bool,
    amend: bool,
    no_post_rewrite: bool,
    untracked_files: Option<Vec<u8>>,
    pathspec_from_file: Option<Vec<u8>>,
    pathspec_file_nul: bool,
    allow_empty: bool,
    allow_empty_message: bool,
}

impl Cli {
    fn new() -> Self {
        Self {
            quiet: 0,
            verbose: -1,
            message: Vec::new(),
            have_option_m: false,
            logfile: None,
            author: None,
            date: None,
            edit_message: None,
            use_message: None,
            fixup_message: None,
            squash_message: None,
            reset_author: false,
            trailers: Vec::new(),
            signoff: false,
            template: None,
            edit_flag: -1,
            cleanup_arg: None,
            status_explicit: None,
            gpg_sign_explicit: None,
            all: false,
            include: false,
            interactive: false,
            patch: false,
            unified: -1,
            interhunk_context: -1,
            only: false,
            no_verify: false,
            dry_run: false,
            status_format: Format::None,
            branch: None,
            ahead_behind: None,
            null: false,
            amend: false,
            no_post_rewrite: false,
            untracked_files: None,
            pathspec_from_file: None,
            pathspec_file_nul: false,
            allow_empty: false,
            allow_empty_message: false,
        }
    }

    fn fold(&mut self, event: &Event<Id>) -> Result<()> {
        let value = event.value.as_deref().map(OsStr::as_bytes).unwrap_or_default().to_vec();
        let clear_value = |slot: &mut Option<Vec<u8>>| {
            if event.negated {
                *slot = None;
            } else {
                *slot = Some(value.clone());
            }
        };
        match event.id {
            Id::GroupMessage | Id::GroupContents => {}
            Id::Quiet => {
                if event.negated {
                    self.quiet = 0;
                } else {
                    if self.quiet < 0 {
                        self.quiet = 0;
                    }
                    self.quiet += 1;
                }
            }
            Id::Verbose => {
                if event.negated {
                    self.verbose = 0;
                } else {
                    if self.verbose < 0 {
                        self.verbose = 0;
                    }
                    self.verbose += 1;
                }
            }
            Id::File => clear_value(&mut self.logfile),
            Id::Author => clear_value(&mut self.author),
            Id::Date => clear_value(&mut self.date),
            Id::Message => {
                if event.negated {
                    self.have_option_m = false;
                    self.message.clear();
                } else {
                    self.have_option_m = true;
                    if !self.message.is_empty() {
                        self.message.push(b'\n');
                    }
                    self.message.extend_from_slice(&value);
                    commit::complete_line(&mut self.message);
                }
            }
            Id::ReeditMessage => clear_value(&mut self.edit_message),
            Id::ReuseMessage => clear_value(&mut self.use_message),
            Id::Fixup => clear_value(&mut self.fixup_message),
            Id::Squash => clear_value(&mut self.squash_message),
            Id::ResetAuthor => self.reset_author = !event.negated,
            Id::Trailer => {
                if event.negated {
                    self.trailers.clear();
                } else {
                    self.trailers.push(value);
                }
            }
            Id::Signoff => self.signoff = !event.negated,
            Id::Template => clear_value(&mut self.template),
            Id::Edit => self.edit_flag = i64::from(!event.negated),
            Id::Cleanup => clear_value(&mut self.cleanup_arg),
            Id::Status => self.status_explicit = Some(!event.negated),
            Id::GpgSign => {
                self.gpg_sign_explicit = Some(if event.negated {
                    None
                } else {
                    Some(event.value.as_deref().map(OsStr::as_bytes).unwrap_or_default().to_vec())
                });
            }
            Id::All => self.all = !event.negated,
            Id::Include => self.include = !event.negated,
            Id::Interactive => self.interactive = !event.negated,
            Id::Patch => self.patch = !event.negated,
            Id::Unified => {
                self.unified = options::small_integer("option `unified'", event.value.as_deref())?;
            }
            Id::InterhunkContext => {
                self.interhunk_context =
                    options::small_integer("option `inter-hunk-context'", event.value.as_deref())?;
            }
            Id::Only => self.only = !event.negated,
            Id::NoVerify => self.no_verify = !event.negated,
            Id::DryRun => self.dry_run = !event.negated,
            Id::Short => self.status_format = if event.negated { Format::None } else { Format::Short },
            Id::Branch => self.branch = Some(!event.negated),
            Id::AheadBehind => self.ahead_behind = Some(!event.negated),
            Id::Porcelain => self.status_format = if event.negated { Format::None } else { Format::Porcelain },
            Id::Long => self.status_format = if event.negated { Format::None } else { Format::Long },
            Id::Null => self.null = !event.negated,
            Id::Amend => self.amend = !event.negated,
            Id::NoPostRewrite => self.no_post_rewrite = !event.negated,
            Id::UntrackedFiles => {
                self.untracked_files = if event.negated {
                    None
                } else {
                    Some(
                        event
                            .value
                            .as_deref()
                            .map(OsStr::as_bytes)
                            .unwrap_or(b"all")
                            .to_vec(),
                    )
                };
            }
            Id::PathspecFromFile => clear_value(&mut self.pathspec_from_file),
            Id::PathspecFileNul => self.pathspec_file_nul = !event.negated,
            Id::AllowEmpty => self.allow_empty = !event.negated,
            Id::AllowEmptyMessage => self.allow_empty_message = !event.negated,
        }
        Ok(())
    }
}

fn write_stderr(bytes: &[u8]) {
    let _ = io::stderr().lock().write_all(bytes);
}



fn prefix_filename(prefix: &[u8], argument: &[u8], dash_is_stdin: bool) -> Vec<u8> {
    if dash_is_stdin && argument == b"-" {
        return b"-".to_vec();
    }
    if prefix.is_empty() || argument.first() == Some(&b'/') {
        argument.to_vec()
    } else {
        [prefix, argument].concat()
    }
}

fn missing_file(path: &[u8]) -> bool {
    !Path::new(OsStr::from_bytes(path)).exists()
}

fn cli_filename(prefix: &[u8], value: Option<Vec<u8>>) -> Option<Vec<u8>> {
    let value = value?;
    let optional = value.strip_prefix(b":(optional)").map(|rest| rest.to_vec());
    let raw = optional.clone().unwrap_or(value);
    let path = prefix_filename(prefix, &raw, true);
    if optional.is_some() && missing_file(&path) {
        return None;
    }
    Some(path)
}

fn config_template(environment: &Environment, config: &Config) -> Result<Option<Vec<u8>>> {
    let Some(entry) = config.get("commit.template") else { return Ok(None) };
    Ok(entry.path(environment)?.map(|path| path.as_os_str().as_bytes().to_vec()))
}

fn incompatible(options: &[(&str, bool)]) -> Result<()> {
    let selected: Vec<&str> = options.iter().filter(|(_, used)| *used).map(|(name, _)| *name).collect();
    let text = match selected.as_slice() {
        [] | [_] => return Ok(()),
        [a, b] => format!("options '{a}' and '{b}' cannot be used together"),
        [a, b, c] => format!("options '{a}', '{b}', and '{c}' cannot be used together"),
        [a, b, c, d] => format!("options '{a}', '{b}', '{c}', and '{d}' cannot be used together"),
        _ => return Ok(()),
    };
    Err(Error::Fatal(text.into_bytes()))
}

fn lookup_commit(
    names: &ObjectNames<'_>,
    odb: &Odb,
    name: &[u8],
) -> Result<Option<(Oid, xgit_core::odb::Object)>> {
    let options = NameOptions { hint: Hint::Committish, ..NameOptions::default() };
    let oid = match names.resolve(name, &options) {
        Ok(NameAnswer::Found(named)) => named.oid,
        Err(error @ Error::Unsupported(_)) => return Err(error),
        Ok(_) => return Ok(None),
        Err(_) => return Ok(None),
    };
    match odb.read_peeled(&oid, ObjectKind::Commit) {
        Ok(Some(pair)) => Ok(Some(pair)),
        Ok(None) => Ok(None),
        Err(xgit_core::odb::ReadError::Failed(error)) => Err(error),
        Err(xgit_core::odb::ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
    }
}

fn read_commit_message(names: &ObjectNames<'_>, odb: &Odb, name: &[u8]) -> Result<Vec<u8>> {
    match lookup_commit(names, odb, name)? {
        Some((_, object)) => Ok(object.data),
        None => Err(Error::Fatal([b"could not lookup commit '".as_slice(), name, b"'"].concat())),
    }
}

struct Head {
    oid: Oid,
    raw: Vec<u8>,
    commit: Commit,
}

fn read_head(refs: &Refs, odb: &Odb, hash: HashKind) -> Result<Option<Head>> {
    let Resolution::Found { oid, .. } = refs.resolve(b"HEAD")? else { return Ok(None) };
    let Some((peeled, object)) = odb.read_peeled(&oid, ObjectKind::Commit).map_err(read_error)? else {
        let info = odb.info(&oid).map_err(read_error)?;
        let kind = info.map_or("missing", |info| info.kind.name());
        let text = [b"object ".as_slice(), oid.to_string().as_bytes(), b" is a ", kind.as_bytes(), b", not a commit"].concat();
        return Err(Error::fatal(text));
    };
    let commit = Commit::parse(&object.data, hash).map_err(|_| Error::fatal("could not parse HEAD commit"))?;
    Ok(Some(Head { oid: peeled, raw: object.data, commit }))
}

fn read_error(error: xgit_core::odb::ReadError) -> Error {
    match error {
        xgit_core::odb::ReadError::Failed(error) => error,
        xgit_core::odb::ReadError::Corrupt(text) => Error::Fatal(text),
    }
}

fn find_author_by_nickname(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    refs: &Refs,
    directory: &Path,
    name: &[u8],
) -> Result<Vec<u8>> {
    let walk = Walk::new(odb, repository, environment, directory);
    let refs_list = refs.list(b"refs/")?;
    let mut heads: Vec<Oid> = refs_list.into_iter().map(|reference| reference.oid).collect();
    if let Resolution::Found { oid, .. } = refs.resolve(b"HEAD")? {
        heads.push(oid);
    }
    let needle = name;
    for oid in heads {
        let mut current = Some(oid);
        let mut seen = std::collections::HashSet::new();
        while let Some(commit_oid) = current {
            if !seen.insert(commit_oid) {
                break;
            }
            let Some((_, object)) = odb.read_peeled(&commit_oid, ObjectKind::Commit).map_err(read_error)? else { break };
            let commit = Commit::parse(&object.data, repository.format.hash)?;
            let split = ident::split_ident_line(&commit.author);
            if let Some(split) = split {
                let matches = split.name.windows(needle.len()).any(|window| window.eq_ignore_ascii_case(needle))
                    || split.mail.windows(needle.len()).any(|window| window.eq_ignore_ascii_case(needle));
                if matches {
                    let mut out = Vec::new();
                    out.extend_from_slice(split.name);
                    out.extend_from_slice(b" <");
                    out.extend_from_slice(split.mail);
                    out.push(b'>');
                    return Ok(out);
                }
            }
            let headers = xgit_core::commit_object::Headers::parse(&commit_oid, &object.data)?;
            current = headers.parents.first().copied();
        }
    }
    let _ = walk;
    Err(Error::Fatal(
        [b"--author '".as_slice(), name, b"' is not 'Name <email>' and matches no existing author"].concat(),
    ))
}


fn config_commit_verbose(config: &Config) -> Result<i64> {
    let Some(entry) = config.get("commit.verbose") else { return Ok(-1) };
    let Some(value) = entry.value.as_deref() else { return Ok(1) };
    if let Some(number) = xgit_core::config::parse_integer(value) {
        return Ok(number);
    }
    if let Some(flag) = xgit_core::config::parse_bool(value) {
        return Ok(if flag { 1 } else { 0 });
    }
    Err(Error::Fatal([b"bad numeric config value '".as_slice(), value, b"' for 'commit.verbose'".as_slice()].concat()))
}

struct Validated {
    cleanup_mode: CleanupMode,
    auto_comment_line: bool,
    use_editor: bool,
    include_status: bool,
    template_file: Option<Vec<u8>>,
    verbose: usize,
    cleanup_arg: Option<Vec<u8>>,
    use_message: Option<Vec<u8>>,
    use_message_buffer: Option<Vec<u8>>,
    author_message: Option<(Vec<u8>, Vec<u8>)>,
    fixup_message: Option<Vec<u8>>,
    fixup_commit: Option<Vec<u8>>,
    fixup_prefix: &'static str,
    squash_message: Option<Vec<u8>>,
    force_author: Option<Vec<u8>>,
    force_date: Option<Vec<u8>>,
    sign_commit: Option<Vec<u8>>,
    fixup_display: Option<Vec<u8>>,
}

fn check_fixup_reword(
    whence: Whence,
    positional: &[OsString],
    cli: &Cli,
) -> Result<()> {
    if whence != Whence::Commit {
        return Err(Error::fatal(if whence == Whence::Merge {
            "You are in the middle of a merge -- cannot reword."
        } else {
            "You are in the middle of a cherry-pick -- cannot reword."
        }));
    }
    if let Some(path) = positional.first() {
        return Err(Error::Fatal(
            [b"reword option of '--fixup' and path '".as_slice(), path.as_bytes(), b"' cannot be used together"].concat(),
        ));
    }
    if cli.patch || cli.interactive || cli.all || cli.include || cli.only {
        return Err(Error::fatal(
            "reword option of '--fixup' and '--patch/--interactive/--all/--include/--only' cannot be used together",
        ));
    }
    Ok(())
}

fn same_path(a: &Path, b: &Path) -> bool {
    if xgit_core::config::normalize_path(a) == xgit_core::config::normalize_path(b) {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn config_scope_arg(
    repository: &Repository,
    environment: &Environment,
    path: &[u8],
    scope: Scope,
) -> Vec<u8> {
    let path_buf = Path::new(OsStr::from_bytes(path));
    let notices = Notices::default();
    let system = xgit_core::config::system_config_path(environment);
    let global = xgit_core::config::global_config_file(environment, &notices);
    let local = repository.git_dir.join("config");
    let worktree = repository.common_dir.join("config.worktree");
    if scope == Scope::System {
        let writable = fs::metadata(&system).map(|meta| !meta.permissions().readonly()).unwrap_or(false);
        if !writable {
            return b"--global ".to_vec();
        }
    }
    if same_path(path_buf, &system) {
        return b"--system ".to_vec();
    }
    if let Some(global) = global
        && same_path(path_buf, &global)
    {
        return b"--global ".to_vec();
    }
    if same_path(path_buf, &local) {
        return Vec::new();
    }
    if same_path(path_buf, &worktree) {
        return b"--worktree ".to_vec();
    }
    let mut display = path.to_vec();
    if let Some(home) = environment.get("HOME") {
        let home = home.as_bytes();
        if display.starts_with(home) && display.get(home.len()) == Some(&b'/') {
            display = [b"~/".as_slice(), &display[home.len() + 1..]].concat();
        }
    }
    let mut out = b"--file ".to_vec();
    if display.iter().all(|&byte| byte.is_ascii_alphanumeric() || b"~_./+-".contains(&byte)) {
        out.extend_from_slice(&display);
    } else {
        xgit_core::quote::shell(&display, &mut out);
    }
    out.push(b' ');
    out
}

fn emit_advice(text: &[u8]) {
    let body = text.strip_suffix(b"\n").unwrap_or(text);
    for line in body.split(|&byte| byte == b'\n') {
        let mut out = b"hint: ".to_vec();
        out.extend_from_slice(line);
        out.push(b'\n');
        write_stderr(&out);
    }
}

fn warn_auto_comment_char(
    repository: &Repository,
    environment: &Environment,
    config: &Config,
) -> Result<bool> {
    struct Item {
        path: Vec<u8>,
        scope: Scope,
        key_id: u8,
    }
    let mut auto = false;
    let mut last_key_id = 0u8;
    let mut auto_set_in_file = false;
    let mut items: Vec<Item> = Vec::new();
    let mut seen: BTreeMap<(Vec<u8>, u8), u8> = BTreeMap::new();
    for entry in config.entries() {
        let key_id = if entry.key.as_slice() == b"core.commentchar" {
            0
        } else if entry.key.as_slice() == b"core.commentstring" {
            1
        } else {
            continue;
        };
        let is_auto = entry.value.as_deref() == Some(b"auto");
        last_key_id = key_id;
        auto = is_auto;
        if let Origin::File { path, .. } = &entry.origin {
            auto_set_in_file = is_auto;
            let path = path.as_os_str().as_bytes().to_vec();
            let key = (path.clone(), key_id);
            match seen.get_mut(&key) {
                Some(count) => *count = 2,
                None => {
                    seen.insert(key, 1);
                    items.push(Item { path, scope: entry.scope, key_id });
                }
            }
        }
    }
    if !auto {
        return Ok(false);
    }
    if environment.flag("GIT_AUTO_COMMENT_CHAR_CONFIG_WARNING_GIVEN", false)? {
        return Ok(true);
    }
    let key_name = if last_key_id == 0 { "core.commentChar" } else { "core.commentString" };
    let warning = format!(
        "warning: Support for '{key_name}=auto' is deprecated and will be removed in Git 3.0\n"
    );
    write_stderr(warning.as_bytes());
    if auto_set_in_file {
        let mut first = String::from("\nTo use the default comment string (#) please run\n\n");
        for item in &items {
            first.push_str("    git config unset ");
            let scope = config_scope_arg(repository, environment, &item.path, item.scope);
            first.push_str(&String::from_utf8_lossy(&scope));
            if seen.get(&(item.path.clone(), item.key_id)).copied().unwrap_or(0) == 2 {
                first.push_str("--all ");
            }
            first.push_str(if item.key_id == 0 { "core.commentChar" } else { "core.commentString" });
            first.push('\n');
        }
        emit_advice(first.as_bytes());
        if let Some(last) = items.last() {
            let key_name =
                if last_key_id == 0 { "core.commentChar" } else { "core.commentString" };
            let mut second = String::from("\nTo set a custom comment string please run\n\n    git config set ");
            let scope = config_scope_arg(repository, environment, &last.path, last.scope);
            second.push_str(&String::from_utf8_lossy(&scope));
            second.push_str(key_name);
            second.push_str(" <comment string>\n\nwhere '<comment string>' is the string you wish to use.\n");
            emit_advice(second.as_bytes());
        }
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn validate_options(
    cli: &mut Cli,
    config: &Config,
    environment: &Environment,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    directory: &Path,
    current_head: Option<&Head>,
    whence: Whence,
    positional: &[OsString],
    status: &mut Status<'_>,
) -> Result<Validated> {
    let names = ObjectNames::new(repository, environment, directory, refs, odb);
    let mut include_status = config.flag("commit.status")?.unwrap_or(true);
    if let Some(explicit) = cli.status_explicit {
        include_status = explicit;
    }
    let mut template_file = cli.template.clone().or(config_template(environment, config)?);
    let sign_commit = match &cli.gpg_sign_explicit {
        Some(chosen) => chosen.clone(),
        None => {
            if config.flag("commit.gpgsign")?.unwrap_or(false) {
                Some(Vec::new())
            } else {
                None
            }
        }
    };
    let config_verbose = config_commit_verbose(config)?;
    let verbose_value = if cli.verbose == -1 {
        if config_verbose < 0 { 0 } else { config_verbose }
    } else {
        cli.verbose
    };
    let verbose = usize::try_from(verbose_value.max(0)).unwrap_or(usize::MAX);

    let mut force_author = cli.author.clone();
    if let Some(author) = &force_author
        && !author.contains(&b'>')
    {
        force_author = Some(find_author_by_nickname(
            repository,
            environment,
            odb,
            refs,
            directory,
            author,
        )?);
    }
    if force_author.is_some() && cli.reset_author {
        return Err(Error::fatal("options '--reset-author' and '--author' cannot be used together"));
    }
    let mut use_editor = true;
    if cli.logfile.is_some() || cli.have_option_m || cli.use_message.is_some() {
        use_editor = false;
    }
    if cli.amend && current_head.is_none() {
        return Err(Error::fatal("You have nothing to amend."));
    }
    if cli.amend && whence != Whence::Commit {
        return Err(Error::fatal(match whence {
            Whence::Merge => "You are in the middle of a merge -- cannot amend.",
            Whence::CherryPickSingle | Whence::CherryPickMulti => {
                "You are in the middle of a cherry-pick -- cannot amend."
            }
            Whence::RebasePick => "You are in the middle of a rebase -- cannot amend.",
            Whence::Commit => "",
        }));
    }
    if cli.fixup_message.is_some() && cli.squash_message.is_some() {
        return Err(Error::fatal("options '--squash' and '--fixup' cannot be used together"));
    }
    incompatible(&[
        ("-C", cli.use_message.is_some()),
        ("-c", cli.edit_message.is_some()),
        ("-F", cli.logfile.is_some()),
        ("--fixup", cli.fixup_message.is_some()),
    ])?;
    incompatible(&[
        ("-m", cli.have_option_m),
        ("-c", cli.edit_message.is_some()),
        ("-C", cli.use_message.is_some()),
        ("-F", cli.logfile.is_some()),
    ])?;
    if cli.use_message.is_some()
        || cli.edit_message.is_some()
        || cli.logfile.is_some()
        || cli.fixup_message.is_some()
        || cli.have_option_m
    {
        template_file = None;
    }
    let mut use_message = cli.use_message.clone();
    if let Some(edit) = &cli.edit_message {
        use_message = Some(edit.clone());
    }
    if cli.amend && use_message.is_none() && cli.fixup_message.is_none() {
        use_message = Some(b"HEAD".to_vec());
    }
    if use_message.is_none()
        && !whence.is_cherry_pick()
        && !whence.is_rebase()
        && cli.reset_author
    {
        return Err(Error::fatal("--reset-author can be used only with -C, -c or --amend."));
    }
    let mut use_message_buffer = None;
    let mut author_message = None;
    if let Some(name) = &use_message {
        let buffer = read_commit_message(&names, odb, name)?;
        if !cli.reset_author {
            author_message = Some((name.clone(), buffer.clone()));
        }
        use_message_buffer = Some(buffer);
    }
    if (whence.is_cherry_pick() || whence.is_rebase()) && !cli.reset_author {
        let buffer = read_commit_message(&names, odb, b"CHERRY_PICK_HEAD")?;
        author_message = Some((b"CHERRY_PICK_HEAD".to_vec(), buffer));
    }
    if cli.patch {
        cli.interactive = true;
    }
    incompatible(&[
        ("-i/--include", cli.include),
        ("-o/--only", cli.only),
        ("-a/--all", cli.all),
        ("--interactive/-p/--patch", cli.interactive),
    ])?;

    let mut fixup_message = cli.fixup_message.clone();
    let mut fixup_commit = None;
    let mut fixup_prefix: &'static str = "fixup";
    let mut fixup_display = None;
    if let Some(raw) = fixup_message.clone() {
        let alpha = raw.iter().position(|byte| !byte.is_ascii_alphabetic()).unwrap_or(raw.len());
        if alpha > 0 && raw.get(alpha) == Some(&b':') {
            let name = raw[..alpha].to_vec();
            let commit = raw[alpha + 1..].to_vec();
            fixup_commit = Some(commit);
            if name == b"amend" || name == b"reword" {
                fixup_prefix = "amend";
                cli.allow_empty = true;
                fixup_display = Some(name.clone());
                fixup_message = Some(name.clone());
                if name == b"reword" {
                    check_fixup_reword(whence, positional, cli)?;
                    cli.only = true;
                }
            } else {
                return Err(Error::Fatal(
                    [b"unknown option: --fixup=".as_slice(), &name, b":", &raw[alpha + 1..]].concat(),
                ));
            }
        } else {
            fixup_commit = Some(raw);
            fixup_prefix = "fixup";
            use_editor = false;
        }
    }
    if cli.edit_flag >= 0 {
        use_editor = cli.edit_flag != 0;
    }
    status.handle_untracked_files_arg(cli.untracked_files.as_deref())?;
    if cli.all
        && let Some(path) = positional.first()
    {
        return Err(Error::Fatal(
            [b"paths '".as_slice(), path.as_bytes(), b" ...' with -a does not make sense"].concat(),
        ));
    }
    if cli.status_format != Format::None || status.status_format != Format::None {
        cli.dry_run = true;
    }
    let cleanup_arg = cli
        .cleanup_arg
        .clone()
        .or_else(|| config.string("commit.cleanup").ok().flatten().map(<[u8]>::to_vec));
    Ok(Validated {
        cleanup_mode: CleanupMode::Space,
        auto_comment_line: false,
        use_editor,
        include_status,
        template_file,
        verbose,
        cleanup_arg,
        use_message,
        use_message_buffer,
        author_message,
        fixup_message,
        fixup_commit,
        fixup_prefix,
        squash_message: cli.squash_message.clone(),
        force_author,
        force_date: cli.date.clone(),
        sign_commit,
        fixup_display,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommitStyle {
    AsIs,
    Normal,
    Partial,
}

struct PreparedIndex {
    style: CommitStyle,
    index_file: PathBuf,
    index: Index,
    real_to_write: Option<(PathBuf, Index)>,
    temp_path: Option<PathBuf>,
}

impl PreparedIndex {
    fn refresh_after_hook(
        &mut self,
        repository: &Repository,
        environment: &Environment,
        odb: &Odb,
    ) -> Result<()> {
        let reloaded = Index::read_with_sparsity(
            repository,
            environment,
            odb,
            &self.index_file,
            FullIndex::NotRequired,
        )?;
        self.index = reloaded;
        if self.style == CommitStyle::Normal
            && let Some((_, real)) = &mut self.real_to_write
        {
            *real = self.index.clone();
        }
        Ok(())
    }

    fn cleanup(&mut self) {
        if let Some(path) = self.temp_path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn write_index_at(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    prefix: &[u8],
    worktree: &Worktree<'_>,
    index: &mut Index,
    path: &Path,
    failure: &str,
) -> Result<()> {
    let policy = WritePolicy::load(repository, environment, OsStr::from_bytes(prefix), odb.notices())?;
    let lock = Lock::acquire(path, policy.lock_options())?;
    policy.prepare(index)?;
    index.write(lock, &policy, worktree, odb.notices(), || Error::fatal(failure))?;
    Ok(())
}

fn refresh_cache_or_die(
    index: &mut Index,
    worktree: &Worktree<'_>,
    is_status: bool,
    advice: &Advice,
) -> Result<()> {
    let stale = index.refresh(worktree, RefreshOptions { unmerged: is_status, ..RefreshOptions::default() })?;
    if is_status {
        return Ok(());
    }
    if stale.iter().any(|entry| entry.reason == xgit_core::index::Reason::Unmerged) {
        write_stderr(b"error: Committing is not possible because you have unmerged files.\n");
        if advice.is_enabled(Topic::ResolveConflict) {
            for line in [
                b"Fix them up in the work tree, and then use 'git add/rm <file>'".as_slice(),
                b"as appropriate to mark resolution and make a commit.",
            ] {
                write_stderr(&[b"hint: ".as_slice(), line, b"\n"].concat());
            }
        }
        return Err(Error::fatal("Exiting because of an unresolved conflict."));
    }
    Ok(())
}

fn update_cache_tree(
    index: &mut Index,
    odb: &Odb,
    writer: &loose::Writer<'_>,
    silent: bool,
) -> Result<bool> {
    let flags = WriteFlags { silent, ..WriteFlags::default() };
    match cache_tree::write_tree(index, odb, writer, flags, None)? {
        Answer::Tree(_) => Ok(true),
        Answer::UnmergedIndex | Answer::PrefixNotFound => Ok(false),
    }
}

fn add_worktree_entry(
    index: &mut Index,
    worktree: &Worktree<'_>,
    path: &[u8],
    meta: &fs::Metadata,
) -> Result<()> {
    let old = index.find(path, Stage::Merged)?.cloned();
    let mode = worktree.mode(old.as_ref(), meta);
    let oid = worktree.hash_file(index, path, meta, Storage::Write)?;
    let entry = worktree.entry(path, mode, oid, meta);
    index.add(entry, AddOptions { add: true, replace: true }, worktree.settings())?;
    Ok(())
}

fn add_remove_files(
    index: &mut Index,
    worktree: &Worktree<'_>,
    paths: &BTreeMap<Vec<u8>, bool>,
) -> Result<()> {
    for (path, skip_worktree) in paths {
        if *skip_worktree {
            continue;
        }
        match worktree.lstat(path) {
            Ok(meta) => add_worktree_entry(index, worktree, path, &meta)?,
            Err(_) => index.remove(path)?,
        }
    }
    Ok(())
}

fn report_path_error(pathspec: &Pathspec, seen: &[Match], status: u8) -> Result<()> {
    let unmatched = pathspec.unmatched(seen);
    if unmatched.is_empty() {
        return Ok(());
    }
    for original in unmatched {
        let text = [b"error: pathspec '".as_slice(), original, b"' did not match any file(s) known to git\n"].concat();
        write_stderr(&text);
    }
    Err(Error::Status(status))
}

fn stage_tracked_changes(
    index: &mut Index,
    worktree: &Worktree<'_>,
    pathspec: Option<&Pathspec>,
) -> Result<()> {
    let mut seen = pathspec.map(|pathspec| vec![Match::NONE; pathspec.items.len()]);
    let paths: Vec<Vec<u8>> = {
        let mut unique = Vec::new();
        for entry in index.entries() {
            if unique.last().map(Vec::as_slice) != Some(entry.path.as_slice()) {
                unique.push(entry.path.clone());
            }
        }
        unique
    };
    for path in paths {
        if let Some(pathspec) = pathspec {
            let matched = pathspec.match_pathspec(&path, 0, seen.as_deref_mut(), false);
            if !matched.is_matched() {
                continue;
            }
        }
        let stages = index.stages(&path)?.to_vec();
        if stages.is_empty() {
            continue;
        }
        if stages.iter().any(|entry| entry.stage != Stage::Merged) {
            match worktree.lstat(&path) {
                Ok(meta) => add_worktree_entry(index, worktree, &path, &meta)?,
                Err(_) => index.remove(&path)?,
            }
            continue;
        }
        let entry = &stages[0];
        if entry.skip_worktree {
            continue;
        }
        match worktree.lstat(&path) {
            Ok(meta) => {
                let modified = entry.intent_to_add || worktree.ie_modified(index, entry, &meta)?;
                if modified {
                    add_worktree_entry(index, worktree, &path, &meta)?;
                }
            }
            Err(_) => index.remove(&path)?,
        }
    }
    if let (Some(pathspec), Some(seen)) = (pathspec, seen.as_ref())
        && !pathspec.items.is_empty()
    {
        report_path_error(pathspec, seen, 128)?;
    }
    Ok(())
}

fn list_paths(
    odb: &Odb,
    index: &Index,
    current_tree: Option<Oid>,
    pathspec: &Pathspec,
) -> Result<BTreeMap<Vec<u8>, bool>> {
    if pathspec.items.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut paths: BTreeMap<Vec<u8>, bool> = BTreeMap::new();
    let mut seen = vec![Match::NONE; pathspec.items.len()];
    for entry in index.entries() {
        let matched = pathspec.match_pathspec(&entry.path, 0, Some(&mut seen), false);
        if matched.is_matched() {
            paths.entry(entry.path.clone()).or_insert(entry.skip_worktree);
        }
    }
    if let Some(tree_oid) = current_tree {
        let empty = Pathspec::default();
        let mut visit = |entry: &tree::Entry<'_>, _base: &[u8], full: &[u8]| -> Result<Visit> {
            if entry.mode == Mode::DIRECTORY {
                return Ok(Visit::Recurse);
            }
            let matched = pathspec.match_pathspec(full, 0, Some(&mut seen), false);
            if matched.is_matched() {
                paths.entry(full.to_vec()).or_insert(false);
            }
            Ok(Visit::Skip)
        };
        tree::read_tree(
            odb,
            &tree_oid,
            &empty,
            xgit_core::diff::DEFAULT_MAX_TREE_DEPTH,
            &mut visit,
        )?;
    }
    report_path_error(pathspec, &seen, 1)?;
    Ok(paths)
}

fn create_base_index(
    odb: &Odb,
    hash: HashKind,
    current_tree: Option<Oid>,
    worktree: &Worktree<'_>,
) -> Result<Index> {
    let mut index = Index::empty(hash);
    let Some(tree_oid) = current_tree else { return Ok(index) };
    let empty = Pathspec::default();
    let mut leaves: Vec<(Vec<u8>, Mode, Oid)> = Vec::new();
    let mut visit = |entry: &tree::Entry<'_>, _base: &[u8], full: &[u8]| -> Result<Visit> {
        if entry.mode == Mode::DIRECTORY {
            return Ok(Visit::Recurse);
        }
        leaves.push((full.to_vec(), entry.mode, entry.oid));
        Ok(Visit::Skip)
    };
    tree::read_tree(odb, &tree_oid, &empty, xgit_core::diff::DEFAULT_MAX_TREE_DEPTH, &mut visit)?;
    for (path, mode, oid) in leaves {
        let entry = Entry::new(path, Stage::Merged, mode, oid);
        index.add(entry, AddOptions { add: true, replace: true }, worktree.settings())?;
    }
    Ok(index)
}

fn parse_pathspec_source(data: &[u8], nul: bool) -> Result<Vec<Vec<u8>>> {
    let mut lines: Vec<Vec<u8>> = Vec::new();
    if nul {
        if data.is_empty() {
            return Ok(lines);
        }
        let mut rest = data;
        if rest.last() == Some(&0) {
            rest = &rest[..rest.len() - 1];
        }
        for chunk in rest.split(|&byte| byte == 0) {
            lines.push(chunk.to_vec());
        }
        return Ok(lines);
    }
    let mut rest = data;
    if rest.last() == Some(&b'\n') {
        rest = &rest[..rest.len() - 1];
    }
    if data.is_empty() {
        return Ok(lines);
    }
    for mut line in rest.split(|&byte| byte == b'\n') {
        if line.last() == Some(&b'\r') {
            line = &line[..line.len() - 1];
        }
        let item = if line.first() == Some(&b'"') {
            match xgit_core::quote::unquote_c_style(line) {
                Some((unquoted, consumed)) if consumed == line.len() => unquoted,
                _ => {
                    return Err(Error::Fatal([b"line is badly quoted: ".as_slice(), line].concat()));
                }
            }
        } else {
            line.to_vec()
        };
        lines.push(item);
    }
    Ok(lines)
}

fn read_pathspec_file(path: &[u8], nul: bool) -> Result<Vec<Vec<u8>>> {
    let data = if path == b"-" {
        let mut data = Vec::new();
        io::stdin()
            .lock()
            .read_to_end(&mut data)
            .map_err(|error| Error::fatal(format!("could not read pathspec from standard input: {}", errno_text(&error))))?;
        data
    } else {
        fs::read(Path::new(OsStr::from_bytes(path))).map_err(|error| {
            Error::Fatal(
                [b"could not open '".as_slice(), path, b"' for reading: ", errno_text(&error).as_bytes()].concat(),
            )
        })?
    };
    parse_pathspec_source(&data, nul)
}

struct PrepareContext<'a> {
    repository: &'a Repository,
    environment: &'a Environment,
    odb: &'a Odb,
    refs: &'a Refs,
    writer: &'a loose::Writer<'a>,
    worktree: &'a Worktree<'a>,
    prefix: &'a [u8],
    index_path: &'a Path,
    directory: &'a Path,
    advice: &'a Advice,
}

fn read_index_for_commit(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    path: &Path,
) -> Result<Index> {
    match Index::read_with_sparsity(repository, environment, odb, path, FullIndex::NotRequired) {
        Ok(index) => Ok(index),
        Err(Error::Unsupported(what)) => Err(Error::Unsupported(what)),
        Err(_) => Err(Error::fatal("index file corrupt")),
    }
}

#[allow(clippy::too_many_arguments)]
fn prepare_index(
    context: &PrepareContext<'_>,
    cli: &Cli,
    positional: &[OsString],
    head: Option<&Head>,
    whence: Whence,
    is_status: bool,
    fixup_message: Option<&[u8]>,
    fixup_prefix: &str,
    out: &mut dyn io::Write,
) -> Result<(PreparedIndex, Pathspec)> {
    let repository = context.repository;
    let environment = context.environment;
    let odb = context.odb;
    if cli.unified < -1 {
        return Err(Error::fatal("'--unified' cannot be negative"));
    }
    if cli.interhunk_context < -1 {
        return Err(Error::fatal("'--inter-hunk-context' cannot be negative"));
    }
    let globals = Global::from_environment(environment)?;
    let prefix_option = if context.prefix.is_empty() { None } else { Some(context.prefix) };
    let parse_options = ParseOptions {
        flags: ParseFlags { prefer_full: true, ..ParseFlags::default() },
        globals,
        prefix: prefix_option,
        work_tree: repository.work_tree.as_deref(),
        git_dir: Some(repository.git_dir.as_path()),
    };
    let pathspec;
    if let Some(file) = &cli.pathspec_from_file {
        if cli.interactive || cli.patch {
            return Err(Error::fatal(
                "options '--pathspec-from-file' and '--interactive/--patch' cannot be used together",
            ));
        }
        if cli.all {
            return Err(Error::fatal("options '--pathspec-from-file' and '-a' cannot be used together"));
        }
        if !positional.is_empty() {
            return Err(Error::fatal("'--pathspec-from-file' and pathspec arguments cannot be used together"));
        }
        let items = read_pathspec_file(file, cli.pathspec_file_nul)?;
        let bytes: Vec<&[u8]> = items.iter().map(Vec::as_slice).collect();
        pathspec = Pathspec::parse(&parse_options, Magic::NONE, &bytes)?;
    } else if cli.pathspec_file_nul {
        return Err(Error::fatal("the option '--pathspec-file-nul' requires '--pathspec-from-file'"));
    } else {
        let bytes: Vec<&[u8]> = positional.iter().map(|word| word.as_bytes()).collect();
        pathspec = Pathspec::parse(&parse_options, Magic::NONE, &bytes)?;
    }
    if pathspec.items.is_empty()
        && (cli.include
            || (cli.only
                && !cli.allow_empty
                && (!cli.amend || (fixup_message.is_some() && fixup_prefix != "amend"))))
    {
        return Err(Error::fatal("No paths with --include/--only does not make sense."));
    }
    let index0 = read_index_for_commit(repository, environment, odb, context.index_path)?;
    if cli.interactive {
        let mut index = index0;
        refresh_cache_or_die(&mut index, context.worktree, is_status, context.advice)?;
        let temp = repository.git_dir.join(format!("index-commit-{}", std::process::id()));
        write_index_at(
            repository,
            environment,
            odb,
            context.prefix,
            context.worktree,
            &mut index,
            &temp,
            "unable to create temporary index",
        )?;
        let mut interactive_env = environment.clone();
        interactive_env.set("GIT_INDEX_FILE", temp.as_os_str());
        let mut input = io::stdin().lock();
        let mut err = io::stderr().lock();
        let options = xgit_core::interactive::Options {
            context: cli.unified,
            interhunkcontext: cli.interhunk_context,
            auto_advance: true,
        };
        let outcome = if cli.patch {
            xgit_core::interactive::run_add_p(
                &interactive_env,
                repository,
                odb,
                context.directory,
                context.prefix,
                &pathspec,
                options,
                &mut input,
                out,
                &mut err,
            )
        } else {
            xgit_core::interactive::run_add_i(
                &interactive_env,
                repository,
                odb,
                context.directory,
                context.prefix,
                &pathspec,
                options,
                &mut input,
                out,
                &mut err,
            )
        };
        let _ = out.flush();
        let status = match outcome {
            Ok(status) => status,
            Err(error) => {
                let _ = fs::remove_file(&temp);
                return Err(error);
            }
        };
        if status != 0 {
            let _ = fs::remove_file(&temp);
            return Err(Error::fatal("interactive add failed"));
        }
        let mut staged = read_index_for_commit(repository, &interactive_env, odb, &temp)?;
        if !update_cache_tree(&mut staged, odb, context.writer, true)? {
            write_stderr(b"warning: Failed to update main cache tree\n");
        }
        write_index_at(
            repository,
            environment,
            odb,
            context.prefix,
            context.worktree,
            &mut staged,
            &temp,
            "unable to update temporary index",
        )?;
        let real = staged.clone();
        return Ok((
            PreparedIndex {
                style: CommitStyle::Normal,
                index_file: temp.clone(),
                index: staged,
                real_to_write: Some((context.index_path.to_path_buf(), real)),
                temp_path: Some(temp),
            },
            pathspec,
        ));
    }
    if cli.unified != -1 {
        return Err(Error::fatal("the option '--unified' requires '--interactive/--patch'"));
    }
    if cli.interhunk_context != -1 {
        return Err(Error::fatal("the option '--inter-hunk-context' requires '--interactive/--patch'"));
    }

    if cli.all || (cli.include && !pathspec.items.is_empty()) {
        let mut index = index0;
        let stage_spec = if cli.all { None } else { Some(&pathspec) };
        stage_tracked_changes(&mut index, context.worktree, stage_spec)?;
        refresh_cache_or_die(&mut index, context.worktree, is_status, context.advice)?;
        let _ = update_cache_tree(&mut index, odb, context.writer, true)?;
        let temp = repository.git_dir.join(format!("index-commit-{}", std::process::id()));
        write_index_at(
            repository,
            environment,
            odb,
            context.prefix,
            context.worktree,
            &mut index,
            &temp,
            "unable to write new index file",
        )?;
        let real = index.clone();
        return Ok((
            PreparedIndex {
                style: CommitStyle::Normal,
                index_file: temp.clone(),
                index,
                real_to_write: Some((context.index_path.to_path_buf(), real)),
                temp_path: Some(temp),
            },
            pathspec,
        ));
    }

    if !cli.only && pathspec.items.is_empty() {
        let mut index = index0;
        refresh_cache_or_die(&mut index, context.worktree, is_status, context.advice)?;
        let _ = update_cache_tree(&mut index, odb, context.writer, true)?;
        if index.is_changed() {
            write_index_at(
                repository,
                environment,
                odb,
                context.prefix,
                context.worktree,
                &mut index,
                context.index_path,
                "unable to write new index file",
            )?;
        }
        return Ok((
            PreparedIndex {
                style: CommitStyle::AsIs,
                index_file: context.index_path.to_path_buf(),
                index,
                real_to_write: None,
                temp_path: None,
            },
            pathspec,
        ));
    }

    if whence != Whence::Commit {
        return Err(Error::fatal(match whence {
            Whence::Merge => "cannot do a partial commit during a merge.",
            Whence::CherryPickSingle | Whence::CherryPickMulti => {
                "cannot do a partial commit during a cherry-pick."
            }
            Whence::RebasePick => "cannot do a partial commit during a rebase.",
            Whence::Commit => "",
        }));
    }
    let current_tree = head.map(|head| head.commit.tree);
    let partial = list_paths(odb, &index0, current_tree, &pathspec)?;
    let mut real_index = index0;
    add_remove_files(&mut real_index, context.worktree, &partial)?;
    let _ = real_index.refresh(context.worktree, RefreshOptions::default())?;
    let _ = update_cache_tree(&mut real_index, odb, context.writer, true)?;
    let false_path = repository.git_dir.join(format!("next-index-{}", std::process::id()));
    let mut false_index = create_base_index(odb, repository.format.hash, current_tree, context.worktree)?;
    add_remove_files(&mut false_index, context.worktree, &partial)?;
    let _ = false_index.refresh(context.worktree, RefreshOptions::default())?;
    write_index_at(
        repository,
        environment,
        odb,
        context.prefix,
        context.worktree,
        &mut false_index,
        &false_path,
        "unable to write temporary index file",
    )?;
    Ok((
        PreparedIndex {
            style: CommitStyle::Partial,
            index_file: false_path.clone(),
            index: false_index,
            real_to_write: Some((context.index_path.to_path_buf(), real_index)),
            temp_path: Some(false_path),
        },
        pathspec,
    ))
}

fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let mut prefix = path.as_os_str().as_bytes().to_vec();
    prefix.extend_from_slice(b".tmp-");
    let (name, mut file) = tempfile::create(&prefix)
        .map_err(|error| Error::io("could not create temporary file", path, &error))?;
    file.write_all(data).map_err(|error| Error::io("could not write to", path, &error))?;
    drop(file);
    let _ = fs::set_permissions(OsStr::from_bytes(&name), fs::Permissions::from_mode(0o644));
    let temp = PathBuf::from(OsString::from_vec(name));
    fs::rename(&temp, path).map_err(|error| {
        let _ = fs::remove_file(&temp);
        Error::io("could not rename temporary file to", path, &error)
    })
}

fn read_message_file(path: &Path, what: Option<&[u8]>) -> Result<Vec<u8>> {
    fs::read(path).map_err(|error| {
        let mut text = match what {
            Some(name) => [b"could not read ".as_slice(), name].concat(),
            None => [b"could not read '".as_slice(), path.as_os_str().as_bytes(), b"'"].concat(),
        };
        text.extend_from_slice(b": ");
        text.extend_from_slice(errno_text(&error).as_bytes());
        Error::Fatal(text)
    })
}

fn find_blank_line(data: &[u8]) -> Option<usize> {
    data.windows(2).position(|window| window == b"\n\n")
}

struct MessageSource {
    sb: Vec<u8>,
    hook_arg1: Option<Vec<u8>>,
    hook_arg2: Option<Vec<u8>>,
    clean: bool,
    merge_msg_start: Option<usize>,
}

#[allow(clippy::too_many_arguments)]
fn build_message_source(
    validated: &Validated,
    cli: &Cli,
    repository: &Repository,
    odb: &Odb,
    names: &ObjectNames<'_>,
    current_head: Option<&Head>,
    whence: Whence,
    comment_line: &[u8],
) -> Result<MessageSource> {
    let mut sb = Vec::new();
    let mut hook_arg1: Option<Vec<u8>> = None;
    let mut hook_arg2: Option<Vec<u8>> = None;
    let clean = validated.cleanup_mode != CleanupMode::None;
    let mut merge_msg_start = None;

    if let Some(squash) = &validated.squash_message {
        if validated.use_message.as_deref() == Some(squash.as_slice()) {
            sb.extend_from_slice(b"squash! ");
        } else {
            let Some((_, object)) = lookup_commit(names, odb, squash)? else {
                return Err(Error::Fatal([b"could not lookup commit '".as_slice(), squash, b"'"].concat()));
            };
            let commit = Commit::parse(&object.data, repository.format.hash)?;
            sb.extend_from_slice(b"squash! ");
            sb.extend_from_slice(&format_subject(&commit.message, b" "));
            sb.extend_from_slice(b"\n\n");
        }
    }
    let _ = current_head;
    let _ = comment_line;

    if cli.have_option_m && validated.fixup_message.is_none() {
        sb.extend_from_slice(&cli.message);
        hook_arg1 = Some(b"message".to_vec());
    } else if let Some(logfile) = &cli.logfile {
        hook_arg1 = Some(b"message".to_vec());
        if logfile == b"-" {
            if std::io::IsTerminal::is_terminal(&io::stdin()) {
                write_stderr(b"(reading log message from standard input)\n");
            }
            let mut data = Vec::new();
            io::stdin()
                .lock()
                .read_to_end(&mut data)
                .map_err(|error| Error::fatal(format!("could not read log from standard input: {}", errno_text(&error))))?;
            sb.extend_from_slice(&data);
        } else {
            let data = read_message_file(
                Path::new(OsStr::from_bytes(logfile)),
                Some(&[b"log file '".as_slice(), logfile, b"'"].concat()),
            )?;
            sb.extend_from_slice(&data);
        }
    } else if let Some(use_message) = &validated.use_message {
        if let Some(buffer) = &validated.use_message_buffer
            && let Some(at) = find_blank_line(buffer)
        {
            let rest = &buffer[at + 2..];
            sb.extend_from_slice(commit::skip_blank_lines(rest));
        }
        hook_arg1 = Some(b"commit".to_vec());
        hook_arg2 = Some(use_message.clone());
    } else if validated.fixup_message.is_some() {
        let fixup_commit = validated.fixup_commit.as_deref().unwrap_or_default();
        let Some((_, object)) = lookup_commit(names, odb, fixup_commit)? else {
            return Err(Error::Fatal([b"could not lookup commit '".as_slice(), fixup_commit, b"'"].concat()));
        };
        let commit = Commit::parse(&object.data, repository.format.hash)?;
        sb.extend_from_slice(validated.fixup_prefix.as_bytes());
        sb.extend_from_slice(b"! ");
        sb.extend_from_slice(&format_subject(&commit.message, b" "));
        sb.extend_from_slice(b"\n\n");
        hook_arg1 = Some(b"message".to_vec());
        if cli.have_option_m && validated.fixup_prefix == "fixup" {
            sb.extend_from_slice(&cli.message);
        }
        if validated.fixup_prefix == "amend" {
            if cli.have_option_m {
                let display = validated.fixup_display.as_deref().unwrap_or(b"amend");
                return Err(Error::Fatal(
                    [b"options '-m' and '--fixup:".as_slice(), display, b"' cannot be used together"].concat(),
                ));
            }
            if first_subject_line(&commit.message).starts_with(b"amend!") {
                sb.extend_from_slice(body(&commit.message));
            } else {
                sb.extend_from_slice(&commit.message);
            }
        }
    } else if repository.git_dir.join("MERGE_MSG").exists() {
        if repository.git_dir.join("SQUASH_MSG").exists() {
            let data = read_message_file(&repository.git_dir.join("SQUASH_MSG"), Some(b"SQUASH_MSG"))?;
            sb.extend_from_slice(&data);
            hook_arg1 = Some(b"squash".to_vec());
        } else {
            hook_arg1 = Some(b"merge".to_vec());
        }
        merge_msg_start = Some(sb.len());
        let data = read_message_file(&repository.git_dir.join("MERGE_MSG"), Some(b"MERGE_MSG"))?;
        sb.extend_from_slice(&data);
    } else if repository.git_dir.join("SQUASH_MSG").exists() {
        let data = read_message_file(&repository.git_dir.join("SQUASH_MSG"), Some(b"SQUASH_MSG"))?;
        sb.extend_from_slice(&data);
        hook_arg1 = Some(b"squash".to_vec());
    } else if let Some(template) = &validated.template_file {
        let data = read_message_file(Path::new(OsStr::from_bytes(template)), None)?;
        sb.extend_from_slice(&data);
        hook_arg1 = Some(b"template".to_vec());
    } else if whence == Whence::Merge {
        hook_arg1 = Some(b"merge".to_vec());
    } else if whence.is_cherry_pick() || whence == Whence::RebasePick {
        hook_arg1 = Some(b"commit".to_vec());
        hook_arg2 = Some(b"CHERRY_PICK_HEAD".to_vec());
    }
    if validated.squash_message.is_some() {
        hook_arg1 = Some(b"message".to_vec());
        hook_arg2 = Some(Vec::new());
    }
    Ok(MessageSource {
        sb,
        hook_arg1,
        hook_arg2,
        clean,
        merge_msg_start,
    })
}

fn index_tree_leaves(odb: &Odb, tree: &Oid) -> Result<BTreeMap<Vec<u8>, (Mode, Oid)>> {
    let empty = Pathspec::default();
    let mut leaves = BTreeMap::new();
    let mut visit = |entry: &tree::Entry<'_>, _base: &[u8], full: &[u8]| -> Result<Visit> {
        if entry.mode == Mode::DIRECTORY {
            return Ok(Visit::Recurse);
        }
        leaves.insert(full.to_vec(), (entry.mode, entry.oid));
        Ok(Visit::Skip)
    };
    tree::read_tree(odb, tree, &empty, xgit_core::diff::DEFAULT_MAX_TREE_DEPTH, &mut visit)?;
    Ok(leaves)
}

fn index_differs_from(
    odb: &Odb,
    index: &Index,
    parent_tree: &Oid,
) -> Result<bool> {
    let leaves = index_tree_leaves(odb, parent_tree)?;
    let mut seen: BTreeMap<Vec<u8>, ()> = BTreeMap::new();
    for entry in index.entries() {
        if entry.intent_to_add {
            continue;
        }
        if entry.stage != Stage::Merged {
            return Ok(true);
        }
        seen.insert(entry.path.clone(), ());
        match leaves.get(&entry.path) {
            Some((mode, oid)) => {
                if *mode != entry.mode || *oid != entry.oid {
                    return Ok(true);
                }
            }
            None => return Ok(true),
        }
    }
    Ok(leaves.keys().any(|path| !seen.contains_key(path)))
}

fn set_status_reference(status: &mut Status<'_>, odb: &Odb, amend: bool) -> Result<()> {
    if amend {
        status.amend = true;
        status.reference = b"HEAD^1".to_vec();
        let parent = match status.refs.resolve(b"HEAD")? {
            Resolution::Found { oid, .. } => match odb.read_peeled(&oid, ObjectKind::Commit).map_err(read_error)? {
                Some((_, object)) => Commit::parse(&object.data, status.hash())?.parents.first().copied(),
                None => None,
            },
            _ => None,
        };
        status.is_initial = parent.is_none();
        status.oid_commit = parent;
    } else {
        status.amend = false;
        status.reference = b"HEAD".to_vec();
        let resolution = status.refs.resolve(b"HEAD")?;
        match resolution {
            Resolution::Found { oid, .. } => {
                status.is_initial = false;
                status.oid_commit = Some(oid);
            }
            _ => {
                status.is_initial = true;
                status.oid_commit = None;
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_status_into(
    status: &mut Status<'_>,
    odb: &Odb,
    index: &Index,
    worktree: &Worktree<'_>,
    prefix: &[u8],
    index_file: &Path,
    amend: bool,
    verbose: usize,
    nowarn: bool,
    out: &mut Vec<u8>,
) -> Result<bool> {
    if status.relative_paths {
        status.prefix = if prefix.is_empty() { None } else { Some(prefix.to_vec()) };
    }
    status.verbose = verbose;
    status.index_file = index_file.to_path_buf();
    status.nowarn = nowarn;
    set_status_reference(status, odb, amend)?;
    status.collect(index, worktree)?;
    status.print(out)?;
    Ok(status.committable)
}


fn insert_cut_line(full: &mut Vec<u8>, plain: &[u8], comment_line: &[u8], committable: bool) {
    let mut cut = Vec::new();
    append_cut_line(&mut cut, comment_line);
    let offset = if full.as_slice() == plain {
        if committable {
            full.len()
        } else {
            let mut at = 0usize;
            let mut found = full.len();
            while at < full.len() {
                let end = full[at..]
                    .iter()
                    .position(|&byte| byte == b'\n')
                    .map_or(full.len(), |offset| at + offset + 1);
                if !full[at..].starts_with(comment_line) {
                    found = at;
                    break;
                }
                at = end;
            }
            found
        }
    } else {
        let mut offset = 0usize;
        let mut a = 0usize;
        let mut b = 0usize;
        while a < full.len() && b < plain.len() {
            let a_end = full[a..]
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(full.len(), |delta| a + delta + 1);
            let b_end = plain[b..]
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(plain.len(), |delta| b + delta + 1);
            if full[a..a_end] != plain[b..b_end] {
                break;
            }
            offset += a_end - a;
            a = a_end;
            b = b_end;
        }
        offset
    };
    full.splice(offset..offset, cut.iter().copied());
}

#[allow(clippy::too_many_arguments)]
fn render_status_template(
    status: &mut Status<'_>,
    odb: &Odb,
    index: &Index,
    worktree: &Worktree<'_>,
    prefix: &[u8],
    index_file: &Path,
    amend: bool,
    verbose: usize,
    out: &mut Vec<u8>,
) -> Result<bool> {
    if status.relative_paths {
        status.prefix = if prefix.is_empty() { None } else { Some(prefix.to_vec()) };
    }
    status.verbose = verbose;
    status.index_file = index_file.to_path_buf();
    status.nowarn = true;
    set_status_reference(status, odb, amend)?;
    status.collect(index, worktree)?;
    let committable = status.committable;
    if verbose == 0 {
        status.print(out)?;
        return Ok(committable);
    }
    let mut plain = Vec::new();
    status.verbose = 0;
    status.print(&mut plain)?;
    status.verbose = verbose;
    let mut full = Vec::new();
    status.print(&mut full)?;
    status.verbose = verbose;
    if !status.added_cut_line {
        insert_cut_line(&mut full, &plain, &status.comment_line, committable);
        status.added_cut_line = true;
    }
    out.extend_from_slice(&full);
    Ok(committable)
}

#[allow(clippy::too_many_arguments)]
fn hook_status(
    repository: &Repository,
    environment: &Environment,
    root: &Path,
    prefix: &[u8],
    index_file: &Path,
    editor_is_used: bool,
    event: &str,
    arguments: &[OsString],
) -> Result<i32> {
    let mut hook_env = environment.clone();
    hook_env.set("GIT_INDEX_FILE", index_file.as_os_str());
    if !editor_is_used {
        hook_env.set("GIT_EDITOR", ":");
    }
    let notices = Notices::default();
    let place = Place {
        repository: Some(repository),
        directory: root,
        prefix: OsStr::from_bytes(prefix).to_os_string(),
    };
    let advises = hooks::advises(&repository.config)?;
    let loaded = Hooks::load(place, &repository.config, &hook_env, advises, &notices)?;
    let run_options = RunOptions { arguments, ..RunOptions::default() };
    let status = loaded.run(OsStr::new(event), &run_options)?;
    let _ = notices.write_to(&mut io::stderr().lock());
    Ok(status)
}


const EMPTY_AMEND_ADVICE: &[u8] = b"You asked to amend the most recent commit, but doing so would make\n\
it empty. You can repeat your command with --allow-empty, or you can\n\
remove the commit entirely with \"git reset HEAD^\".\n";

const EMPTY_CHERRY_PICK_ADVICE: &[u8] = b"The previous cherry-pick is now empty, possibly due to conflict resolution.\n\
If you wish to commit it anyway, use:\n\n    git commit --allow-empty\n\n";

const EMPTY_REBASE_PICK_ADVICE: &[u8] = b"Otherwise, please use 'git rebase --skip'\n";
const EMPTY_CHERRY_PICK_SINGLE: &[u8] = b"Otherwise, please use 'git cherry-pick --skip'\n";
const EMPTY_CHERRY_PICK_MULTI: &[u8] = b"and then use:\n\n    git cherry-pick --continue\n\n\
to resume cherry-picking the remaining commits.\nIf you wish to skip this commit, use:\n\n    git cherry-pick --skip\n\n";

enum PrepareOutcome {
    Commit(Vec<u8>),
    Aborted(Vec<u8>),
}

#[allow(clippy::too_many_arguments)]
fn prepare_to_commit(
    context: &PrepareContext<'_>,
    validated: &Validated,
    cli: &Cli,
    status: &mut Status<'_>,
    head: Option<&Head>,
    whence: Whence,
    prepared: &mut PreparedIndex,
    prefix: &[u8],
) -> Result<PrepareOutcome> {
    let repository = context.repository;
    let environment = context.environment;
    let odb = context.odb;
    let root = repository.work_tree.as_deref().unwrap_or(repository.git_dir.as_path());
    let directory = Path::new(".");
    let settings = IdentSettings::from_config(&repository.config)?;
    let author = determine_author_info(
        environment,
        &settings,
        validated.author_message.as_ref().map(|(label, buffer)| (label.as_slice(), buffer.as_slice())),
        validated.force_author.as_deref(),
        validated.force_date.as_deref(),
    )?;
    let mut child_env = environment.clone();
    child_env.set("GIT_AUTHOR_NAME", OsString::from_vec(author.name.clone()));
    child_env.set("GIT_AUTHOR_EMAIL", OsString::from_vec(author.email.clone()));
    child_env.set("GIT_AUTHOR_DATE", OsString::from_vec(author.date.clone()));

    if !cli.no_verify
        && hook_status(
            repository,
            &child_env,
            root,
            prefix,
            &prepared.index_file,
            validated.use_editor,
            "pre-commit",
            &[],
        )? != 0
    {
        return Err(Error::Status(1));
    }

    let names = ObjectNames::new(repository, &child_env, directory, context.refs, odb);
    let source = build_message_source(
        validated,
        cli,
        repository,
        odb,
        &names,
        head,
        whence,
        &status.comment_line,
    )?;
    if validated.cleanup_mode == CleanupMode::Scissors
        && let Some(start) = source.merge_msg_start
    {
        let slice = &source.sb[start..];
        if commit::locate_end(slice, &status.comment_line) < slice.len() {
            status.added_cut_line = true;
        }
    }
    let mut editmsg = if source.clean {
        xgit_core::stripspace::strip(&source.sb, None)
    } else {
        source.sb.clone()
    };
    if cli.signoff {
        let ignore = ignored_log_message_bytes(&editmsg, &status.comment_line);
        let committer = committer_name(environment, &settings)?;
        trailer::append_signoff(
            &mut editmsg,
            ignore,
            false,
            &repository.config,
            environment,
            &status.comment_line,
            &committer,
        )?;
    }

    if validated.auto_comment_line && !xgit_core::BREAKING_CHANGES {
        status.comment_line = commit::adjust_comment_line_char(&editmsg, &status.comment_line)?;
    }
    let committer_ident =
        ident::committer_info(environment, &settings, IdentFlags::STRICT).map_err(ident::report_failure)?;
    let old_display_comment_prefix = status.display_comment_prefix;
    let old_use_color = status.use_color;
    let author_date_interesting = validated.author_message.is_some() || validated.force_date.is_some();
    let committable;
    if validated.use_editor && validated.include_status {
        status.display_comment_prefix = true;
        status.hints = false;
        if whence != Whence::Commit {
            if validated.cleanup_mode == CleanupMode::Scissors && !status.added_cut_line {
                append_cut_line(&mut editmsg, &status.comment_line);
                status.added_cut_line = true;
            }
            let text: &[u8] = if whence == Whence::Merge {
                b"\nIt looks like you may be committing a merge.\nIf this is not correct, please run\n\tgit update-ref -d MERGE_HEAD\nand try again.\n"
            } else {
                b"\nIt looks like you may be committing a cherry-pick.\nIf this is not correct, please run\n\tgit update-ref -d CHERRY_PICK_HEAD\nand try again.\n"
            };
            let normal = status.color_normal();
            status.status_printf_ln(&mut editmsg, &normal, text);
        }
        editmsg.push(b'\n');
        match validated.cleanup_mode {
            CleanupMode::All => {
                let mut text = b"Please enter the commit message for your changes. Lines starting\nwith '"
                    .to_vec();
                text.extend_from_slice(&status.comment_line);
                text.extend_from_slice(b"' will be ignored");
                if cli.allow_empty_message {
                    text.extend_from_slice(b".\n");
                } else {
                    text.extend_from_slice(b", and an empty message aborts the commit.\n");
                }
                let normal = status.color_normal();
                status.status_printf(&mut editmsg, &normal, &text);
            }
            CleanupMode::Scissors => {
                if whence == Whence::Commit && !status.added_cut_line {
                    append_cut_line(&mut editmsg, &status.comment_line);
                    status.added_cut_line = true;
                }
            }
            CleanupMode::Space | CleanupMode::None => {
                let mut text = b"Please enter the commit message for your changes. Lines starting\nwith '"
                    .to_vec();
                text.extend_from_slice(&status.comment_line);
                text.extend_from_slice(b"' will be kept; you may remove them yourself if you want to.\n");
                if !cli.allow_empty_message {
                    text.extend_from_slice(b"An empty message aborts the commit.\n");
                }
                let normal = status.color_normal();
                status.status_printf(&mut editmsg, &normal, &text);
            }
        }
        let author_split =
            ident::split_ident_line(&author.ident).ok_or_else(|| Error::fatal("unable to parse our own ident"))?;
        let committer_split = ident::split_ident_line(&committer_ident)
            .ok_or_else(|| Error::fatal("unable to parse our own ident"))?;
        let mut ident_shown = false;
        let normal = status.color_normal();
        if ident_cmp(&author_split, &committer_split) != std::cmp::Ordering::Equal {
            if !ident_shown {
                status.status_printf_ln(&mut editmsg, &normal, b"");
            }
            let mut text = Vec::new();
            ident_shown = true;
            text.extend_from_slice(b"Author:    ");
            text.extend_from_slice(author_split.name);
            text.extend_from_slice(b" <");
            text.extend_from_slice(author_split.mail);
            text.push(b'>');
            status.status_printf_ln(&mut editmsg, &normal, &text);
        }
        if author_date_interesting {
            if !ident_shown {
                status.status_printf_ln(&mut editmsg, &normal, b"");
            }
            let mut text = Vec::new();
            ident_shown = true;
            text.extend_from_slice(b"Date:      ");
            text.extend_from_slice(&show_ident_date(&author_split));
            status.status_printf_ln(&mut editmsg, &normal, &text);
        }
        if !committer_ident_sufficiently_given(environment, &repository.config) {
            if !ident_shown {
                status.status_printf_ln(&mut editmsg, &normal, b"");
            }
            let mut text = Vec::new();
            text.extend_from_slice(b"Committer: ");
            text.extend_from_slice(committer_split.name);
            text.extend_from_slice(b" <");
            text.extend_from_slice(committer_split.mail);
            text.push(b'>');
            status.status_printf_ln(&mut editmsg, &normal, &text);
        }
        let normal = status.color_normal();
        status.status_printf_ln(&mut editmsg, &normal, b"");
        status.use_color = Some(xgit_core::color::ColorBool::Never);
        committable = render_status_template(
            status,
            odb,
            &prepared.index,
            context.worktree,
            prefix,
            &prepared.index_file,
            cli.amend,
            validated.verbose,
            &mut editmsg,
        )?;
        status.use_color = old_use_color;
    } else {
        let parent_name: &[u8] = if cli.amend { b"HEAD^1" } else { b"HEAD" };
        let resolution = names.resolve(parent_name, &NameOptions { hint: Hint::Committish, ..NameOptions::default() });
        let parent = match resolution {
            Ok(NameAnswer::Found(named)) => Some(named.oid),
            Err(error @ Error::Unsupported(_)) => return Err(error),
            _ => None,
        };
        committable = match parent {
            Some(oid) => {
                let Some((_, object)) = odb.read_peeled(&oid, ObjectKind::Commit).map_err(read_error)? else {
                    return Err(Error::fatal("could not parse HEAD commit"));
                };
                let parent_commit = Commit::parse(&object.data, repository.format.hash)?;
                index_differs_from(odb, &prepared.index, &parent_commit.tree)?
            }
            None => prepared
                .index
                .entries()
                .iter()
                .any(|entry| !(entry.stage == Stage::Merged && entry.intent_to_add)),
        };
    }

    let editmsg_path = repository.git_dir.join("COMMIT_EDITMSG");
    write_atomic(&editmsg_path, &editmsg)?;
    if !cli.trailers.is_empty() {
        trailer::amend_file_with_trailers(
            &editmsg_path,
            &repository.config,
            environment,
            &status.comment_line,
            &cli.trailers,
        )?;
    }

    if !committable
        && whence != Whence::Merge
        && !cli.allow_empty
        && !(cli.amend && head.is_some_and(|head| head.commit.parents.len() > 1))
    {
        status.hints = status.advice.is_enabled(Topic::StatusHints);
        status.display_comment_prefix = old_display_comment_prefix;
        status.use_color = old_use_color;
        let mut out = Vec::new();
        let _ = run_status_into(
            status,
            odb,
            &prepared.index,
            context.worktree,
            prefix,
            &prepared.index_file,
            cli.amend,
            validated.verbose,
            false,
            &mut out,
        )?;
        if cli.amend {
            write_stderr(EMPTY_AMEND_ADVICE);
        } else if whence.is_cherry_pick() || whence == Whence::RebasePick {
            write_stderr(EMPTY_CHERRY_PICK_ADVICE);
            match whence {
                Whence::CherryPickSingle => write_stderr(EMPTY_CHERRY_PICK_SINGLE),
                Whence::CherryPickMulti => write_stderr(EMPTY_CHERRY_PICK_MULTI),
                _ => write_stderr(EMPTY_REBASE_PICK_ADVICE),
            }
        }
        return Ok(PrepareOutcome::Aborted(out));
    }

    prepared.refresh_after_hook(repository, environment, odb)?;
    if !update_cache_tree(&mut prepared.index, odb, context.writer, false)? {
        write_stderr(b"error: Error building trees\n");
        return Err(Error::Status(1));
    }

    let mut hook_args = vec![OsString::from_vec(editmsg_path.as_os_str().as_bytes().to_vec())];
    if let Some(first) = &source.hook_arg1 {
        hook_args.push(OsString::from_vec(first.clone()));
        if let Some(second) = &source.hook_arg2 {
            hook_args.push(OsString::from_vec(second.clone()));
        }
    }
    if hook_status(
        repository,
        &child_env,
        root,
        prefix,
        &prepared.index_file,
        validated.use_editor,
        "prepare-commit-msg",
        &hook_args,
    )? != 0
    {
        return Err(Error::Status(1));
    }
    if validated.use_editor {
        let index_var = OsString::from_vec(prepared.index_file.as_os_str().as_bytes().to_vec());
        match editor::launch(&child_env, &repository.config, &editmsg_path, &[("GIT_INDEX_FILE", index_var)]) {
            Ok(()) => {}
            Err(Error::Status(_) | Error::Failed { .. }) => {
                write_stderr(b"Please supply the message using either -m or -F option.\n");
                return Err(Error::Status(1));
            }
            Err(error) => return Err(error),
        }
    }
    if !cli.no_verify {
        let args = vec![OsString::from_vec(editmsg_path.as_os_str().as_bytes().to_vec())];
        if hook_status(
            repository,
            &child_env,
            root,
            prefix,
            &prepared.index_file,
            validated.use_editor,
            "commit-msg",
            &args,
        )? != 0
        {
            return Err(Error::Status(1));
        }
    }
    Ok(PrepareOutcome::Commit(author.ident))
}

const UTF8_COMMIT_WARNING: &[u8] = b"Warning: commit message did not conform to UTF-8.\n\
You may want to amend it after fixing the message, or set the config\n\
variable i18n.commitEncoding to the encoding your project uses.\n";

fn read_extra_headers_excluding(raw: &[u8], exclude: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at < raw.len() {
        if raw[at..].starts_with(b"\n") {
            break;
        }
        let start = at;
        let line_end = raw[at..].iter().position(|&byte| byte == b'\n').map_or(raw.len(), |offset| at + offset);
        let header_end = match raw[at..line_end].iter().position(|&byte| byte == b' ') {
            Some(space) => &raw[at..at + space],
            None => &raw[at..line_end],
        };
        let key = header_end.to_vec();
        at = (line_end + 1).min(raw.len());
        while at < raw.len() && raw[at] == b' ' {
            let next = raw[at..].iter().position(|&byte| byte == b'\n').map_or(raw.len(), |offset| at + offset + 1);
            at = next.min(raw.len());
        }
        let standard = matches!(key.as_slice(), b"tree" | b"parent" | b"author" | b"committer" | b"encoding");
        if !standard && !exclude.contains(&key.as_slice()) {
            out.extend_from_slice(&raw[start..at]);
        }
    }
    out
}

fn delete_refs_if_present(
    refs: &Refs,
    update_context: &UpdateContext<'_>,
    names: &[&[u8]],
) -> Result<()> {
    let mut updates = Vec::new();
    for name in names {
        if matches!(refs.resolve(name)?, Resolution::Found { .. }) {
            updates.push(RefUpdate {
                name: name.to_vec(),
                new: Some(NewValue::Deleted),
                old: None,
                symbolic: SymbolicPolicy::Replace,
                log: LogPolicy::Configured,
                message: Vec::new(),
            });
        }
    }
    if updates.is_empty() {
        return Ok(());
    }
    refs.update(updates, update_context)
}

fn sequencer_post_commit_cleanup(
    repository: &Repository,
    refs: &Refs,
    update_context: &UpdateContext<'_>,
) -> Result<()> {
    let mut need_cleanup = false;
    if matches!(refs.resolve(b"CHERRY_PICK_HEAD")?, Resolution::Found { .. }) {
        need_cleanup = true;
    }
    if matches!(refs.resolve(b"REVERT_HEAD")?, Resolution::Found { .. }) {
        need_cleanup = true;
    }
    delete_refs_if_present(refs, update_context, &[b"CHERRY_PICK_HEAD", b"REVERT_HEAD", b"AUTO_MERGE"])?;
    if !need_cleanup {
        return Ok(());
    }
    let todo = repository.git_dir.join("sequencer").join("todo");
    let Ok(data) = fs::read(&todo) else { return Ok(()) };
    let finished = match data.iter().position(|&byte| byte == b'\n') {
        None => true,
        Some(at) => at + 1 >= data.len(),
    };
    if finished {
        let _ = fs::remove_dir_all(repository.git_dir.join("sequencer"));
    }
    Ok(())
}

fn commit_post_rewrite_hook(
    repository: &Repository,
    environment: &Environment,
    root: &Path,
    prefix: &[u8],
    index_file: &Path,
    old_oid: &Oid,
    new_oid: &Oid,
) -> Result<()> {
    let mut prefix_bytes = repository.git_dir.as_os_str().as_bytes().to_vec();
    prefix_bytes.extend_from_slice(b".rewrite-");
    let (name, mut file) = tempfile::create(&prefix_bytes)
        .map_err(|error| Error::io("could not create temporary file", &repository.git_dir, &error))?;
    let line = format!("{old_oid} {new_oid}\n");
    file.write_all(line.as_bytes())
        .map_err(|error| Error::io("could not write temporary file", &repository.git_dir, &error))?;
    drop(file);
    let stdin_path = PathBuf::from(OsString::from_vec(name));
    let result = (|| -> Result<()> {
        let mut hook_env = environment.clone();
        hook_env.set("GIT_INDEX_FILE", index_file.as_os_str());
        let notices = Notices::default();
        let place = Place {
            repository: Some(repository),
            directory: root,
            prefix: OsStr::from_bytes(prefix).to_os_string(),
        };
        let advises = hooks::advises(&repository.config)?;
        let loaded = Hooks::load(place, &repository.config, &hook_env, advises, &notices)?;
        let arguments = [OsString::from("amend")];
        let options = RunOptions {
            arguments: &arguments,
            stdin: Some(stdin_path.as_path()),
            ..RunOptions::default()
        };
        let _ = loaded.run(OsStr::new("post-rewrite"), &options)?;
        let _ = notices.write_to(&mut io::stderr().lock());
        Ok(())
    })();
    let _ = fs::remove_file(&stdin_path);
    result
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let environment = context.environment.clone();
    let parsed = SYNTAX.parse(&environment, arguments)?;
    let mut cli = Cli::new();
    for event in &parsed.events {
        cli.fold(event)?;
    }
    let repository = context.repository()?;
    let precompose = Precompose::from_config(&repository.config)?;
    let arguments = precompose.arguments(&parsed.arguments);
    let prefix_os = context.enter_work_tree(&repository)?;
    let prefix = precompose.bytes(prefix_os.as_bytes());
    cli.logfile = cli_filename(&prefix, cli.logfile.take());
    cli.template = cli_filename(&prefix, cli.template.take());
    cli.pathspec_from_file = cli_filename(&prefix, cli.pathspec_from_file.take());
    let directory = context.directory()?.to_owned();
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &environment, &directory, &refs)?;
    let writer = loose::Writer::open(&odb, &repository.config, &environment)?;
    let worktree = Worktree::open(&repository, &environment, &odb)?;
    let index_path = Index::path(&repository, &environment, &directory);

    hooks::refuse(&repository, &environment, "reference-transaction")?;

    let advice = Advice::load(&environment, &repository.config)?;
    let mut status = Status::new(&repository, &environment, &odb, &refs, &prefix)?;
    status.commit_template = true;
    status.status_format = cli.status_format;
    status.null_termination = cli.null;
    if let Some(branch) = cli.branch {
        status.show_branch = branch;
        status.show_branch_explicit = true;
    }
    if let Some(ahead) = cli.ahead_behind {
        status.ahead_behind_flags = if ahead {
            xgit_core::wt_status::AheadBehind::Full
        } else {
            xgit_core::wt_status::AheadBehind::Quick
        };
    }
    if cli.null && status.status_format == Format::Long {
        return Err(Error::fatal("options '--long' and '-z' cannot be used together"));
    }
    status.finalize_config();
    let whence = status.whence;
    let current_head = read_head(&refs, &odb, repository.format.hash)?;
    let auto_comment_line = warn_auto_comment_char(&repository, &environment, &repository.config)?;
    let mut validated = validate_options(
        &mut cli,
        &repository.config,
        &environment,
        &repository,
        &refs,
        &odb,
        &directory,
        current_head.as_ref(),
        whence,
        &arguments,
        &mut status,
    )?;
    validated.cleanup_mode = cleanup_mode(validated.cleanup_arg.as_deref(), validated.use_editor)?;
    validated.auto_comment_line = auto_comment_line;

    let prepare_context = PrepareContext {
        repository: &repository,
        environment: &environment,
        odb: &odb,
        refs: &refs,
        writer: &writer,
        worktree: &worktree,
        prefix: &prefix,
        index_path: &index_path,
        directory: &directory,
        advice: &advice,
    };
    let is_status = cli.dry_run;
    let (mut prepared, _pathspec) = prepare_index(
        &prepare_context,
        &cli,
        &arguments,
        current_head.as_ref(),
        whence,
        is_status,
        validated.fixup_message.as_deref(),
        validated.fixup_prefix,
        &mut *context.out,
    )?;

    let result = (|| -> Result<u8> {
        if cli.dry_run {
            let mut out = Vec::new();
            let committable = run_status_into(
                &mut status,
                &odb,
                &prepared.index,
                &worktree,
                &prefix,
                &prepared.index_file,
                cli.amend,
                validated.verbose,
                false,
                &mut out,
            )?;
            context.write(&out)?;
            return Ok(if committable { 0 } else { 1 });
        }

        let author_ident = match prepare_to_commit(
            &prepare_context,
            &validated,
            &cli,
            &mut status,
            current_head.as_ref(),
            whence,
            &mut prepared,
            &prefix,
        )? {
            PrepareOutcome::Commit(author) => author,
            PrepareOutcome::Aborted(out) => {
                context.write(&out)?;
                return Ok(1);
            }
        };

        let settings = IdentSettings::from_config(&repository.config)?;
        let names = ObjectNames::new(&repository, &environment, Path::new("."), &refs, &odb);
        let parents: Vec<Oid>;
        let default_reflog: &[u8] = if current_head.is_none() {
            parents = Vec::new();
            b"commit (initial)"
        } else if cli.amend {
            parents = current_head.as_ref().map(|head| head.commit.parents.clone()).unwrap_or_default();
            b"commit (amend)"
        } else if whence == Whence::Merge {
            let mut list = match current_head.as_ref() {
                Some(head) => vec![head.oid],
                None => Vec::new(),
            };
            let merge_head = repository.git_dir.join("MERGE_HEAD");
            let data = fs::read(&merge_head).map_err(|error| Error::io("could not read", &merge_head, &error))?;
            let mut start = 0usize;
            while start < data.len() {
                let end = data[start..].iter().position(|&byte| byte == b'\n').map_or(data.len(), |offset| start + offset);
                let raw_line = &data[start..end];
                start = if end < data.len() { end + 1 } else { end };
                if raw_line.is_empty() {
                    continue;
                }
                let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
                match lookup_commit(&names, &odb, line)? {
                    Some((oid, _)) => list.push(oid),
                    None => {
                        return Err(Error::Fatal(
                            [b"Corrupt MERGE_HEAD file (".as_slice(), line, b")"].concat(),
                        ));
                    }
                }
            }
            let mut allow_fast_forward = true;
            let merge_mode = repository.git_dir.join("MERGE_MODE");
            if let Ok(mode) = fs::read(&merge_mode)
                && mode == b"no-ff"
            {
                allow_fast_forward = false;
            }
            if allow_fast_forward {
                let mut walk = Walk::new(&odb, &repository, &environment, &directory);
                list = walk.reduce_heads(&list)?;
            }
            parents = list;
            b"commit (merge)"
        } else {
            parents = match current_head.as_ref() {
                Some(head) => vec![head.oid],
                None => Vec::new(),
            };
            if whence.is_cherry_pick() {
                b"commit (cherry-pick)"
            } else if whence.is_rebase() {
                b"commit (rebase)"
            } else {
                b"commit"
            }
        };
        let reflog_msg: Vec<u8> = match environment.get("GIT_REFLOG_ACTION") {
            Some(action) => action.as_bytes().to_vec(),
            None => default_reflog.to_vec(),
        };

        let editmsg_path = repository.git_dir.join("COMMIT_EDITMSG");
        let mut message = fs::read(&editmsg_path).map_err(|error| {
            Error::Fatal(format!("could not read commit message: {}", errno_text(&error)).into_bytes())
        })?;
        cleanup_message(&mut message, validated.cleanup_mode, validated.verbose, &status.comment_line);
        if message_is_empty(&message, validated.cleanup_mode) && !cli.allow_empty_message {
            write_stderr(b"Aborting commit due to empty commit message.\n");
            return Err(Error::Status(1));
        }
        if template_untouched(
            &message,
            validated.template_file.as_deref(),
            validated.cleanup_mode,
            &status.comment_line,
        ) && !cli.allow_empty_message
        {
            write_stderr(b"Aborting commit; you did not edit the message.\n");
            return Err(Error::Status(1));
        }
        if validated.fixup_message.is_some()
            && message.starts_with(b"amend! ")
            && !cli.allow_empty_message
        {
            let length = commit_subject_length(&message);
            let body_slice = &message[length.min(message.len())..];
            if message_is_empty(body_slice, validated.cleanup_mode) {
                write_stderr(b"Aborting commit due to empty commit message body.\n");
                return Err(Error::Status(1));
            }
        }

        let extra_headers = if cli.amend {
            match current_head.as_ref() {
                Some(head) => read_extra_headers_excluding(&head.raw, &[b"gpgsig", b"gpgsig-sha256"]),
                None => Vec::new(),
            }
        } else {
            Vec::new()
        };

        let tree_oid = match cache_tree::write_tree(&mut prepared.index, &odb, &writer, WriteFlags::default(), None)? {
            Answer::Tree(oid) => oid,
            _ => {
                write_stderr(b"error: Error building trees\n");
                return Err(Error::Status(1));
            }
        };
        let configured_encoding =
            repository.config.string("i18n.commitencoding")?.map(<[u8]>::to_vec);
        let encoding_is_utf8 = commit_object::is_utf8_encoding(configured_encoding.as_deref());
        let encoding = if encoding_is_utf8 { None } else { configured_encoding };
        let committer = ident::committer_info(&environment, &settings, IdentFlags::STRICT)
            .map_err(ident::report_failure)?;
        commit_object::check_message(&message)?;
        let commit = Commit {
            tree: tree_oid,
            parents: parents.clone(),
            author: author_ident,
            committer,
            encoding,
            extra_headers,
            message: message.clone(),
        };
        let mut data = commit.to_bytes();
        if encoding_is_utf8 && !commit_object::ensure_utf8(&mut data) {
            write_stderr(UTF8_COMMIT_WARNING);
        }
        if let Some(key) = validated.sign_commit.as_deref() {
            let notices = Notices::default();
            let signed = sign_commit(&mut data, key, &repository, &odb, &environment, &notices);
            let _ = notices.write_to(&mut io::stderr().lock());
            if !signed? {
                return Err(Error::fatal("failed to write commit object"));
            }
        }
        let new_oid = match writer.write(ObjectKind::Commit, &data, || Error::Status(1)) {
            Ok(oid) => oid,
            Err(Error::Unsupported(what)) => return Err(Error::Unsupported(what)),
            Err(_) => return Err(Error::fatal("failed to write commit object")),
        };

        let mut reflog = Vec::new();
        reflog.extend_from_slice(&reflog_msg);
        reflog.extend_from_slice(b": ");
        match message.iter().position(|&byte| byte == b'\n') {
            Some(at) => reflog.extend_from_slice(&message[..=at]),
            None => {
                reflog.extend_from_slice(&message);
                reflog.push(b'\n');
            }
        }
        let update = RefUpdate {
            name: b"HEAD".to_vec(),
            new: Some(NewValue::Oid(new_oid)),
            old: Some(match &current_head {
                Some(head) => OldValue::Oid(head.oid),
                None => OldValue::Missing,
            }),
            symbolic: SymbolicPolicy::Follow,
            log: LogPolicy::Configured,
            message: reflog,
        };
        let update_context = UpdateContext {
            repository: &repository,
            environment: &environment,
            odb: &odb,
        };
        refs.update(vec![update], &update_context)?;

        sequencer_post_commit_cleanup(&repository, &refs, &update_context)?;
        for name in ["MERGE_HEAD", "MERGE_LABELS", "MERGE_MSG", "MERGE_MODE", "SQUASH_MSG"] {
            let _ = fs::remove_file(repository.git_dir.join(name));
        }

        if let Some((real_path, mut real_index)) = prepared.real_to_write.take() {
            write_index_at(
                &repository,
                &environment,
                &odb,
                &prefix,
                &worktree,
                &mut real_index,
                &real_path,
                "repository has been updated, but unable to write\nnew index file. Check that disk is not full and quota is\nnot exceeded, and then \"git restore --staged :/\" to recover.",
            )?;
            if let Ok(mut rerere_index) = Index::read_with_sparsity(
                &repository,
                &environment,
                &odb,
                &real_path,
                FullIndex::NotRequired,
            ) {
                let mut err = io::stderr();
                let _ = xgit_core::rerere::repo_rerere(
                    &repository,
                    &environment,
                    &odb,
                    &mut rerere_index,
                    &directory,
                    xgit_core::rerere::Flags::default(),
                    &mut err,
                );
            }
        }

        let _ = xgit_core::maintenance::run_auto_maintenance(
            &repository,
            &environment,
            &directory,
            cli.quiet != 0,
            false,
        )?;

        let root = repository.work_tree.as_deref().unwrap_or(repository.git_dir.as_path());
        let mut child_env = environment.clone();
        let author_split = ident::split_ident_line(&commit.author);
        if let Some(split) = author_split {
            child_env.set("GIT_AUTHOR_NAME", OsString::from_vec(split.name.to_vec()));
            child_env.set("GIT_AUTHOR_EMAIL", OsString::from_vec(split.mail.to_vec()));
            let mut date = b"@".to_vec();
            if let Some(date_time) = split.date_time {
                date.extend_from_slice(date_time);
            }
            child_env.set("GIT_AUTHOR_DATE", OsString::from_vec(date));
        }
        let _ = hook_status(
            &repository,
            &child_env,
            root,
            &prefix,
            &index_path,
            validated.use_editor,
            "post-commit",
            &[],
        )?;
        if cli.amend
            && !cli.no_post_rewrite
            && let Some(head) = current_head.as_ref()
        {
            commit::copy_notes_rewrite(
                &repository,
                &context.environment,
                &refs,
                &odb,
                &directory,
                &head.oid,
                &new_oid,
            )?;
            commit_post_rewrite_hook(
                &repository,
                &child_env,
                root,
                &prefix,
                &index_path,
                &head.oid,
                &new_oid,
            )?;
        }
        if cli.quiet == 0 {
            let mut out = Vec::new();
            commit::print_commit_summary(
                &repository,
                &environment,
                &odb,
                &refs,
                &directory,
                &new_oid,
                SummaryFlags {
                    initial: current_head.is_none(),
                    show_author_date: validated.author_message.is_some() || validated.force_date.is_some(),
                },
                &mut out,
            )?;
            context.write(&out)?;
        }
        {
            let mut err = io::stderr().lock();
            xgit_core::autostash::apply_merge_autostash(
                &repository,
                &environment,
                &refs,
                &odb,
                &directory,
                context.out,
                &mut err,
            )?;
        }
        Ok(0)
    })();
    prepared.cleanup();
    result
}
