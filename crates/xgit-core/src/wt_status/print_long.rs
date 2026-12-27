//! Long status output.

use std::fs;
use std::path::PathBuf;

use crate::diff;
use crate::error::message;
use crate::object_name::{Answer, ObjectNames, Options as NameOptions};
use crate::oid::Oid;
use crate::refs::Resolution;
use crate::Result;
use crate::Error;

use super::output::{NO_QUOTE_FLAGS, utf8_width};
use super::{ChangeData, Status, Whence, CHANGED, HEADER, NOBRANCH, ONBRANCH, UNMERGED, UNTRACKED, UPDATED};

pub fn print(status: &mut Status<'_>, out: &mut Vec<u8>) -> Result<()> {
    let branch_color = status.color(ONBRANCH);
    let mut branch_status_color = status.color(HEADER);
    if let Some(branch) = status.branch.clone() {
        let mut on_what: &[u8] = b"On branch ";
        let mut branch_name = branch.clone();
        if branch == b"HEAD" {
            branch_status_color = status.color(NOBRANCH);
            if status.state.rebase_in_progress || status.state.rebase_interactive_in_progress {
                on_what = if status.state.rebase_interactive_in_progress {
                    b"interactive rebase in progress; onto "
                } else {
                    b"rebase in progress; onto "
                };
                branch_name = status.state.onto.clone().unwrap_or_default();
            } else if let Some(from) = status.state.detached_from.clone() {
                branch_name = from;
                on_what = if status.state.detached_at { b"HEAD detached at " } else { b"HEAD detached from " };
            } else {
                branch_name.clear();
                on_what = b"Not currently on any branch.";
            }
        } else if let Some(short) = branch_name.strip_prefix(b"refs/heads/") {
            branch_name = short.to_vec();
        }
        let header = status.color(HEADER);
        status.status_printf(out, &header, b"");
        status.status_printf_more(out, &branch_status_color, on_what);
        let mut line = branch_name;
        line.push(b'\n');
        status.status_printf_more(out, &branch_color, &line);
        if !status.is_initial {
            print_tracking(status, out)?;
        }
    }
    print_state(status, out)?;
    if status.is_initial {
        let header = status.color(HEADER);
        status.status_printf_ln(out, &header, b"");
        let text: &[u8] = if status.commit_template { b"Initial commit" } else { b"No commits yet" };
        status.status_printf_ln(out, &header, text);
        status.status_printf_ln(out, &header, b"");
    }
    print_updated(status, out)?;
    print_unmerged(status, out)?;
    print_changed(status, out)?;
    if status.submodule_summary != 0
        && status.ignore_submodule_arg.as_deref() != Some(b"all")
    {
        super::summary::print_summary(status, out, false)?;
        super::summary::print_summary(status, out, true)?;
    }
    if status.show_untracked_files != super::ShowUntracked::No {
        print_other(status, out, &status.untracked, b"Untracked files", "add")?;
        if status.show_ignored_mode.is_on() {
            let ignored = status.ignored.clone();
            print_other(status, out, &ignored, b"Ignored files", "add -f")?;
        }
        if status.untracked_in_ms > 2000 && status.advice.is_enabled(crate::advice::Topic::StatusUoption) {
            let normal = status.color_normal();
            status.status_printf_ln(out, &normal, b"");
            let seconds = status.untracked_in_ms as f64 / 1000.0;
            if status.fsmonitor_enabled() {
                let text = format!(
                    "It took {seconds:.2} seconds to enumerate untracked files,\nbut the results were cached, and subsequent runs may be faster."
                );
                status.status_printf_ln(out, &normal, text.as_bytes());
            } else {
                let text = format!("It took {seconds:.2} seconds to enumerate untracked files.");
                status.status_printf_ln(out, &normal, text.as_bytes());
            }
            status.status_printf_ln(
                out,
                &normal,
                b"See 'git help status' for information on how to improve this.",
            );
            status.status_printf_ln(out, &normal, b"");
        }
    } else if status.committable {
        let normal = status.color_normal();
        let text: &[u8] = if status.hints {
            b"Untracked files not listed (use -u option to show untracked files)"
        } else {
            b"Untracked files not listed"
        };
        status.status_printf_ln(out, &normal, text);
    }
    if status.verbose > 0 {
        print_verbose(status, out)?;
    }
    if !status.committable {
        print_no_changes(status, out);
    }
    if status.show_stash {
        let count = status.count_stash_entries()?;
        if count > 0 {
            let normal = status.color_normal();
            let text = if count == 1 {
                format!("Your stash currently has {count} entry")
            } else {
                format!("Your stash currently has {count} entries")
            };
            status.status_printf_ln(out, &normal, text.as_bytes());
        }
    }
    Ok(())
}

fn print_tracking(status: &Status<'_>, out: &mut Vec<u8>) -> Result<()> {
    let Some(branch) = status.branch.as_deref() else { return Ok(()) };
    let Some(short) = branch.strip_prefix(b"refs/heads/") else { return Ok(()) };
    let Some(text) = super::tracking::format_tracking_info(
        status,
        short,
        status.ahead_behind_flags,
        !status.commit_template,
    )?
    else {
        return Ok(());
    };
    let header = status.color(HEADER);
    for line in text.split(|&b| b == b'\n') {
        if line.is_empty() && text.ends_with(b"\n") {
            continue;
        }
        let mut full = Vec::new();
        if status.display_comment_prefix {
            full.extend_from_slice(&status.comment_line);
            full.push(b' ');
        }
        full.extend_from_slice(line);
        full.push(b'\n');
        status.color_fprintf(out, &header, &full);
    }
    if status.display_comment_prefix {
        let mut full = status.comment_line.clone();
        full.push(b'\n');
        status.color_fprintf(out, &header, &full);
    } else {
        out.push(b'\n');
    }
    Ok(())
}

