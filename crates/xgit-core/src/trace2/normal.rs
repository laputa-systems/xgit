//! The format for people, `GIT_TRACE2`. Ported from upstream `trace2/tr2_tgt_normal.c`.

use std::os::unix::ffi::OsStrExt as _;

use super::session_id::local_timestamp;
use super::{Event, Origin, append, append_words, exec_error, pid_number, scope_name, seconds};
use crate::{VERSION, quote};

/// Where the text begins after the time and the source line.
const TEXT_COLUMN: usize = 50;

pub(super) fn line(brief: bool, origin: &Origin<'_>, event: &Event<'_>) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    if !brief {
        append(&mut out, format_args!("{} {}:{} ", local_timestamp(), origin.site.file(), origin.site.line()));
        out.resize(out.len().max(TEXT_COLUMN), b' ');
    }
    text(event, &mut out)?;
    Some(out)
}

fn text(event: &Event<'_>, out: &mut Vec<u8>) -> Option<()> {
    match event {
        Event::Version => append(out, format_args!("version {VERSION}")),
        Event::Start { arguments, .. } => {
            out.extend_from_slice(b"start ");
            append_words(arguments, out);
        }
        Event::Exit { elapsed, code } => append(out, format_args!("exit elapsed:{:.6} code:{code}", seconds(*elapsed))),
        Event::AtExit { elapsed, code } => {
            append(out, format_args!("atexit elapsed:{:.6} code:{code}", seconds(*elapsed)));
        }
        Event::Signal { elapsed, number } => {
            append(out, format_args!("signal elapsed:{:.6} code:{number}", seconds(*elapsed)));
        }
        Event::Error { message, .. } => {
            out.extend_from_slice(b"error ");
            out.extend_from_slice(message);
        }
        Event::CommandPath(path) => {
            out.extend_from_slice(b"cmd_path ");
            out.extend_from_slice(path);
        }
        Event::CommandAncestry(names) => {
            out.extend_from_slice(b"cmd_ancestry ");
            out.extend_from_slice(&names.join(&b" <- "[..]));
        }
        Event::CommandName { name, hierarchy } => {
            out.extend_from_slice(&[b"cmd_name ", *name, b" (", hierarchy, b")"].concat());
        }
        Event::CommandMode(mode) => {
            out.extend_from_slice(b"cmd_mode ");
            out.extend_from_slice(mode);
        }
        Event::Alias { name, arguments } => {
            out.extend_from_slice(&[b"alias ", *name, b" -> "].concat());
            append_words(arguments, out);
        }
        Event::ChildStart { id, command, arguments, .. } => {
            append(out, format_args!("child_start[{id}]"));
            if let Some(directory) = command.directory {
                out.extend_from_slice(b" cd ");
                quote::shell_if_needed(directory.as_os_str().as_bytes(), out);
                out.push(b';');
            }
            out.push(b' ');
            if command.git {
                out.extend_from_slice(b"git ");
            }
            append_words(arguments, out);
        }
        Event::ChildExit { id, pid, code, running, .. } => {
            let (pid, elapsed) = (pid_number(*pid), seconds(*running));
            append(out, format_args!("child_exit[{id}] pid:{pid} code:{code} elapsed:{elapsed:.6}"));
        }
        Event::ChildReady { id, pid, state, running, .. } => {
            let (pid, elapsed) = (pid_number(*pid), seconds(*running));
            append(out, format_args!("child_ready[{id}] pid:{pid} ready:{state} elapsed:{elapsed:.6}"));
        }
        Event::Exec { id, program, arguments, .. } => {
            append(out, format_args!("exec[{id}] "));
            if let Some(program) = program {
                out.extend_from_slice(program);
                out.push(b' ');
            }
            append_words(arguments, out);
        }
        Event::ExecResult { id, code, .. } => {
            append(out, format_args!("exec_result[{id}] code:{code}"));
            if let Some(error) = exec_error(*code) {
                append(out, format_args!(" err:{error}"));
            }
        }
        Event::Parameter { scope, name, value } => {
            append(out, format_args!("def_param scope:{} ", scope_name(*scope)));
            out.extend_from_slice(name);
            if let Some(value) = value {
                out.push(b'=');
                out.extend_from_slice(value);
            }
        }
        Event::Repository { root, .. } => {
            out.extend_from_slice(b"worktree ");
            quote::shell_if_needed(root.as_os_str().as_bytes(), out);
        }
        Event::Printf { message, .. } => out.extend_from_slice(message),
        Event::Timer { timer, times, last } => append(
            out,
            format_args!(
                "{} {}/{} intervals:{} total:{:8.6} min:{:8.6} max:{:8.6}",
                if *last { "timer" } else { "th_timer" },
                timer.category(),
                timer.name(),
                times.intervals,
                times.total.as_secs_f64(),
                times.shortest.as_secs_f64(),
                times.longest.as_secs_f64(),
            ),
        ),
        Event::Counter { counter, value, last } => {
            let event = if *last { "counter" } else { "th_counter" };
            append(out, format_args!("{event} {}/{} value:{value}", counter.category(), counter.name()));
        }
        Event::ThreadStart { .. }
        | Event::ThreadExit { .. }
        | Event::RegionEnter { .. }
        | Event::RegionLeave { .. }
        | Event::Data { .. } => return None,
    }
    Some(())
}
