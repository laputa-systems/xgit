//! `git name-rev`: find symbolic names for given revs.
//!
//! Behavior follows upstream `builtin/name-rev.c`.

use std::ffi::OsString;
use std::io::{self, BufRead as _, Write};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::error::{errno_text, message};
use xgit_core::name_rev::{Options as NameRevOptions, RevisionOutcome, Session, Shown};
use xgit_core::object::ObjectKind;
use xgit_core::object_name::ObjectNames;
use xgit_core::odb::Odb;
use xgit_core::oid::Oid;
use xgit_core::refs::Refs;
use xgit_core::{Error, Result};

use crate::context::{Context, write_error};
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    NameOnly,
    Tags,
    Refs,
    Exclude,
    Heading,
    All,
    #[cfg(not(feature = "breaking-changes"))]
    Stdin,
    AnnotateStdin,
    Undefined,
    Always,
    PeelTag,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git name-rev [<options>] <commit>...",
        "git name-rev [<options>] --all",
        "git name-rev [<options>] --annotate-stdin",
    ],
    options: &[
        Opt::new(Id::NameOnly, "", "name-only", "print only ref-based names (no object names)"),
        Opt::new(Id::Tags, "", "tags", "only use tags to name the commits"),
        Opt::new(Id::Refs, "", "refs", "only use refs matching <pattern>").takes("pattern"),
        Opt::new(Id::Exclude, "", "exclude", "ignore refs matching <pattern>").takes("pattern"),
        Opt::group(Id::Heading, ""),
        Opt::new(Id::All, "", "all", "list all commits reachable from all refs"),
        #[cfg(not(feature = "breaking-changes"))]
        Opt::new(Id::Stdin, "", "stdin", "deprecated: use --annotate-stdin instead").hidden(),
        Opt::new(Id::AnnotateStdin, "", "annotate-stdin", "annotate text from stdin"),
        Opt::new(Id::Undefined, "", "undefined", "allow to print `undefined` names (default)"),
        Opt::new(Id::Always, "", "always", "show abbreviated commit object as fallback"),
        Opt::new(Id::PeelTag, "", "peel-tag", "dereference tags in the input (internal use)").hidden(),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

struct Settings {
    options: NameRevOptions,
    all: bool,
    annotate_stdin: bool,
    #[cfg(not(feature = "breaking-changes"))]
    transform_stdin: bool,
}

impl Settings {
    fn new() -> Self {
        Self {
            options: NameRevOptions::default(),
            all: false,
            annotate_stdin: false,
            #[cfg(not(feature = "breaking-changes"))]
            transform_stdin: false,
        }
    }

    fn apply(&mut self, event: &crate::options::Event<Id>) {
        match event.id {
            Id::NameOnly => self.options.name_only = !event.negated,
            Id::Tags => self.options.tags_only = !event.negated,
            Id::Refs => {
                if event.negated {
                    self.options.ref_filters.clear();
                } else if let Some(value) = &event.value {
                    self.options.ref_filters.push(value.as_bytes().to_vec());
                }
            }
            Id::Exclude => {
                if event.negated {
                    self.options.exclude_filters.clear();
                } else if let Some(value) = &event.value {
                    self.options.exclude_filters.push(value.as_bytes().to_vec());
                }
            }
            Id::Heading => {}
            Id::All => self.all = !event.negated,
            #[cfg(not(feature = "breaking-changes"))]
            Id::Stdin => self.transform_stdin = !event.negated,
            Id::AnnotateStdin => self.annotate_stdin = !event.negated,
            Id::Undefined => self.options.allow_undefined = !event.negated,
            Id::Always => self.options.always = !event.negated,
            Id::PeelTag => self.options.peel_tag = !event.negated,
        }
    }
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut settings = Settings::new();
    for event in &parsed.events {
        settings.apply(event);
    }
    #[cfg(not(feature = "breaking-changes"))]
    if settings.transform_stdin {
        let text = b"warning: --stdin is deprecated. Please use --annotate-stdin instead, \
which is functionally equivalent.\nThis option will be removed in a future release.\n";
        let _ = io::stderr().lock().write_all(text);
        settings.annotate_stdin = true;
    }
    let mode_count = usize::from(settings.all)
        + usize::from(settings.annotate_stdin)
        + usize::from(!parsed.arguments.is_empty());
    if mode_count > 1 {
        return Err(SYNTAX.misuse(Some(b"Specify either a list, or --all, not both!")));
    }

    let repository = context.repository()?;
    let directory = context.directory()?.to_owned();
    let Context { environment, out, .. } = context;
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, environment, &directory, &refs)?;
    let names = ObjectNames::new(&repository, environment, &directory, &refs, &odb);
    let result = execute(&repository, environment, &directory, &refs, &odb, &names, &settings, &parsed.arguments, *out);
    let _ = refs.notices().write_to(&mut io::stderr().lock());
    result
}

