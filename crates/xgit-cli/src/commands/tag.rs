//! `git tag`: list, create, delete and verify tags.
//!
//! Behavior follows upstream `builtin/tag.c`.

use std::ffi::{OsStr, OsString};
use std::io::{self, Read as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use xgit_core::color::ColorBool;
use xgit_core::column::{self, Colopts, Options as ColumnOptions};
use xgit_core::config::{Config, parse_integer};
use xgit_core::environment::Environment;
use xgit_core::error::{errno_text, message};
use xgit_core::gpg::{self, GPG_VERIFY_OMIT_STATUS, GPG_VERIFY_VERBOSE};
use xgit_core::object_name::{Answer, Options as NameOptions};
use xgit_core::oid::Oid;
use xgit_core::reffilter::{
    self, Filter, Format, FormatVerifyError, Sorting, Workspace, FILTER_REFS_TAGS,
};
use xgit_core::refs::{
    LogPolicy, NewValue, OldValue, RefUpdate, Resolution, SymbolicPolicy, UpdateContext,
};
use xgit_core::repository::Repository;
use xgit_core::tag::{self, CleanupMode, CreateOptions, CreateRequest, VersionSort};
use xgit_core::{Error, Result, wildmatch};

use crate::context::Context;
use crate::options::{self, Event, Opt, Rules, Step, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    List,
    Lines,
    Delete,
    Verify,
    Annotate,
    Message,
    File,
    Trailer,
    Edit,
    Sign,
    Cleanup,
    LocalUser,
    Force,
    CreateReflog,
    Column,
    Contains,
    NoContains,
    With,
    Without,
    Merged,
    NoMerged,
    OmitEmpty,
    Sort,
    PointsAt,
    Format,
    Color,
    IgnoreCase,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git tag [-a | -s | -u <key-id>] [-f] [-m <msg> | -F <file>] [-e]\n\
         \x20       [(--trailer <token>[(=|:)<value>])...]\n\
         \x20       <tagname> [<commit> | <object>]",
        "git tag -d <tagname>...",
        "git tag [-n[<num>]] -l [--contains <commit>] [--no-contains <commit>]\n\
         \x20       [--points-at <object>] [--column[=<options>] | --no-column]\n\
         \x20       [--create-reflog] [--sort=<key>] [--format=<format>]\n\
         \x20       [--merged <commit>] [--no-merged <commit>] [<pattern>...]",
        "git tag -v [--format=<format>] <tagname>...",
    ],
    options: &[
        Opt::new(Id::List, "l", "list", "list tag names").mode(),
        Opt::new(Id::Lines, "n", "", "print <n> lines of each tag message").may_take("n"),
        Opt::new(Id::Delete, "d", "delete", "delete tags").mode(),
        Opt::new(Id::Verify, "v", "verify", "verify tags").mode(),
        Opt::group(Id::Annotate, "Tag creation options"),
        Opt::new(Id::Annotate, "a", "annotate", "annotated tag, needs a message"),
        Opt::new(Id::Message, "m", "message", "tag message").takes("message").no_negation(),
        Opt::new(Id::File, "F", "file", "read message from file").takes("file"),
        Opt::new(Id::Trailer, "", "trailer", "add custom trailer(s)").takes("trailer"),
        Opt::new(Id::Edit, "e", "edit", "force edit of tag message"),
        Opt::new(Id::Sign, "s", "sign", "annotated and GPG-signed tag"),
        Opt::new(Id::Cleanup, "", "cleanup", "how to strip spaces and #comments from message").takes("mode"),
        Opt::new(Id::LocalUser, "u", "local-user", "use another key to sign the tag").takes("key-id"),
        Opt::new(Id::Force, "f", "force", "replace the tag if exists"),
        Opt::new(Id::CreateReflog, "", "create-reflog", "create a reflog"),
        Opt::group(Id::Column, "Tag listing options"),
        Opt::new(Id::Column, "", "column", "show tag list in columns").may_take("options"),
        Opt::new(Id::Contains, "", "contains", "print only tags that contain the commit").may_take("commit").no_negation(),
        Opt::new(Id::NoContains, "", "no-contains", "print only tags that don't contain the commit").may_take("commit").no_negation(),
        Opt::new(Id::With, "", "with", "print only tags that contain the commit").may_take("commit").no_negation().hidden(),
        Opt::new(Id::Without, "", "without", "print only tags that don't contain the commit").may_take("commit").no_negation().hidden(),
        Opt::new(Id::Merged, "", "merged", "print only tags that are merged").may_take("commit").no_negation(),
        Opt::new(Id::NoMerged, "", "no-merged", "print only tags that are not merged").may_take("commit").no_negation(),
        Opt::new(Id::OmitEmpty, "", "omit-empty", "do not output a newline after empty formatted refs"),
        Opt::new(Id::Sort, "", "sort", "field name to sort on").takes("key"),
        Opt::new(Id::PointsAt, "", "points-at", "print only tags of the object").may_take("object"),
        Opt::new(Id::Format, "", "format", "format to use for the output").takes("format"),
        Opt::new(Id::Color, "", "color", "respect format colors").may_take("when"),
        Opt::new(Id::IgnoreCase, "i", "ignore-case", "sorting and filtering are case insensitive"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

struct Parsed {
    events: Vec<Event<Id>>,
    arguments: Vec<OsString>,
}

fn lastarg_default(id: Id) -> bool {
    matches!(
        id,
        Id::Contains | Id::NoContains | Id::With | Id::Without | Id::Merged | Id::NoMerged | Id::PointsAt
    )
}

fn parse(environment: &Environment, arguments: &[OsString]) -> Result<Parsed> {
    let mut steps = SYNTAX.steps(environment, arguments)?;
    let mut parsed = Parsed { events: Vec::new(), arguments: Vec::new() };
    while let Some(step) = steps.step()? {
        match step {
            Step::Argument(word) => parsed.arguments.push(word),
            Step::Option(mut event) => {
                if lastarg_default(event.id) && !event.negated && event.value.is_none() {
                    if steps.rest().is_empty() {
                        event.value = Some(OsString::from("HEAD"));
                    } else {
                        event.value = Some(steps.take(1)[0].clone());
                    }
                }
                parsed.events.push(event);
            }
        }
    }
    Ok(parsed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    List,
    Delete,
    Verify,
}

enum FilterEvent {
    PointsAt { value: Vec<u8>, negated: bool },
    Contains { value: Vec<u8>, no: bool },
    Merged { value: Vec<u8>, no: bool },
}

struct Settings {
    mode: Option<Mode>,
    lines: i64,
    annotate: bool,
    message: Vec<u8>,
    message_given: bool,
    msgfile: Option<Vec<u8>>,
    trailers: Vec<Vec<u8>>,
    edit: bool,
    sign: Option<bool>,
    cleanup: Option<Vec<u8>>,
    keyid: Option<Vec<u8>>,
    force: bool,
    create_reflog: bool,
    icase: bool,
    format: Option<Vec<u8>>,
    omit_empty: bool,
    sort_options: Vec<Vec<u8>>,
    color: ColorBool,
    column_events: Vec<(Option<Vec<u8>>, bool)>,
    filter_events: Vec<FilterEvent>,
}

fn color_event(event: &Event<Id>) -> Result<ColorBool> {
    if event.negated {
        return Ok(ColorBool::Never);
    }
    let Some(value) = &event.value else { return Ok(ColorBool::Always) };
    let text = value.as_bytes();
    if let Some(named) = ColorBool::from_name(text) {
        return Ok(named);
    }
    let flag = if text.eq_ignore_ascii_case(b"true") || text.eq_ignore_ascii_case(b"yes") || text.eq_ignore_ascii_case(b"on") {
        Some(true)
    } else if text.is_empty()
        || text.eq_ignore_ascii_case(b"false")
        || text.eq_ignore_ascii_case(b"no")
        || text.eq_ignore_ascii_case(b"off")
    {
        Some(false)
    } else {
        parse_integer(text).map(|number| number != 0)
    };
    match flag {
        Some(true) => Ok(ColorBool::Auto),
        Some(false) => Ok(ColorBool::Never),
        None => Err(SYNTAX.misuse(Some(b"option `color' expects \"always\", \"auto\", or \"never\""))),
    }
}

fn color_config(config: &Config) -> Result<ColorBool> {
    let mut value = ColorBool::Auto;
    for entry in config.entries().iter().filter(|entry| entry.key == b"color.ui") {
        value = ColorBool::from_entry(entry)?;
    }
    Ok(value)
}

fn config_bool(config: &Config, key: &str) -> Result<Option<bool>> {
    config.get(key).map(|entry| entry.flag()).transpose()
}

fn message_event(event: &Event<Id>, message: &mut Vec<u8>) {
    if event.negated {
        return;
    }
    if !message.is_empty() {
        message.extend_from_slice(b"\n\n");
    }
    if let Some(value) = &event.value {
        message.extend_from_slice(value.as_bytes());
    }
}

fn read_file(path: &[u8]) -> Result<Vec<u8>> {
    let path = Path::new(OsStr::from_bytes(path));
    std::fs::read(path).map_err(|error| {
        let mut text = b"could not open or read '".to_vec();
        text.extend_from_slice(path.as_os_str().as_bytes());
        text.extend_from_slice(b"': ");
        text.extend_from_slice(errno_text(&error).as_bytes());
        Error::Fatal(text)
    })
}

fn read_stdin() -> Result<Vec<u8>> {
    let mut data = Vec::new();
    io::stdin()
        .read_to_end(&mut data)
        .map_err(|error| Error::fatal(format!("cannot read '-': {}", errno_text(&error))))?;
    Ok(data)
}

fn write_stderr_line(parts: &[&[u8]]) {
    let mut out = Vec::new();
    for part in parts {
        out.extend_from_slice(part);
    }
    out.push(b'\n');
    let _ = io::stderr().lock().write_all(&out);
}

fn read_settings(events: &[Event<Id>], config: &Config) -> Result<Settings> {
    let mut sort_options = Vec::new();
    for entry in config.get_all("tag.sort") {
        sort_options.push(entry.string()?.to_vec());
    }
    if sort_options.is_empty() {
        sort_options.push(b"refname".to_vec());
    }
    let mut settings = Settings {
        mode: None,
        lines: -1,
        annotate: false,
        message: Vec::new(),
        message_given: false,
        msgfile: None,
        trailers: Vec::new(),
        edit: false,
        sign: None,
        cleanup: None,
        keyid: None,
        force: false,
        create_reflog: false,
        icase: false,
        format: None,
        omit_empty: false,
        sort_options,
        color: color_config(config)?,
        column_events: Vec::new(),
        filter_events: Vec::new(),
    };
    for event in events {
        let value = || event.value.as_ref().map(|value| value.as_bytes().to_vec()).unwrap_or_default();
        match event.id {
            Id::List => settings.mode = Some(Mode::List),
            Id::Delete => settings.mode = Some(Mode::Delete),
            Id::Verify => settings.mode = Some(Mode::Verify),
            Id::Lines => {
                if event.negated {
                    settings.lines = 0;
                } else if event.value.is_none() {
                    settings.lines = 1;
                } else {
                    settings.lines = i64::from(options::small_integer("option `n'", event.value.as_deref())?);
                }
            }
            Id::Annotate => settings.annotate = !event.negated,
            Id::Message => {
                message_event(event, &mut settings.message);
                settings.message_given = true;
            }
            Id::File => {
                settings.msgfile = if event.negated { None } else { Some(value()) };
            }
            Id::Trailer => {
                if event.negated {
                    settings.trailers.clear();
                } else {
                    settings.trailers.push(value());
                }
            }
            Id::Edit => settings.edit = !event.negated,
            Id::Sign => settings.sign = Some(!event.negated),
            Id::Cleanup => {
                settings.cleanup = if event.negated { None } else { Some(value()) };
            }
            Id::LocalUser => {
                settings.keyid = if event.negated { None } else { Some(value()) };
            }
            Id::Force => settings.force = !event.negated,
            Id::CreateReflog => settings.create_reflog = !event.negated,
            Id::Column => settings.column_events.push((
                if event.negated { None } else { event.value.as_ref().map(|v| v.as_bytes().to_vec()) },
                event.negated,
            )),
            Id::Contains | Id::With | Id::NoContains | Id::Without => {
                settings.filter_events.push(FilterEvent::Contains {
                    value: value(),
                    no: matches!(event.id, Id::NoContains | Id::Without),
                });
            }
            Id::Merged | Id::NoMerged => {
                settings.filter_events.push(FilterEvent::Merged {
                    value: value(),
                    no: event.id == Id::NoMerged,
                });
            }
            Id::PointsAt => {
                settings.filter_events.push(FilterEvent::PointsAt {
                    value: if event.negated { Vec::new() } else { value() },
                    negated: event.negated,
                });
            }
            Id::OmitEmpty => settings.omit_empty = !event.negated,
            Id::Sort => {
                if event.negated {
                    settings.sort_options.clear();
                } else {
                    settings.sort_options.push(value());
                }
            }
            Id::Format => {
                settings.format = if event.negated { None } else { Some(value()) };
            }
            Id::Color => settings.color = color_event(event)?,
            Id::IgnoreCase => settings.icase = !event.negated,
        }
    }
    Ok(settings)
}

fn apply_filter_events(workspace: &Workspace, filter: &mut Filter, events: &[FilterEvent]) -> Result<()> {
    for event in events {
        match event {
            FilterEvent::PointsAt { value, negated } => {
                if *negated {
                    filter.points_at.clear();
                    continue;
                }
                let name = if value.is_empty() { &b"HEAD"[..] } else { &value[..] };
                let Some(oid) = workspace.resolve_oid(name)? else {
                    let mut text = b"error: malformed object name '".to_vec();
                    text.extend_from_slice(name);
                    text.extend_from_slice(b"'\n");
                    return Err(Error::Usage { text, requested: false });
                };
                filter.points_at.push(oid);
            }
            FilterEvent::Contains { value, no } => {
                let name = if value.is_empty() { &b"HEAD"[..] } else { &value[..] };
                let Some(oid) = workspace.resolve_oid(name)? else {
                    let mut text = b"error: malformed object name ".to_vec();
                    text.extend_from_slice(name);
                    text.push(b'\n');
                    return Err(Error::Usage { text, requested: false });
                };
                let Some(commit) = workspace.peel_to_commit(oid, false)? else {
                    let mut text = b"error: no such commit ".to_vec();
                    text.extend_from_slice(name);
                    text.push(b'\n');
                    return Err(Error::Usage { text, requested: false });
                };
                if *no {
                    filter.no_commit.push(commit);
                } else {
                    filter.with_commit.push(commit);
                }
            }
            FilterEvent::Merged { value, no } => {
                let name = if value.is_empty() { &b"HEAD"[..] } else { &value[..] };
                let Some(oid) = workspace.resolve_oid(name)? else {
                    return Err(Error::Fatal(message([&"malformed object name " as _, &name as _])));
                };
                let Some(commit) = workspace.peel_to_commit(oid, false)? else {
                    let long: &[u8] = if *no { b"no-merged" } else { b"merged" };
                    return Err(Error::Usage {
                        text: message([&"error: option `" as _, &long as _, &"' must point to a commit\n" as _]),
                        requested: false,
                    });
                };
                if *no {
                    filter.unreachable_from.push(commit);
                } else {
                    filter.reachable_from.push(commit);
                }
            }
        }
    }
    Ok(())
}

struct SortKeySpec {
    reverse: bool,
    version: bool,
    atom: Vec<u8>,
}

fn custom_version_order(options: &[Vec<u8>]) -> Option<Vec<SortKeySpec>> {
    let active = options.iter().any(|option| {
        let arg = option.strip_prefix(b"-").unwrap_or(option);
        arg.starts_with(b"version:") || arg.starts_with(b"v:")
    });
    if !active {
        return None;
    }
    let mut keys = Vec::new();
    for option in options.iter().rev() {
        let mut arg: &[u8] = option;
        let reverse = arg.first() == Some(&b'-');
        if reverse {
            arg = &arg[1..];
        }
        let version = if let Some(rest) = arg.strip_prefix(b"version:").or_else(|| arg.strip_prefix(b"v:")) {
            arg = rest;
            true
        } else {
            false
        };
        if arg != b"refname" && arg != b"tag" {
            return None;
        }
        keys.push(SortKeySpec { reverse, version, atom: arg.to_vec() });
    }
    Some(keys)
}

fn collect_suffixes(config: &Config, key: &[u8]) -> Vec<Vec<u8>> {
    let mut values = Vec::new();
    for entry in config.entries().iter().filter(|entry| entry.key == key) {
        match &entry.value {
            Some(value) => values.push(value.clone()),
            None => write_stderr_line(&[b"error: missing value for '", key, b"'"]),
        }
    }
    values
}

fn load_version_sort(config: &Config) -> VersionSort {
    let new = collect_suffixes(config, b"versionsort.suffix");
    let old = collect_suffixes(config, b"versionsort.prereleasesuffix");
    if !new.is_empty() && !old.is_empty() {
        write_stderr_line(&[b"warning: ignoring versionsort.prereleasesuffix because versionsort.suffix is set"]);
    }
    let suffixes = if !new.is_empty() {
        new
    } else if !old.is_empty() {
        old
    } else {
        Vec::new()
    };
    VersionSort::new(suffixes)
}

fn compare_bytes(a: &[u8], b: &[u8], icase: bool) -> std::cmp::Ordering {
    let len = a.len().min(b.len());
    for at in 0..len {
        let (x, y) = if icase {
            (a[at].to_ascii_lowercase(), b[at].to_ascii_lowercase())
        } else {
            (a[at], b[at])
        };
        if x != y {
            return x.cmp(&y);
        }
    }
    a.len().cmp(&b.len())
}

fn compare_tag_names(
    keys: &[SortKeySpec],
    versions: &VersionSort,
    icase: bool,
    a: &[u8],
    b: &[u8],
) -> std::cmp::Ordering {
    for key in keys {
        let (av, bv) = if key.atom == b"tag" {
            (
                a.strip_prefix(b"refs/tags/").unwrap_or(a),
                b.strip_prefix(b"refs/tags/").unwrap_or(b),
            )
        } else {
            (a, b)
        };
        let mut order = if key.version {
            let diff = versions.compare(av, bv);
            diff.cmp(&0)
        } else {
            compare_bytes(av, bv, icase)
        };
        if key.reverse {
            order = order.reverse();
        }
        if order != std::cmp::Ordering::Equal {
            return order;
        }
    }
    compare_bytes(a, b, icase)
}

fn tag_name_matches(filter: &Filter, full: &[u8], icase: bool) -> bool {
    if filter.name_patterns.is_empty() || filter.name_patterns[0].is_empty() {
        return true;
    }
    let trimmed = full.strip_prefix(b"refs/tags/").unwrap_or(full);
    let flags = wildmatch::Flags { ignore_case: icase, pathname: false };
    filter.name_patterns.iter().any(|pattern| wildmatch::matches(pattern, trimmed, flags))
}

fn check_commit_cycles(workspace: &Workspace<'_>, filter: &Filter, icase: bool) -> Result<()> {
    if filter.with_commit.is_empty() && filter.no_commit.is_empty() {
        return Ok(());
    }
    use std::collections::HashMap;
    use xgit_core::oid::Oid;
    let mut state: HashMap<Oid, u8> = HashMap::new();
    let load = |oid: &Oid| -> Vec<Oid> {
        match workspace.odb().commit(oid) {
            Ok(Some(commit)) => commit.parents,
            _ => Vec::new(),
        }
    };
    for reference in workspace.refs().list(b"refs/tags/")? {
        if !tag_name_matches(filter, &reference.name, icase) {
            continue;
        }
        let Some(start) = workspace.peel_to_commit(reference.oid, true)? else { continue };
        match state.get(&start).copied() {
            Some(2) => continue,
            Some(1) => return Err(Error::fatal("commit ancestry contains a cycle")),
            _ => {}
        }
        state.insert(start, 1);
        let parents = load(&start);
        let mut stack: Vec<(Oid, Vec<Oid>, usize)> = vec![(start, parents, 0)];
        while let Some(top) = stack.last_mut() {
            if top.2 < top.1.len() {
                let parent = top.1[top.2];
                top.2 += 1;
                match state.get(&parent).copied() {
                    Some(1) => return Err(Error::fatal("commit ancestry contains a cycle")),
                    Some(2) => {}
                    _ => {
                        state.insert(parent, 1);
                        let next = load(&parent);
                        stack.push((parent, next, 0));
                    }
                }
            } else {
                if let Some((node, _, _)) = stack.pop() {
                    state.insert(node, 2);
                }
            }
        }
    }
    Ok(())
}

fn report_ahead_behind_non_commits(workspace: &Workspace<'_>, filter: &Filter, icase: bool) -> Result<()> {
    for reference in workspace.refs().list(b"refs/tags/")? {
        if !tag_name_matches(filter, &reference.name, icase) {
            continue;
        }
        if let Ok(Some((_, object))) = workspace.odb().peel_tags(&reference.oid)
            && object.kind != xgit_core::object::ObjectKind::Commit
        {
            write_stderr_line(&[
                b"error: object ",
                reference.oid.to_string().as_bytes(),
                b" is a ",
                object.kind.name().as_bytes(),
                b", not a commit",
            ]);
        }
    }
    Ok(())
}

fn list_tags(
    context: &mut Context<'_>,
    workspace: &Workspace<'_>,
    settings: &Settings,
    arguments: &[OsString],
    mut filter: Filter,
    mut colopts: Colopts,
    column_given: bool,
) -> Result<u8> {
    let lines = if settings.lines == -1 { 0 } else { settings.lines };
    let mut format = Format::default();
    format.use_color = settings.color;
    format.omit_empty = settings.omit_empty;
    format.format = settings.format.clone();
    if format.format.is_none() {
        if lines > 0 {
            let mut text = b"%(align:15)%(refname:lstrip=2)%(end) %(contents:lines=".to_vec();
            text.extend_from_slice(lines.to_string().as_bytes());
            text.push(b')');
            format.format = Some(text);
        } else {
            format.format = Some(b"%(refname:lstrip=2)".to_vec());
        }
    }
    if let Err(error) = format.verify(workspace) {
        return Err(match error {
            FormatVerifyError::Fatal(error) | FormatVerifyError::Usage(error) => error,
            FormatVerifyError::Malformed(_) => Error::fatal("unable to parse format string"),
        });
    }
    let mut sorting: Sorting = reffilter::sorting_options(&mut format, workspace, &settings.sort_options)?;
    reffilter::set_sort_icase(&mut sorting, settings.icase);
    filter.ignore_case = settings.icase;
    filter.match_as_path = false;
    filter.name_patterns = arguments.iter().map(|word| word.as_bytes().to_vec()).collect();
    check_commit_cycles(workspace, &filter, settings.icase)?;
    if format.format.as_ref().is_some_and(|text| text.windows(12).any(|window| window == b"ahead-behind")) {
        report_ahead_behind_non_commits(workspace, &filter, settings.icase)?;
    }
    let custom = custom_version_order(&settings.sort_options)
        .map(|keys| (keys, load_version_sort(&workspace.repository.config)));

    colopts.finalize(workspace.environment, None)?;
    if settings.lines != -1 {
        if column_given && colopts.active() {
            return Err(Error::fatal("options '--column' and '-n' cannot be used together"));
        }
        colopts.set_raw(0);
    }

    let mut buffer = Vec::new();
    let result = if let Some((keys, versions)) = &custom {
        let mut discovery = Format::default();
        discovery.format = Some(b"%(refname)".to_vec());
        if let Err(error) = discovery.verify(workspace) {
            return Err(match error {
                FormatVerifyError::Fatal(error) | FormatVerifyError::Usage(error) => error,
                FormatVerifyError::Malformed(_) => Error::fatal("unable to parse format string"),
            });
        }
        let mut names_buffer = Vec::new();
        reffilter::filter_and_format_refs(
            workspace,
            &filter,
            FILTER_REFS_TAGS,
            None,
            &mut discovery,
            &mut names_buffer,
        )?;
        let mut names: Vec<Vec<u8>> = names_buffer
            .split(|&byte| byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(<[u8]>::to_vec)
            .collect();
        names.sort_by(|a, b| compare_tag_names(keys, versions, settings.icase, a, b));
        let mut ordered = Vec::new();
        for name in names {
            let short = name.strip_prefix(b"refs/tags/").unwrap_or(&name);
            let mut one = filter.clone();
            one.name_patterns = vec![short.to_vec()];
            let mut piece = Vec::new();
            reffilter::filter_and_format_refs(
                workspace,
                &one,
                FILTER_REFS_TAGS,
                None,
                &mut format,
                &mut piece,
            )?;
            ordered.extend_from_slice(&piece);
        }
        buffer = ordered;
        Ok(())
    } else {
        reffilter::filter_and_format_refs(
            workspace,
            &filter,
            FILTER_REFS_TAGS,
            Some(&sorting),
            &mut format,
            &mut buffer,
        )
    };
    workspace.write_messages(&mut io::stderr().lock())?;
    result?;
    if colopts.active() {
        let mut items = Vec::new();
        let mut rest = &buffer[..];
        while !rest.is_empty() {
            match rest.iter().position(|&byte| byte == b'\n') {
                Some(at) => {
                    items.push(rest[..at].to_vec());
                    rest = &rest[at + 1..];
                }
                None => {
                    items.push(rest.to_vec());
                    break;
                }
            }
        }
        let column_options = ColumnOptions { width: 0, padding: 2, indent: b"", nl: b"\n" };
        let rendered = column::print_columns(workspace.environment, &items, colopts, &column_options)?;
        context.write(&rendered)?;
    } else {
        context.write(&buffer)?;
    }
    Ok(0)
}

fn delete_tags(
    context: &mut Context<'_>,
    workspace: &Workspace<'_>,
    repository: &Repository,
    environment: &Environment,
    arguments: &[OsString],
) -> Result<u8> {
    let mut found: Vec<(Vec<u8>, Oid)> = Vec::new();
    let mut had_error = false;
    for word in arguments {
        let name = word.as_bytes();
        let full = tag::ref_name(name);
        let oid = match workspace.refs().resolve(&full)? {
            Resolution::Found { oid, .. } if !oid.is_null() => Some(oid),
            _ => None,
        };
        if let Some(oid) = oid {
            found.push((full, oid));
        } else {
            write_stderr_line(&[b"error: tag '", name, b"' not found."]);
            had_error = true;
        }
    }
    if !found.is_empty() {
        let updates: Vec<RefUpdate> = found
            .iter()
            .map(|(full, _)| RefUpdate {
                name: full.clone(),
                new: Some(NewValue::Deleted),
                old: None,
                symbolic: SymbolicPolicy::Replace,
                log: LogPolicy::Configured,
                message: Vec::new(),
            })
            .collect();
        let update_context = UpdateContext { repository, environment, odb: workspace.odb() };
        if let Err(error) = workspace.refs().update(updates, &update_context) {
            if let Error::Fatal(text) | Error::Failed { message: text, .. } = error {
                write_stderr_line(&[b"error: ", &text]);
            }
            had_error = true;
        }
    }
    let names = workspace.names();
    for (full, oid) in &found {
        let gone = !matches!(workspace.refs().resolve(full)?, Resolution::Found { .. });
        if gone {
            let short = full.strip_prefix(b"refs/tags/").unwrap_or(full);
            let abbrev = names.abbreviate(oid, None)?;
            let mut line = b"Deleted tag '".to_vec();
            line.extend_from_slice(short);
            line.extend_from_slice(b"' (was ");
            line.extend_from_slice(&abbrev);
            line.extend_from_slice(b")\n");
            context.write(&line)?;
        }
    }
    Ok(if had_error { 1 } else { 0 })
}

fn verify_tags(
    context: &mut Context<'_>,
    workspace: &Workspace<'_>,
    settings: &Settings,
    arguments: &[OsString],
) -> Result<u8> {
    let mut ref_format = Format::default();
    let format_given = settings.format.is_some();
    if let Some(format) = &settings.format {
        ref_format.format = Some(format.clone());
        if let Err(error) = ref_format.verify(workspace) {
            return Err(match error {
                FormatVerifyError::Fatal(error) | FormatVerifyError::Usage(error) => error,
                FormatVerifyError::Malformed(text) => {
                    SYNTAX.misuse(Some(&message([&"malformed format string " as _, &text as _])))
                }
            });
        }
    }
    let flags = if format_given { GPG_VERIFY_OMIT_STATUS } else { GPG_VERIFY_VERBOSE };
    let notices = xgit_core::odb::Notices::default();
    let mut had_error = false;
    for word in arguments {
        let name = word.as_bytes();
        let full = tag::ref_name(name);
        let oid = match workspace.refs().resolve(&full)? {
            Resolution::Found { oid, .. } if !oid.is_null() => oid,
            _ => {
                write_stderr_line(&[b"error: tag '", name, b"' not found."]);
                had_error = true;
                continue;
            }
        };
        let kind = match workspace.odb().info(&oid) {
            Ok(Some(info)) => info.kind,
            Ok(None) => {
                write_stderr_line(&[b"error: ", name, b": cannot verify a non-tag object of type bad."]);
                had_error = true;
                continue;
            }
            Err(xgit_core::odb::ReadError::Failed(error)) => return Err(error),
            Err(xgit_core::odb::ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
        };
        if kind != xgit_core::object::ObjectKind::Tag {
            write_stderr_line(&[
                b"error: ",
                name,
                b": cannot verify a non-tag object of type ",
                kind.name().as_bytes(),
                b".",
            ]);
            had_error = true;
            continue;
        }
        let data = match workspace.odb().read(&oid) {
            Ok(Some(object)) => object.data,
            Ok(None) => {
                write_stderr_line(&[b"error: ", name, b": unable to read file."]);
                had_error = true;
                continue;
            }
            Err(xgit_core::odb::ReadError::Failed(error)) => return Err(error),
            Err(xgit_core::odb::ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
        };
        let outcome = gpg::run_gpg_verify(
            &data,
            flags,
            &workspace.repository.config,
            workspace.environment,
            &notices,
        )?;
        let _ = notices.write_to(&mut io::stderr().lock());
        context.write(&outcome.stdout)?;
        if !outcome.stderr.is_empty() {
            let _ = io::stderr().lock().write_all(&outcome.stderr);
        }
        if outcome.missing {
            write_stderr_line(&[b"error: no signature found"]);
        }
        if !outcome.verified {
            had_error = true;
            continue;
        }
        if format_given {
            let mut line = Vec::new();
            reffilter::pretty_print_ref(workspace, name, oid, None, &ref_format, &mut line)?;
            context.write(&line)?;
        }
    }
    Ok(if had_error { 1 } else { 0 })
}

fn create_tags(
    context: &mut Context<'_>,
    workspace: &Workspace<'_>,
    settings: &Settings,
    arguments: &[OsString],
    sign: bool,
    create_tag_object: bool,
    cleanup: CleanupMode,
) -> Result<u8> {
    let repository = workspace.repository;
    let environment = workspace.environment;
    let mut message_buf = settings.message.clone();
    if settings.message_given || settings.msgfile.is_some() {
        if settings.message_given && settings.msgfile.is_some() {
            return Err(Error::fatal("options '-F' and '-m' cannot be used together"));
        }
        if let Some(file) = &settings.msgfile {
            if file == b"-" {
                message_buf = read_stdin()?;
            } else {
                message_buf = read_file(file)?;
            }
        }
    }
    let tag = arguments[0].as_bytes();
    let object_ref: &[u8] = if arguments.len() == 2 { arguments[1].as_bytes() } else { b"HEAD" };
    if arguments.len() > 2 {
        return Err(Error::fatal("too many arguments"));
    }
    let names = workspace.names();
    let object = match names.resolve(object_ref, &NameOptions::default()) {
        Ok(Answer::Found(named)) => named.oid,
        Err(error @ Error::Unsupported(_)) => return Err(error),
        Err(_) => {
            let _ = workspace.write_messages(&mut io::stderr().lock());
            return Err(Error::fatal(message([
                &"Failed to resolve '" as _,
                &object_ref as _,
                &"' as a valid ref." as _,
            ])));
        }
        Ok(_) => {
            let _ = workspace.write_messages(&mut io::stderr().lock());
            return Err(Error::fatal(message([
                &"Failed to resolve '" as _,
                &object_ref as _,
                &"' as a valid ref." as _,
            ])));
        }
    };
    if !tag::check_tag_ref(tag) {
        return Err(Error::fatal(message([&"'" as _, &tag as _, &"' is not a valid tag name." as _])));
    }
    let full = tag::ref_name(tag);
    let previous = match workspace.refs().resolve(&full)? {
        Resolution::Found { oid, .. } if !oid.is_null() => Some(oid),
        _ => None,
    };
    if previous.is_some() && !settings.force {
        return Err(Error::fatal(message([&"tag '" as _, &tag as _, &"' already exists" as _])));
    }
    let reflog_message =
        tag::create_reflog_message(environment, repository, workspace.odb(), &names, &object)?;
    let mut path_used: Option<std::path::PathBuf> = None;
    let new_oid = if create_tag_object {
        let path = repository.git_dir.join("TAG_EDITMSG");
        let created = tag::create_tag(CreateRequest {
            repository,
            environment,
            odb: workspace.odb(),
            object,
            object_ref,
            tag,
            message: message_buf,
            options: CreateOptions {
                message_given: settings.message_given || settings.msgfile.is_some(),
                use_editor: settings.edit,
                cleanup,
                sign,
            },
            previous,
            trailers: &settings.trailers,
            edit_path: &path,
            keyid: settings.keyid.as_deref(),
        })?;
        path_used = Some(path);
        created
    } else {
        object
    };
    let update = RefUpdate {
        name: full,
        new: Some(NewValue::Oid(new_oid)),
        old: Some(match previous {
            Some(oid) => OldValue::Oid(oid),
            None => OldValue::Missing,
        }),
        symbolic: SymbolicPolicy::Follow,
        log: if settings.create_reflog { LogPolicy::Always } else { LogPolicy::Configured },
        message: reflog_message,
    };
    let update_context = UpdateContext { repository, environment, odb: workspace.odb() };
    if let Err(error) = workspace.refs().update(vec![update], &update_context) {
        if let Some(path) = &path_used {
            write_stderr_line(&[b"The tag message has been left in ", path.as_os_str().as_bytes()]);
        }
        return Err(error);
    }
    if let Some(path) = &path_used {
        let _ = std::fs::remove_file(path);
    }
    if settings.force
        && let Some(previous) = previous
        && previous != new_oid
    {
        let abbrev = names.abbreviate(&previous, None)?;
        let mut line = b"Updated tag '".to_vec();
        line.extend_from_slice(tag);
        line.extend_from_slice(b"' (was ");
        line.extend_from_slice(&abbrev);
        line.extend_from_slice(b")\n");
        context.write(&line)?;
    }
    workspace.write_messages(&mut io::stderr().lock())?;
    Ok(0)
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = parse(&context.environment, arguments)?;
    let repository = context.repository()?;
    let directory = context.directory()?.to_owned();
    let environment = context.environment.clone();
    let workspace = Workspace::open(&repository, &environment, &directory)?;
    let config = &repository.config;
    let config_sign_tag = config_bool(config, "tag.gpgsign")?.unwrap_or(false);
    let force_sign_annotate = config_bool(config, "tag.forcesignannotated")?.unwrap_or(false);
    let settings = read_settings(&parsed.events, config)?;
    let mut filter = Filter::new();
    apply_filter_events(&workspace, &mut filter, &settings.filter_events)?;
    let has_list_like = settings.lines != -1
        || !filter.with_commit.is_empty()
        || !filter.no_commit.is_empty()
        || !filter.reachable_from.is_empty()
        || !filter.unreachable_from.is_empty()
        || !filter.points_at.is_empty();
    let mut mode = settings.mode;
    if mode.is_none() && (parsed.arguments.is_empty() || has_list_like) {
        mode = Some(Mode::List);
    }
    let mut sign = settings.sign;
    if sign.is_none() {
        sign = Some(match mode {
            Some(_) => false,
            None => config_sign_tag,
        });
    }
    if settings.keyid.is_some() {
        sign = Some(true);
    }
    let sign = sign.unwrap_or(false);
    let create_tag_object = sign
        || settings.annotate
        || settings.message_given
        || settings.msgfile.is_some()
        || settings.edit
        || !settings.trailers.is_empty();
    if (create_tag_object || settings.force) && mode.is_some() {
        return Err(SYNTAX.misuse(None));
    }
    if mode != Some(Mode::List) {
        let only_in_list = if settings.lines != -1 {
            Some("-n")
        } else if !filter.with_commit.is_empty() {
            Some("--contains")
        } else if !filter.no_commit.is_empty() {
            Some("--no-contains")
        } else if !filter.points_at.is_empty() {
            Some("--points-at")
        } else if !filter.reachable_from.is_empty() {
            Some("--merged")
        } else if !filter.unreachable_from.is_empty() {
            Some("--no-merged")
        } else {
            None
        };
        if let Some(option) = only_in_list {
            return Err(Error::fatal(message([
                &"the '" as _,
                &option.as_bytes() as _,
                &"' option is only allowed in list mode" as _,
            ])));
        }
    }
    match mode {
        Some(Mode::List) => {
            let mut colopts = Colopts::from_config(config, Some(b"tag"))?;
            for (value, negated) in &settings.column_events {
                colopts.parseopt(value.as_deref(), *negated)?;
            }
            let column_given = settings.column_events.iter().any(|(_, negated)| !*negated);
            list_tags(context, &workspace, &settings, &parsed.arguments, filter, colopts, column_given)
        }
        Some(Mode::Delete) => delete_tags(context, &workspace, &repository, &environment, &parsed.arguments),
        Some(Mode::Verify) => verify_tags(context, &workspace, &settings, &parsed.arguments),
        None => {
            let cleanup = match settings.cleanup.as_deref() {
                None | Some(b"strip") => CleanupMode::All,
                Some(b"verbatim") => CleanupMode::None,
                Some(b"whitespace") => CleanupMode::Space,
                Some(other) => return Err(Error::fatal(message([&"Invalid cleanup mode " as _, &other as _]))),
            };
            let mut sign = sign;
            if force_sign_annotate && !settings.annotate && create_tag_object {
                sign = true;
            }
            create_tags(
                context,
                &workspace,
                &settings,
                &parsed.arguments,
                sign,
                create_tag_object,
                cleanup,
            )
        }
    }
}