fn print_no_changes(status: &Status<'_>, out: &mut Vec<u8>) {
    if status.committable {
        return;
    }
    let hints = status.hints;
    if status.amend {
        out.extend_from_slice(b"No changes\n");
    } else if status.nowarn {
    } else if status.workdir_dirty {
        if hints {
            out.extend_from_slice(b"no changes added to commit (use \"git add\" and/or \"git commit -a\")\n");
        } else {
            out.extend_from_slice(b"no changes added to commit\n");
        }
    } else if !status.untracked.is_empty() {
        if hints {
            out.extend_from_slice(b"nothing added to commit but untracked files present (use \"git add\" to track)\n");
        } else {
            out.extend_from_slice(b"nothing added to commit but untracked files present\n");
        }
    } else if status.is_initial {
        if hints {
            out.extend_from_slice(b"nothing to commit (create/copy files and use \"git add\" to track)\n");
        } else {
            out.extend_from_slice(b"nothing to commit\n");
        }
    } else if status.show_untracked_files == super::ShowUntracked::No {
        if hints {
            out.extend_from_slice(b"nothing to commit (use -u to show untracked files)\n");
        } else {
            out.extend_from_slice(b"nothing to commit\n");
        }
    } else {
        out.extend_from_slice(b"nothing to commit, working tree clean\n");
    }
}

fn print_trailer(status: &Status<'_>, out: &mut Vec<u8>) {
    let header = status.color(HEADER);
    status.status_printf_ln(out, &header, b"");
}

fn diff_status_string(status: u8) -> Option<&'static str> {
    match status {
        diff::STATUS_ADDED => Some("new file:"),
        diff::STATUS_COPIED => Some("copied:"),
        diff::STATUS_DELETED => Some("deleted:"),
        diff::STATUS_MODIFIED => Some("modified:"),
        diff::STATUS_RENAMED => Some("renamed:"),
        diff::STATUS_TYPE_CHANGED => Some("typechange:"),
        diff::STATUS_UNKNOWN => Some("unknown:"),
        diff::STATUS_UNMERGED => Some("unmerged:"),
        _ => None,
    }
}

fn unmerged_status_string(stagemask: u8) -> &'static str {
    match stagemask {
        1 => "both deleted:",
        2 => "added by us:",
        3 => "deleted by them:",
        4 => "added by them:",
        5 => "deleted by us:",
        6 => "both added:",
        _ => "both modified:",
    }
}

fn print_change_data(status: &Status<'_>, out: &mut Vec<u8>, path: &[u8], data: &ChangeData, updated: bool) {
    let header = status.color(HEADER);
    let slot = if updated { UPDATED } else { CHANGED };
    let color = status.color(slot);
    let status_letter = if updated { data.index_status } else { data.worktree_status };
    let mut extra = Vec::new();
    if !updated && (data.new_submodule_commits || data.dirty_submodule != 0) {
        extra.extend_from_slice(b" (");
        let mut parts: Vec<&[u8]> = Vec::new();
        if data.new_submodule_commits {
            parts.push(b"new commits");
        }
        if data.dirty_submodule & super::DIRTY_SUBMODULE_MODIFIED != 0 {
            parts.push(b"modified content");
        }
        if data.dirty_submodule & super::DIRTY_SUBMODULE_UNTRACKED != 0 {
            parts.push(b"untracked content");
        }
        for (index, part) in parts.iter().enumerate() {
            if index > 0 {
                extra.extend_from_slice(b", ");
            }
            extra.extend_from_slice(part);
        }
        extra.push(b')');
    }
    let one_name: Vec<u8> = if data.rename_status == status_letter {
        data.rename_source.clone().unwrap_or_else(|| path.to_vec())
    } else {
        path.to_vec()
    };
    let one = status.quote_path(&one_name, NO_QUOTE_FLAGS);
    let two = status.quote_path(path, NO_QUOTE_FLAGS);
    let what = diff_status_string(status_letter).unwrap_or("unknown:");
    let labels = [
        "new file:", "copied:", "deleted:", "modified:", "renamed:", "typechange:", "unknown:", "unmerged:",
    ];
    let label_width = labels.iter().map(|label| label.len()).max().unwrap_or(0) + 1;
    let pad = label_width.saturating_sub(what.len());
    status.status_printf(out, &header, b"\t");
    let mut mid = Vec::new();
    mid.extend_from_slice(what.as_bytes());
    mid.extend(std::iter::repeat_n(b' ', pad));
    mid.extend_from_slice(&one);
    if one_name != path {
        mid.extend_from_slice(b" -> ");
        mid.extend_from_slice(&two);
    }
    status.status_printf_more(out, &color, &mid);
    if !extra.is_empty() {
        status.status_printf_more(out, &header, &extra);
    }
    status.status_printf_more(out, &status.color_normal(), b"\n");
}

