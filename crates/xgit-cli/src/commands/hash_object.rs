//! `git hash-object`: compute object ids and optionally write loose objects.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, BufRead as _, Read};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

use xgit_core::attributes::Sources;
use xgit_core::config::Config;
use xgit_core::convert::Converter;
use xgit_core::error::{errno_text, message};
use xgit_core::fsck_object::{Checker, Options as FsckOptions, Problem};
use xgit_core::index::Storage;
use xgit_core::object::{self, ObjectKind};
use xgit_core::oid::{HashKind, Oid};
use xgit_core::odb::{Notices, Odb};
use xgit_core::refs::Refs;
use xgit_core::repository::{DEFAULT_HASH, Repository};
use xgit_core::{Error, Result, loose, quote};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Type,
    Write,
    Stdin,
    StdinPaths,
    NoFilters,
    Literally,
    Path,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git hash-object [-t <type>] [-w] [--path=<file> | --no-filters]\n\
         \x20               [--stdin [--literally]] [--] <file>...",
        "git hash-object [-t <type>] [-w] --stdin-paths [--no-filters]",
    ],
    options: &[
        Opt::new(Id::Type, "t", "", "object type").takes("type"),
        Opt::new(Id::Write, "w", "", "write the object into the object database"),
        Opt::new(Id::Stdin, "", "stdin", "read the object from stdin"),
        Opt::new(Id::StdinPaths, "", "stdin-paths", "read file names from stdin"),
        Opt::new(Id::NoFilters, "", "no-filters", "store file as is without filters"),
        Opt::new(
            Id::Literally,
            "",
            "literally",
            "just hash any random garbage to create corrupt objects for debugging Git",
        )
        .no_negation(),
        Opt::new(Id::Path, "", "path", "process file as it were from this path").takes("file"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut type_name = b"blob".to_vec();
    let mut write = false;
    let mut stdin_count = 0u64;
    let mut stdin_paths = false;
    let mut no_filters = false;
    let mut format_check = true;
    let mut vpath: Option<Vec<u8>> = None;
    for event in &parsed.events {
        match event.id {
            Id::Type => {
                type_name = event
                    .value
                    .as_ref()
                    .filter(|_| !event.negated)
                    .map_or_else(Vec::new, |value| value.as_bytes().to_vec());
            }
            Id::Write => write = !event.negated,
            Id::Stdin => {
                if event.negated {
                    stdin_count = 0;
                } else {
                    stdin_count = stdin_count.saturating_add(1);
                }
            }
            Id::StdinPaths => stdin_paths = !event.negated,
            Id::NoFilters => no_filters = !event.negated,
            Id::Literally => format_check = false,
            Id::Path => {
                vpath = if event.negated {
                    None
                } else {
                    Some(event.value.as_ref().map_or_else(Vec::new, |value| value.as_bytes().to_vec()))
                };
            }
        }
    }

    let repository = if write { Some(context.repository()?) } else { context.repository_if_any()? };
    let (hash, config) = match &repository {
        Some(repo) => (repo.format.hash, repo.config.clone()),
        None => (DEFAULT_HASH, Config::load(&context.environment, None)?),
    };
    let mut prefix: Option<OsString> = None;
    if let Some(repo) = &repository
        && let Some(root) = &repo.work_tree
        && let Some(relative) = repo.prefix(context.directory()?)
    {
        context.change_directory(root)?;
        prefix = Some(relative);
    }
    if let Some(value) = vpath.take() {
        vpath = Some(
            prefix_filename(prefix.as_deref(), OsStr::from_bytes(&value)).into_vec(),
        );
    }

    let problem = if stdin_paths {
        if stdin_count > 0 {
            Some("Can't use --stdin-paths with --stdin")
        } else if !parsed.arguments.is_empty() {
            Some("Can't specify files with --stdin-paths")
        } else if vpath.is_some() {
            Some("Can't use --stdin-paths with --path")
        } else {
            None
        }
    } else {
        let mut problem = None;
        if stdin_count > 1 {
            problem = Some("Multiple --stdin arguments are not supported");
        }
        if vpath.is_some() && no_filters {
            problem = Some("Can't use --path with --no-filters");
        }
        problem
    };
    if let Some(text) = problem {
        return Err(SYNTAX.misuse(Some(text.as_bytes())));
    }

    let refs = repository.as_ref().map(Refs::open).transpose()?;
    let odb = match (&repository, &refs) {
        (Some(repository), Some(refs)) => {
            Some(Odb::open(repository, &context.environment, context.directory()?, refs)?)
        }
        _ => None,
    };
    let writer =
        odb.as_ref().filter(|_| write).map(|odb| loose::Writer::open(odb, &config, &context.environment)).transpose()?;

    let notices = odb.as_ref().map_or_else(Notices::default, |odb| odb.notices().clone());
    let session = Session {
        repository: repository.as_ref(),
        config: &config,
        hash,
        type_name,
        writer,
        odb: odb.as_ref(),
        format_check,
        converter: Converter::load(&context.environment, &config, repository.as_ref(), &notices)?,
        no_filters,
        vpath,
        notices: notices.clone(),
    };

    let outcome = hash_all(context, &session, prefix.as_deref(), stdin_count > 0, stdin_paths, &parsed.arguments);
    // Filters that end now may still report something.
    drop(session);
    flush(&notices);
    outcome?;
    Ok(0)
}

fn hash_all(
    context: &mut Context<'_>,
    session: &Session<'_>,
    prefix: Option<&OsStr>,
    from_stdin: bool,
    stdin_paths: bool,
    arguments: &[OsString],
) -> Result<()> {
    if from_stdin {
        let stdin = io::stdin();
        let mut lock = stdin.lock();
        session.hash_reader(context, &mut lock, session.vpath.as_deref())?;
    }
    for argument in arguments {
        let path = prefix_filename(prefix, argument.as_os_str());
        let attribute_path = if session.no_filters {
            None
        } else {
            Some(match &session.vpath {
                Some(path) => path.clone(),
                None => path.as_bytes().to_vec(),
            })
        };
        session.hash_file(context, &path, attribute_path.as_deref())?;
    }
    if stdin_paths {
        hash_stdin_paths(context, session)?;
    }
    Ok(())
}

fn hash_stdin_paths(context: &mut Context<'_>, session: &Session<'_>) -> Result<()> {
    let stdin = io::stdin();
    let mut lock = stdin.lock();
    loop {
        let mut line = Vec::new();
        let read = lock
            .read_until(b'\n', &mut line)
            .map_err(|error| Error::fatal(format!("read error from stdin: {}", errno_text(&error))))?;
        if read == 0 {
            break;
        }
        if line.last() == Some(&b'\n') {
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
        }
        let path = if line.first() == Some(&b'"') {
            match quote::unquote_c_style(&line) {
                Some((unquoted, _)) => unquoted,
                None => return Err(Error::fatal("line is badly quoted")),
            }
        } else {
            line
        };
        let attribute_path = if session.no_filters { None } else { Some(path.as_slice()) };
        session.hash_file(context, OsStr::from_bytes(&path), attribute_path)?;
    }
    Ok(())
}

struct Session<'a> {
    repository: Option<&'a Repository>,
    config: &'a Config,
    hash: HashKind,
    type_name: Vec<u8>,
    writer: Option<loose::Writer<'a>>,
    odb: Option<&'a Odb>,
    format_check: bool,
    converter: Converter,
    no_filters: bool,
    vpath: Option<Vec<u8>>,
    notices: Notices,
}

