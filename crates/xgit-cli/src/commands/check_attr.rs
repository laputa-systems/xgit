//! `git check-attr`: display gitattributes information.

use std::ffi::OsString;
use std::io::{self, BufRead as _};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::attributes::{Attributes, Direction, Sources, Value, resolve_treeish, valid_name};
use xgit_core::error::{errno_text, message};
use xgit_core::index::Index;
use xgit_core::odb::{Notices, Odb};
use xgit_core::path;
use xgit_core::quote;
use xgit_core::refs::Refs;
use xgit_core::repository::Repository;
use xgit_core::{Error, Result};

use crate::context::{Context, write_error};
use crate::options::{Event, Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    All,
    Cached,
    Stdin,
    Nul,
    Source,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git check-attr [--source <tree-ish>] [-a | --all | <attr>...] [--] <pathname>...",
        "git check-attr --stdin [-z] [--source <tree-ish>] [-a | --all | <attr>...]",
    ],
    options: &[
        Opt::new(Id::All, "a", "all", "report all attributes set on file"),
        Opt::new(Id::Cached, "", "cached", "use .gitattributes only from the index"),
        Opt::new(Id::Stdin, "", "stdin", "read file names from stdin"),
        Opt::new(
            Id::Nul,
            "z",
            "",
            "terminate input and output records by a NUL character",
        ),
        Opt::new(
            Id::Source,
            "",
            "source",
            "which tree-ish to check attributes at",
        )
        .takes("<tree-ish>"),
    ],
    rules: Rules { keep_dashdash: true, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Default)]
struct Flags {
    all: bool,
    cached: bool,
    stdin: bool,
    nul: bool,
    source: Option<OsString>,
}

impl Flags {
    fn read(events: &[Event<Id>]) -> Self {
        let mut flags = Self::default();
        for event in events {
            match event.id {
                Id::All => flags.all = !event.negated,
                Id::Cached => flags.cached = !event.negated,
                Id::Stdin => flags.stdin = !event.negated,
                Id::Nul => flags.nul = !event.negated,
                Id::Source => {
                    flags.source = if event.negated { None } else { event.value.clone() };
                }
            }
        }
        flags
    }
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let flags = Flags::read(&parsed.events);
    let words = parsed.arguments;

    let doubledash = words.iter().position(|word| word == "--");
    let argc = words.len();
    let (cnt, filei) = if flags.all {
        if doubledash.is_some_and(|at| at >= 1) {
            return Err(SYNTAX.misuse(Some(b"Attributes and --all both specified")));
        }
        (0usize, doubledash.map_or(0, |at| at + 1))
    } else if doubledash == Some(0) {
        return Err(SYNTAX.misuse(Some(b"No attribute specified")));
    } else if let Some(at) = doubledash {
        (at, at + 1)
    } else {
        if argc == 0 {
            return Err(SYNTAX.misuse(Some(b"No attribute specified")));
        }
        if flags.stdin {
            (argc, argc)
        } else {
            (1, 1)
        }
    };
    if flags.stdin {
        if filei < argc {
            return Err(SYNTAX.misuse(Some(b"Can't specify files with --stdin")));
        }
    } else if filei >= argc {
        return Err(SYNTAX.misuse(Some(b"No file specified")));
    }

    let mut names: Vec<Vec<u8>> = Vec::new();
    if !flags.all {
        for word in &words[..cnt] {
            let name = word.as_bytes();
            if !valid_name(name) {
                return Err(Error::Failed {
                    message: message([&name as _, &": not a valid attribute name" as _]),
                    status: 255,
                });
            }
            names.push(name.to_vec());
        }
    }