fn print_updated(status: &Status<'_>, out: &mut Vec<u8>) -> Result<()> {
    let header = status.color(HEADER);
    let mut shown = false;
    for (path, data) in &status.change {
        if data.index_status == 0 || data.index_status == diff::STATUS_UNMERGED {
            continue;
        }
        if !shown {
            status.status_printf_ln(out, &header, b"Changes to be committed:");
            if status.hints && status.whence == Whence::Commit {
                if !status.is_initial {
                    let reference = status.reference.clone();
                    let line = if reference == b"HEAD" {
                        b"  (use \"git restore --staged <file>...\" to unstage)".to_vec()
                    } else {
                        message([
                            &"  (use \"git restore --source=" as _,
                            &reference as _,
                            &" --staged <file>...\" to unstage)" as _,
                        ])
                    };
                    status.status_printf_ln(out, &header, &line);
                } else {
                    status.status_printf_ln(out, &header, b"  (use \"git rm --cached <file>...\" to unstage)");
                }
            }
            shown = true;
        }
        print_change_data(status, out, path, data, true);
    }
    if shown {
        print_trailer(status, out);
    }
    Ok(())
}

fn print_unmerged(status: &Status<'_>, out: &mut Vec<u8>) -> Result<()> {
    let header = status.color(HEADER);
    let mut shown = false;
    for (path, data) in &status.change {
        if data.stagemask == 0 {
            continue;
        }
        if !shown {
            status.status_printf_ln(out, &header, b"Unmerged paths:");
            let mut both_deleted = false;
            let mut del_mod_conflict = false;
            let mut not_deleted = false;
            for data in status.change.values() {
                match data.stagemask {
                    0 => {}
                    1 => both_deleted = true,
                    3 | 5 => del_mod_conflict = true,
                    _ => not_deleted = true,
                }
            }
            if status.hints {
                if status.whence == Whence::Commit {
                    if !status.is_initial {
                        let reference = status.reference.clone();
                        if reference == b"HEAD" {
                            status.status_printf_ln(
                                out,
                                &header,
                                b"  (use \"git restore --staged <file>...\" to unstage)",
                            );
                        } else {
                            let line = message([
                                &"  (use \"git restore --source=" as _,
                                &reference as _,
                                &" --staged <file>...\" to unstage)" as _,
                            ]);
                            status.status_printf_ln(out, &header, &line);
                        }
                    } else {
                        status.status_printf_ln(
                            out,
                            &header,
                            b"  (use \"git rm --cached <file>...\" to unstage)",
                        );
                    }
                }
                if !both_deleted {
                    if !del_mod_conflict {
                        status.status_printf_ln(
                            out,
                            &header,
                            b"  (use \"git add <file>...\" to mark resolution)",
                        );
                    } else {
                        status.status_printf_ln(
                            out,
                            &header,
                            b"  (use \"git add/rm <file>...\" as appropriate to mark resolution)",
                        );
                    }
                } else if !del_mod_conflict && !not_deleted {
                    status.status_printf_ln(
                        out,
                        &header,
                        b"  (use \"git rm <file>...\" to mark resolution)",
                    );
                } else {
                    status.status_printf_ln(
                        out,
                        &header,
                        b"  (use \"git add/rm <file>...\" as appropriate to mark resolution)",
                    );
                }
            }
            shown = true;
        }
        let how = unmerged_status_string(data.stagemask);
        let labels = [
            "both deleted:",
            "added by us:",
            "deleted by them:",
            "added by them:",
            "deleted by us:",
            "both added:",
            "both modified:",
        ];
        let label_width = labels.iter().map(|label| label.len()).max().unwrap_or(0) + 1;
        let color = status.color(UNMERGED);
        let one = status.quote_path(path, NO_QUOTE_FLAGS);
        status.status_printf(out, &header, b"\t");
        let mut mid = Vec::new();
        mid.extend_from_slice(how.as_bytes());
        let pad = label_width.saturating_sub(utf8_width(how.as_bytes()));
        mid.extend(std::iter::repeat_n(b' ', pad));
        mid.extend_from_slice(&one);
        mid.push(b'\n');
        status.status_printf_more(out, &color, &mid);
    }
    if shown {
        print_trailer(status, out);
    }
    Ok(())
}

fn print_changed(status: &Status<'_>, out: &mut Vec<u8>) -> Result<()> {
    let header = status.color(HEADER);
    let mut changes = 0i8;
    let mut dirty_submodules = false;
    for data in status.change.values() {
        if data.worktree_status == 0 || data.worktree_status == diff::STATUS_UNMERGED {
            continue;
        }
        if changes == 0 {
            changes = 1;
        }
        if data.dirty_submodule != 0 {
            dirty_submodules = true;
        }
        if data.worktree_status == diff::STATUS_DELETED {
            changes = -1;
        }
    }
    if changes == 0 {
        return Ok(());
    }
    status.status_printf_ln(out, &header, b"Changes not staged for commit:");
    if status.hints {
        if changes >= 0 {
            status.status_printf_ln(
                out,
                &header,
                b"  (use \"git add <file>...\" to update what will be committed)",
            );
        } else {
            status.status_printf_ln(
                out,
                &header,
                b"  (use \"git add/rm <file>...\" to update what will be committed)",
            );
        }
        status.status_printf_ln(
            out,
            &header,
            b"  (use \"git restore <file>...\" to discard changes in working directory)",
        );
        if dirty_submodules {
            status.status_printf_ln(
                out,
                &header,
                b"  (commit or discard the untracked or modified content in submodules)",
            );
        }
    }
    for (path, data) in &status.change {
        if data.worktree_status == 0 || data.worktree_status == diff::STATUS_UNMERGED {
            continue;
        }
        print_change_data(status, out, path, data, false);
    }
    print_trailer(status, out);
    Ok(())
}

