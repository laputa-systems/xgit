//! `git mktag`: read a tag object from standard input, validate it strictly, and write it.

use std::ffi::OsString;
use std::io::{self, Read as _, Write as _};
use std::path::PathBuf;

use xgit_core::config::{Config, Entry};
use xgit_core::error::errno_text;
use xgit_core::fsck_object::{self, MsgId, MsgType, Options as FsckOptions};
use xgit_core::object::{self, ObjectKind};
use xgit_core::odb::{Odb, ReadError};
use xgit_core::permissions::Sharing;
use xgit_core::refs::Refs;
use xgit_core::{Error, Result, loose};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Strict,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git mktag"],
    options: &[Opt::new(Id::Strict, "", "strict", "enable more strict checking")],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut strict = true;
    for event in &parsed.events {
        if event.id == Id::Strict {
            strict = !event.negated;
        }
    }

    let repository = context.repository()?;
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, context.directory()?, &refs)?;

    let mut data = Vec::new();
    io::stdin()
        .read_to_end(&mut data)
        .map_err(|error| Error::fatal(format!("could not read from stdin: {}", errno_text(&error))))?;

    let mut options = FsckOptions::new(repository.format.hash, true);
    options.set_msg_type(MsgId::ExtraHeaderEntry, MsgType::Warn);
    options.apply_config(&repository.config, &context.environment, "fsck")?;

    let target = fsck_object::fsck_tag_standalone(&data, &options, None, &mut |problem| {
        match problem.msg_type {
            MsgType::Warn if !strict => {
                write_stderr(
                    b"warning: tag input does not pass fsck: ",
                    problem.id.name().as_bytes(),
                    b": ",
                    problem.message,
                );
                false
            }
            _ => {
                write_stderr(
                    b"error: tag input does not pass fsck: ",
                    problem.id.name().as_bytes(),
                    b": ",
                    problem.message,
                );
                true
            }
        }
    })
    .map_err(|_| Error::fatal("tag on stdin did not pass our strict fsck check"))?;

    verify_object_in_tag(&odb, &repository, &target)?;

    let oid = object::hash_object(repository.format.hash, ObjectKind::Tag, &data)?;
    let level = compression_level(&repository.config)?;
    let sharing = Sharing::from_config(&repository.config)?;
    let objects_dir = match context.environment.get("GIT_OBJECT_DIRECTORY").filter(|path| !path.is_empty()) {
        Some(path) => {
            let path = PathBuf::from(path);
            if path.is_absolute() {
                path
            } else {
                context.directory()?.join(path)
            }
        }
        None => repository.common_dir.join("objects"),
    };
    loose::write(&objects_dir, sharing, level, ObjectKind::Tag, &data, oid)
        .map_err(|_| Error::fatal("unable to write tag file"))?;

    let mut line = oid.to_string().into_bytes();
    line.push(b'\n');
    context.write(&line)?;
    Ok(0)
}

fn verify_object_in_tag(
    odb: &Odb,
    repository: &xgit_core::repository::Repository,
    target: &fsck_object::TagTarget,
) -> Result<()> {
    let object = match odb.read(&target.oid) {
        Ok(Some(object)) => object,
        Ok(None) => {
            return Err(Error::fatal(format!("could not read tagged object '{}'", target.oid)));
        }
        Err(ReadError::Failed(error)) => return Err(error),
        Err(ReadError::Corrupt(summary)) => return Err(Error::Fatal(summary)),
    };
    let expected_name = target.kind.map_or("(null)", ObjectKind::name);
    if target.kind != Some(object.kind) {
        return Err(Error::fatal(format!(
            "object '{}' tagged as '{}', but is a '{}' type",
            target.oid,
            expected_name,
            object.kind.name()
        )));
    }
    let replacement = odb.replacement(&target.oid)?;
    let actual = object::hash_object(repository.format.hash, object.kind, &object.data)?;
    if actual != replacement {
        return Err(Error::fatal("tag on stdin did not refer to a valid object"));
    }
    Ok(())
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

fn write_stderr(prefix: &[u8], id: &[u8], separator: &[u8], message: &[u8]) {
    let mut stderr = io::stderr().lock();
    let _ = stderr.write_all(prefix);
    let _ = stderr.write_all(id);
    let _ = stderr.write_all(separator);
    let _ = stderr.write_all(message);
    let _ = stderr.write_all(b"\n");
}
