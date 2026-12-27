//! Shared pieces of `git bisect`: state files, terms, refs, commit names and the status
//! and message helpers that upstream `builtin/bisect.c` prints.

use std::fs;
use std::io::{IsTerminal as _, Read as _, Write};
use std::path::{Path, PathBuf};

use crate::commit_object::Commit;
use crate::error::errno_text;
use crate::lockfile::{Lock, LockOptions};
use crate::object::ObjectKind;
use crate::object_name::{Answer, Hint, ObjectNames, Options as NameOptions};
use crate::oid::Oid;
use crate::pretty::{format_subject, skip_blank_lines};
use crate::refname::{RefNameOptions, check_refname_format};
use crate::refs::{LogPolicy, NewValue, RefUpdate, SymbolicPolicy, UpdateContext};
use crate::{Error, Result};

use super::{Outcome, Run};

pub trait Driver {
    fn checkout(&mut self, args: &[Vec<u8>], out: &mut dyn Write) -> Result<u8>;
    fn show(&mut self, oid: &Oid, out: &mut dyn Write) -> Result<u8>;
    fn visualize(&mut self, args: &[Vec<u8>], out: &mut dyn Write) -> Result<u8>;
    fn shell(&mut self, command: &[u8]) -> Result<i32>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Terms {
    pub bad: Vec<u8>,
    pub good: Vec<u8>,
}

impl Terms {
    pub fn default_bad_good() -> Self {
        Self { bad: b"bad".to_vec(), good: b"good".to_vec() }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResetMode {
    Original,
    Found,
}

pub enum Lookup {
    Missing,
    NotCommit,
    Commit(Oid),
}

pub fn cat(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

pub fn error_text(error: &Error) -> Vec<u8> {
    match error {
        Error::Fatal(text) | Error::Unsupported(text) => text.clone(),
        Error::Failed { message, .. } => message.clone(),
        Error::Usage { text, .. } => text.clone(),
        Error::Status(status) => format!("status {status}").into_bytes(),
        Error::ClosedOutput => b"closed output".to_vec(),
    }
}

pub fn failed(message: Vec<u8>) -> Error {
    Error::Failed { message, status: 1 }
}

impl Run<'_> {
    pub fn path(&self, name: &str) -> PathBuf {
        self.repository.git_dir.join(name)
    }

    pub fn write_out(&mut self, bytes: &[u8]) -> Result<()> {
        self.out.write_all(bytes).map_err(|error| write_error(&error))
    }

    pub fn write_err(&mut self, bytes: &[u8]) -> Result<()> {
        self.err.write_all(bytes).map_err(|error| write_error(&error))
    }

    pub fn flush_out(&mut self) -> Result<()> {
        self.out.flush().map_err(|error| write_error(&error))
    }

    pub fn lookup(&self, name: &[u8]) -> Result<Lookup> {
        let names = ObjectNames::new(self.repository, self.environment, self.directory, self.refs, self.odb);
        let answer = names.resolve(name, &NameOptions { hint: Hint::Any, ..NameOptions::default() })?;
        let Answer::Found(named) = answer else { return Ok(Lookup::Missing) };
        Ok(match names.peel_to_commit(&named.oid)? {
            Some(commit) => Lookup::Commit(commit),
            None => Lookup::NotCommit,
        })
    }

    pub fn resolve_oid(&self, name: &[u8]) -> Result<Option<Oid>> {
        let names = ObjectNames::new(self.repository, self.environment, self.directory, self.refs, self.odb);
        match names.resolve(name, &NameOptions { hint: Hint::Any, ..NameOptions::default() })? {
            Answer::Found(named) => Ok(Some(named.oid)),
            _ => Ok(None),
        }
    }

    pub fn resolve_commit(&self, name: &[u8]) -> Result<Option<Oid>> {
        match self.lookup(name)? {
            Lookup::Commit(oid) => Ok(Some(oid)),
            _ => Ok(None),
        }
    }

    pub fn ref_oid(&self, name: &[u8]) -> Result<Option<Oid>> {
        match self.refs.resolve(name)? {
            crate::refs::Resolution::Found { oid, .. } => Ok(Some(oid)),
            _ => Ok(None),
        }
    }

    pub fn ref_exists(&self, name: &[u8]) -> Result<bool> {
        Ok(self.ref_oid(name)?.is_some())
    }

    pub fn update_ref(&self, name: &[u8], oid: Oid) -> Result<()> {
        let context = UpdateContext {
            repository: self.repository,
            environment: self.environment,
            odb: self.odb,
        };
        let update = RefUpdate {
            name: name.to_vec(),
            new: Some(NewValue::Oid(oid)),
            old: None,
            symbolic: SymbolicPolicy::Replace,
            log: LogPolicy::Never,
            message: Vec::new(),
        };
        self.refs.update(vec![update], &context)
    }

    pub fn delete_ref(&self, name: &[u8]) -> Result<()> {
        let context = UpdateContext {
            repository: self.repository,
            environment: self.environment,
            odb: self.odb,
        };
        let update = RefUpdate {
            name: name.to_vec(),
            new: Some(NewValue::Deleted),
            old: None,
            symbolic: SymbolicPolicy::Replace,
            log: LogPolicy::Never,
            message: b"bisect: remove".to_vec(),
        };
        self.refs.update(vec![update], &context)
    }

    pub fn commit_subject(&self, oid: &Oid) -> Result<Vec<u8>> {
        let Some(object) = self.odb.read(oid)? else { return Ok(Vec::new()) };
        if object.kind != ObjectKind::Commit {
            return Ok(Vec::new());
        }
        let commit = Commit::parse(&object.data, self.odb.hash())?;
        let skip = skip_blank_lines(&commit.message);
        let mut out = Vec::new();
        format_subject(&mut out, &commit.message[skip..], b" ");
        Ok(out)
    }

    pub fn commit_line(&self, oid: &Oid) -> Result<Vec<u8>> {
        let subject = self.commit_subject(oid)?;
        Ok(cat(&[b"[", oid.to_string().as_bytes(), b"] ", &subject]))
    }

    pub fn append_log(&mut self, data: &[u8]) -> Result<()> {
        let path = self.path("BISECT_LOG");
        let mut existing = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(Error::io("couldn't open the file", &path, &error)),
        };
        existing.extend_from_slice(data);
        write_atomic(&path, &existing)
    }

    pub fn log_line(&mut self, line: &[u8]) -> Result<()> {
        self.write_out(line)?;
        let mut entry = b"# ".to_vec();
        entry.extend_from_slice(line);
        self.append_log(&entry)
    }
}

pub fn write_error(error: &std::io::Error) -> Error {
    if error.kind() == std::io::ErrorKind::BrokenPipe {
        return Error::ClosedOutput;
    }
    Error::fatal(format!("write failure on standard output: {}", errno_text(error)))
}

pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let mut lock = Lock::acquire(path, LockOptions::default())
        .map_err(|error| Error::Fatal(error_text(&error)))?;
    lock.write_all(data).map_err(|error| Error::io("could not write to file", path, &error))?;
    lock.commit()
        .map_err(|error| Error::io("could not write to file", path, &error))
}

pub fn write_file(path: &Path, data: &[u8]) -> Result<()> {
    write_atomic(path, data)
}

pub fn read_optional(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => Ok(None),
        Err(error) => Err(Error::io("could not read", path, &error)),
    }
}

