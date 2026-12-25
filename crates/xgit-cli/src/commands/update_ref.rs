//! `git update-ref`: change refs safely, directly or from standard input.
//!
//! Behavior follows upstream `builtin/update-ref.c`.

use std::ffi::OsString;
use std::io::{self, BufRead as _, Write};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::ctype;
use xgit_core::environment::Environment;
use xgit_core::object_name::{Answer, ObjectNames, Options as ResolveOptions};
use xgit_core::odb::Odb;
use xgit_core::oid::{HashKind, Oid};
use xgit_core::refname::{self, RefNameOptions};
use xgit_core::refs::{
    AddFailure, LogPolicy, NewValue, OldValue, RefUpdate, Rejected, Refs, SymbolicPolicy, Transaction, UpdateContext,
};
use xgit_core::{Error, Result, quote};

use crate::context::{Context, write_error};
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Message,
    Delete,
    NoDeref,
    NullTerminated,
    Stdin,
    CreateReflog,
    BatchUpdates,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git update-ref [<options>] -d <refname> [<old-oid>]",
        "git update-ref [<options>]    <refname> <new-oid> [<old-oid>]",
        "git update-ref [<options>] --stdin [-z] [--batch-updates]",
    ],
    options: &[
        Opt::new(Id::Message, "m", "", "reason of the update").takes("reason").no_negation(),
        Opt::new(Id::Delete, "d", "", "delete the reference"),
        Opt::new(Id::NoDeref, "", "no-deref", "update <refname> not the one it points to"),
        Opt::new(Id::NullTerminated, "z", "", "stdin has NUL-terminated arguments"),
        Opt::new(Id::Stdin, "", "stdin", "read updates from stdin"),
        Opt::new(Id::CreateReflog, "", "create-reflog", "create a reflog"),
        Opt::new(Id::BatchUpdates, "0", "batch-updates", "batch reference updates"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

const ALLOW_ONELEVEL: RefNameOptions = RefNameOptions { allow_onelevel: true, refspec_pattern: false };
const NO_DEREF: u32 = 1;

struct Settings {
    delete: bool,
    no_deref: bool,
    end_null: bool,
    create_reflog: bool,
    batch_updates: bool,
    message: Option<Vec<u8>>,
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut settings = Settings {
        delete: false,
        no_deref: false,
        end_null: false,
        create_reflog: false,
        batch_updates: false,
        message: None,
    };
    let mut read_stdin = false;
    for event in &parsed.events {
        let on = !event.negated;
        match event.id {
            Id::Message => settings.message = event.value.as_ref().map(|value| value.as_bytes().to_vec()),
            Id::Delete => settings.delete = on,
            Id::NoDeref => settings.no_deref = on,
            Id::NullTerminated => settings.end_null = on,
            Id::Stdin => read_stdin = on,
            Id::CreateReflog => settings.create_reflog = on,
            Id::BatchUpdates => settings.batch_updates = on,
        }
    }
    if settings.message.as_ref().is_some_and(Vec::is_empty) {
        return Err(Error::fatal("Refusing to perform update with empty message."));
    }
    if read_stdin {
        if settings.delete || !parsed.arguments.is_empty() {
            return Err(SYNTAX.misuse(None));
        }
        return read_standard_input(context, settings);
    }
    if settings.batch_updates {
        return Err(Error::fatal("--batch-updates can only be used with --stdin"));
    }
    if settings.end_null {
        return Err(SYNTAX.misuse(None));
    }
    let arguments = &parsed.arguments;
    if settings.delete {
        if arguments.is_empty() || arguments.len() > 2 {
            return Err(SYNTAX.misuse(None));
        }
    } else if arguments.len() < 2 || arguments.len() > 3 {
        return Err(SYNTAX.misuse(None));
    }
    let repository = context.repository()?;
    let refs = Refs::open(&repository)?;
    let directory = context.directory()?.to_owned();
    let odb = Odb::open(&repository, &context.environment, directory.as_path(), &refs)?;
    let update_context = UpdateContext { repository: &repository, environment: &context.environment, odb: &odb };
    let names =
        ObjectNames::new(&repository, &context.environment, directory.as_path(), &refs, &odb).without_id_warnings();
    let resolve = |text: &[u8], old: bool| -> Result<Oid> {
        match names.resolve(text, &ResolveOptions::default()) {
            Ok(Answer::Found(named)) => Ok(named.oid),
            Err(error @ Error::Unsupported(_)) => Err(error),
            _ => {
                let tail: &[u8] = if old { b": not a valid old SHA1" } else { b": not a valid SHA1" };
                Err(Error::fatal([text, tail].concat()))
            }
        }
    };
    let symbolic = if settings.no_deref { SymbolicPolicy::Replace } else { SymbolicPolicy::Follow };
    let log = if settings.create_reflog { LogPolicy::Always } else { LogPolicy::Configured };
    let message = settings.message.unwrap_or_default();
    let refname = arguments[0].as_bytes();
    if settings.delete {
        let old = match arguments.get(1).map(|value| value.as_bytes()) {
            None => None,
            Some([]) => None,
            Some(value) => {
                let oid = resolve(value, true)?;
                (!oid.is_null()).then_some(OldValue::Oid(oid))
            }
        };
        let update = RefUpdate {
            name: refname.to_vec(),
            new: Some(NewValue::Deleted),
            old,
            symbolic,
            log: LogPolicy::Configured,
            message,
        };
        let result = refs.update(vec![update], &update_context);
        let _ = odb.notices().write_to(&mut io::stderr().lock());
        return match result {
            Ok(()) => Ok(0),
            Err(Error::Fatal(text)) => Err(Error::Failed { message: text, status: 1 }),
            Err(error) => Err(error),
        };
    }
    let oid = resolve(arguments[1].as_bytes(), false)?;
    let old = match arguments.get(2).map(|value| value.as_bytes()) {
        None => None,
        Some([]) => Some(OldValue::Missing),
        Some(value) => Some(OldValue::Oid(resolve(value, true)?)),
    };
    let update =
        RefUpdate { name: refname.to_vec(), new: Some(NewValue::Oid(oid)), old, symbolic, log, message };
    let result = refs.update(vec![update], &update_context);
    let _ = odb.notices().write_to(&mut io::stderr().lock());
    match result {
        Ok(()) => Ok(0),
        Err(Error::Fatal(text)) => {
            let mut failure = b"update_ref failed for ref '".to_vec();
            failure.extend_from_slice(refname);
            failure.extend_from_slice(b"': ");
            failure.extend_from_slice(&text);
            Err(Error::fatal(failure))
        }
        Err(error) => Err(error),
    }
}

fn read_standard_input(context: &mut Context<'_>, settings: Settings) -> Result<u8> {
    let repository = context.repository()?;
    let refs = Refs::open(&repository)?;
    let directory = context.directory()?.to_owned();
    let Context { environment, out, .. } = context;
    let environment: &Environment = environment;
    let odb = Odb::open(&repository, environment, directory.as_path(), &refs)?;
    let update_context = UpdateContext { repository: &repository, environment, odb: &odb };
    let names = ObjectNames::new(&repository, environment, directory.as_path(), &refs, &odb).without_id_warnings();
    let default_flags = if settings.no_deref { NO_DEREF } else { 0 };
    let transaction = if settings.batch_updates {
        refs.batch_transaction(&update_context)
    } else {
        refs.transaction(&update_context)
    };
    let mut session = Session {
        transaction,
        names: &names,
        out: &mut **out,
        hash: repository.format.hash,
        update_flags: default_flags,
        default_flags,
        create_reflog: settings.create_reflog,
        message: settings.message.as_deref().unwrap_or_default(),
        termination: if settings.end_null { 0 } else { b'\n' },
    };
    let result = update_refs_stdin(&mut session);
    drop(session);
    let _ = odb.notices().write_to(&mut io::stderr().lock());
    result
}

struct Session<'a, 'o> {
    transaction: Transaction<'a>,
    names: &'o ObjectNames<'a>,
    out: &'o mut dyn Write,
    hash: HashKind,
    update_flags: u32,
    default_flags: u32,
    create_reflog: bool,
    message: &'o [u8],
    termination: u8,
}

impl Session<'_, '_> {
    fn symbolic(&self) -> SymbolicPolicy {
        if self.update_flags & NO_DEREF != 0 { SymbolicPolicy::Replace } else { SymbolicPolicy::Follow }
    }

    fn apply(
        &mut self,
        name: Vec<u8>,
        new: Option<NewValue>,
        old: Option<OldValue>,
        create_reflog: bool,
    ) -> Result<()> {
        let update = RefUpdate {
            name,
            new,
            old,
            symbolic: self.symbolic(),
            log: if create_reflog && self.create_reflog {
                LogPolicy::Always
            } else {
                LogPolicy::Configured
            },
            message: self.message.to_vec(),
        };
        let result = match self.transaction.add(update) {
            Ok(()) => Ok(()),
            Err(AddFailure::Error(error)) => Err(error),
            Err(AddFailure::Rejected(rejected)) => self.print_rejected(&rejected),
        };
        self.update_flags = self.default_flags;
        result
    }

    fn print_rejected(&mut self, rejected: &Rejected) -> Result<()> {
        if !rejected.details.is_empty() {
            let mut text = b"error: ".to_vec();
            text.extend_from_slice(&rejected.details);
            text.push(b'\n');
            let mut stderr = io::stderr().lock();
            stderr.write_all(&text).map_err(|error| write_error(&error))?;
        }
        let mut line = b"rejected ".to_vec();
        line.extend_from_slice(&rejected.name);
        line.push(b' ');
        line.extend_from_slice(&rejected.new);
        line.push(b' ');
        line.extend_from_slice(&rejected.old);
        line.push(b' ');
        line.extend_from_slice(rejected.reason.message());
        line.push(b'\n');
        self.out.write_all(&line).map_err(|error| write_error(&error))
    }

    fn print_rejections(&mut self) -> Result<()> {
        let rejections = self.transaction.rejections().to_vec();
        for rejected in &rejections {
            self.print_rejected(rejected)?;
        }
        Ok(())
    }

    fn report_ok(&mut self, command: &str) -> Result<()> {
        let text = format!("{command}: ok\n");
        self.out.write_all(text.as_bytes()).map_err(|error| write_error(&error))?;
        self.out.flush().map_err(|error| write_error(&error))
    }

    fn resolve_oid(&self, text: &[u8]) -> Result<Option<Oid>> {
        match self.names.resolve(text, &ResolveOptions::default()) {
            Ok(Answer::Found(named)) => Ok(Some(named.oid)),
            Err(error @ Error::Unsupported(_)) => Err(error),
            _ => Ok(None),
        }
    }
}

fn shown(text: &[u8]) -> &[u8] {
    match text.iter().position(|&byte| byte == 0) {
        Some(end) => &text[..end],
        None => text,
    }
}

fn ref_message(command: &str, refname: &[u8], tail: &[u8]) -> Vec<u8> {
    let mut text = command.as_bytes().to_vec();
    text.push(b' ');
    text.extend_from_slice(refname);
    text.extend_from_slice(tail);
    text
}

struct Reader<'a> {
    line: &'a [u8],
    pos: usize,
    termination: u8,
}

impl Reader<'_> {
    fn peek(&self) -> u8 {
        self.line.get(self.pos).copied().unwrap_or(0)
    }

    fn rest(&self) -> &[u8] {
        self.line.get(self.pos..).unwrap_or(b"")
    }

    fn at_end(&self) -> bool {
        self.pos == self.line.len()
    }

    fn advance(&mut self) {
        self.pos = self.pos.saturating_add(1);
    }

    fn parse_arg(&mut self) -> Result<Vec<u8>> {
        if self.peek() == b'"' {
            let orig = self.rest().to_vec();
            let Some((arg, consumed)) = quote::unquote_c_style(&orig) else {
                return Err(Error::fatal([&b"badly quoted argument: "[..], shown(&orig)].concat()));
            };
            self.pos += consumed;
            let next = self.peek();
            if next != 0 && !ctype::is_space(next) {
                return Err(Error::fatal(
                    [&b"unexpected character after quoted argument: "[..], shown(&orig)].concat(),
                ));
            }
            Ok(arg)
        } else {
            let start = self.pos;
            let mut end = self.pos;
            while let Some(&byte) = self.line.get(end) {
                if byte == 0 || ctype::is_space(byte) {
                    break;
                }
                end += 1;
            }
            self.pos = end;
            Ok(self.line.get(start..end).unwrap_or_default().to_vec())
        }
    }

    fn parse_refname(&mut self) -> Result<Option<Vec<u8>>> {
        let name = if self.termination != 0 {
            self.parse_arg()?
        } else {
            let rest = self.rest();
            let end = rest.iter().position(|&byte| byte == 0).unwrap_or(rest.len());
            let name = rest[..end].to_vec();
            self.pos += end;
            name
        };
        if name.is_empty() {
            return Ok(None);
        }
        if !refname::check_refname_format(&name, ALLOW_ONELEVEL) {
            return Err(Error::fatal([&b"invalid ref format: "[..], &name[..]].concat()));
        }
        Ok(Some(name))
    }

    fn parse_next_refname(&mut self) -> Result<Option<Vec<u8>>> {
        if self.termination != 0 {
            let peek = self.peek();
            if peek == 0 || peek == self.termination {
                return Ok(None);
            }
            if peek != b' ' {
                return Err(Error::fatal([&b"expected SP but got: "[..], shown(self.rest())].concat()));
            }
        } else if self.peek() != 0 {
            return Ok(None);
        }
        self.advance();
        self.parse_refname()
    }

    fn parse_next_arg(&mut self) -> Result<Option<Vec<u8>>> {
        if self.termination != 0 {
            let peek = self.peek();
            if peek == 0 || peek == self.termination {
                return Ok(None);
            }
            if peek != b' ' {
                return Err(Error::fatal([&b"expected SP but got: "[..], shown(self.rest())].concat()));
            }
            self.advance();
            let arg = self.parse_arg()?;
            Ok((!arg.is_empty()).then_some(arg))
        } else {
            if self.peek() != 0 {
                return Ok(None);
            }
            self.advance();
            let rest = self.rest();
            let end = rest.iter().position(|&byte| byte == 0).unwrap_or(rest.len());
            let arg = rest[..end].to_vec();
            self.pos += end;
            Ok((!arg.is_empty()).then_some(arg))
        }
    }
}

