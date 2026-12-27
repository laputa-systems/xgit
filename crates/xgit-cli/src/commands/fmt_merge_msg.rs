//! `git fmt-merge-msg`: produce a merge commit message.
//!
//! Behavior follows upstream `builtin/fmt-merge-msg.c`.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{Read as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use xgit_core::error::errno_text;
use xgit_core::fmt_merge_msg::{self, DEFAULT_MERGE_LOG_LEN, Options, Settings};
use xgit_core::reffilter::Workspace;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{self, Event, Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Log,
    Summary,
    Message,
    IntoName,
    File,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git fmt-merge-msg [-m <message>] [--log[=<n>] | --no-log] [--file <file>]"],
    options: &[
        Opt::new(
            Id::Log,
            "",
            "log",
            "populate log with at most <n> entries from shortlog",
        )
        .may_take("n"),
        Opt::new(Id::Summary, "", "summary", "alias for --log (deprecated)").may_take("n").hidden(),
        Opt::new(Id::Message, "m", "message", "use <text> as start of message").takes("text"),
        Opt::new(Id::IntoName, "", "into-name", "use <name> instead of the real target branch")
            .takes("name"),
        Opt::new(Id::File, "F", "file", "file to read from").takes("file"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

struct Flags {
    message: Option<Vec<u8>>,
    into_name: Option<Vec<u8>>,
    file: Option<Vec<u8>>,
    shortlog_len: i64,
}

fn fold(flags: &mut Flags, event: &Event<Id>) -> Result<()> {
    match event.id {
        Id::Log | Id::Summary => {
            let name = if event.id == Id::Log { "option `log'" } else { "option `summary'" };
            if event.negated {
                flags.shortlog_len = 0;
            } else if let Some(value) = &event.value {
                flags.shortlog_len = i64::from(options::small_integer(name, Some(value))?);
            } else {
                flags.shortlog_len = DEFAULT_MERGE_LOG_LEN;
            }
        }
        Id::Message => {
            flags.message =
                if event.negated { None } else { event.value.as_ref().map(|value| value.as_bytes().to_vec()) };
        }
        Id::IntoName => {
            flags.into_name =
                if event.negated { None } else { event.value.as_ref().map(|value| value.as_bytes().to_vec()) };
        }
        Id::File => {
            if !event.negated
                && let Some(value) = &event.value
                && !value.is_empty()
            {
                flags.file = Some(value.as_bytes().to_vec());
            }
        }
    }
    Ok(())
}

fn prefix_filename(prefix: &[u8], argument: &[u8]) -> Vec<u8> {
    if prefix.is_empty() || argument.first() == Some(&b'/') {
        argument.to_vec()
    } else {
        let mut out = Vec::with_capacity(prefix.len() + argument.len());
        out.extend_from_slice(prefix);
        out.extend_from_slice(argument);
        out
    }
}

fn resolve_input_path(prefix: &[u8], file: Vec<u8>) -> Option<Vec<u8>> {
    if file == b"-" {
        return Some(file);
    }
    let (optional, path) = match file.strip_prefix(b":(optional)") {
        Some(rest) => (true, rest.to_vec()),
        None => (false, file),
    };
    if path.is_empty() {
        return None;
    }
    let resolved = prefix_filename(prefix, &path);
    if optional && !Path::new(OsStr::from_bytes(&resolved)).exists() {
        return None;
    }
    Some(resolved)
}

fn read_input(path: Option<&[u8]>) -> Result<Vec<u8>> {
    let mut input = Vec::new();
    match path.filter(|path| *path != b"-") {
        Some(path) => {
            let path = Path::new(OsStr::from_bytes(path));
            let mut file =
                fs::File::open(path).map_err(|error| Error::io("cannot open", path, &error))?;
            file.read_to_end(&mut input).map_err(|error| {
                Error::fatal(format!("could not read input file: {}", errno_text(&error)))
            })?;
        }
        None => {
            std::io::stdin().read_to_end(&mut input).map_err(|error| {
                Error::fatal(format!("could not read input file: {}", errno_text(&error)))
            })?;
        }
    }
    Ok(input)
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut flags = Flags {
        message: None,
        into_name: None,
        file: None,
        shortlog_len: -1,
    };
    for event in &parsed.events {
        fold(&mut flags, event)?;
    }
    if !parsed.arguments.is_empty() {
        return Err(SYNTAX.misuse(None));
    }

    let repository = context.repository()?;
    let settings = Settings::load(&repository.config)?;
    let prefix = context.follow_setup(&repository)?.as_bytes().to_vec();
    let file = flags.file.and_then(|file| resolve_input_path(&prefix, file));
    let mut shortlog_len = flags.shortlog_len;
    if shortlog_len < 0 {
        let configured = settings.merge_log_length();
        shortlog_len = if configured > 0 { configured } else { 0 };
    }
    let input = read_input(file.as_deref())?;
    let mut output = Vec::new();
    if let Some(message) = &flags.message {
        output.extend_from_slice(message);
    }
    let options = Options {
        add_title: flags.message.is_none(),
        credit_people: true,
        shortlog_len,
        into_name: flags.into_name.as_deref(),
    };
    let directory = context.directory()?.to_owned();
    let mut stderr = std::io::stderr().lock();
    let result = {
        let workspace = Workspace::open(&repository, &context.environment, &directory)?;
        let result =
            fmt_merge_msg::fmt_merge_msg(&workspace, &input, &options, &settings, &mut output);
        workspace.write_messages(&mut stderr)?;
        result
    };
    result?;
    let _ = stderr.flush();
    context.write(&output)?;
    Ok(0)
}
