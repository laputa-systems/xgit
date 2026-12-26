//! Porcelain version 2 output.

use crate::oid::Oid;
use crate::Result;

use super::{ChangeData, Status};

pub fn print(status: &mut Status<'_>, out: &mut Vec<u8>) -> Result<()> {
    if status.show_branch {
        print_tracking(status, out)?;
    }
    if status.show_stash {
        let count = status.count_stash_entries()?;
        if count > 0 {
            let eol = if status.null_termination { 0u8 } else { b'\n' };
            out.extend_from_slice(format!("# stash {count}").as_bytes());
            out.push(eol);
        }
    }
    let keys: Vec<Vec<u8>> = status.change.keys().cloned().collect();
    for path in &keys {
        let data = &status.change[path];
        if data.stagemask == 0 {
            print_changed(status, out, path, data)?;
        }
    }
    for path in &keys {
        let data = &status.change[path];
        if data.stagemask != 0 {
            print_unmerged(status, out, path, data);
        }
    }
    for path in &status.untracked {
        print_other(status, out, b'?', path);
    }
    for path in &status.ignored {
        print_other(status, out, b'!', path);
    }
    Ok(())
}

fn print_tracking(status: &Status<'_>, out: &mut Vec<u8>) -> Result<()> {
    let eol = if status.null_termination { 0u8 } else { b'\n' };
    let oid = match status.oid_commit {
        Some(oid) if !status.is_initial => oid.to_string(),
        _ => "(initial)".to_string(),
    };
    out.extend_from_slice(format!("# branch.oid {oid}").as_bytes());
    out.push(eol);
    let Some(branch) = status.branch.as_deref() else {
        out.extend_from_slice(b"# branch.head (unknown)");
        out.push(eol);
        return Ok(());
    };
    let branch_name: Vec<u8>;
    if branch == b"HEAD" {
        out.extend_from_slice(b"# branch.head (detached)");
        out.push(eol);
        branch_name = if status.state.rebase_in_progress || status.state.rebase_interactive_in_progress {
            status.state.onto.clone().unwrap_or_default()
        } else {
            status.state.detached_from.clone().unwrap_or_default()
        };
    } else {
        branch_name = branch.strip_prefix(b"refs/heads/").unwrap_or(branch).to_vec();
        out.extend_from_slice(b"# branch.head ");
        out.extend_from_slice(&branch_name);
        out.push(eol);
    }
    if branch_name.is_empty() {
        return Ok(());
    }
    let info = super::tracking::stat_tracking_info(status, &branch_name, status.ahead_behind_flags)?;
    let Some(base) = info.base else { return Ok(()) };
    let short = status.refs.shorten(&base, false)?;
    out.extend_from_slice(b"# branch.upstream ");
    out.extend_from_slice(&short);
    out.push(eol);
    if info.status > 0 {
        if info.ahead != 0 || info.behind != 0 {
            out.extend_from_slice(format!("# branch.ab +{} -{}", info.ahead, info.behind).as_bytes());
        } else {
            out.extend_from_slice(b"# branch.ab +? -?");
        }
        out.push(eol);
    } else if info.status == 0 {
        out.extend_from_slice(b"# branch.ab +0 -0");
        out.push(eol);
    }
    Ok(())
}

fn submodule_token(data: &ChangeData) -> [u8; 4] {
    let gitlink = [data.mode_head, data.mode_index, data.mode_worktree]
        .iter()
        .any(|&mode| mode & 0o170000 == 0o160000 && mode != 0);
    if gitlink {
        [
            b'S',
            if data.new_submodule_commits { b'C' } else { b'.' },
            if data.dirty_submodule & super::DIRTY_SUBMODULE_MODIFIED != 0 { b'M' } else { b'.' },
            if data.dirty_submodule & super::DIRTY_SUBMODULE_UNTRACKED != 0 { b'U' } else { b'.' },
        ]
    } else {
        *b"N..."
    }
}

fn null_oid_text(status: &Status<'_>) -> String {
    Oid::null(status.hash()).to_string()
}