fn invalid_oid(command: &str, refname: &[u8], old: bool, arg: &[u8]) -> Error {
    let side: &[u8] = if old { b"invalid <old-oid>: " } else { b"invalid <new-oid>: " };
    Error::fatal(ref_message(command, refname, &[&b": "[..], side, arg].concat()))
}

fn missing_oid(command: &str, refname: &[u8], old: bool) -> Error {
    let side: &[u8] = if old { b"old-oid" } else { b"new-oid" };
    let tail = [&b": unexpected end of input when reading <"[..], side, &b">"[..]].concat();
    Error::fatal(ref_message(command, refname, &tail))
}

fn parse_next_oid(
    session: &mut Session<'_, '_>,
    reader: &mut Reader<'_>,
    command: &str,
    refname: &[u8],
    old: bool,
    allow_empty: bool,
) -> Result<Option<Oid>> {
    if reader.at_end() {
        return Err(missing_oid(command, refname, old));
    }
    if reader.termination != 0 {
        let peek = reader.peek();
        if peek == 0 || peek == reader.termination {
            return Ok(None);
        }
        if peek != b' ' {
            let mut text = ref_message(command, refname, b": expected SP but got: ");
            text.extend_from_slice(shown(reader.rest()));
            return Err(Error::fatal(text));
        }
        reader.advance();
        let arg = reader.parse_arg()?;
        if arg.is_empty() {
            return Ok(Some(Oid::null(session.hash)));
        }
        match session.resolve_oid(&arg)? {
            Some(oid) => Ok(Some(oid)),
            None => Err(invalid_oid(command, refname, old, &arg)),
        }
    } else {
        if reader.peek() != 0 {
            let mut text = ref_message(command, refname, b": expected NUL but got: ");
            text.extend_from_slice(shown(reader.rest()));
            return Err(Error::fatal(text));
        }
        reader.advance();
        if reader.at_end() {
            return Err(missing_oid(command, refname, old));
        }
        let rest = reader.rest();
        let end = rest.iter().position(|&byte| byte == 0).unwrap_or(rest.len());
        let arg = rest[..end].to_vec();
        reader.pos += end;
        if !arg.is_empty() {
            match session.resolve_oid(&arg)? {
                Some(oid) => Ok(Some(oid)),
                None => Err(invalid_oid(command, refname, old, &arg)),
            }
        } else if allow_empty {
            let mut warning = b"warning: ".to_vec();
            warning.extend_from_slice(command.as_bytes());
            warning.push(b' ');
            warning.extend_from_slice(refname);
            warning.extend_from_slice(b": missing <new-oid>, treating as zero\n");
            let mut stderr = io::stderr().lock();
            stderr.write_all(&warning).map_err(|error| write_error(&error))?;
            Ok(Some(Oid::null(session.hash)))
        } else {
            Ok(None)
        }
    }
}

