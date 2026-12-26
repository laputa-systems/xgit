//! Listing branches with the ref-filter machinery. Ported from `builtin/branch.c` and the
//! branch formats in `ref-filter.c`.

use crate::color::ColorBool;
use crate::column::{self, Colopts};
use crate::reffilter::{
    filter_and_format_refs, set_sort_icase, sorting_options, Filter, Format, FormatVerifyError, Workspace,
    FILTER_REFS_BRANCHES, FILTER_REFS_DETACHED_HEAD, FILTER_REFS_REMOTES,
};
use crate::{Error, Result};

use super::diag::write_out;

#[derive(Clone, Debug)]
pub struct BranchColors {
    pub reset: Vec<u8>,
    pub plain: Vec<u8>,
    pub remote: Vec<u8>,
    pub local: Vec<u8>,
    pub current: Vec<u8>,
    pub upstream: Vec<u8>,
    pub worktree: Vec<u8>,
}

impl Default for BranchColors {
    fn default() -> Self {
        Self {
            reset: b"\x1b[m".to_vec(),
            plain: Vec::new(),
            remote: b"\x1b[31m".to_vec(),
            local: Vec::new(),
            current: b"\x1b[32m".to_vec(),
            upstream: b"\x1b[34m".to_vec(),
            worktree: b"\x1b[36m".to_vec(),
        }
    }
}

impl BranchColors {
    fn get(&self, index: usize, use_color: bool) -> &[u8] {
        if !use_color {
            return b"";
        }
        match index {
            0 => &self.reset,
            1 => &self.plain,
            2 => &self.remote,
            3 => &self.local,
            4 => &self.current,
            5 => &self.upstream,
            _ => &self.worktree,
        }
    }
}

pub const COLOR_RESET: usize = 0;
pub const COLOR_PLAIN: usize = 1;
pub const COLOR_REMOTE: usize = 2;
pub const COLOR_LOCAL: usize = 3;
pub const COLOR_CURRENT: usize = 4;
pub const COLOR_UPSTREAM: usize = 5;
pub const COLOR_WORKTREE: usize = 6;

pub struct ListOptions {
    pub kind: u32,
    pub detached: bool,
    pub verbose: i32,
    pub abbrev: i32,
    pub ignore_case: bool,
    pub patterns: Vec<Vec<u8>>,
    pub format: Option<Vec<u8>>,
    pub sort_options: Vec<Vec<u8>>,
    pub omit_empty: bool,
    pub color: ColorBool,
    pub colors: BranchColors,
    pub filter: Filter,
    pub column: Colopts,
}

fn lines_of(mut bytes: Vec<u8>) -> Vec<Vec<u8>> {
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    if bytes.is_empty() {
        return Vec::new();
    }
    bytes.split(|&byte| byte == b'\n').map(<[u8]>::to_vec).collect()
}

fn width(bytes: &[u8]) -> usize {
    bytes.len()
}

fn escape_literal(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for &byte in bytes {
        if byte == b'%' {
            out.extend_from_slice(b"%%");
        } else {
            out.push(byte);
        }
    }
    out
}

fn refname_literal(format: &[u8], description: &[u8]) -> Vec<u8> {
    let literal = escape_literal(description);
    let mut out = Vec::with_capacity(format.len());
    let mut at = 0usize;
    while at < format.len() {
        if format[at] != b'%' || at + 1 >= format.len() {
            out.push(format[at]);
            at += 1;
            continue;
        }
        match format[at + 1] {
            b'%' => {
                out.extend_from_slice(b"%%");
                at += 2;
            }
            b'(' => {
                let Some(close) = format[at + 2..].iter().position(|&byte| byte == b')') else {
                    out.push(format[at]);
                    at += 1;
                    continue;
                };
                let end = at + 2 + close;
                let name = &format[at + 2..end];
                if name == b"refname" || name.starts_with(b"refname:") {
                    out.extend_from_slice(&literal);
                } else {
                    out.extend_from_slice(&format[at..=end]);
                }
                at = end + 1;
            }
            _ => {
                out.push(format[at]);
                at += 1;
            }
        }
    }
    out
}

fn detached_format(format: &Format, workspace: &Workspace<'_>, description: &[u8]) -> Result<Format> {
    let text = format.format.clone().unwrap_or_default();
    let mut detached = format.clone();
    detached.format = Some(refname_literal(&text, description));
    detached.verify(workspace).map_err(format_error)?;
    Ok(detached)
}