fn print_other(
    status: &Status<'_>,
    out: &mut Vec<u8>,
    items: &[Vec<u8>],
    what: &[u8],
    how: &str,
) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let header = status.color(HEADER);
    let mut title = what.to_vec();
    title.push(b':');
    status.status_printf_ln(out, &header, &title);
    if status.hints {
        let mut line = b"  (use \"git ".to_vec();
        line.extend_from_slice(how.as_bytes());
        line.extend_from_slice(b" <file>...\" to include in what will be committed)");
        status.status_printf_ln(out, &header, &line);
    }
    let untracked_color = status.color(UNTRACKED);
    if status.colopts.active() {
        let mut quoted = Vec::with_capacity(items.len());
        for path in items {
            quoted.push(status.quote_path(path, NO_QUOTE_FLAGS));
        }
        let mut indent = Vec::new();
        indent.extend_from_slice(&header);
        if status.display_comment_prefix {
            indent.push(b'#');
        }
        indent.push(b'\t');
        indent.extend_from_slice(&untracked_color);
        let nl = if status.want_color() { b"\x1b[m\n".as_slice() } else { b"\n".as_slice() };
        let options = crate::column::Options { width: 0, padding: 1, indent: &indent, nl };
        let rendered = crate::column::print_columns(status.environment, &quoted, status.colopts, &options)?;
        out.extend_from_slice(&rendered);
    } else {
        for path in items {
            let quoted = status.quote_path(path, NO_QUOTE_FLAGS);
            status.status_printf(out, &header, b"\t");
            let mut line = quoted;
            line.push(b'\n');
            status.status_printf_more(out, &untracked_color, &line);
        }
    }
    let normal = status.color_normal();
    status.status_printf_ln(out, &normal, b"");
    Ok(())
}

fn print_state(status: &Status<'_>, out: &mut Vec<u8>) -> Result<()> {
    let color = status.color(HEADER);
    if status.state.merge_in_progress {
        if status.state.rebase_interactive_in_progress {
            show_rebase_information(status, out, &color)?;
            out.push(b'\n');
        }
        show_merge_in_progress(status, out, &color);
    } else if status.state.am_in_progress {
        show_am_in_progress(status, out, &color);
    } else if status.state.rebase_in_progress || status.state.rebase_interactive_in_progress {
        show_rebase_in_progress(status, out, &color)?;
    } else if status.state.cherry_pick_in_progress {
        show_cherry_pick_in_progress(status, out, &color)?;
    } else if status.state.revert_in_progress {
        show_revert_in_progress(status, out, &color)?;
    }
    if status.state.bisect_in_progress {
        show_bisect_in_progress(status, out, &color);
    }
    if status.state.sparse_checkout_percentage != super::state::SPARSE_CHECKOUT_DISABLED {
        if status.state.sparse_checkout_percentage == super::state::SPARSE_CHECKOUT_SPARSE_INDEX {
            status.status_printf_ln(out, &color, b"You are in a sparse checkout.");
        } else {
            let text = format!(
                "You are in a sparse checkout with {}% of tracked files present.",
                status.state.sparse_checkout_percentage
            );
            status.status_printf_ln(out, &color, text.as_bytes());
        }
        print_trailer(status, out);
    }
    Ok(())
}

fn has_unmerged(status: &Status<'_>) -> bool {
    status.change.values().any(|data| data.stagemask != 0)
}

fn show_merge_in_progress(status: &Status<'_>, out: &mut Vec<u8>, color: &[u8]) {
    if has_unmerged(status) {
        status.status_printf_ln(out, color, b"You have unmerged paths.");
        if status.hints {
            status.status_printf_ln(out, color, b"  (fix conflicts and run \"git merge --continue\")");
            status.status_printf_ln(out, color, b"  (use \"git merge --abort\" to abort the merge)");
        }
    } else {
        status.status_printf_ln(out, color, b"All conflicts fixed but you are still merging.");
        if status.hints {
            status.status_printf_ln(out, color, b"  (use \"git merge --continue\" to conclude the merge)");
        }
    }
    print_trailer(status, out);
}

fn show_am_in_progress(status: &Status<'_>, out: &mut Vec<u8>, color: &[u8]) {
    status.status_printf_ln(out, color, b"You are in the middle of an am session.");
    if status.state.am_empty_patch {
        status.status_printf_ln(out, color, b"The current patch is empty.");
    }
    if status.hints {
        let empty = status.state.am_empty_patch;
        if !empty {
            status.status_printf_ln(out, color, b"  (fix conflicts and then run \"git am --continue\")");
        }
        status.status_printf_ln(out, color, b"  (use \"git am --skip\" to skip this patch)");
        if empty {
            status.status_printf_ln(
                out,
                color,
                b"  (use \"git am --allow-empty\" to record this patch as an empty commit)",
            );
        }
        status.status_printf_ln(out, color, b"  (use \"git am --abort\" to restore the original branch)");
    }
    print_trailer(status, out);
}

