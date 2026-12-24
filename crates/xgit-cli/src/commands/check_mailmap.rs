//! `git check-mailmap`: show canonical names and addresses from the mailmap.

use std::ffi::OsString;
use std::io::{self, BufRead as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use xgit_core::error::errno_text;
use xgit_core::mailmap::Mailmap;
use xgit_core::object_name::ObjectNames;
use xgit_core::odb::Odb;
use xgit_core::refs::Refs;
use xgit_core::{Error, Result};

use crate::context::{write_error, Context};
use crate::options::{Event, Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Stdin,
    MailmapFile,
    MailmapBlob,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git check-mailmap [<options>] <contact>..."],
    options: &[
        Opt::new(Id::Stdin, "", "stdin", "also read contacts from stdin"),
        Opt::new(
            Id::MailmapFile,
            "",
            "mailmap-file",
            "read additional mailmap entries from file",
        )
        .takes("file"),
        Opt::new(
            Id::MailmapBlob,
            "",
            "mailmap-blob",
            "read additional mailmap entries from blob",
        )
        .takes("blob"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Default)]
struct Flags {
    stdin: bool,
    mailmap_file: Option<OsString>,
    mailmap_blob: Option<OsString>,
}

impl Flags {
    fn read(events: &[Event<Id>]) -> Self {
        let mut flags = Self::default();
        for event in events {
            match event.id {
                Id::Stdin => flags.stdin = !event.negated,
                Id::MailmapFile => {
                    // An empty or negated OPTION_FILENAME leaves the setting untouched.
                    if let Some(value) = event.value.as_ref().filter(|_| !event.negated)
                        && !value.is_empty()
                    {
                        flags.mailmap_file = Some(value.clone());
                    }
                }
                Id::MailmapBlob => {
                    flags.mailmap_blob = if event.negated { None } else { event.value.clone() };
                }
            }
        }
        flags
    }
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    if let [word] = arguments
        && (word == "-h" || word == "--help-all")
    {
        SYNTAX.parse(&context.environment, arguments)?;
    }
    let repository = context.repository()?;
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let flags = Flags::read(&parsed.events);
    if parsed.arguments.is_empty() && !flags.stdin {
        return Err(Error::fatal("no contacts specified"));
    }
    let directory = context.directory()?.to_owned();
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
    let names = ObjectNames::new(&repository, &context.environment, &directory, &refs, &odb);
    let mut mailmap = Mailmap::load(&repository, &context.environment, &directory, &odb, &names)?;
    if let Some(blob) = &flags.mailmap_blob {
        mailmap.load_blob(blob.as_bytes(), &odb, &names)?;
    }
    if let Some(file) = &flags.mailmap_file {
        mailmap.load_file(&directory, Path::new(file), odb.notices());
    }
    let _ = odb.notices().write_to(&mut io::stderr().lock());

    for contact in &parsed.arguments {
        write_contact(context, &mailmap, contact.as_bytes())?;
    }
    flush(context)?;

    if flags.stdin {
        let stdin = io::stdin();
        let mut input = stdin.lock();
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = input.read_until(b'\n', &mut line).map_err(|e| {
                Error::fatal(format!("could not read the input: {}", errno_text(&e)))
            })?;
            if read == 0 {
                break;
            }
            if line.last() == Some(&b'\n') {
                line.pop();
            }
            let contact = line.split(|&byte| byte == 0).next().unwrap_or_default();
            write_contact(context, &mailmap, contact)?;
            flush(context)?;
        }
    }
    Ok(0)
}

fn write_contact(context: &mut Context<'_>, mailmap: &Mailmap, contact: &[u8]) -> Result<()> {
    let mut line = mailmap.format_contact(contact);
    line.push(b'\n');
    context.write(&line)
}

fn flush(context: &mut Context<'_>) -> Result<()> {
    context.out.flush().map_err(|e| write_error(&e))
}
