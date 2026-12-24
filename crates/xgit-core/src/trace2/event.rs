//! One JSON object per line for programs, `GIT_TRACE2_EVENT`. Ported from upstream
//! `trace2/tr2_tgt_event.c`.

use std::borrow::Cow;
use std::os::unix::ffi::OsStrExt as _;

use super::json::{Object, Value};
use super::session_id::utc_timestamp;
use super::{Event, Origin, Region, RepositoryId, pid_number, scope_name, seconds, thread};
use crate::VERSION;

/// The version of the format, which readers check.
const FORMAT_VERSION: &str = "4";

/// `nesting` is the depth beyond which regions and their data are left out.
pub(super) fn line(brief: bool, nesting: usize, origin: &Origin<'_>, event: &Event<'_>) -> Option<Vec<u8>> {
    let in_region = matches!(event, Event::RegionEnter { .. } | Event::RegionLeave { .. } | Event::Data { .. });
    if in_region && origin.nesting > nesting {
        return None;
    }
    let (name, repository) = name(event);
    let mut object = prepare(brief, origin, name, repository);
    describe(origin, event, &mut object);
    Some(object.finish().as_bytes().to_vec())
}

/// The last thing written to a directory that holds too many files.
pub(super) fn too_many_files(brief: bool, origin: &Origin<'_>) -> Vec<u8> {
    prepare(brief, origin, "too_many_files", None).finish().as_bytes().to_vec()
}

fn prepare(brief: bool, origin: &Origin<'_>, name: &str, repository: Option<RepositoryId>) -> Object {
    let mut object = Object::new();
    object.member("event", Value::string(name));
    object.member("sid", Value::string(&origin.session.text));
    object.member("thread", Value::string(origin.thread));
    if !brief || matches!(name, "version" | "atexit") {
        object.member("time", Value::string(utc_timestamp()));
    }
    if !brief {
        object.member("file", Value::string(origin.site.file()));
        object.member("line", Value::integer(origin.site.line()));
    }
    if let Some(repository) = repository {
        object.member("repo", Value::integer(repository.0));
    }
    object
}

fn name(event: &Event<'_>) -> (&'static str, Option<RepositoryId>) {
    let name = match event {
        Event::Version => "version",
        Event::Start { .. } => "start",
        Event::Exit { .. } => "exit",
        Event::AtExit { .. } => "atexit",
        Event::Signal { .. } => "signal",
        Event::Error { .. } => "error",
        Event::CommandPath(_) => "cmd_path",
        Event::CommandAncestry(_) => "cmd_ancestry",
        Event::CommandName { .. } => "cmd_name",
        Event::CommandMode(_) => "cmd_mode",
        Event::Alias { .. } => "alias",
        Event::ChildStart { .. } => "child_start",
        Event::ChildExit { .. } => "child_exit",
        Event::ChildReady { .. } => "child_ready",
        Event::Exec { .. } => "exec",
        Event::ExecResult { .. } => "exec_result",
        Event::ThreadStart { .. } => "thread_start",
        Event::ThreadExit { .. } => "thread_exit",
        Event::Parameter { .. } => "def_param",
        Event::Repository { id, .. } => return ("def_repo", Some(*id)),
        Event::RegionEnter { region, .. } => return ("region_enter", region.repository),
        Event::RegionLeave { region, .. } => return ("region_leave", region.repository),
        Event::Data { data, .. } => {
            let name = if matches!(data.value, super::Value::Json(_)) { "data_json" } else { "data" };
            return (name, data.repository);
        }
        Event::Printf { .. } => "printf",
        Event::Timer { last, .. } => if *last { "timer" } else { "th_timer" },
        Event::Counter { last, .. } => if *last { "counter" } else { "th_counter" },
    };
    (name, None)
}

fn time(microseconds: u64) -> Value {
    Value::decimal(seconds(microseconds), 6)
}

