//! `git commit-tree`: create a commit object from a tree, parents and a message.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;

use xgit_core::commit_object::{self, Commit};
use xgit_core::config::Config;
use xgit_core::error::errno_text;
use xgit_core::ident::{self, IdentFlags, IdentSettings};
use xgit_core::object::ObjectKind;
use xgit_core::object_name::{Answer, Hint, ObjectNames, Options};
use xgit_core::odb::Odb;
use xgit_core::oid::Oid;
use xgit_core::permissions::Sharing;
use xgit_core::refs::Refs;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

const UTF8_WARNING: &[u8] = b"Warning: commit message did not conform to UTF-8.\n\
You may want to amend it after fixing the message, or set the config\n\
variable i18n.commitEncoding to the encoding your project uses.\n";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Parent,
    Message,
    File,
    GpgSign,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git commit-tree <tree> [(-p <parent>)...]",
        "git commit-tree [(-p <parent>)...] [-S[<keyid>]] [(-m <message>)...]\n\
         \x20               [(-F <file>)...] <tree>",
    ],
    options: &[
        Opt::new(Id::Parent, "p", "", "id of a parent commit object").takes("parent").no_negation(),
        Opt::new(Id::Message, "m", "", "commit message").takes("message").no_negation(),
        Opt::new(Id::File, "F", "", "read commit log message from file").takes("file").no_negation(),
        Opt::new(Id::GpgSign, "S", "gpg-sign", "GPG sign commit").may_take("key-id"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let repository = context.repository()?;
    let directory = context.directory()?.to_owned();
    let directory = directory.as_path();
    let Context { environment, out, .. } = context;
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, environment, directory, &refs)?;
    let names = ObjectNames::new(&repository, environment, directory, &refs, &odb);

    let mut buffer = Vec::new();
    let mut parents: Vec<Oid> = Vec::new();
    let mut sign_commit: Option<Vec<u8>> = None;
    for event in &parsed.events {
        let value = event.value.as_deref().map(OsStr::as_bytes).unwrap_or_default();
        match event.id {
            Id::Parent => {
                let parent = resolve(&names, &refs, value, Hint::Commit)?;
                assert_kind(&odb, &refs, &parent, ObjectKind::Commit)?;
                if parents.contains(&parent) {
                    write_stderr(format!("error: duplicate parent {parent} ignored\n").as_bytes());
                } else {
                    parents.push(parent);
                }
            }
            Id::Message => {
                if !buffer.is_empty() {
                    buffer.push(b'\n');
                }
                buffer.extend_from_slice(value);
                if !buffer.is_empty() && buffer.last() != Some(&b'\n') {
                    buffer.push(b'\n');
                }
            }
            Id::File => {
                if !buffer.is_empty() {
                    buffer.push(b'\n');
                }
                if value == b"-" {
                    read_stdin(&mut buffer, Some(value))?;
                } else {
                    read_message_file(OsStr::from_bytes(value), &mut buffer)?;
                }
            }
            Id::GpgSign => {
                sign_commit = if event.negated {
                    None
                } else {
                    Some(event.value.as_ref().map(|value| value.as_bytes().to_vec()).unwrap_or_default())
                };
            }
        }
    }

    if parsed.arguments.len() != 1 {
        return Err(Error::fatal("must give exactly one tree"));
    }
    let tree = resolve(&names, &refs, parsed.arguments[0].as_bytes(), Hint::Tree)?;
    if buffer.is_empty() {
        read_stdin(&mut buffer, None)?;
    }
    assert_kind(&odb, &refs, &tree, ObjectKind::Tree)?;
    commit_object::check_message(&buffer)?;

    let settings = IdentSettings::from_config(&repository.config)?;
    let author =
        ident::author_info(environment, &settings, IdentFlags::STRICT).map_err(ident::report_failure)?;
    let committer = ident::committer_info(environment, &settings, IdentFlags::STRICT)
        .map_err(ident::report_failure)?;

    let configured_encoding =
        repository.config.string("i18n.commitencoding")?.map(|value| value.to_vec());
    let encoding_is_utf8 = commit_object::is_utf8_encoding(configured_encoding.as_deref());
    let encoding = if encoding_is_utf8 { None } else { configured_encoding };

    let commit = Commit {
        tree,
        parents,
        author,
        committer,
        encoding,
        extra_headers: Vec::new(),
        message: buffer,
    };
    let mut data = commit.to_bytes();
    if encoding_is_utf8 && !commit_object::ensure_utf8(&mut data) {
        write_stderr(UTF8_WARNING);
    }
    if sign_commit.is_some() {
        return Err(Error::unsupported("signing a commit with -S/--gpg-sign"));
    }

    let sharing = Sharing::from_config(&repository.config)?;
    let level = compression_level(&repository.config)?;
    let objects_dir = match environment.get("GIT_OBJECT_DIRECTORY").filter(|path| !path.is_empty()) {
        Some(path) => {
            let path = PathBuf::from(path);
            if path.is_absolute() {
                path
            } else {
                directory.join(path)
            }
        }
        None => repository.common_dir.join("objects"),
    };
    let oid = commit_object::write(&data, &objects_dir, sharing, level, repository.format.hash)?;
    let mut line = oid.to_string().into_bytes();
    line.push(b'\n');
    out.write_all(&line).map_err(|error| crate::context::write_error(&error))?;
    Ok(0)
}