pub fn is_empty_or_missing(path: &Path) -> bool {
    match fs::metadata(path) {
        Ok(meta) => !meta.is_file() || meta.len() == 0,
        Err(_) => true,
    }
}

pub fn trim_start(mut bytes: &[u8]) -> &[u8] {
    while let [first, rest @ ..] = bytes {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

pub fn trim(mut bytes: &[u8]) -> &[u8] {
    while let [first, rest @ ..] = bytes {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let [rest @ .., last] = bytes {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

pub fn lines(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut rest = data;
    while !rest.is_empty() {
        let end = rest.iter().position(|&byte| byte == b'\n').unwrap_or(rest.len());
        out.push(&rest[..end]);
        rest = if end < rest.len() { &rest[end + 1..] } else { &[] };
    }
    out
}

pub fn unlink_quiet(path: &Path) {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {}
    }
}

pub fn load_terms(run: &Run<'_>, terms: &mut Terms, missing_ok: bool) -> Result<bool> {
    let path = run.path("BISECT_TERMS");
    let data = match read_optional(&path)? {
        Some(data) => data,
        None => return Ok(missing_ok),
    };
    let parsed = lines(&data);
    if parsed.len() < 2 {
        return Ok(false);
    }
    terms.bad = parsed[0].to_vec();
    terms.good = parsed[1].to_vec();
    Ok(true)
}

pub fn read_bisect_terms(run: &Run<'_>) -> Result<Terms> {
    let path = run.path("BISECT_TERMS");
    let data = match read_optional(&path)? {
        Some(data) => data,
        None => return Ok(Terms::default_bad_good()),
    };
    let parsed = lines(&data);
    let Some(bad) = parsed.first() else {
        return Err(Error::Fatal(format!(
            "could not read bad term from file '{}'",
            path.display()
        ).into_bytes()));
    };
    let Some(good) = parsed.get(1) else {
        return Err(Error::Fatal(format!(
            "could not read good term from file '{}'",
            path.display()
        ).into_bytes()));
    };
    Ok(Terms { bad: bad.to_vec(), good: good.to_vec() })
}

pub fn check_term_format(term: &[u8], orig_term: &[u8]) -> Result<()> {
    let full = cat(&[b"refs/bisect/", term]);
    if !check_refname_format(&full, RefNameOptions::default()) {
        return Err(failed(cat(&[b"'", term, b"' is not a valid term"])));
    }
    for word in ["help", "start", "skip", "next", "reset", "visualize", "view", "replay", "log", "run", "terms"] {
        if term == word.as_bytes() {
            return Err(failed(cat(&[b"can't use the builtin command '", term, b"' as a term"])));
        }
    }
    if orig_term != b"bad"
        && (term == b"bad" || term == b"new")
        || orig_term != b"good" && (term == b"good" || term == b"old")
    {
        return Err(failed(cat(&[b"can't change the meaning of the term '", term, b"'"])));
    }
    Ok(())
}

pub fn write_terms(run: &Run<'_>, bad: &[u8], good: &[u8]) -> Result<()> {
    if bad == good {
        return Err(failed(b"please use two different terms".to_vec()));
    }
    check_term_format(bad, b"bad")?;
    check_term_format(good, b"good")?;
    write_file(&run.path("BISECT_TERMS"), &cat(&[bad, b"\n", good, b"\n"]))
}

pub fn one_of(term: &[u8], options: &[&[u8]]) -> bool {
    options.iter().any(|option| *option == term)
}

pub fn check_and_set_terms(run: &mut Run<'_>, terms: &mut Terms, cmd: &[u8]) -> Result<bool> {
    let has_term_file = !is_empty_or_missing(&run.path("BISECT_TERMS"));
    if one_of(cmd, &[b"skip", b"start", b"terms"]) {
        return Ok(true);
    }
    if has_term_file && cmd != terms.bad && cmd != terms.good {
        return Err(failed(cat(&[
            b"Invalid command: you're currently in a ",
            &terms.bad,
            b"/",
            &terms.good,
            b" bisect",
        ])));
    }
    if !has_term_file {
        if one_of(cmd, &[b"bad", b"good"]) {
            terms.bad = b"bad".to_vec();
            terms.good = b"good".to_vec();
            write_terms(run, &terms.bad, &terms.good)?;
        } else if one_of(cmd, &[b"new", b"old"]) {
            terms.bad = b"new".to_vec();
            terms.good = b"old".to_vec();
            write_terms(run, &terms.bad, &terms.good)?;
        }
    }
    Ok(true)
}

pub fn bisect_status(run: &Run<'_>, terms: &Terms) -> Result<(usize, usize)> {
    let bad_name = cat(&[b"refs/bisect/", &terms.bad]);
    let bad = usize::from(run.ref_exists(&bad_name)?);
    let mut good = 0usize;
    let prefix = cat(&[terms.good.as_slice(), b"-"]);
    for reference in run.refs.list(b"refs/bisect/")? {
        let Some(name) = reference.name.strip_prefix(b"refs/bisect/".as_slice()) else { continue };
        if name.starts_with(&prefix) {
            good += 1;
        }
    }
    Ok((good, bad))
}

pub fn bisect_print_status(run: &mut Run<'_>, terms: &Terms) -> Result<()> {
    let (good, bad) = bisect_status(run, terms)?;
    if good > 0 && bad > 0 {
        return Ok(());
    }
    let line = if good == 0 && bad == 0 {
        cat(&[b"status: waiting for both '", &terms.good, b"' and '", &terms.bad, b"' commits\n"])
    } else if good > 0 {
        let noun = if good == 1 { "commit known" } else { "commits known" };
        cat(&[
            b"status: waiting for '",
            &terms.bad,
            b"' commit, ",
            good.to_string().as_bytes(),
            b" '",
            &terms.good,
            b"' ",
            noun.as_bytes(),
            b"\n",
        ])
    } else {
        cat(&[
            b"status: waiting for '",
            &terms.good,
            b"' commit(s), '",
            &terms.bad,
            b"' commit known\n",
        ])
    };
    run.log_line(&line)
}

pub fn decide_next(
    run: &mut Run<'_>,
    terms: &Terms,
    current_term: Option<&[u8]>,
    missing_good: bool,
    missing_bad: bool,
) -> Result<bool> {
    if !missing_good && !missing_bad {
        return Ok(true);
    }
    let Some(current_term) = current_term else { return Ok(false) };
    if missing_good && !missing_bad && current_term == terms.good {
        run.write_err(&cat(&[b"warning: bisecting only with a ", &terms.bad, b" commit\n"]))?;
        if !std::io::stdin().is_terminal() {
            return Ok(true);
        }
        run.write_err(b"Are you sure [Y/n]? ")?;
        let mut answer = Vec::new();
        let _ = std::io::stdin().read_to_end(&mut answer);
        if answer.first().is_some_and(|byte| *byte == b'N' || *byte == b'n') {
            return Ok(false);
        }
        return Ok(true);
    }
    let vocab_bad = b"bad|new".as_slice();
    let vocab_good = b"good|old".as_slice();
    let message = if !is_empty_or_missing(&run.path("BISECT_START")) {
        cat(&[
            b"You need to give me at least one ",
            vocab_bad,
            b" and ",
            vocab_good,
            b" revision.\nYou can use \"git bisect ",
            vocab_bad,
            b"\" and \"git bisect ",
            vocab_good,
            b"\" for that.",
        ])
    } else {
        cat(&[
            b"You need to start by \"git bisect start\".\nYou then need to give me at least one ",
            vocab_good,
            b" and ",
            vocab_bad,
            b" revision.\nYou can use \"git bisect ",
            vocab_good,
            b"\" and \"git bisect ",
            vocab_bad,
            b"\" for that.",
        ])
    };
    Err(failed(message))
}

pub fn next_check(run: &mut Run<'_>, terms: &Terms, current_term: Option<&[u8]>) -> Result<bool> {
    let (good, bad) = bisect_status(run, terms)?;
    decide_next(run, terms, current_term, good == 0, bad == 0)
}

pub fn autostart(run: &mut Run<'_>) -> Result<bool> {
    if !is_empty_or_missing(&run.path("BISECT_START")) {
        return Ok(true);
    }
    run.write_err(b"You need to start by \"git bisect start\"\n")?;
    if !std::io::stdin().is_terminal() {
        return Ok(false);
    }
    run.write_err(b"Do you want me to do it for you [Y/n]? ")?;
    let mut answer = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut answer);
    if answer.first().is_some_and(|byte| *byte == b'n' || *byte == b'N') {
        return Ok(false);
    }
    let outcome = super::state::start_command(run, &[])?;
    if outcome.is_success() {
        Ok(true)
    } else {
        Ok(false)
    }
}

pub fn clean_state(run: &mut Run<'_>) -> Result<()> {
    let mut names: Vec<Vec<u8>> = run
        .refs
        .list(b"refs/bisect/")?
        .into_iter()
        .map(|reference| reference.name)
        .collect();
    names.push(b"BISECT_HEAD".to_vec());
    names.push(b"BISECT_EXPECTED_REV".to_vec());
    let mut result = Ok(());
    for name in names {
        if run.ref_oid(&name)?.is_some() {
            if let Err(error) = run.delete_ref(&name) {
                if result.is_ok() {
                    result = Err(error);
                }
            }
        }
    }
    for name in [
        "BISECT_ANCESTORS_OK",
        "BISECT_LOG",
        "BISECT_NAMES",
        "BISECT_RUN",
        "BISECT_TERMS",
        "BISECT_FIRST_PARENT",
        "BISECT_RESET_WHEN_FOUND",
        "BISECT_START",
    ] {
        unlink_quiet(&run.path(name));
    }
    result
}

pub fn parse_reset_when_found(value: &[u8]) -> Result<ResetMode> {
    match value {
        b"original" => Ok(ResetMode::Original),
        b"found" => Ok(ResetMode::Found),
        _ => Err(failed(cat(&[b"invalid value for '--reset-when-found': '", value, b"'"]))),
    }
}

pub fn read_reset_when_found(run: &mut Run<'_>) -> Result<Option<ResetMode>> {
    let path = run.path("BISECT_RESET_WHEN_FOUND");
    let Some(data) = read_optional(&path)? else { return Ok(None) };
    let value = trim(&data);
    if value.is_empty() {
        return Ok(None);
    }
    parse_reset_when_found(value).map(Some)
}

pub fn bisect_reset(run: &mut Run<'_>, commit: Option<&[u8]>, quiet: bool) -> Result<()> {
    let branch: Vec<u8> = match commit {
        Some(commit) => {
            if run.resolve_commit(commit)?.is_none() {
                return Err(failed(cat(&[b"'", commit, b"' is not a valid commit"])));
            }
            commit.to_vec()
        }
        None => {
            let path = run.path("BISECT_START");
            match read_optional(&path)? {
                Some(data) => {
                    if data.is_empty() {
                        run.write_out(b"We are not bisecting.\n")?;
                        Vec::new()
                    } else {
                        trim(&data).to_vec()
                    }
                }
                None => Vec::new(),
            }
        }
    };
    if !branch.is_empty() && !run.ref_exists(b"BISECT_HEAD")? {
        let mut args: Vec<Vec<u8>> = vec![b"--ignore-other-worktrees".to_vec()];
        if quiet {
            args.push(b"--quiet".to_vec());
        }
        args.push(branch.clone());
        args.push(b"--".to_vec());
        let status = run.driver.checkout(&args, &mut *run.out)?;
        if status != 0 {
            return Err(failed(cat(&[
                b"could not check out original HEAD '",
                &branch,
                b"'. Try 'git bisect reset <commit>'.",
            ])));
        }
    }
    Ok(())
}

pub fn reset_when_found(run: &mut Run<'_>, mode: ResetMode) -> Result<()> {
    let commit = match mode {
        ResetMode::Original => None,
        ResetMode::Found => {
            let terms = read_bisect_terms(run)?;
            Some(cat(&[b"refs/bisect/", &terms.bad]))
        }
    };
    bisect_reset(run, commit.as_deref(), true)?;
    clean_state(run)
}

pub fn usage_unknown(arg: &[u8]) -> Error {
    super::usage_error(Some(&cat(&[b"unknown command: '", arg, b"'"])))
}

pub fn catch_step(run: &mut Run<'_>, result: Result<Outcome>) -> Result<Outcome> {
    match result {
        Ok(outcome) => Ok(outcome),
        Err(Error::Failed { message, status }) => {
            run.write_err(&cat(&[b"error: ", &message, b"\n"]))?;
            if let Some(outcome) = Outcome::from_status(status) {
                Ok(outcome)
            } else {
                Err(Error::Status(status))
            }
        }
        Err(Error::Status(status)) => match Outcome::from_status(status) {
            Some(outcome) => Ok(outcome),
            None => Err(Error::Status(status)),
        },
        Err(error) => Err(error),
    }
}