impl Session<'_> {
    /// Upstream `index_mem` with `INDEX_FORMAT_CHECK`: every message counts, whatever its severity,
    /// but what the files that a tree names contain is only reported.
    fn check_format(&self, object: ObjectKind, data: &[u8]) -> Result<()> {
        let mut report = |problem: &Problem<'_>| {
            let name = problem.id.name();
            self.notices.error(message([
                &"object fails fsck: " as _,
                &name as _,
                &": " as _,
                &problem.message as _,
            ]));
            true
        };
        let mut checker = Checker::new(FsckOptions::new(self.hash, true), self.notices.clone());
        if checker.check(&Oid::null(self.hash), object, Some(data), &mut report)? {
            return Err(Error::fatal("refusing to create malformed object"));
        }
        let mut read = |oid: &Oid| match self.odb {
            Some(odb) => Ok(odb.read(oid)?),
            None => Ok(None),
        };
        checker.finish(&mut read, &mut report).map(|_| ())
    }

    fn object_kind(&self) -> Result<ObjectKind> {
        ObjectKind::from_name(&self.type_name).ok_or_else(|| {
            let mut text = b"invalid object type \"".to_vec();
            text.extend_from_slice(&self.type_name);
            text.push(b'"');
            Error::Fatal(text)
        })
    }

    fn hash_reader(
        &self,
        context: &mut Context<'_>,
        reader: &mut impl Read,
        attribute_path: Option<&[u8]>,
    ) -> Result<()> {
        let object = self.object_kind()?;
        let mut data = Vec::new();
        reader
            .read_to_end(&mut data)
            .map_err(|error| Error::fatal(format!("read error on stdin: {}", errno_text(&error))))?;
        self.finish(context, object, data, attribute_path)
    }

    fn hash_file(
        &self,
        context: &mut Context<'_>,
        path: &OsStr,
        attribute_path: Option<&[u8]>,
    ) -> Result<()> {
        let mut file = File::open(path).map_err(|error| xopen_error(path, &error))?;
        let object = self.object_kind()?;
        if file.metadata().is_ok_and(|meta| meta.is_file()) {
            self.config.big_file_threshold()?;
        }
        let mut data = Vec::new();
        file.read_to_end(&mut data).map_err(|error| read_error(path, &error))?;
        self.finish(context, object, data, attribute_path)
    }

    fn finish(
        &self,
        context: &mut Context<'_>,
        object: ObjectKind,
        mut data: Vec<u8>,
        attribute_path: Option<&[u8]>,
    ) -> Result<()> {
        if object == ObjectKind::Blob
            && let Some(path) = attribute_path
        {
            let storage = if self.writer.is_some() { Storage::Write } else { Storage::HashOnly };
            let sources = Sources { repository: self.repository, odb: self.odb, index: None };
            let converted = self.converter.convert_to_git(sources, path, data, storage);
            flush(&self.notices);
            data = converted?;
        }
        if self.format_check {
            self.check_format(object, &data)?;
        }
        let oid = match &self.writer {
            None => object::hash_object(self.hash, object, &data)?,
            Some(writer) => writer.write(object, &data, || {
                let mut text = b"Unable to add ".to_vec();
                text.extend_from_slice(attribute_path.unwrap_or(b"(null)"));
                text.extend_from_slice(b" to database");
                Error::Fatal(text)
            })?,
        };
        let mut line = oid.to_string().into_bytes();
        line.push(b'\n');
        context.write(&line)
    }
}