fn extra_input(
    session: &Session<'_, '_>,
    reader: &Reader<'_>,
    command: &str,
    refname: Option<&[u8]>,
) -> Result<()> {
    if reader.peek() == session.termination {
        return Ok(());
    }
    let mut text = match refname {
        Some(refname) => ref_message(command, refname, b": extra input: "),
        None => {
            let mut text = command.as_bytes().to_vec();
            text.extend_from_slice(b": extra input: ");
            text
        }
    };
    text.extend_from_slice(shown(reader.rest()));
    Err(Error::fatal(text))
}

fn prefixed(command: &str, error: Error) -> Error {
    match error {
        Error::Fatal(text) => {
            let mut joined = command.as_bytes().to_vec();
            joined.extend_from_slice(b": ");
            joined.extend_from_slice(&text);
            Error::Fatal(joined)
        }
        other => other,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Command {
    Update,
    Create,
    Delete,
    Verify,
    SymrefUpdate,
    SymrefCreate,
    SymrefDelete,
    SymrefVerify,
    Option,
    Start,
    Prepare,
    Abort,
    Commit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum State {
    Open,
    Started,
    Prepared,
    Closed,
}

struct Spec {
    prefix: &'static [u8],
    args: usize,
    state: State,
    command: Command,
}

const SPECS: &[Spec] = &[
    Spec { prefix: b"update", args: 3, state: State::Open, command: Command::Update },
    Spec { prefix: b"create", args: 2, state: State::Open, command: Command::Create },
    Spec { prefix: b"delete", args: 2, state: State::Open, command: Command::Delete },
    Spec { prefix: b"verify", args: 2, state: State::Open, command: Command::Verify },
    Spec { prefix: b"symref-update", args: 4, state: State::Open, command: Command::SymrefUpdate },
    Spec { prefix: b"symref-create", args: 2, state: State::Open, command: Command::SymrefCreate },
    Spec { prefix: b"symref-delete", args: 2, state: State::Open, command: Command::SymrefDelete },
    Spec { prefix: b"symref-verify", args: 2, state: State::Open, command: Command::SymrefVerify },
    Spec { prefix: b"option", args: 1, state: State::Open, command: Command::Option },
    Spec { prefix: b"start", args: 0, state: State::Started, command: Command::Start },
    Spec { prefix: b"prepare", args: 0, state: State::Prepared, command: Command::Prepare },
    Spec { prefix: b"abort", args: 0, state: State::Closed, command: Command::Abort },
    Spec { prefix: b"commit", args: 0, state: State::Closed, command: Command::Commit },
];

fn find_command(line: &[u8], termination: u8) -> Option<&'static Spec> {
    for spec in SPECS {
        if line.starts_with(spec.prefix) {
            let following = line.get(spec.prefix.len()).copied().unwrap_or(0);
            let expected = if spec.args > 0 { b' ' } else { termination };
            if following == expected {
                return Some(spec);
            }
        }
    }
    None
}

fn update_refs_stdin(session: &mut Session<'_, '_>) -> Result<u8> {
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let mut state = State::Open;
    loop {
        let mut line = Vec::new();
        let read = input.read_until(session.termination, &mut line).map_err(|error| {
            Error::fatal(format!("read from standard input: {}", xgit_core::error::errno_text(&error)))
        })?;
        if read == 0 {
            break;
        }
        let first = line.first().copied().unwrap_or(0);
        if first == session.termination {
            return Err(Error::fatal("empty command in input"));
        }
        if ctype::is_space(first) {
            let mut text = b"whitespace before command: ".to_vec();
            text.extend_from_slice(shown(&line));
            return Err(Error::fatal(text));
        }
        let Some(spec) = find_command(&line, session.termination) else {
            let mut text = b"unknown command: ".to_vec();
            text.extend_from_slice(shown(&line));
            return Err(Error::fatal(text));
        };
        if session.termination == 0 {
            for _ in 1..spec.args {
                let mut more = Vec::new();
                let got = input.read_until(0, &mut more).map_err(|error| {
                    Error::fatal(format!("read from standard input: {}", xgit_core::error::errno_text(&error)))
                })?;
                if got == 0 {
                    break;
                }
                line.extend_from_slice(&more);
            }
        }
        let next = spec.state;
        match state {
            State::Open | State::Started => {
                if state == State::Started && next == State::Started {
                    return Err(Error::fatal("cannot restart ongoing transaction"));
                }
                if next >= state {
                    state = next;
                }
            }
            State::Prepared => {
                if next != State::Closed {
                    return Err(Error::fatal("prepared transactions can only be closed"));
                }
                state = next;
            }
            State::Closed => {
                if next != State::Started {
                    return Err(Error::fatal("transaction is closed"));
                }
                state = next;
                session.transaction.restart();
            }
        }
        let start = spec.prefix.len() + usize::from(spec.args > 0);
        let mut reader = Reader { line: &line, pos: start, termination: session.termination };
        session.dispatch(spec.command, &mut reader)?;
    }
    match state {
        State::Open => {
            session.transaction.commit()?;
            session.print_rejections()?;
        }
        State::Started | State::Prepared => {
            session.transaction.abort()?;
        }
        State::Closed => {}
    }
    Ok(0)
}

impl Session<'_, '_> {
    fn dispatch(&mut self, command: Command, reader: &mut Reader<'_>) -> Result<()> {
        match command {
            Command::Update => self.parse_update(reader),
            Command::Create => self.parse_create(reader),
            Command::Delete => self.parse_delete(reader),
            Command::Verify => self.parse_verify(reader),
            Command::SymrefUpdate => self.parse_symref_update(reader),
            Command::SymrefCreate => self.parse_symref_create(reader),
            Command::SymrefDelete => self.parse_symref_delete(reader),
            Command::SymrefVerify => self.parse_symref_verify(reader),
            Command::Option => self.parse_option(reader),
            Command::Start => {
                extra_input(self, reader, "start", None)?;
                self.report_ok("start")
            }
            Command::Prepare => {
                extra_input(self, reader, "prepare", None)?;
                self.transaction.prepare().map_err(|error| prefixed("prepare", error))?;
                self.report_ok("prepare")
            }
            Command::Abort => {
                extra_input(self, reader, "abort", None)?;
                self.transaction.abort().map_err(|error| prefixed("abort", error))?;
                self.report_ok("abort")
            }
            Command::Commit => {
                extra_input(self, reader, "commit", None)?;
                self.transaction.commit().map_err(|error| prefixed("commit", error))?;
                self.print_rejections()?;
                self.report_ok("commit")
            }
        }
    }

    fn parse_update(&mut self, reader: &mut Reader<'_>) -> Result<()> {
        let refname = reader.parse_refname()?.ok_or_else(|| Error::fatal("update: missing <ref>"))?;
        let new_oid = parse_next_oid(self, reader, "update", &refname, false, true)?
            .ok_or_else(|| Error::fatal(ref_message("update", &refname, b": missing <new-oid>")))?;
        let old_oid = parse_next_oid(self, reader, "update", &refname, true, false)?;
        extra_input(self, reader, "update", Some(&refname))?;
        self.apply(refname, Some(NewValue::Oid(new_oid)), old_oid.map(OldValue::Oid), true)
    }

    fn parse_symref_update(&mut self, reader: &mut Reader<'_>) -> Result<()> {
        let refname = reader.parse_refname()?.ok_or_else(|| Error::fatal("symref-update: missing <ref>"))?;
        let new_target = reader
            .parse_next_refname()?
            .ok_or_else(|| Error::fatal(ref_message("symref-update", &refname, b": missing <new-target>")))?;
        let mut old_oid = None;
        let mut old_target = None;
        if let Some(old_arg) = reader.parse_next_arg()? {
            let target = reader
                .parse_next_arg()?
                .ok_or_else(|| Error::fatal(ref_message("symref-update", &refname, b": expected old value")))?;
            if old_arg == b"oid" {
                let oid = self.resolve_oid(&target)?.ok_or_else(|| {
                    let mut text = ref_message("symref-update", &refname, b": invalid oid: ");
                    text.extend_from_slice(&target);
                    Error::fatal(text)
                })?;
                old_oid = Some(oid);
            } else if old_arg == b"ref" {
                if !refname::check_refname_format(&target, ALLOW_ONELEVEL) {
                    let mut text = ref_message("symref-update", &refname, b": invalid ref: ");
                    text.extend_from_slice(&target);
                    return Err(Error::fatal(text));
                }
                old_target = Some(target);
            } else {
                let mut text = ref_message("symref-update", &refname, b": invalid arg '");
                text.extend_from_slice(&old_arg);
                text.extend_from_slice(b"' for old value");
                return Err(Error::fatal(text));
            }
        }
        extra_input(self, reader, "symref-update", Some(&refname))?;
        let old = match (old_oid, old_target) {
            (Some(oid), _) => Some(OldValue::Oid(oid)),
            (None, target) => target.map(OldValue::Symbolic),
        };
        self.apply(refname, Some(NewValue::Symbolic(new_target)), old, true)
    }

    fn parse_create(&mut self, reader: &mut Reader<'_>) -> Result<()> {
        let refname = reader.parse_refname()?.ok_or_else(|| Error::fatal("create: missing <ref>"))?;
        let new_oid = parse_next_oid(self, reader, "create", &refname, false, false)?
            .ok_or_else(|| Error::fatal(ref_message("create", &refname, b": missing <new-oid>")))?;
        if new_oid.is_null() {
            return Err(Error::fatal(ref_message("create", &refname, b": zero <new-oid>")));
        }
        extra_input(self, reader, "create", Some(&refname))?;
        self.apply(refname, Some(NewValue::Oid(new_oid)), Some(OldValue::Missing), true)
    }

    fn parse_symref_create(&mut self, reader: &mut Reader<'_>) -> Result<()> {
        let refname = reader.parse_refname()?.ok_or_else(|| Error::fatal("symref-create: missing <ref>"))?;
        let new_target = reader
            .parse_next_refname()?
            .ok_or_else(|| Error::fatal(ref_message("symref-create", &refname, b": missing <new-target>")))?;
        extra_input(self, reader, "symref-create", Some(&refname))?;
        self.apply(refname, Some(NewValue::Symbolic(new_target)), Some(OldValue::Missing), true)
    }

    fn parse_delete(&mut self, reader: &mut Reader<'_>) -> Result<()> {
        let refname = reader.parse_refname()?.ok_or_else(|| Error::fatal("delete: missing <ref>"))?;
        let old_oid = parse_next_oid(self, reader, "delete", &refname, true, false)?;
        if old_oid.as_ref().is_some_and(Oid::is_null) {
            return Err(Error::fatal(ref_message("delete", &refname, b": zero <old-oid>")));
        }
        extra_input(self, reader, "delete", Some(&refname))?;
        self.apply(refname, Some(NewValue::Deleted), old_oid.map(OldValue::Oid), false)
    }

    fn parse_symref_delete(&mut self, reader: &mut Reader<'_>) -> Result<()> {
        if self.update_flags & NO_DEREF == 0 {
            return Err(Error::fatal("symref-delete: cannot operate with deref mode"));
        }
        let refname = reader.parse_refname()?.ok_or_else(|| Error::fatal("symref-delete: missing <ref>"))?;
        let old_target = reader.parse_next_refname()?;
        extra_input(self, reader, "symref-delete", Some(&refname))?;
        self.apply(refname, Some(NewValue::Deleted), old_target.map(OldValue::Symbolic), false)
    }

    fn parse_verify(&mut self, reader: &mut Reader<'_>) -> Result<()> {
        let refname = reader.parse_refname()?.ok_or_else(|| Error::fatal("verify: missing <ref>"))?;
        let old_oid = parse_next_oid(self, reader, "verify", &refname, true, false)?
            .unwrap_or_else(|| Oid::null(self.hash));
        extra_input(self, reader, "verify", Some(&refname))?;
        self.apply(refname, None, Some(OldValue::Oid(old_oid)), false)
    }

    fn parse_symref_verify(&mut self, reader: &mut Reader<'_>) -> Result<()> {
        if self.update_flags & NO_DEREF == 0 {
            return Err(Error::fatal("symref-verify: cannot operate with deref mode"));
        }
        let refname = reader.parse_refname()?.ok_or_else(|| Error::fatal("symref-verify: missing <ref>"))?;
        let old_target = reader.parse_next_refname()?;
        extra_input(self, reader, "symref-verify", Some(&refname))?;
        let old = match old_target {
            Some(target) => OldValue::Symbolic(target),
            None => OldValue::Missing,
        };
        self.apply(refname, None, Some(old), false)
    }

    fn parse_option(&mut self, reader: &mut Reader<'_>) -> Result<()> {
        let rest = reader.rest();
        if let Some(tail) = rest.strip_prefix(b"no-deref")
            && tail.first() == Some(&self.termination)
        {
            self.update_flags |= NO_DEREF;
            return Ok(());
        }
        let mut text = b"option unknown: ".to_vec();
        text.extend_from_slice(shown(rest));
        Err(Error::fatal(text))
    }
}