fn words(words: &[Cow<'_, [u8]>]) -> Value {
    Value::array(words.iter().map(Value::string))
}

fn describe(origin: &Origin<'_>, event: &Event<'_>, object: &mut Object) {
    match event {
        Event::Version => {
            object.member("evt", Value::string(FORMAT_VERSION));
            object.member("exe", Value::string(VERSION));
        }
        Event::Start { elapsed, arguments } => {
            object.member("t_abs", time(*elapsed));
            object.member("argv", words(arguments));
        }
        Event::Exit { elapsed, code } | Event::AtExit { elapsed, code } => {
            object.member("t_abs", time(*elapsed));
            object.member("code", Value::integer(*code));
        }
        Event::Signal { elapsed, number } => {
            object.member("t_abs", time(*elapsed));
            object.member("signo", Value::integer(*number));
        }
        Event::Error { message, format } => {
            object.member("msg", Value::string(message));
            if let Some(format) = format {
                object.member("fmt", Value::string(format));
            }
        }
        Event::CommandPath(path) => object.member("path", Value::string(path)),
        Event::CommandAncestry(names) => object.member("ancestry", words(names)),
        Event::CommandName { name, hierarchy } => {
            object.member("name", Value::string(name));
            object.member("hierarchy", Value::string(hierarchy));
        }
        Event::CommandMode(mode) => object.member("name", Value::string(mode)),
        Event::Alias { name, arguments } => {
            object.member("alias", Value::string(name));
            object.member("argv", words(arguments));
        }
        Event::ChildStart { id, command, arguments, .. } => {
            object.member("child_id", Value::integer(*id));
            if let Some(hook) = command.hook {
                object.member("child_class", Value::string("hook"));
                object.member("hook_name", Value::string(hook));
            } else {
                object.member("child_class", Value::string(command.class.unwrap_or("?")));
            }
            if let Some(directory) = command.directory {
                object.member("cd", Value::string(directory.as_os_str().as_bytes()));
            }
            object.member("use_shell", Value::boolean(command.shell));
            let git = command.git.then(|| Value::string("git"));
            object.member("argv", Value::array(git.into_iter().chain(arguments.iter().map(Value::string))));
        }
        Event::ChildExit { id, pid, code, running, .. } => {
            object.member("child_id", Value::integer(*id));
            object.member("pid", Value::integer(pid_number(*pid)));
            object.member("code", Value::integer(*code));
            object.member("t_rel", time(*running));
        }
        Event::ChildReady { id, pid, state, running, .. } => {
            object.member("child_id", Value::integer(*id));
            object.member("pid", Value::integer(pid_number(*pid)));
            object.member("ready", Value::string(state));
            object.member("t_rel", time(*running));
        }
        Event::Exec { id, program, arguments, .. } => {
            object.member("exec_id", Value::integer(*id));
            if let Some(program) = program {
                object.member("exe", Value::string(program));
            }
            object.member("argv", words(arguments));
        }
        Event::ExecResult { id, code, .. } => {
            object.member("exec_id", Value::integer(*id));
            object.member("code", Value::integer(*code));
        }
        Event::ThreadStart { .. } => {}
        Event::ThreadExit { running, .. } => object.member("t_rel", time(*running)),
        Event::Parameter { scope, name, value } => {
            object.member("scope", Value::string(scope_name(*scope)));
            object.member("param", Value::string(name));
            if let Some(value) = value {
                object.member("value", Value::string(value));
            }
        }
        Event::Repository { root, .. } => object.member("worktree", Value::string(root.as_os_str().as_bytes())),
        Event::RegionEnter { region, .. } => describe_region(origin, region, object),
        Event::RegionLeave { inside, region, .. } => {
            object.member("t_rel", time(*inside));
            describe_region(origin, region, object);
        }
        Event::Data { elapsed, inside, data } => {
            object.member("t_abs", time(*elapsed));
            object.member("t_rel", time(*inside));
            object.member("nesting", Value::unsigned(origin.nesting as u64));
            object.member("category", Value::string(data.category));
            object.member("key", Value::string(data.key));
            object.member("value", match data.value {
                super::Value::Text(text) => Value::string(text),
                super::Value::Json(json) => json.clone(),
            });
        }
        Event::Printf { elapsed, message } => {
            object.member("t_abs", time(*elapsed));
            object.member("msg", Value::string(message));
        }
        Event::Timer { timer, times, .. } => {
            let thread::Times { intervals, total, shortest, longest } = times;
            object.member("category", Value::string(timer.category()));
            object.member("name", Value::string(timer.name()));
            object.member("intervals", Value::unsigned(*intervals));
            object.member("t_total", Value::decimal(total.as_secs_f64(), 6));
            object.member("t_min", Value::decimal(shortest.as_secs_f64(), 6));
            object.member("t_max", Value::decimal(longest.as_secs_f64(), 6));
        }
        Event::Counter { counter, value, .. } => {
            object.member("category", Value::string(counter.category()));
            object.member("name", Value::string(counter.name()));
            object.member("count", Value::unsigned(*value));
        }
    }
}

fn describe_region(origin: &Origin<'_>, region: &Region<'_>, object: &mut Object) {
    object.member("nesting", Value::unsigned(origin.nesting as u64));
    if let Some(category) = region.category {
        object.member("category", Value::string(category));
    }
    if let Some(label) = region.label {
        object.member("label", Value::string(label));
    }
    if let Some(message) = region.message {
        object.member("msg", Value::string(message));
    }
}