fn prefix_filename(prefix: Option<&OsStr>, argument: &OsStr) -> OsString {
    let bytes = argument.as_bytes();
    if let Some(prefix) = prefix {
        let prefix_bytes = prefix.as_bytes();
        if !prefix_bytes.is_empty() && bytes.first() != Some(&b'/') {
            let mut joined = Vec::with_capacity(prefix_bytes.len() + bytes.len());
            joined.extend_from_slice(prefix_bytes);
            joined.extend_from_slice(bytes);
            return OsString::from_vec(joined);
        }
    }
    argument.to_os_string()
}

fn xopen_error(path: &OsStr, error: &io::Error) -> Error {
    let mut text = b"could not open '".to_vec();
    text.extend_from_slice(path.as_bytes());
    text.extend_from_slice(b"' for reading: ");
    text.extend_from_slice(errno_text(error).as_bytes());
    Error::Fatal(text)
}

fn read_error(path: &OsStr, error: &io::Error) -> Error {
    let mut text = b"read error while indexing ".to_vec();
    text.extend_from_slice(path.as_bytes());
    text.extend_from_slice(b": ");
    text.extend_from_slice(errno_text(error).as_bytes());
    Error::Fatal(text)
}

fn flush(notices: &Notices) {
    let _ = notices.write_to(&mut io::stderr().lock());
}