#[expect(clippy::too_many_arguments, reason = "mirrors upstream command state")]
fn execute(
    repository: &xgit_core::repository::Repository,
    environment: &xgit_core::environment::Environment,
    directory: &std::path::Path,
    refs: &Refs,
    odb: &Odb,
    names: &ObjectNames<'_>,
    settings: &Settings,
    arguments: &[OsString],
    out: &mut dyn Write,
) -> Result<u8> {
    let mut session =
        Session::new(repository, environment, directory, refs, odb, names, settings.options.clone());
    if settings.all || settings.annotate_stdin {
        session.disable_cutoff();
    }
    for argument in arguments {
        let argument = argument.as_bytes();
        let outcome = session.add_revision(argument)?;
        let _ = refs.notices().write_to(&mut io::stderr().lock());
        match outcome {
            RevisionOutcome::Added => {}
            RevisionOutcome::NoSha1 => skip(b"Could not get sha1 for ", argument),
            RevisionOutcome::NoObject => skip(b"Could not get object for ", argument),
            RevisionOutcome::NoCommit => skip(b"Could not get commit for ", argument),
        }
    }
    session.adjust_cutoff();
    session.build()?;
    let _ = refs.notices().write_to(&mut io::stderr().lock());
    if settings.annotate_stdin {
        let stdin = io::stdin();
        let mut reader = stdin.lock();
        let mut raw = Vec::new();
        loop {
            raw.clear();
            let read = reader
                .read_until(b'\n', &mut raw)
                .map_err(|error| Error::fatal(format!("could not read the input: {}", errno_text(&error))))?;
            if read == 0 {
                break;
            }
            if raw.last() == Some(&b'\n') {
                raw.pop();
                if raw.last() == Some(&b'\r') {
                    raw.pop();
                }
            }
            let mut line = raw.clone();
            line.push(b'\n');
            let annotated = session.annotate_line(&line)?;
            out.write_all(&annotated).map_err(|error| write_error(&error))?;
        }
    } else if settings.all {
        for oid in session.all_commits() {
            write_shown(&session, oid, ObjectKind::Commit, None, out)?;
        }
    } else {
        for rev in session.revisions() {
            write_shown(&session, rev.oid, rev.kind, Some(&rev.caller_name), out)?;
        }
    }
    Ok(0)
}

fn write_shown(
    session: &Session<'_>,
    oid: Oid,
    kind: ObjectKind,
    caller_name: Option<&[u8]>,
    out: &mut dyn Write,
) -> Result<()> {
    match session.show_name(&oid, kind, caller_name)? {
        Shown::Line(line) => out.write_all(&line).map_err(|error| write_error(&error)),
        Shown::CannotDescribe { prefix, oid } => {
            if !prefix.is_empty() {
                out.write_all(&prefix).map_err(|error| write_error(&error))?;
            }
            Err(Error::fatal(format!("cannot describe '{oid}'")))
        }
    }
}

fn skip(prefix: &[u8], argument: &[u8]) {
    let text = message([&prefix as _, &argument as _, &". Skipping.\n" as _]);
    let _ = io::stderr().lock().write_all(&text);
}
