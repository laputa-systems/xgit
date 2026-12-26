//! `git for-each-ref`: output information on each ref.
//!
//! Behavior follows upstream `builtin/for-each-ref.c` and `ref-filter.c`.

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::color::ColorBool;
use xgit_core::error::message;
use xgit_core::reffilter::{
    Filter, Format, FormatVerifyError, QuoteStyle, Workspace, FILTER_REFS_DETACHED_HEAD,
    FILTER_REFS_REGULAR, FILTER_REFS_ROOT_REFS, QUOTE_PERL, QUOTE_PYTHON, QUOTE_SHELL, QUOTE_TCL,
};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{small_integer, Opt, Rules, Syntax, Step};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Shell,
    Perl,
    Python,
    Tcl,
    OmitEmpty,
    Group,
    Count,
    Format,
    StartAfter,
    Color,
    Exclude,
    Sort,
    PointsAt,
    Merged,
    NoMerged,
    Contains,
    NoContains,
    IgnoreCase,
    Stdin,
    IncludeRootRefs,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[concat!(
        "git for-each-ref ",
        "[--count=<count>] [--shell|--perl|--python|--tcl]\n",
        "                         [(--sort=<key>)...] [--format=<format>]\n",
        "                         [--include-root-refs] [--points-at=<object>]\n",
        "                         [--merged[=<object>]] [--no-merged[=<object>]]\n",
        "                         [--contains[=<object>]] [--no-contains[=<object>]]\n",
        "                         [(--exclude=<pattern>)...] [--start-after=<marker>]\n",
        "                         [ --stdin | (<pattern>...)]"
    )],
    options: &[
        Opt::new(Id::Shell, "s", "shell", "quote placeholders suitably for shells"),
        Opt::new(Id::Perl, "p", "perl", "quote placeholders suitably for perl"),
        Opt::new(Id::Python, "", "python", "quote placeholders suitably for python"),
        Opt::new(Id::Tcl, "", "tcl", "quote placeholders suitably for Tcl"),
        Opt::new(
            Id::OmitEmpty,
            "",
            "omit-empty",
            "do not output a newline after empty formatted refs",
        ),
        Opt::group(Id::Group, ""),
        Opt::new(Id::Count, "", "count", "show only <n> matched refs").takes("n"),
        Opt::new(Id::Format, "", "format", "format to use for the output").takes("format"),
        Opt::new(
            Id::StartAfter,
            "",
            "start-after",
            "start iteration after the provided marker",
        )
        .takes("marker"),
        Opt::new(Id::Color, "", "color", "respect format colors").may_take("when"),
        Opt::new(Id::Exclude, "", "exclude", "exclude refs which match pattern").takes("pattern"),
        Opt::new(Id::Sort, "", "sort", "field name to sort on").takes("key"),
        Opt::new(
            Id::PointsAt,
            "",
            "points-at",
            "print only refs which points at the given object",
        )
        .takes("object"),
        Opt::new(Id::Merged, "", "merged", "print only refs that are merged")
            .may_take("commit")
            .no_negation(),
        Opt::new(Id::NoMerged, "", "no-merged", "print only refs that are not merged")
            .may_take("commit")
            .no_negation(),
        Opt::new(Id::Contains, "", "contains", "print only refs which contain the commit")
            .may_take("commit")
            .no_negation(),
        Opt::new(
            Id::NoContains,
            "",
            "no-contains",
            "print only refs which don't contain the commit",
        )
        .may_take("commit")
        .no_negation(),
        Opt::new(
            Id::IgnoreCase,
            "",
            "ignore-case",
            "sorting and filtering are case insensitive",
        ),
        Opt::new(Id::Stdin, "", "stdin", "read reference patterns from stdin"),
        Opt::new(
            Id::IncludeRootRefs,
            "",
            "include-root-refs",
            "also include root refs",
        ),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

struct ObjectEvent {
    id: Id,
    value: Vec<u8>,
    negated: bool,
}

struct Settings {
    quote_style: QuoteStyle,
    omit_empty: bool,
    max_count: i32,
    format: Option<Vec<u8>>,
    start_after: Option<Vec<u8>>,
    use_color: ColorBool,
    exclude: Vec<Vec<u8>>,
    sort_options: Vec<Vec<u8>>,
    icase: bool,
    from_stdin: bool,
    include_root_refs: bool,
    patterns: Vec<Vec<u8>>,
    object_events: Vec<ObjectEvent>,
}

impl Settings {
    fn new() -> Self {
        Self {
            quote_style: 0,
            omit_empty: false,
            max_count: 0,
            format: None,
            start_after: None,
            use_color: ColorBool::Auto,
            exclude: Vec::new(),
            sort_options: vec![b"refname".to_vec()],
            icase: false,
            from_stdin: false,
            include_root_refs: false,
            patterns: Vec::new(),
            object_events: Vec::new(),
        }
    }
}

fn parse_color_value(negated: bool, value: Option<&OsString>) -> Result<ColorBool> {
    let text: &[u8] = match value {
        Some(value) => value.as_bytes(),
        None if negated => b"never",
        None => b"always",
    };
    if let Some(colorbool) = ColorBool::from_name(text) {
        return Ok(colorbool);
    }
    let flag = if text.eq_ignore_ascii_case(b"true") || text.eq_ignore_ascii_case(b"yes") || text.eq_ignore_ascii_case(b"on") {
        Some(true)
    } else if text.is_empty() || text.eq_ignore_ascii_case(b"false") || text.eq_ignore_ascii_case(b"no") || text.eq_ignore_ascii_case(b"off") {
        Some(false)
    } else {
        xgit_core::config::parse_integer(text).map(|number| number != 0)
    };
    if let Some(flag) = flag {
        return Ok(if flag { ColorBool::Auto } else { ColorBool::Never });
    }
    Err(Error::Usage {
        text: b"error: option `color' expects \"always\", \"auto\", or \"never\"\n".to_vec(),
        requested: false,
    })
}

fn parse_settings(context: &Context<'_>, arguments: &[OsString]) -> Result<Settings> {
    let mut settings = Settings::new();
    let mut steps = SYNTAX.steps(&context.environment, arguments)?;
    while let Some(step) = steps.step()? {
        match step {
            Step::Argument(word) => settings.patterns.push(word.as_bytes().to_vec()),
            Step::Option(event) => {
                let set_quote = |settings: &mut Settings, bit: QuoteStyle, negated: bool| {
                    if negated {
                        settings.quote_style &= !bit;
                    } else {
                        settings.quote_style |= bit;
                    }
                };
                let mut take_default = |value: Option<&OsString>| -> Vec<u8> {
                    if let Some(value) = value {
                        return value.as_bytes().to_vec();
                    }
                    if !steps.rest().is_empty() {
                        let taken = steps.take(1);
                        return taken[0].as_bytes().to_vec();
                    }
                    b"HEAD".to_vec()
                };
                match event.id {
                    Id::Shell => set_quote(&mut settings, QUOTE_SHELL, event.negated),
                    Id::Perl => set_quote(&mut settings, QUOTE_PERL, event.negated),
                    Id::Python => set_quote(&mut settings, QUOTE_PYTHON, event.negated),
                    Id::Tcl => set_quote(&mut settings, QUOTE_TCL, event.negated),
                    Id::OmitEmpty => settings.omit_empty = !event.negated,
                    Id::Group => {}
                    Id::Count => {
                        settings.max_count = small_integer("option `count'", event.value.as_deref())?;
                    }
                    Id::Format => {
                        settings.format = if event.negated {
                            None
                        } else {
                            event.value.as_ref().map(|value| value.as_bytes().to_vec())
                        };
                    }
                    Id::StartAfter => {
                        settings.start_after = if event.negated {
                            None
                        } else {
                            event.value.as_ref().map(|value| value.as_bytes().to_vec())
                        };
                    }
                    Id::Color => {
                        settings.use_color = parse_color_value(event.negated, event.value.as_ref())?;
                    }
                    Id::Exclude => {
                        if event.negated {
                            settings.exclude.clear();
                        } else if let Some(value) = &event.value {
                            settings.exclude.push(value.as_bytes().to_vec());
                        }
                    }
                    Id::Sort => {
                        if event.negated {
                            settings.sort_options.clear();
                        } else if let Some(value) = &event.value {
                            settings.sort_options.push(value.as_bytes().to_vec());
                        }
                    }
                    Id::PointsAt => {
                        let value = event
                            .value
                            .as_ref()
                            .map(|value| value.as_bytes().to_vec())
                            .unwrap_or_default();
                        settings.object_events.push(ObjectEvent {
                            id: event.id,
                            value,
                            negated: event.negated,
                        });
                    }
                    Id::Merged | Id::NoMerged | Id::Contains | Id::NoContains => {
                        let value = take_default(event.value.as_ref());
                        settings.object_events.push(ObjectEvent {
                            id: event.id,
                            value,
                            negated: event.negated,
                        });
                    }
                    Id::IgnoreCase => settings.icase = !event.negated,
                    Id::Stdin => settings.from_stdin = !event.negated,
                    Id::IncludeRootRefs => settings.include_root_refs = !event.negated,
                }
            }
        }
    }
    Ok(settings)
}

fn apply_object_events(workspace: &Workspace, filter: &mut Filter, events: &[ObjectEvent]) -> Result<()> {
    for event in events {
        match event.id {
            Id::PointsAt => {
                if event.negated {
                    filter.points_at.clear();
                } else {
                    let Some(oid) = workspace.resolve_oid(&event.value)? else {
                        let mut message = b"error: malformed object name '".to_vec();
                        message.extend_from_slice(&event.value);
                        message.extend_from_slice(b"'\n");
                        return Err(Error::Usage { text: message, requested: false });
                    };
                    filter.points_at.push(oid);
                }
            }
            Id::Merged | Id::NoMerged => {
                let Some(oid) = workspace.resolve_oid(&event.value)? else {
                    return Err(Error::Fatal(message([
                        &"malformed object name " as _,
                        &event.value as _,
                    ])));
                };
                let Some(commit) = workspace.peel_to_commit(oid, false)? else {
                    let long = if event.id == Id::Merged { "merged" } else { "no-merged" };
                    let text = message([&"error: option `" as _, &long as _, &"' must point to a commit\n" as _]);
                    return Err(Error::Usage { text, requested: false });
                };
                if event.id == Id::Merged {
                    filter.reachable_from.push(commit);
                } else {
                    filter.unreachable_from.push(commit);
                }
            }
            Id::Contains | Id::NoContains => {
                let Some(oid) = workspace.resolve_oid(&event.value)? else {
                    let text = message([
                        &"error: malformed object name " as _,
                        &event.value as _,
                        &"\n" as _,
                    ]);
                    return Err(Error::Usage { text, requested: false });
                };
                let Some(commit) = workspace.peel_to_commit(oid, false)? else {
                    let text = message([
                        &"error: no such commit " as _,
                        &event.value as _,
                        &"\n" as _,
                    ]);
                    return Err(Error::Usage { text, requested: false });
                };
                if event.id == Id::Contains {
                    filter.with_commit.push(commit);
                } else {
                    filter.no_commit.push(commit);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn read_stdin_patterns() -> Result<Vec<Vec<u8>>> {
    use std::io::BufRead as _;
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let mut patterns = Vec::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = input
            .read_until(b'\n', &mut line)
            .map_err(|error| Error::fatal(format!("could not read the input: {}", error)))?;
        if read == 0 {
            break;
        }
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        patterns.push(line.clone());
    }
    Ok(patterns)
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let settings = parse_settings(context, arguments)?;
    let repository = context.repository()?;
    let directory = context.directory()?.to_path_buf();
    let workspace = Workspace::open(&repository, &context.environment, &directory)?;

    let mut filter = Filter::new();
    filter.exclude = settings.exclude.clone();
    apply_object_events(&workspace, &mut filter, &settings.object_events)?;

    let mut format = Format::default();
    format.format = settings.format.clone();
    format.quote_style = settings.quote_style;
    format.use_color = settings.use_color;
    format.max_count = settings.max_count;
    format.omit_empty = settings.omit_empty;
    if format.format.is_none() {
        format.format = Some(b"%(objectname) %(objecttype)\t%(refname)".to_vec());
    }
    if format.max_count < 0 {
        return Err(SYNTAX.misuse(Some(format!("invalid --count argument: `{}'", format.max_count).as_bytes())));
    }
    if format.quote_style.count_ones() > 1 {
        return Err(SYNTAX.misuse(Some(b"more than one quoting style?")));
    }
    if let Err(error) = format.verify(&workspace) {
        return Err(match error {
            FormatVerifyError::Fatal(error) => error,
            FormatVerifyError::Usage(error) => error,
            FormatVerifyError::Malformed(text) => {
                let mut message = b"malformed format string ".to_vec();
                message.extend_from_slice(&text);
                SYNTAX.misuse(Some(&message))
            }
        });
    }
    if settings.start_after.is_some() && settings.sort_options.len() > 1 {
        return Err(Error::fatal("cannot use --start-after with custom sort options"));
    }
    let mut sorting = if settings.sort_options.is_empty() {
        None
    } else {
        Some(xgit_core::reffilter::sorting_options(
            &mut format,
            &workspace,
            &settings.sort_options,
        )?)
    };
    if let Some(sorting) = sorting.as_mut() {
        xgit_core::reffilter::set_sort_icase(sorting, settings.icase);
    }
    filter.ignore_case = settings.icase;
    if settings.from_stdin {
        if !settings.patterns.is_empty() {
            return Err(Error::fatal(message([&"unknown arguments supplied with --stdin" as _])));
        }
        filter.name_patterns = read_stdin_patterns()?;
    } else {
        filter.name_patterns = settings.patterns.clone();
    }
    if settings.start_after.is_some() && !filter.name_patterns.is_empty() {
        return Err(Error::fatal("cannot use --start-after with patterns"));
    }
    filter.start_after = settings.start_after.clone();
    filter.match_as_path = true;
    let mut flags = FILTER_REFS_REGULAR;
    if settings.include_root_refs {
        flags |= FILTER_REFS_ROOT_REFS | FILTER_REFS_DETACHED_HEAD;
    }
    let result = xgit_core::reffilter::filter_and_format_refs(
        &workspace,
        &filter,
        flags,
        sorting.as_ref(),
        &mut format,
        &mut *context.out,
    );
    workspace.write_messages(&mut io::stderr().lock())?;
    result?;
    Ok(0)
}
