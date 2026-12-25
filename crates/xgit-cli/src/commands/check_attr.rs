//! `git check-attr`: display gitattributes information.

use std::ffi::OsString;
use std::io::{self, Read as _};
use std::os::unix::ffi::OsStrExt as _;
use std::rc::Rc;

use xgit_core::attributes::{Attributes, Direction, Value, valid_name};
use xgit_core::error::{errno_text, message};
use xgit_core::index::Index;
use xgit_core::object_name::{Answer, Hint, ObjectNames, Options};
use xgit_core::odb::{Notices, Odb};
use xgit_core::oid::Oid;
use xgit_core::pathspec::{Magic, ParseFlags, ParseOptions, Pathspec};
use xgit_core::quote;
use xgit_core::refs::Refs;
use xgit_core::repository::Repository;
use xgit_core::{Error, Result};

use crate::context::Context;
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
    let prefix = if repository.is_bare() {
        Vec::new()
    } else {
        context.enter_work_tree(&repository)?.as_bytes().to_vec()
    };
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, context.directory()?, &refs)?;
    let index_path = Index::path(&repository, &context.environment, context.directory()?);
    let index = match Index::read(&index_path, odb.hash(), odb.notices()) {
        Ok(index) => index,
        Err(_) => {
            let _ = odb.notices().write_to(&mut io::stderr().lock());
            return Err(Error::fatal("invalid cache"));
        }
    };
    let _ = odb.notices().write_to(&mut io::stderr().lock());
    let odb = Rc::new(odb);

    let mut attributes = Attributes::load(
        &context.environment,
        &repository.config,
        repository.work_tree.as_deref(),
        Some(&repository.git_dir),
    )?;
    attributes.attach(odb.clone(), Some(index));
    if flags.cached {
        attributes.set_direction(Direction::Index);
    }

    let source = match &flags.source {
        Some(source) => match resolve_treeish(&repository, context, &refs, &odb, source.as_bytes())? {
            Some(oid) => Some(oid),
            None => {
                return Err(Error::Fatal(message([
                    &source.as_bytes() as _,
                    &": not a valid tree-ish source" as _,
                ])));
            }
        },
        None => default_source(&repository, context, &refs, &odb)?,
    };
    if let Some(oid) = source {
        attributes.set_source(oid);
    }

    let mut state = State {
        context,
        attributes,
        repository: &repository,
        prefix: &prefix,
        names: &names,
        all: flags.all,
        nul: flags.nul,
    };

    if flags.stdin {
        let mut input = Vec::new();
        io::stdin()
            .read_to_end(&mut input)
            .map_err(|error| Error::fatal(format!("could not read the input: {}", errno_text(&error))))?;
        for segment in split_lines(&input, flags.nul) {
            let path: std::borrow::Cow<'_, [u8]> = if !flags.nul && segment.first() == Some(&b'"') {
                match quote::unquote_c_style(segment) {
                    Some((text, _)) => std::borrow::Cow::Owned(text),
                    None => return Err(Error::fatal("line is badly quoted")),
                }
            } else {
                std::borrow::Cow::Borrowed(segment)
            };
            state.check(&path)?;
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
    repository: &'a Repository,
    prefix: &'a [u8],
    names: &'a [Vec<u8>],
    all: bool,
    nul: bool,
}

impl State<'_, '_> {
    fn check(&mut self, file: &[u8]) -> Result<()> {
        let full = prefix_path(self.prefix, file, self.repository)?;
        if self.all {
            let (rows, notices) = self.attributes.query_all(&full);
            write_notices(&notices)?;
            for (name, value) in rows {
                self.write(file, &name, value.display())?;
            }
        } else {
            let (rows, notices) = self.attributes.query(&full, self.names)?;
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

fn split_lines(input: &[u8], nul: bool) -> Vec<&[u8]> {
    let terminator = if nul { 0 } else { b'\n' };
    let mut lines = Vec::new();
    let mut pos = 0usize;
    while pos < input.len() {
        let end = input[pos..]
            .iter()
            .position(|&byte| byte == terminator)
            .map_or(input.len(), |at| pos + at);
        lines.push(&input[pos..end]);
        if end >= input.len() {
            break;
        }
        pos = end + 1;
    }
    lines
}

fn prefix_path(prefix: &[u8], argument: &[u8], repository: &Repository) -> Result<Vec<u8>> {
    if argument.is_empty() {
        return Ok(prefix.to_vec());
    }
    let options = ParseOptions {
        flags: ParseFlags { literal_path: true, ..ParseFlags::default() },
        prefix: (!prefix.is_empty()).then_some(prefix),
        work_tree: repository.work_tree.as_deref(),
        git_dir: Some(&repository.git_dir),
        ..ParseOptions::default()
    };
    match Pathspec::parse(&options, Magic::NONE, &[argument]) {
        Ok(pathspec) => Ok(pathspec.items.into_iter().next().map(|item| item.pattern).unwrap_or_default()),
        Err(Error::Fatal(text)) => {
            let lead = [argument, b": "].concat();
            Err(Error::fatal(text.strip_prefix(&lead[..]).unwrap_or(&text)))
        }
        Err(error) => Err(error),
    }
}

fn resolve_treeish(
    repository: &Repository,
    context: &Context<'_>,
    refs: &Refs,
    odb: &Odb,
    name: &[u8],
) -> Result<Option<Oid>> {
    let names = ObjectNames::new(repository, &context.environment, context.directory()?, refs, odb);
    let options = Options { hint: Hint::Treeish, ..Options::default() };
    match names.resolve(name, &options)? {
        Answer::Found(named) => Ok(Some(named.oid)),
        _ => Ok(None),
    }
}

fn default_source(
    repository: &Repository,
    context: &Context<'_>,
    refs: &Refs,
    odb: &Odb,
) -> Result<Option<Oid>> {
    if let Some(source) = context.environment.get("GIT_ATTR_SOURCE") {
        return match resolve_treeish(repository, context, refs, odb, source.as_bytes())? {
            Some(oid) => Ok(Some(oid)),
            None => Err(Error::fatal("bad --attr-source or GIT_ATTR_SOURCE")),
        };
    }
    let Some(source) = repository.config.string("attr.tree")? else {
        return Ok(None);
    };
    resolve_treeish(repository, context, refs, odb, source)
}
