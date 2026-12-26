//! Short and porcelain v1 status output.

use super::output::{QUOTE_SP};
use super::{Status, CHANGED, UNMERGED, UNTRACKED, UPDATED};
use crate::Result;

pub fn print_short(status: &mut Status<'_>, out: &mut Vec<u8>) -> Result<()> {
    short_print(status, out, false)
}

pub fn print_porcelain(status: &mut Status<'_>, out: &mut Vec<u8>) -> Result<()> {
    let saved_color = status.use_color;
    let saved_relative = status.relative_paths;
    let saved_prefix = status.prefix.clone();
    let saved_no_gettext = status.no_gettext;
    status.use_color = Some(crate::color::ColorBool::Never);
    status.relative_paths = false;
    status.prefix = None;
    status.no_gettext = true;
    let result = short_print(status, out, true);
    status.use_color = saved_color;
    status.relative_paths = saved_relative;
    status.prefix = saved_prefix;
    status.no_gettext = saved_no_gettext;
    result
}

fn short_print(status: &Status<'_>, out: &mut Vec<u8>, _porcelain: bool) -> Result<()> {
    if status.show_branch {
        super::tracking::short_tracking_line(status, out)?;
        out.push(if status.null_termination { 0 } else { b'\n' });
    }
    for (path, data) in &status.change {
        if data.stagemask != 0 {
            let how = match data.stagemask {
                1 => "DD",
                2 => "AU",
                3 => "UD",
                4 => "UA",
                5 => "DU",
                6 => "AA",
                7 => "UU",
                _ => "??",
            };
            let color = status.color(UNMERGED);
            status.color_fprintf(out, &color, how.as_bytes());
            out.push(b' ');
            if status.null_termination {
                out.extend_from_slice(path);
                out.push(0);
            } else {
                let quoted = status.quote_path(path, QUOTE_SP);
                out.extend_from_slice(&quoted);
                out.push(b'\n');
            }
        } else {
            if data.index_status != 0 {
                let color = status.color(UPDATED);
                status.color_fprintf(out, &color, &[data.index_status]);
            } else {
                out.push(b' ');
            }
            if data.worktree_status != 0 {
                let color = status.color(CHANGED);
                status.color_fprintf(out, &color, &[data.worktree_status]);
            } else {
                out.push(b' ');
            }
            out.push(b' ');
            if status.null_termination {
                out.extend_from_slice(path);
                out.push(0);
                if let Some(source) = &data.rename_source {
                    out.extend_from_slice(source);
                    out.push(0);
                }
            } else {
                if let Some(source) = &data.rename_source {
                    let source = status.quote_path(source, QUOTE_SP);
                    out.extend_from_slice(&source);
                    out.extend_from_slice(b" -> ");
                }
                let target = status.quote_path(path, QUOTE_SP);
                out.extend_from_slice(&target);
                out.push(b'\n');
            }
        }
    }
    for path in &status.untracked {
        short_other(status, out, b"??", path);
    }
    for path in &status.ignored {
        short_other(status, out, b"!!", path);
    }
    Ok(())
}

fn short_other(status: &Status<'_>, out: &mut Vec<u8>, sign: &[u8], path: &[u8]) {
    let color = status.color(UNTRACKED);
    status.color_fprintf(out, &color, sign);
    out.push(b' ');
    if status.null_termination {
        out.extend_from_slice(path);
        out.push(0);
    } else {
        let quoted = status.quote_path(path, QUOTE_SP);
        out.extend_from_slice(&quoted);
        out.push(b'\n');
    }
}

