//! The table for studying where time goes, `GIT_TRACE2_PERF`. Ported from upstream
//! `trace2/tr2_tgt_perf.c`.

use std::borrow::Cow;
use std::os::unix::ffi::OsStrExt as _;

use super::session_id::local_timestamp;
use super::thread::MAX_NAME;
use super::{
    Event, Origin, Region, RepositoryId, Value, append, append_words, exec_error, pid_number,
    scope_name, seconds,
};
use crate::{VERSION, quote};

const SOURCE_WIDTH: usize = 28;
const EVENT_WIDTH: usize = 12;
const REPOSITORY_WIDTH: usize = 3;
const CATEGORY_WIDTH: usize = 12;

/// The columns before the text.
#[derive(Default)]
struct Columns<'a> {
    event: &'static str,
    repository: Option<RepositoryId>,
    absolute: Option<u64>,
    relative: Option<u64>,
    category: Option<Cow<'a, str>>,
}

impl Columns<'_> {
    fn new(event: &'static str) -> Self {
        Self { event, ..Self::default() }
    }

    fn at(event: &'static str, elapsed: u64) -> Self {
        Self { event, absolute: Some(elapsed), ..Self::default() }
    }

    fn lasting(event: &'static str, elapsed: u64, relative: u64) -> Self {
        Self { event, absolute: Some(elapsed), relative: Some(relative), ..Self::default() }
    }
}

pub(super) fn line(brief: bool, origin: &Origin<'_>, event: &Event<'_>) -> Vec<u8> {
    let mut text = Vec::new();
    let columns = describe(event, &mut text);
    let mut out = Vec::new();
    if !brief {
        append(&mut out, format_args!("{} ", local_timestamp()));
        let source = format!("{}:{}", origin.site.file(), origin.site.line());
        if source.len() <= SOURCE_WIDTH {
            append(&mut out, format_args!("{source:SOURCE_WIDTH$}"));
        } else {
            out.extend_from_slice(b"...");
            out.extend_from_slice(&source.as_bytes()[source.len() - (SOURCE_WIDTH - 3)..]);
        }
        out.extend_from_slice(b" | ");
    }
    append(&mut out, format_args!("d{} | ", origin.session.depth));
    out.extend_from_slice(origin.thread);
    out.resize(out.len() + MAX_NAME.saturating_sub(origin.thread.len()), b' ');
    append(&mut out, format_args!(" | {:EVENT_WIDTH$} | ", columns.event));
    let repository = columns.repository.map_or_else(String::new, |id| format!("r{} ", id.0));
    append(&mut out, format_args!("{repository:REPOSITORY_WIDTH$} | "));
    for time in [columns.absolute, columns.relative] {
        match time {
            Some(time) => append(&mut out, format_args!("{:9.6} | ", seconds(time))),
            None => append(&mut out, format_args!("{:9} | ", "")),
        }
    }
    let category = columns.category.unwrap_or_default();
    append(&mut out, format_args!("{category:CATEGORY_WIDTH$.CATEGORY_WIDTH$} | "));
    out.resize(out.len() + origin.nesting.saturating_sub(1) * 2, b'.');
    out.extend_from_slice(&text);
    out
}