fn maxwidth(
    workspace: &Workspace<'_>,
    options: &ListOptions,
    detached_pass: bool,
    regular_kind: u32,
    description: Option<&[u8]>,
) -> Result<usize> {
    let mut format = Format { format: Some(b"%(refname)".to_vec()), ..Format::default() };
    format.verify(workspace).map_err(format_error)?;
    let mut detached = match description {
        Some(description) => Some(detached_format(&format, workspace, description)?),
        None => None,
    };
    let remote_prefix: &[u8] = if options.kind == FILTER_REFS_REMOTES { b"" } else { b"remotes/" };
    let mut max = 0usize;
    let passes: Vec<(u32, bool)> = if detached_pass {
        vec![(FILTER_REFS_DETACHED_HEAD, true), (regular_kind, false)]
    } else {
        vec![(regular_kind, false)]
    };
    for (flags, is_detached) in passes {
        let mut buffer = Vec::new();
        let chosen = if is_detached { detached.as_mut().unwrap_or(&mut format) } else { &mut format };
        filter_and_format_refs(workspace, &options.filter, flags, None, chosen, &mut buffer)?;
        for line in lines_of(buffer) {
            let w = if is_detached {
                width(&line)
            } else {
                let desc = line
                    .strip_prefix(b"refs/heads/")
                    .or_else(|| line.strip_prefix(b"refs/remotes/"))
                    .unwrap_or(&line);
                let mut w = width(desc);
                if line.starts_with(b"refs/remotes/") {
                    w += remote_prefix.len();
                }
                w
            };
            max = max.max(w);
        }
    }
    Ok(max)
}

fn format_error(error: FormatVerifyError) -> Error {
    match error {
        FormatVerifyError::Fatal(error) | FormatVerifyError::Usage(error) => error,
        FormatVerifyError::Malformed(text) => {
            Error::fatal(super::cat!([&"malformed format string ", &text]))
        }
    }
}

fn build_format(
    options: &ListOptions,
    maxwidth: usize,
    remote_prefix: &[u8],
    use_color: bool,
) -> Vec<u8> {
    let color = |index| options.colors.get(index, use_color);
    let mut local = Vec::new();
    local.extend_from_slice(b"%(if)%(HEAD)%(then)* ");
    local.extend_from_slice(color(COLOR_CURRENT));
    local.extend_from_slice(b"%(else)%(if)%(worktreepath)%(then)+ ");
    local.extend_from_slice(color(COLOR_WORKTREE));
    local.extend_from_slice(b"%(else)  ");
    local.extend_from_slice(color(COLOR_LOCAL));
    local.extend_from_slice(b"%(end)%(end)");
    let mut remote = Vec::new();
    remote.extend_from_slice(b"  ");
    remote.extend_from_slice(color(COLOR_REMOTE));
    if options.verbose != 0 {
        let obname: Vec<u8> = if options.abbrev < 0 {
            b"%(objectname:short)".to_vec()
        } else if options.abbrev == 0 {
            b"%(objectname)".to_vec()
        } else {
            format!("%(objectname:short={})", options.abbrev).into_bytes()
        };
        local.extend_from_slice(format!("%(align:{},left)%(refname:lstrip=2)%(end)", maxwidth).as_bytes());
        local.extend_from_slice(color(COLOR_RESET));
        local.push(b' ');
        local.extend_from_slice(&obname);
        local.push(b' ');
        if options.verbose > 1 {
            local.extend_from_slice(b"%(if:notequals=*)%(HEAD)%(then)%(if)%(worktreepath)%(then)(");
            local.extend_from_slice(color(COLOR_WORKTREE));
            local.extend_from_slice(b"%(worktreepath)");
            local.extend_from_slice(color(COLOR_RESET));
            local.extend_from_slice(b") %(end)%(end)");
            local.extend_from_slice(b"%(if)%(upstream)%(then)[");
            local.extend_from_slice(color(COLOR_UPSTREAM));
            local.extend_from_slice(b"%(upstream:short)");
            local.extend_from_slice(color(COLOR_RESET));
            local.extend_from_slice(
                b"%(if)%(upstream:track)%(then): %(upstream:track,nobracket)%(end)] %(end)%(contents:subject)",
            );
        } else {
            local.extend_from_slice(b"%(if)%(upstream:track)%(then)%(upstream:track) %(end)%(contents:subject)");
        }
        remote.extend_from_slice(format!("%(align:{},left)", maxwidth).as_bytes());
        remote.extend_from_slice(remote_prefix);
        remote.extend_from_slice(b"%(refname:lstrip=2)%(end)");
        remote.extend_from_slice(color(COLOR_RESET));
        remote.extend_from_slice(b"%(if)%(symref)%(then) -> %(symref:short)%(else) ");
        remote.extend_from_slice(&obname);
        remote.extend_from_slice(b" %(contents:subject)%(end)");
    } else {
        local.extend_from_slice(b"%(refname:lstrip=2)");
        local.extend_from_slice(color(COLOR_RESET));
        local.extend_from_slice(b"%(if)%(symref)%(then) -> %(symref:short)%(end)");
        remote.extend_from_slice(remote_prefix);
        remote.extend_from_slice(b"%(refname:lstrip=2)");
        remote.extend_from_slice(color(COLOR_RESET));
        remote.extend_from_slice(b"%(if)%(symref)%(then) -> %(symref:short)%(end)");
    }
    let mut format = Vec::new();
    format.extend_from_slice(b"%(if:notequals=refs/remotes)%(refname:rstrip=-2)%(then)");
    format.extend_from_slice(&local);
    format.extend_from_slice(b"%(else)");
    format.extend_from_slice(&remote);
    format.extend_from_slice(b"%(end)");
    format
}

