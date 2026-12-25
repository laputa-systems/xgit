//! `git mailinfo`: extract the commit message, patch and author information of one message.
//!
//! Ported from upstream Git `builtin/mailinfo.c`.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{Read as _, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::PathBuf;

use xgit_core::config::Config;
use xgit_core::ctype::without_controls;
use xgit_core::error::errno_text;
use xgit_core::mailinfo::{self, Options, QuotedCr};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    KeepSubject,
    KeepBrackets,
    Message,
    Reencode,
    NoReencode,
    Encoding,
    Scissors,
    QuotedCr,
    InbodyHeaders,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git mailinfo [<options>] <msg> <patch> < mail >info"],
    options: &[
        Opt::new(Id::KeepSubject, "k", "", "keep subject"),
        Opt::new(Id::KeepBrackets, "b", "", "keep non patch brackets in subject"),
        Opt::new(Id::Message, "m", "message-id", "copy Message-ID to the end of commit message"),
        Opt::new(Id::Reencode, "u", "", "re-code metadata to i18n.commitEncoding").no_negation(),
        Opt::new(Id::NoReencode, "n", "", "disable charset re-coding of metadata").no_negation(),
        Opt::new(Id::Encoding, "", "encoding", "re-code metadata to this encoding")
            .takes("encoding")
            .no_negation(),
        Opt::new(Id::Scissors, "", "scissors", "use scissors"),
        Opt::new(Id::QuotedCr, "", "quoted-cr", "action when quoted CR is found")
            .takes("<action>")
            .no_negation(),
        Opt::new(Id::InbodyHeaders, "", "inbody-headers", "use headers in message's body").hidden(),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

enum Policy {
    Default,
    NoReencode,
    Explicit(Vec<u8>),
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let repository = context.repository_if_any()?;
    let prefix = match &repository {
        Some(repository) => context.follow_setup(repository)?,
        None => OsString::new(),
    };
    let config = match &repository {
        Some(repository) => repository.config.clone(),
        None => Config::load(&context.environment, None)?,
    };
    let mut options = Options::default();
    let mut startup = Vec::new();
    if let Some(enabled) = config.flag("mailinfo.scissors")? {
        options.use_scissors = enabled;
    }
    if let Some(action) = config.string("mailinfo.quotedcr")? {
        match QuotedCr::parse(action) {
            Some(parsed) => options.quoted_cr = parsed,
            None => {
                startup.extend_from_slice(b"error: ");
                startup
                    .extend_from_slice(&without_controls(&bad_action(action, b"mailinfo.quotedcr")));
                startup.push(b'\n');
            }
        }
    }

    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    if parsed.arguments.len() != 2 {
        return Err(SYNTAX.misuse(None));
    }
    let mut policy = Policy::Default;
    for event in parsed.events {
        match event.id {
            Id::KeepSubject => options.keep_subject = !event.negated,
            Id::KeepBrackets => options.keep_non_patch_brackets_in_subject = !event.negated,
            Id::Message => options.add_message_id = !event.negated,
            Id::Reencode => policy = Policy::Default,
            Id::NoReencode => policy = Policy::NoReencode,
            Id::Encoding => {
                let value = event.value.ok_or_else(|| SYNTAX.misuse(None))?;
                policy = Policy::Explicit(value.as_bytes().to_vec());
            }
            Id::Scissors => options.use_scissors = !event.negated,
            Id::QuotedCr => {
                let value = event.value.ok_or_else(|| SYNTAX.misuse(None))?;
                let Some(action) = QuotedCr::parse(value.as_bytes()) else {
                    let mut text = b"error: ".to_vec();
                    text.extend_from_slice(&without_controls(&bad_action(value.as_bytes(), b"--quoted-cr")));
                    text.push(b'\n');
                    return Err(Error::Usage { text, requested: false });
                };
                options.quoted_cr = action;
            }
            Id::InbodyHeaders => options.use_inbody_headers = !event.negated,
        }
    }
    options.metainfo_charset = match policy {
        Policy::Default => {
            let encoding = config.string("i18n.commitencoding")?.unwrap_or(b"UTF-8");
            Some(encoding.to_vec())
        }
        Policy::NoReencode => None,
        Policy::Explicit(encoding) => Some(encoding),
    };

    let msg_path = PathBuf::from(prefix_filename(&prefix, &parsed.arguments[0]));
    let patch_arg = prefix_filename(&prefix, &parsed.arguments[1]);
    let patch_path = PathBuf::from(&patch_arg);
    let mut msg_file = match File::create(&msg_path) {
        Ok(file) => file,
        Err(error) => {
            report_errno(&msg_path, &error);
            return Ok(1);
        }
    };
    let mut patch_file = match File::create(&patch_path) {
        Ok(file) => file,
        Err(error) => {
            drop(msg_file);
            report_errno(&patch_path, &error);
            return Ok(1);
        }
    };

    let mut input = Vec::new();
    std::io::stdin()
        .read_to_end(&mut input)
        .map_err(|error| Error::fatal(format!("could not read the input: {}", errno_text(&error))))?;
    let outcome = mailinfo::run(&input, &options, patch_arg.as_bytes());
    msg_file
        .write_all(&outcome.log_message)
        .map_err(|error| Error::io("unable to write", &msg_path, &error))?;
    patch_file
        .write_all(&outcome.patch)
        .map_err(|error| Error::io("unable to write", &patch_path, &error))?;
    {
        let mut stderr = std::io::stderr().lock();
        let _ = stderr.write_all(&startup);
        let _ = stderr.write_all(&outcome.diagnostics);
    }
    context.write(&outcome.info)?;
    Ok(outcome.status)
}

fn bad_action(action: &[u8], option: &[u8]) -> Vec<u8> {
    let mut text = b"bad action '".to_vec();
    text.extend_from_slice(action);
    text.extend_from_slice(b"' for '");
    text.extend_from_slice(option);
    text.push(b'\'');
    text
}

fn report_errno(path: &std::path::Path, error: &std::io::Error) {
    let mut line = path.as_os_str().as_bytes().to_vec();
    line.extend_from_slice(b": ");
    line.extend_from_slice(errno_text(error).as_bytes());
    line.push(b'\n');
    let _ = std::io::stderr().lock().write_all(&line);
}

fn prefix_filename(prefix: &OsStr, argument: &OsStr) -> OsString {
    let bytes = argument.as_bytes();
    let prefix_bytes = prefix.as_bytes();
    if !prefix_bytes.is_empty() && bytes.first() != Some(&b'/') {
        let mut joined = Vec::with_capacity(prefix_bytes.len() + bytes.len());
        joined.extend_from_slice(prefix_bytes);
        joined.extend_from_slice(bytes);
        return OsString::from_vec(joined);
    }
    argument.to_os_string()
}