fn print_changed(
    status: &Status<'_>,
    out: &mut Vec<u8>,
    path: &[u8],
    original: &ChangeData,
) -> Result<()> {
    let mut data = original.clone();
    if data.index_status == 0 {
        data.mode_head = data.mode_index;
        data.oid_head = data.oid_index;
    }
    if data.worktree_status == 0 {
        data.mode_worktree = data.mode_index;
    }
    let token = submodule_token(&data);
    let key = [
        if data.index_status != 0 { data.index_status } else { b'.' },
        if data.worktree_status != 0 { data.worktree_status } else { b'.' },
    ];
    let oid_head = data.oid_head.map_or_else(|| null_oid_text(status), |oid| oid.to_string());
    let oid_index = data.oid_index.map_or_else(|| null_oid_text(status), |oid| oid.to_string());
    if let Some(source) = &data.rename_source {
        let (path_text, source_text, sep, eol) = if status.null_termination {
            (path.to_vec(), source.clone(), 0u8, 0u8)
        } else {
            (status.quote_path(path, super::output::NO_QUOTE_FLAGS), status.quote_path(source, super::output::NO_QUOTE_FLAGS), b'\t', b'\n')
        };
        out.extend_from_slice(
            format!(
                "2 {}{} {}{} {:06o} {:06o} {:06o} {oid_head} {oid_index} {}{} ",
                key[0] as char,
                key[1] as char,
                token[0] as char,
                std::str::from_utf8(&token[1..]).unwrap_or("..."),
                data.mode_head,
                data.mode_index,
                data.mode_worktree,
                data.rename_status as char,
                data.rename_score,
            )
            .as_bytes(),
        );
        out.extend_from_slice(&path_text);
        out.push(sep);
        out.extend_from_slice(&source_text);
        out.push(eol);
    } else {
        let (path_text, eol) = if status.null_termination {
            (path.to_vec(), 0u8)
        } else {
            (status.quote_path(path, super::output::NO_QUOTE_FLAGS), b'\n')
        };
        out.extend_from_slice(
            format!(
                "1 {}{} {}{} {:06o} {:06o} {:06o} {oid_head} {oid_index} ",
                key[0] as char,
                key[1] as char,
                token[0] as char,
                std::str::from_utf8(&token[1..]).unwrap_or("..."),
                data.mode_head,
                data.mode_index,
                data.mode_worktree,
            )
            .as_bytes(),
        );
        out.extend_from_slice(&path_text);
        out.push(eol);
    }
    Ok(())
}

fn print_unmerged(status: &Status<'_>, out: &mut Vec<u8>, path: &[u8], data: &ChangeData) {
    let key = match data.stagemask {
        1 => "DD",
        2 => "AU",
        3 => "UD",
        4 => "UA",
        5 => "DU",
        6 => "AA",
        7 => "UU",
        _ => "UU",
    };
    let token = submodule_token(data);
    let mut modes = [0u16; 3];
    let mut oids: [Option<Oid>; 3] = [None; 3];
    for entry in &status.index_entries {
        if entry.path == path && entry.stage != crate::index::Stage::Merged {
            let index = entry.stage as usize - 1;
            if index < 3 {
                modes[index] = entry.mode.bits();
                oids[index] = Some(entry.oid);
            }
        }
    }
    let zero = null_oid_text(status);
    let oid_text: Vec<String> = oids.iter().map(|oid| oid.map_or_else(|| zero.clone(), |oid| oid.to_string())).collect();
    let eol = if status.null_termination { 0u8 } else { b'\n' };
    let path_text = if status.null_termination {
        path.to_vec()
    } else {
        status.quote_path(path, super::output::NO_QUOTE_FLAGS)
    };
    out.extend_from_slice(
        format!(
            "u {key} {}{} {:06o} {:06o} {:06o} {:06o} {} {} {} ",
            token[0] as char,
            std::str::from_utf8(&token[1..]).unwrap_or("..."),
            modes[0],
            modes[1],
            modes[2],
            data.mode_worktree,
            oid_text[0],
            oid_text[1],
            oid_text[2],
        )
        .as_bytes(),
    );
    out.extend_from_slice(&path_text);
    out.push(eol);
}

fn print_other(status: &Status<'_>, out: &mut Vec<u8>, prefix: u8, path: &[u8]) {
    out.push(prefix);
    out.push(b' ');
    if status.null_termination {
        out.extend_from_slice(path);
        out.push(0);
    } else {
        let quoted = status.quote_path(path, super::output::NO_QUOTE_FLAGS);
        out.extend_from_slice(&quoted);
        out.push(b'\n');
    }
}
