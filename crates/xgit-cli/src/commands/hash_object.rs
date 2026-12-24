//! `git hash-object`: compute object ids and optionally write loose objects.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, BufRead as _, Read, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::PathBuf;

use xgit_core::config::{Config, Entry};
use xgit_core::convert::Converter;
use xgit_core::error::errno_text;
use xgit_core::object::{self, ObjectKind};
use xgit_core::oid::HashKind;
use xgit_core::permissions::Sharing;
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
    let (hash, config, work_tree, git_dir) = match &repository {
        Some(repo) => (
            repo.format.hash,
            repo.config.clone(),
            repo.work_tree.clone(),
            Some(repo.git_dir.clone()),
        ),
        None => (HashKind::Sha1, Config::load(&context.environment, None)?, None, None),
    };
    let mut prefix: Option<OsString> = None;
    if let Some(repo) = &repository
        && let Some(root) = &work_tree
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

    let level = compression_level(&config)?;
    let converter = Converter::load(
        &context.environment,
        &config,
        work_tree.as_deref(),
        git_dir.as_deref(),
    )?
    .with_hash(hash);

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

    let mut sharing = Sharing::Umask;
    let mut objects_dir: Option<PathBuf> = None;
    if write {
        sharing = Sharing::from_config(&config)?;
        let directory = match context.environment.get("GIT_OBJECT_DIRECTORY").filter(|path| !path.is_empty()) {
            Some(path) => {
                let path = PathBuf::from(path);
                if path.is_absolute() { path } else { context.directory()?.join(path) }
            }
            None => repository
                .as_ref()
                .map(|repo| repo.common_dir.join("objects"))
                .unwrap_or_default(),
        };
        objects_dir = Some(directory);
    }

    let session = Session {
        hash,
        type_name,
        write,
        format_check,
        objects_dir,
        sharing,
        level,
        converter,
        no_filters,
        vpath,
    };

    if stdin_count > 0 {
        let stdin = io::stdin();
        let mut lock = stdin.lock();
        session.hash_reader(context, &mut lock, session.vpath.as_deref())?;
    }
    for argument in &parsed.arguments {
        let path = prefix_filename(prefix.as_deref(), argument.as_os_str());
        let attribute_path = if no_filters {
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
        hash_stdin_paths(context, &session)?;
    }
    Ok(0)
}

fn hash_stdin_paths(context: &mut Context<'_>, session: &Session) -> Result<()> {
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

struct Session {
    hash: HashKind,
    type_name: Vec<u8>,
    write: bool,
    format_check: bool,
    objects_dir: Option<PathBuf>,
    sharing: Sharing,
    level: i32,
    converter: Converter,
    no_filters: bool,
    vpath: Option<Vec<u8>>,
}

impl Session {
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
            let result = self.converter.convert_to_git(path, &data, self.write);
            for notice in self.converter.take_pending_notices() {
                write_notice(&notice);
            }
            let converted = result?;
            for notice in &converted.notices {
                write_notice(notice);
            }
            data = converted.data;
        }
        if self.format_check {
            let messages = object::format_check(self.hash, object, &data);
            if !messages.is_empty() {
                for line in &messages {
                    write_stderr(b"error: ", line);
                }
                return Err(Error::fatal("refusing to create malformed object"));
            }
        }
        let oid = object::hash_object(self.hash, object, &data)?;
        if self.write {
            let Some(directory) = self.objects_dir.as_deref() else {
                return Err(Error::fatal("not a git repository"));
            };
            if let Err(error) = loose::write(directory, self.sharing, self.level, object, &data, oid) {
                if let Error::Fatal(detail) = &error {
                    write_stderr(b"error: ", detail);
                }
                let mut text = b"Unable to add ".to_vec();
                text.extend_from_slice(attribute_path.unwrap_or(b"(null)"));
                text.extend_from_slice(b" to database");
                return Err(Error::Fatal(text));
            }
        }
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

fn compression_level(config: &Config) -> Result<i32> {
    let mut level = -1;
    let mut loose_seen = false;
    for entry in config.entries() {
        match entry.key.as_slice() {
            b"core.loosecompression" => {
                level = parse_level(entry)?;
                loose_seen = true;
            }
            b"core.compression" if !loose_seen => {
                level = parse_level(entry)?;
            }
            _ => {}
        }
    }
    Ok(level)
}

fn parse_level(entry: &Entry) -> Result<i32> {
    let level = entry.integer()?;
    if level == -1 {
        Ok(-1)
    } else if (0..=9).contains(&level) {
        Ok(level as i32)
    } else {
        Err(Error::fatal(format!("bad zlib compression level {level}")))
    }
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

fn write_notice(notice: &xgit_core::convert::Notice) {
    use xgit_core::convert::NoticeLevel;
    let prefix: &[u8] = match notice.level {
        NoticeLevel::Warning => b"warning: ",
        NoticeLevel::Error => b"error: ",
        NoticeLevel::Hint => b"hint: ",
    };
    write_stderr(prefix, &notice.text);
}

fn write_stderr(prefix: &[u8], text: &[u8]) {
    let mut stderr = io::stderr().lock();
    let _ = stderr.write_all(prefix);
    let _ = stderr.write_all(text);
    let _ = stderr.write_all(b"\n");
}
