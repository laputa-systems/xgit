//! `git mktag`: read a tag object from standard input, validate it strictly, and write it.

use std::ffi::OsString;
use std::io::{self, Read as _, Write as _};

use xgit_core::error::errno_text;
use xgit_core::fsck_object::{self, MsgId, MsgType, Options as FsckOptions};
use xgit_core::object::{self, ObjectKind};
use xgit_core::odb::{Odb, ReadError};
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

    let writer = loose::Writer::open(&odb, &repository.config, &context.environment)?;
    let oid = writer.write(ObjectKind::Tag, &data, || Error::fatal("unable to write tag file"));
    let _ = odb.notices().write_to(&mut io::stderr().lock());
    let oid = oid?;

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

fn write_stderr(prefix: &[u8], id: &[u8], separator: &[u8], message: &[u8]) {
    let mut stderr = io::stderr().lock();
    let _ = stderr.write_all(prefix);
    let _ = stderr.write_all(id);
    let _ = stderr.write_all(separator);
    let _ = stderr.write_all(message);
    let _ = stderr.write_all(b"\n");
}