fn describe<'a>(event: &Event<'a>, out: &mut Vec<u8>) -> Columns<'a> {
    match event {
        Event::Version => {
            out.extend_from_slice(VERSION.as_bytes());
            Columns::new("version")
        }
        Event::Start { elapsed, arguments } => {
            append_words(arguments, out);
            Columns::at("start", *elapsed)
        }
        Event::Exit { elapsed, code } => {
            append(out, format_args!("code:{code}"));
            Columns::at("exit", *elapsed)
        }
        Event::AtExit { elapsed, code } => {
            append(out, format_args!("code:{code}"));
            Columns::at("atexit", *elapsed)
        }
        Event::Signal { elapsed, number } => {
            append(out, format_args!("signo:{number}"));
            Columns::at("signal", *elapsed)
        }
        Event::Error { message, .. } => {
            out.extend_from_slice(message);
            Columns::new("error")
        }
        Event::CommandPath(path) => {
            out.extend_from_slice(path);
            Columns::new("cmd_path")
        }
        Event::CommandAncestry(names) => {
            out.extend_from_slice(b"ancestry:[");
            append_words(names, out);
            out.push(b']');
            Columns::new("cmd_ancestry")
        }
        Event::CommandName { name, hierarchy } => {
            out.extend_from_slice(&[*name, b" (", hierarchy, b")"].concat());
            Columns::new("cmd_name")
        }
        Event::CommandMode(mode) => {
            out.extend_from_slice(mode);
            Columns::new("cmd_mode")
        }
        Event::Alias { name, arguments } => {
            out.extend_from_slice(&[b"alias:", *name, b" argv:["].concat());
            append_words(arguments, out);
            out.push(b']');
            Columns::new("alias")
        }
        Event::ChildStart { elapsed, id, command, arguments } => {
            append(out, format_args!("[ch{id}] class:"));
            match command.hook {
                Some(hook) => append(out, format_args!("hook hook:{hook}")),
                None => append(out, format_args!("{}", command.class.unwrap_or("?"))),
            }
            if let Some(directory) = command.directory {
                out.extend_from_slice(b" cd:");
                quote::shell_if_needed(directory.as_os_str().as_bytes(), out);
            }
            out.extend_from_slice(b" argv:[");
            if command.git {
                out.extend_from_slice(if arguments.is_empty() { b"git" } else { b"git " });
            }
            append_words(arguments, out);
            out.push(b']');
            Columns::at("child_start", *elapsed)
        }
        Event::ChildExit { elapsed, id, pid, code, running } => {
            append(out, format_args!("[ch{id}] pid:{} code:{code}", pid_number(*pid)));
            Columns::lasting("child_exit", *elapsed, *running)
        }
        Event::ChildReady { elapsed, id, pid, state, running } => {
            append(out, format_args!("[ch{id}] pid:{} ready:{state}", pid_number(*pid)));
            Columns::lasting("child_ready", *elapsed, *running)
        }
        Event::Exec { elapsed, id, program, arguments } => {
            append(out, format_args!("id:{id} argv:["));
            if let Some(program) = program {
                out.extend_from_slice(program);
                if !arguments.is_empty() {
                    out.push(b' ');
                }
            }
            append_words(arguments, out);
            out.push(b']');
            Columns::at("exec", *elapsed)
        }
        Event::ExecResult { elapsed, id, code } => {
            append(out, format_args!("id:{id} code:{code}"));
            if let Some(error) = exec_error(*code) {
                append(out, format_args!(" err:{error}"));
            }
            Columns::at("exec_result", *elapsed)
        }
        Event::ThreadStart { elapsed } => Columns::at("thread_start", *elapsed),
        Event::ThreadExit { elapsed, running } => Columns::lasting("thread_exit", *elapsed, *running),
        Event::Parameter { scope, name, value } => {
            out.extend_from_slice(name);
            if let Some(value) = value {
                out.push(b':');
                out.extend_from_slice(value);
            }
            let scope = format!("scope:{}", scope_name(*scope));
            Columns { category: Some(scope.into()), ..Columns::new("def_param") }
        }
        Event::Repository { id, root } => {
            out.extend_from_slice(b"worktree:");
            quote::shell_if_needed(root.as_os_str().as_bytes(), out);
            Columns { repository: Some(*id), ..Columns::new("def_repo") }
        }
        Event::RegionEnter { elapsed, region } => {
            describe_region(region, out);
            let columns = Columns::at("region_enter", *elapsed);
            Columns { repository: region.repository, category: region.category.map(Cow::from), ..columns }
        }
        Event::RegionLeave { elapsed, inside, region } => {
            describe_region(region, out);
            let columns = Columns::lasting("region_leave", *elapsed, *inside);
            Columns { repository: region.repository, category: region.category.map(Cow::from), ..columns }
        }
        Event::Data { elapsed, inside, data } => {
            append(out, format_args!("{}:", data.key));
            let event = match data.value {
                Value::Text(text) => {
                    out.extend_from_slice(text);
                    "data"
                }
                Value::Json(json) => {
                    out.extend_from_slice(json.as_bytes());
                    "data_json"
                }
            };
            let columns = Columns::lasting(event, *elapsed, *inside);
            Columns { repository: data.repository, category: Some(data.category.into()), ..columns }
        }
        Event::Printf { elapsed, message } => {
            out.extend_from_slice(message);
            Columns::at("printf", *elapsed)
        }
        Event::Timer { timer, times, last } => {
            append(
                out,
                format_args!(
                    "name:{} intervals:{} total:{:8.6} min:{:8.6} max:{:8.6}",
                    timer.name(),
                    times.intervals,
                    times.total.as_secs_f64(),
                    times.shortest.as_secs_f64(),
                    times.longest.as_secs_f64(),
                ),
            );
            let event = if *last { "timer" } else { "th_timer" };
            Columns { category: Some(timer.category().into()), ..Columns::new(event) }
        }
        Event::Counter { counter, value, last } => {
            append(out, format_args!("name:{} value:{value}", counter.name()));
            let event = if *last { "counter" } else { "th_counter" };
            Columns { category: Some(counter.category().into()), ..Columns::new(event) }
        }
    }
}

fn describe_region(region: &Region<'_>, out: &mut Vec<u8>) {
    if let Some(label) = region.label {
        append(out, format_args!("label:{label}"));
    }
    if let Some(message) = region.message {
        out.push(b' ');
        out.extend_from_slice(message);
    }
}