fn show_rebase_in_progress(status: &Status<'_>, out: &mut Vec<u8>, color: &[u8]) -> Result<()> {
    show_rebase_information(status, out, color)?;
    if has_unmerged(status) {
        print_rebase_state(status, out, color);
        if status.hints {
            status.status_printf_ln(out, color, b"  (fix conflicts and then run \"git rebase --continue\")");
            status.status_printf_ln(out, color, b"  (use \"git rebase --skip\" to skip this patch)");
            status.status_printf_ln(out, color, b"  (use \"git rebase --abort\" to check out the original branch)");
        }
    } else if status.state.rebase_in_progress
        || fs::metadata(status.repository.git_dir.join("MERGE_MSG")).is_ok()
    {
        print_rebase_state(status, out, color);
        if status.hints {
            status.status_printf_ln(out, color, b"  (all conflicts fixed: run \"git rebase --continue\")");
        }
    } else if status.split_commit_in_progress(status.workdir_dirty) {
        if let Some(branch) = &status.state.branch {
            let mut text = b"You are currently splitting a commit while rebasing branch '".to_vec();
            text.extend_from_slice(branch);
            text.extend_from_slice(b"' on '");
            text.extend_from_slice(status.state.onto.as_deref().unwrap_or(b""));
            text.extend_from_slice(b"'.");
            status.status_printf_ln(out, color, &text);
        } else {
            status.status_printf_ln(out, color, b"You are currently splitting a commit during a rebase.");
        }
        if status.hints {
            status.status_printf_ln(out, color, b"  (Once your working directory is clean, run \"git rebase --continue\")");
        }
    } else {
        if let Some(branch) = &status.state.branch {
            let mut text = b"You are currently editing a commit while rebasing branch '".to_vec();
            text.extend_from_slice(branch);
            text.extend_from_slice(b"' on '");
            text.extend_from_slice(status.state.onto.as_deref().unwrap_or(b""));
            text.extend_from_slice(b"'.");
            status.status_printf_ln(out, color, &text);
        } else {
            status.status_printf_ln(out, color, b"You are currently editing a commit during a rebase.");
        }
        if status.hints && !status.amend {
            status.status_printf_ln(out, color, b"  (use \"git commit --amend\" to amend the current commit)");
            status.status_printf_ln(out, color, b"  (use \"git rebase --continue\" once you are satisfied with your changes)");
        }
    }
    print_trailer(status, out);
    Ok(())
}

fn print_rebase_state(status: &Status<'_>, out: &mut Vec<u8>, color: &[u8]) {
    if let Some(branch) = &status.state.branch {
        let mut text = b"You are currently rebasing branch '".to_vec();
        text.extend_from_slice(branch);
        text.extend_from_slice(b"' on '");
        text.extend_from_slice(status.state.onto.as_deref().unwrap_or(b""));
        text.extend_from_slice(b"'.");
        status.status_printf_ln(out, color, &text);
    } else {
        status.status_printf_ln(out, color, b"You are currently rebasing.");
    }
}

fn show_cherry_pick_in_progress(status: &Status<'_>, out: &mut Vec<u8>, color: &[u8]) -> Result<()> {
    match &status.state.cherry_pick_head_oid {
        None => status.status_printf_ln(out, color, b"Cherry-pick currently in progress."),
        Some(oid) => {
            let short = status.abbreviate(oid, 7)?;
            let text = message([&"You are currently cherry-picking commit " as _, &short as _, &"." as _]);
            status.status_printf_ln(out, color, &text);
        }
    }
    if status.hints {
        if has_unmerged(status) {
            status.status_printf_ln(out, color, b"  (fix conflicts and run \"git cherry-pick --continue\")");
        } else if status.state.cherry_pick_head_oid.is_none() {
            status.status_printf_ln(out, color, b"  (run \"git cherry-pick --continue\" to continue)");
        } else {
            status.status_printf_ln(out, color, b"  (all conflicts fixed: run \"git cherry-pick --continue\")");
        }
        status.status_printf_ln(out, color, b"  (use \"git cherry-pick --skip\" to skip this patch)");
        status.status_printf_ln(out, color, b"  (use \"git cherry-pick --abort\" to cancel the cherry-pick operation)");
    }
    print_trailer(status, out);
    Ok(())
}

fn show_revert_in_progress(status: &Status<'_>, out: &mut Vec<u8>, color: &[u8]) -> Result<()> {
    match &status.state.revert_head_oid {
        None => status.status_printf_ln(out, color, b"Revert currently in progress."),
        Some(oid) => {
            let short = status.abbreviate(oid, 7)?;
            let text = message([&"You are currently reverting commit " as _, &short as _, &"." as _]);
            status.status_printf_ln(out, color, &text);
        }
    }
    if status.hints {
        if has_unmerged(status) {
            status.status_printf_ln(out, color, b"  (fix conflicts and run \"git revert --continue\")");
        } else if status.state.revert_head_oid.is_none() {
            status.status_printf_ln(out, color, b"  (run \"git revert --continue\" to continue)");
        } else {
            status.status_printf_ln(out, color, b"  (all conflicts fixed: run \"git revert --continue\")");
        }
        status.status_printf_ln(out, color, b"  (use \"git revert --skip\" to skip this patch)");
        status.status_printf_ln(out, color, b"  (use \"git revert --abort\" to cancel the revert operation)");
    }
    print_trailer(status, out);
    Ok(())
}