pub fn list(workspace: &Workspace<'_>, options: &ListOptions, out: &mut dyn std::io::Write) -> Result<()> {
    let use_color = options.color.wants_color(workspace.environment, workspace.stdout_is_terminal)?;
    let remote_prefix: &[u8] = if options.kind == FILTER_REFS_REMOTES { b"" } else { b"remotes/" };
    let detached_pass = options.detached && (options.kind & FILTER_REFS_BRANCHES != 0);
    let regular_kind = options.kind;
    let description = if detached_pass { Some(super::head::description(workspace)?) } else { None };
    let maxwidth = if options.verbose != 0 {
        maxwidth(workspace, options, detached_pass, regular_kind, description.as_deref())?
    } else {
        0
    };
    let mut format = Format {
        format: Some(match &options.format {
            Some(format) => format.clone(),
            None => build_format(options, maxwidth, remote_prefix, use_color),
        }),
        ..Format::default()
    };
    format.use_color = options.color;
    format.omit_empty = options.omit_empty;
    format.verify(workspace).map_err(format_error)?;
    let mut sorting = if options.sort_options.is_empty() {
        None
    } else {
        Some(sorting_options(&mut format, workspace, &options.sort_options)?)
    };
    let detached = match &description {
        Some(description) => Some(detached_format(&format, workspace, description)?),
        None => None,
    };
    if let Some(sorting) = sorting.as_mut() {
        set_sort_icase(sorting, options.ignore_case);
    }
    let mut filter = options.filter.clone();
    filter.name_patterns = options.patterns.clone();
    filter.ignore_case = options.ignore_case;

    if options.column.active() {
        let mut items: Vec<Vec<u8>> = Vec::new();
        let passes: Vec<u32> = if detached_pass {
            vec![FILTER_REFS_DETACHED_HEAD, regular_kind]
        } else {
            vec![regular_kind]
        };
        for flags in passes {
            let mut buffer = Vec::new();
            if flags == FILTER_REFS_DETACHED_HEAD
                && let Some(detached) = detached.as_ref()
            {
                let mut detached = detached.clone();
                filter_and_format_refs(workspace, &filter, flags, sorting.as_ref(), &mut detached, &mut buffer)?;
            } else {
                filter_and_format_refs(workspace, &filter, flags, sorting.as_ref(), &mut format, &mut buffer)?;
            }
            items.extend(lines_of(buffer));
        }
        let rendered = column::print_columns(
            workspace.environment,
            &items,
            options.column,
            &column::Options::default(),
        )?;
        write_out(out, &rendered)?;
        return Ok(());
    }

    if detached_pass
        && let Some(detached) = detached.as_ref()
    {
        let mut detached = detached.clone();
        filter_and_format_refs(
            workspace,
            &filter,
            FILTER_REFS_DETACHED_HEAD,
            sorting.as_ref(),
            &mut detached,
            out,
        )?;
    }
    filter_and_format_refs(workspace, &filter, regular_kind, sorting.as_ref(), &mut format, out)?;
    Ok(())
}
