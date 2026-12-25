//! `git replace`: create, list, delete and edit replacement refs and grafts.
//!
//! Behavior follows upstream `builtin/replace.c`.

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::odb::Odb;
use xgit_core::refs::Refs;
use xgit_core::replace::Replace;
use xgit_core::Result;

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    List,
    Delete,
    Edit,
    Graft,
    ConvertGraftFile,
    Force,
    Raw,
    Format,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git replace [-f] <object> <replacement>",
        "git replace [-f] --edit <object>",
        "git replace [-f] --graft <commit> [<parent>...]",
        "git replace [-f] --convert-graft-file",
        "git replace -d <object>...",
        "git replace [--format=<format>] [-l [<pattern>]]",
    ],
    options: &[
        Opt::new(Id::List, "l", "list", "list replace refs").mode(),
        Opt::new(Id::Delete, "d", "delete", "delete replace refs").mode(),
        Opt::new(Id::Edit, "e", "edit", "edit existing object").mode(),
        Opt::new(Id::Graft, "g", "graft", "change a commit's parents").mode(),
        Opt::new(Id::ConvertGraftFile, "", "convert-graft-file", "convert existing graft file").mode(),
        Opt::new(Id::Force, "f", "force", "replace the ref if it exists"),
        Opt::new(Id::Raw, "", "raw", "do not pretty-print contents for --edit"),
        Opt::new(Id::Format, "", "format", "use this format").takes("format"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    List,
    Delete,
    Edit,
    Graft,
    ConvertGraftFile,
    Replace,
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut mode: Option<Mode> = None;
    let mut force = false;
    let mut raw = false;
    let mut format: Option<Vec<u8>> = None;
    for event in &parsed.events {
        let on = !event.negated;
        match event.id {
            Id::List => {
                if on {
                    mode = Some(Mode::List);
                }
            }
            Id::Delete => {
                if on {
                    mode = Some(Mode::Delete);
                }
            }
            Id::Edit => {
                if on {
                    mode = Some(Mode::Edit);
                }
            }
            Id::Graft => {
                if on {
                    mode = Some(Mode::Graft);
                }
            }
            Id::ConvertGraftFile => {
                if on {
                    mode = Some(Mode::ConvertGraftFile);
                }
            }
            Id::Force => force = on,
            Id::Raw => raw = on,
            Id::Format => {
                format = if event.negated {
                    None
                } else {
                    event.value.as_ref().map(|value| value.as_bytes().to_vec())
                };
            }
        }
    }
    let count = parsed.arguments.len();
    let mode = match mode {
        Some(mode) => mode,
        None if count > 0 => Mode::Replace,
        None => Mode::List,
    };
    if format.is_some() && mode != Mode::List {
        return Err(SYNTAX.misuse(Some(b"--format cannot be used when not listing")));
    }
    if force && !matches!(mode, Mode::Replace | Mode::Edit | Mode::Graft | Mode::ConvertGraftFile) {
        return Err(SYNTAX.misuse(Some(b"-f only makes sense when writing a replacement")));
    }
    if raw && mode != Mode::Edit {
        return Err(SYNTAX.misuse(Some(b"--raw only makes sense with --edit")));
    }
    match mode {
        Mode::Delete if count < 1 => {
            return Err(SYNTAX.misuse(Some(b"-d needs at least one argument")));
        }
        Mode::Replace if count != 2 => {
            return Err(SYNTAX.misuse(Some(b"bad number of arguments")));
        }
        Mode::Edit if count != 1 => {
            return Err(SYNTAX.misuse(Some(b"-e needs exactly one argument")));
        }
        Mode::Graft if count < 1 => {
            return Err(SYNTAX.misuse(Some(b"-g needs at least one argument")));
        }
        Mode::ConvertGraftFile if count != 0 => {
            return Err(SYNTAX.misuse(Some(b"--convert-graft-file takes no argument")));
        }
        Mode::List if count > 1 => {
            return Err(SYNTAX.misuse(Some(b"only one pattern can be given with -l")));
        }
        _ => {}
    }
    let arguments: Vec<Vec<u8>> = parsed.arguments.iter().map(|argument| argument.as_bytes().to_vec()).collect();
    let repository = context.repository()?;
    let directory = context.directory()?.to_owned();
    let Context { environment, out, .. } = context;
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, environment, &directory, &refs)?.without_replacements();
    let replacer = Replace::new(&repository, environment, &refs, &odb, &directory);
    let out: &mut dyn io::Write = &mut **out;
    let result = match mode {
        Mode::List => replacer.list(arguments.first().map(Vec::as_slice), format.as_deref(), out).map(|()| 0),
        Mode::Delete => replacer.delete(&arguments, out),
        Mode::Replace => replacer.replace_object(&arguments[0], &arguments[1], force).map(|()| 0),
        Mode::Edit => replacer.edit(&arguments[0], force, raw).map(|()| 0),
        Mode::Graft => replacer.graft(&arguments, force).map(|()| 0),
        Mode::ConvertGraftFile => replacer.convert_graft_file(force),
    };
    let _ = odb.notices().write_to(&mut io::stderr().lock());
    result
}