    let repository = context.repository()?;
    let start = context.directory()?.to_owned();
    let prefix = context.follow_setup(&repository)?.as_bytes().to_vec();
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, context.directory()?, &refs)?;
    let index_path = Index::path(&repository, &context.environment, &start);
    let index = Index::read_with_sparsity(
        &repository,
        &context.environment,
        &odb,
        &index_path,
        xgit_core::index::FullIndex::NotRequired,
    );
    let _ = odb.notices().write_to(&mut io::stderr().lock());
    let index = index?;

    let mut attributes = Attributes::load(
        &context.environment,
        &repository.config,
        repository.work_tree.as_deref(),
        Some(&repository.common_dir),
    )?;
    if flags.cached {
        attributes.set_direction(Direction::Index);
    }

    if let Some(source) = &flags.source {
        let tree = resolve_treeish(&repository, &context.environment, &odb, source.as_bytes())?;
        let tree = tree.ok_or_else(|| {
            Error::Fatal(message([&source.as_os_str() as _, &": not a valid tree-ish source" as _]))
        })?;
        attributes.set_source(tree);
    }

    let mut state = State {
        context,
        attributes,
        sources: Sources { repository: Some(&repository), odb: Some(&odb), index: Some(&index) },
        repository: &repository,
        prefix: &prefix,
        names: &names,
        all: flags.all,
        nul: flags.nul,
    };

    if flags.stdin {
        let delimiter = if flags.nul { 0 } else { b'\n' };
        let mut input = io::stdin().lock();
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = input.read_until(delimiter, &mut line).map_err(|error| {
                Error::fatal(format!("could not read the input: {}", errno_text(&error)))
            })?;
            if read == 0 {
                break;
            }
            if line.last() == Some(&delimiter) {
                line.pop();
            }
            if !flags.nul && line.first() == Some(&b'"') {
                let unquoted = quote::unquote_c_style(&line).ok_or_else(|| Error::fatal("line is badly quoted"))?;
                line = unquoted.0;
            }
            state.check(&line)?;
            // Other programs keep this command running and wait for each answer.
            state.context.out.flush().map_err(|error| write_error(&error))?;
        }
    } else {
        for word in &words[filei..] {
            state.check(word.as_bytes())?;
        }
    }
    Ok(0)
}

struct State<'a, 'c> {
    context: &'a mut Context<'c>,
    attributes: Attributes,
    sources: Sources<'a>,
    repository: &'a Repository,
    prefix: &'a [u8],
    names: &'a [Vec<u8>],
    all: bool,
    nul: bool,
}

impl State<'_, '_> {
    fn check(&mut self, file: &[u8]) -> Result<()> {
        let full = path::prefix_path(self.repository, self.prefix, file)?;
        if self.all {
            let (rows, notices) = self.attributes.query_all(self.sources, &full)?;
            write_notices(&notices)?;
            for (name, value) in rows {
                self.write(file, &name, value.display())?;
            }
        } else {
            let (rows, notices) = self.attributes.query(self.sources, &full, self.names)?;
            write_notices(&notices)?;
            for (name, value) in rows {
                self.write(file, &name, value.as_ref().map_or(b"unspecified", Value::display))?;
            }
        }
        Ok(())
    }

    fn write(&mut self, file: &[u8], name: &[u8], value: &[u8]) -> Result<()> {
        if self.nul {
            let mut line = Vec::with_capacity(file.len() + name.len() + value.len() + 3);
            line.extend_from_slice(file);
            line.push(0);
            line.extend_from_slice(name);
            line.push(0);
            line.extend_from_slice(value);
            line.push(0);
            self.context.write(&line)
        } else {
            let mut line = Vec::new();
            quote::quote_c_style(file, false, &mut line);
            line.extend_from_slice(b": ");
            line.extend_from_slice(name);
            line.extend_from_slice(b": ");
            line.extend_from_slice(value);
            line.push(b'\n');
            self.context.write(&line)
        }
    }
}

fn write_notices(notices: &[xgit_core::odb::Notice]) -> Result<()> {
    if notices.is_empty() {
        return Ok(());
    }
    let batch = Notices::default();
    for notice in notices {
        batch.push(notice.clone());
    }
    batch
        .write_to(&mut io::stderr().lock())
        .map_err(|error| Error::fatal(format!("write failure: {}", errno_text(&error))))
}