fn show_bisect_in_progress(status: &Status<'_>, out: &mut Vec<u8>, color: &[u8]) {
    if let Some(from) = &status.state.bisecting_from {
        let text = message([
            &"You are currently bisecting, started from branch '" as _,
            from as _,
            &"'." as _,
        ]);
        status.status_printf_ln(out, color, &text);
    } else {
        status.status_printf_ln(out, color, b"You are currently bisecting.");
    }
    if status.hints {
        status.status_printf_ln(out, color, b"  (use \"git bisect reset\" to get back to the original branch)");
    }
    print_trailer(status, out);
}

fn git_path_display(status: &Status<'_>, git_dir: &std::path::Path, relative: &str) -> Vec<u8> {
    let path = git_dir.join(relative);
    let base = status.repository.setup.directory.as_path();
    let displayed: PathBuf = path.strip_prefix(base).map(PathBuf::from).unwrap_or(path);
    displayed.into_os_string().into_encoded_bytes()
}

fn read_rebase_todolist(status: &Status<'_>, fname: &str) -> Result<Option<Vec<Vec<u8>>>> {
    let path = status.repository.git_dir.join(fname);
    let text = match fs::read(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            let shown = git_path_display(status, &status.repository.git_dir, fname);
            return Err(Error::Fatal(message([
                &"Could not open file " as _,
                &shown.as_slice() as _,
                &" for reading: " as _,
                &crate::error::errno_text(&error).as_bytes() as _,
            ])));
        }
    };
    let mut lines = Vec::new();
    for raw in text.split(|&b| b == b'\n') {
        let line = trim(raw);
        if let Some(formatted) = format_todo_line(status, line)? {
            lines.push(formatted);
        }
    }
    Ok(Some(lines))
}