fn resolve(names: &ObjectNames<'_>, refs: &Refs, name: &[u8], hint: Hint) -> Result<Oid> {
    let options = Options { hint, ..Options::default() };
    let answer = match names.resolve(name, &options) {
        Ok(answer) => answer,
        Err(error) => {
            print_notices(refs);
            return Err(error);
        }
    };
    match answer {
        Answer::Found(named) => Ok(named.oid),
        _ => {
            print_notices(refs);
            let mut text = b"not a valid object name ".to_vec();
            text.extend_from_slice(name);
            Err(Error::Fatal(text))
        }
    }
}

fn assert_kind(odb: &Odb, refs: &Refs, oid: &Oid, expected: ObjectKind) -> Result<()> {
    let info = match odb.info(oid) {
        Ok(info) => info,
        Err(error) => {
            print_notices(refs);
            return Err(error.into());
        }
    };
    match info {
        None => Err(Error::fatal(format!("{oid} is not a valid object"))),
        Some(info) if info.kind != expected => {
            Err(Error::fatal(format!("{oid} is not a valid '{}' object", expected.name())))
        }
        Some(_) => Ok(()),
    }
}

fn read_stdin(buffer: &mut Vec<u8>, label: Option<&[u8]>) -> Result<()> {
    let stdin = io::stdin();
    let mut input = stdin.lock();
    input
        .read_to_end(buffer)
        .map(|_| ())
        .map_err(|error| read_error("git commit-tree: failed to read", label, &error))
}

fn read_message_file(path: &OsStr, buffer: &mut Vec<u8>) -> Result<()> {
    let mut file = loop {
        match File::open(path) {
            Ok(file) => break file,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                let mut text = b"could not open '".to_vec();
                text.extend_from_slice(path.as_bytes());
                text.extend_from_slice(b"' for reading: ");
                text.extend_from_slice(errno_text(&error).as_bytes());
                return Err(Error::Fatal(text));
            }
        }
    };
    file.read_to_end(buffer)
        .map(|_| ())
        .map_err(|error| read_error("git commit-tree: failed to read", Some(path.as_bytes()), &error))
}

fn read_error(action: &str, label: Option<&[u8]>, error: &io::Error) -> Error {
    let mut text = action.as_bytes().to_vec();
    if let Some(label) = label {
        text.extend_from_slice(b" '");
        text.extend_from_slice(label);
        text.push(b'\'');
    }
    text.extend_from_slice(b": ");
    text.extend_from_slice(errno_text(error).as_bytes());
    Error::Fatal(text)
}

fn print_notices(refs: &Refs) {
    let mut stderr = io::stderr().lock();
    let _ = refs.notices().write_to(&mut stderr);
}

fn write_stderr(text: &[u8]) {
    let mut stderr = io::stderr().lock();
    let _ = stderr.write_all(text);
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

fn parse_level(entry: &xgit_core::config::Entry) -> Result<i32> {
    let level = entry.integer()?;
    if level == -1 {
        Ok(-1)
    } else if (0..=9).contains(&level) {
        Ok(level as i32)
    } else {
        Err(Error::fatal(format!("bad zlib compression level {level}")))
    }
}