fn trim(line: &[u8]) -> &[u8] {
    let start = line.iter().position(|&b| !crate::ctype::is_space(b)).unwrap_or(line.len());
    let end = line.iter().rposition(|&b| !crate::ctype::is_space(b)).map_or(start, |at| at + 1);
    &line[start..end.max(start)]
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Todo {
    Pick,
    Revert,
    Edit,
    Reword,
    Fixup,
    Squash,
    Exec,
    Break,
    Label,
    Reset,
    Merge,
    UpdateRef,
    Noop,
    Drop,
    Comment,
}

const TODO_COMMANDS: &[(&[u8], Option<u8>, Todo)] = &[
    (b"pick", Some(b'p'), Todo::Pick),
    (b"revert", None, Todo::Revert),
    (b"edit", Some(b'e'), Todo::Edit),
    (b"reword", Some(b'r'), Todo::Reword),
    (b"fixup", Some(b'f'), Todo::Fixup),
    (b"squash", Some(b's'), Todo::Squash),
    (b"exec", Some(b'x'), Todo::Exec),
    (b"break", Some(b'b'), Todo::Break),
    (b"label", Some(b'l'), Todo::Label),
    (b"reset", Some(b't'), Todo::Reset),
    (b"merge", Some(b'm'), Todo::Merge),
    (b"update-ref", Some(b'u'), Todo::UpdateRef),
    (b"noop", None, Todo::Noop),
    (b"drop", Some(b'd'), Todo::Drop),
];

fn parse_todo(line: &[u8]) -> Option<(Todo, usize)> {
    for &(name, nick, command) in TODO_COMMANDS {
        if let Some(rest) = line.strip_prefix(name)
            && rest.first().is_none_or(|&b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
        {
            return Some((command, name.len()));
        }
        if let Some(nick) = nick
            && line.first() == Some(&nick)
            && line.get(1).is_none_or(|&b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
        {
            return Some((command, 1));
        }
    }
    if line.is_empty() || line[0] == b'\n' || line.starts_with(b"\r\n") {
        return Some((Todo::Comment, 0));
    }
    None
}

fn format_todo_line(status: &Status<'_>, line: &[u8]) -> Result<Option<Vec<u8>>> {
    if line.starts_with(&status.comment_line) {
        return Ok(None);
    }
    let Some((command, mut p)) = parse_todo(line) else {
        return Ok(Some(line.to_vec()));
    };
    if command == Todo::Comment {
        return Ok(None);
    }
    let mut line = line.to_vec();
    match command {
        Todo::Merge => {
            let mut maybe_label = !skip_dash_c(&line, &mut p);
            loop {
                p += line[p.min(line.len())..].iter().take_while(|&&b| b == b' ' || b == b'\t').count();
                if p >= line.len() || (line[p] == b'#' && (p + 1 >= line.len() || crate::ctype::is_space(line[p + 1]))) {
                    break;
                }
                abbrev_oid_in_line(status, &mut line, &mut p, maybe_label)?;
                maybe_label = true;
            }
        }
        Todo::Fixup => {
            skip_dash_c(&line, &mut p);
            abbrev_oid_in_line(status, &mut line, &mut p, false)?;
        }
        Todo::Drop | Todo::Edit | Todo::Pick | Todo::Revert | Todo::Reword | Todo::Squash => {
            abbrev_oid_in_line(status, &mut line, &mut p, false)?;
        }
        Todo::Reset => {
            abbrev_oid_in_line(status, &mut line, &mut p, true)?;
        }
        Todo::Break | Todo::Exec | Todo::Label | Todo::Noop | Todo::UpdateRef | Todo::Comment => {}
    }
    Ok(Some(line))
}

fn skip_dash_c(line: &[u8], p: &mut usize) -> bool {
    let mut at = *p;
    while at < line.len() && (line[at] == b' ' || line[at] == b'\t') {
        at += 1;
    }
    let skipped = line.get(at..).is_some_and(|rest| rest.starts_with(b"-C") || rest.starts_with(b"-c"));
    if skipped {
        at += 2;
    }
    *p = at;
    skipped
}

fn abbrev_oid_in_line(
    status: &Status<'_>,
    line: &mut Vec<u8>,
    p: &mut usize,
    maybe_label: bool,
) -> Result<()> {
    let mut at = *p;
    while at < line.len() && (line[at] == b' ' || line[at] == b'\t') {
        at += 1;
    }
    let start = at;
    while at < line.len() && line[at] != b' ' && line[at] != b'\t' {
        at += 1;
    }
    let end = at;
    let token = line[start..end].to_vec();
    let finish = |p: &mut usize, at: usize| {
        *p = at;
    };
    if token.is_empty() || token.iter().any(|b| !b.is_ascii_hexdigit()) {
        finish(p, end);
        return Ok(());
    }
    if maybe_label {
        let label = [b"refs/rewritten/".as_slice(), &token].concat();
        if matches!(status.refs.resolve(&label)?, Resolution::Found { .. }) {
            finish(p, end);
            return Ok(());
        }
    }
    let oid = if let Some(oid) = Oid::from_hex(status.hash(), &token) {
        Some(oid)
    } else {
        let directory = status.repository.git_dir.as_path();
        let names = ObjectNames::new(
            status.repository,
            status.environment,
            directory,
            status.refs,
            status.odb,
        );
        match names.resolve(&token, &NameOptions { quiet: true, ..NameOptions::default() })? {
            Answer::Found(named) => Some(named.oid),
            _ => None,
        }
    };
    let Some(oid) = oid else {
        finish(p, end);
        return Ok(());
    };
    let abbrev = status.abbreviate(&oid, 7)?;
    if !token.starts_with(&abbrev) {
        finish(p, end);
        return Ok(());
    }
    let new_end = start + abbrev.len();
    line.drain(new_end..end);
    finish(p, new_end);
    Ok(())
}

fn show_rebase_information(status: &Status<'_>, out: &mut Vec<u8>, color: &[u8]) -> Result<()> {
    if !status.state.rebase_interactive_in_progress {
        return Ok(());
    }
    let done = read_rebase_todolist(status, "rebase-merge/done")?.unwrap_or_default();
    let todo = read_rebase_todolist(status, "rebase-merge/git-rebase-todo")?;
    if done.is_empty() {
        status.status_printf_ln(out, color, b"No commands done.");
    } else {
        let text = if done.len() == 1 {
            format!("Last command done ({} command done):", done.len())
        } else {
            format!("Last commands done ({} commands done):", done.len())
        };
        status.status_printf_ln(out, color, text.as_bytes());
        let start = done.len().saturating_sub(2);
        for line in &done[start..] {
            let mut text = b"   ".to_vec();
            text.extend_from_slice(line);
            status.status_printf_ln(out, color, &text);
        }
        if done.len() > 2 && status.hints {
            let path = git_path_display(status, &status.repository.git_dir, "rebase-merge/done");
            let mut text = b"  (see more in file ".to_vec();
            text.extend_from_slice(&path);
            text.push(b')');
            status.status_printf_ln(out, color, &text);
        }
    }
    match todo {
        None => status.status_printf_ln(out, color, b"git-rebase-todo is missing."),
        Some(todo) if todo.is_empty() => {
            status.status_printf_ln(out, color, b"No commands remaining.");
        }
        Some(todo) => {
            let text = if todo.len() == 1 {
                format!("Next command to do ({} remaining command):", todo.len())
            } else {
                format!("Next commands to do ({} remaining commands):", todo.len())
            };
            status.status_printf_ln(out, color, text.as_bytes());
            for line in todo.iter().take(2) {
                let mut text = b"   ".to_vec();
                text.extend_from_slice(line);
                status.status_printf_ln(out, color, &text);
            }
            if status.hints {
                status.status_printf_ln(out, color, b"  (use \"git rebase --edit-todo\" to view and edit)");
            }
        }
    }
    Ok(())
}

fn print_verbose(status: &mut Status<'_>, out: &mut Vec<u8>) -> Result<()> {
    let Some(index) = status.index.clone() else { return Ok(()) };
    let header = status.color(HEADER);
    let mut options = crate::diff::Options::new();
    options.output_format = crate::diff::DIFF_FORMAT_PATCH;
    options.allow_textconv = true;
    let read = options.read_config(&status.repository.config, status.environment);
    options.report_pending(status.odb.notices());
    read?;
    options.set_runtime(status.environment, status.repository, status.odb.notices())?;
    options.detect_rename = match status.detect_rename {
        value if value >= 0 => u8::try_from(value).unwrap_or(1),
        _ => 1,
    };
    if status.rename_limit >= 0 {
        options.rename_limit = status.rename_limit;
    } else if options.rename_limit < 0 {
        options.rename_limit = status
            .repository
            .config
            .integer("diff.renamelimit")?
            .unwrap_or(1000);
    }
    if status.rename_score >= 0 {
        options.rename_score = status.rename_score;
    }
    options.pathspec = status.pathspec.clone();
    options.finalize(status.hash(), &status.repository.config)?;
    let mut attributes = crate::attributes::Attributes::load(
        status.environment,
        &status.repository.config,
        status.repository.work_tree.as_deref(),
        Some(&status.repository.common_dir),
    )?;
    if status.repository.work_tree.is_none()
        && !status.repository.config.flag("core.bare")?.unwrap_or(false)
    {
        attributes.set_direction(crate::attributes::Direction::Index);
    }
    let diff_env = crate::diff::DiffEnv {
        odb: status.odb,
        config: &status.repository.config,
        attributes: Some(&attributes),
        sources: crate::attributes::Sources {
            repository: Some(status.repository),
            odb: Some(status.odb),
            index: Some(&index),
        },
        quote_path: status.quote_path_fully,
        ellipsis: false,
    };
    if status.verbose > 1 && status.committable {
        if status.display_comment_prefix {
            print_trailer(status, out);
        }
        status.status_printf_ln(out, &header, b"Changes to be committed:");
        options.src_prefix = b"c/".to_vec();
        options.dst_prefix = b"i/".to_vec();
    }
    let tree_oid = if status.is_initial {
        crate::object::hash_object(status.hash(), crate::object::ObjectKind::Tree, b"")?
    } else {
        status.oid_commit.unwrap_or_else(|| Oid::null(status.hash()))
    };
    let flags = crate::diff_lib::DiffIndexOptions {
        cached: true,
        match_missing: false,
        ita_invisible_in_index: true,
        combine_merges: false,
    };
    crate::diff_lib::run_diff_index(
        status.repository,
        status.environment,
        status.odb,
        &index,
        &tree_oid,
        status.reference.as_slice(),
        &flags,
        &mut options,
        &diff_env,
        out,
    )?;
    if status.verbose > 1 {
        let mut dirty_submodules = false;
        let mut worktree_changes = false;
        for data in status.change.values() {
            if data.worktree_status == 0 || data.worktree_status == diff::STATUS_UNMERGED {
                continue;
            }
            worktree_changes = true;
            if data.dirty_submodule != 0 {
                dirty_submodules = true;
            }
        }
        let _ = dirty_submodules;
        if worktree_changes {
            status.status_printf_ln(out, &header, b"--------------------------------------------------");
            status.status_printf_ln(out, &header, b"Changes not staged for commit:");
            let mut worktree_options = crate::diff::Options::new();
            worktree_options.output_format = crate::diff::DIFF_FORMAT_PATCH;
            let read = worktree_options.read_config(&status.repository.config, status.environment);
            worktree_options.report_pending(status.odb.notices());
            read?;
            worktree_options
                .set_runtime(status.environment, status.repository, status.odb.notices())?;
            worktree_options.src_prefix = b"i/".to_vec();
            worktree_options.dst_prefix = b"w/".to_vec();
            worktree_options.pathspec = status.pathspec.clone();
            worktree_options.finalize(status.hash(), &status.repository.config)?;
            let worktree = crate::index::Worktree::open(status.repository, status.environment, status.odb)?;
            worktree.begin_transaction()?;
            let mut pairs = Vec::new();
            let entries = super::collect::expanded_entries(status, &index)?;
            for entry in &entries {
                if entry.stage != crate::index::Stage::Merged || entry.skip_worktree || entry.mode.is_directory() {
                    continue;
                }
                let attrs = crate::pathspec::AttrLookup {
                    attributes: &attributes,
                    sources: crate::attributes::Sources {
                        repository: Some(status.repository),
                        odb: Some(status.odb),
                        index: Some(&index),
                    },
                };
                if !status
                    .pathspec
                    .match_pathspec_with_attrs(&entry.path, 0, None, false, Some(attrs))?
                    .is_matched()
                {
                    continue;
                }
                let meta = match worktree.lstat(&entry.path) {
                    Ok(meta) => meta,
                    Err(_) => continue,
                };
                if worktree.matches(&index, entry, &meta, crate::index::Trust::Marks)? {
                    continue;
                }
                let new_mode = worktree.mode(Some(entry), &meta);
                let oid = worktree.hash_file(&index, &entry.path, &meta, crate::index::Storage::Write)?;
                let one = crate::diff::FileSpec::present(entry.path.clone(), entry.mode, entry.oid);
                let two = crate::diff::FileSpec::present(entry.path.clone(), new_mode, oid);
                pairs.push(crate::diff::FilePair::new(one, two));
            }
            let mut probe = worktree_options.clone();
            probe.output_format = crate::diff::DIFF_FORMAT_PATCH;
            let tmp_env = crate::diff::DiffEnv {
                sources: crate::attributes::Sources {
                    repository: Some(status.repository),
                    odb: Some(status.odb),
                    index: Some(&index),
                },
                ..diff_env
            };
            crate::diffcore::resolve_rename_copy(&mut pairs);
            let result = crate::diff::flush(&mut probe, &pairs, &tmp_env, out);
            worktree.abort_transaction();
            result?;
        }
    }
    Ok(())
}
