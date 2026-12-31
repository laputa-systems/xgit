//! Generates the `git log -p` output that `range-diff` normalizes into patches.
//!
//! Mirrors the fixed invocation in upstream `range-diff.c` `read_patches`:
//! `git log --no-color -p --reverse --date-order --decorate=no --no-prefix
//! --submodule=short --output-indicator-new=> --output-indicator-old=<
//! --output-indicator-context=# --no-abbrev-commit --pretty=medium
//! --show-notes-by-default [--no-merges] <range> [log arguments]`.

use std::os::unix::ffi::OsStrExt as _;

use crate::attributes::{Attributes, Direction};
use crate::date::{self, DateMode};
use crate::diff::{self, Options as DiffOptions};
use crate::index::Index;
use crate::log_tree::{LogTree, LogTreeOptions};
use crate::notes::{self, DisplayOptions, Notes};
use crate::object_name::ObjectNames;
use crate::pathspec::{self, Magic, ParseOptions, Pathspec};
use crate::pretty::{self, CommitFormat, PrettyCommit};
use crate::revwalk::{Revision, SortOrder};
use crate::{Error, Result};

use super::Request;

#[derive(Clone, Debug)]
pub enum NoteArg {
    NoNotes,
    Default,
    Ref(Vec<u8>),
}

pub struct LogOptions<'a> {
    pub notes: &'a [NoteArg],
    pub diff_merges: Option<&'a [u8]>,
    pub paths: &'a [Vec<u8>],
    pub extra_revisions: &'a [Vec<u8>],
}

struct MergeModes {
    separate: bool,
    first_parent: bool,
    combine: bool,
    dense_combined: bool,
    need_diff: bool,
}

fn merge_modes(style: Option<&[u8]>) -> Result<MergeModes> {
    let mut modes = MergeModes {
        separate: false,
        first_parent: false,
        combine: false,
        dense_combined: false,
        need_diff: false,
    };
    let Some(style) = style else { return Ok(modes) };
    match style {
        b"off" | b"none" => {}
        b"separate" | b"m" | b"on" => {
            modes.separate = true;
            modes.need_diff = true;
        }
        b"1" | b"first-parent" => {
            modes.separate = true;
            modes.first_parent = true;
            modes.need_diff = true;
        }
        b"c" | b"combined" => {
            modes.combine = true;
            modes.need_diff = true;
        }
        b"cc" | b"dense-combined" => {
            modes.combine = true;
            modes.dense_combined = true;
            modes.need_diff = true;
        }
        b"r" | b"remerge" => {
            return Err(Error::Unsupported(b"--diff-merges=remerge".to_vec()));
        }
        other => {
            return Err(Error::Fatal(
                [b"invalid value for '--diff-merges': '".as_slice(), other, b"'"].concat(),
            ));
        }
    }
    Ok(modes)
}

fn pathspec_for(
    request: &Request<'_>,
    paths: &[Vec<u8>],
) -> Result<Pathspec> {
    if paths.is_empty() {
        return Ok(Pathspec::default());
    }
    let prefix = request.repository.prefix(request.directory);
    let parse_options = ParseOptions {
        flags: pathspec::ParseFlags::default(),
        globals: pathspec::Global::from_environment(request.environment)?,
        prefix: prefix.as_ref().map(|value| value.as_os_str().as_bytes()),
        work_tree: request.repository.work_tree.as_deref(),
        git_dir: Some(request.repository.git_dir.as_path()),
    };
    let refs: Vec<&[u8]> = paths.iter().map(Vec::as_slice).collect();
    let mut pathspec = Pathspec::parse(&parse_options, Magic::NONE, &refs)?;
    pathspec.recursive = true;
    Ok(pathspec)
}

pub fn run_log(
    request: &Request<'_>,
    range: &[u8],
    options: &LogOptions<'_>,
) -> Result<Vec<u8>> {
    let include_merges = options.diff_merges.is_some();
    let modes = merge_modes(options.diff_merges)?;

    let mut revision = Revision::new(
        request.odb,
        request.repository,
        request.environment,
        request.directory,
        request.refs,
        request.config,
    );
    revision.options_mut().sort_order = SortOrder::CommitDate;
    if !include_merges {
        revision.options_mut().max_parents = 1;
    }
    if modes.separate {
        revision.options_mut().simplify_history = false;
    }

    let pathspec = pathspec_for(request, options.paths)?;
    let has_paths = !pathspec.items.is_empty();
    if has_paths {
        revision.options_mut().prune = true;
        revision.set_prune_data(pathspec.clone());
    }
    if !revision.add_revision_arg(range, 0)? {
        return Err(Error::Fatal([b"bad revision '".as_slice(), range, b"'"].concat()));
    }
    for extra in options.extra_revisions {
        if !revision.add_revision_arg(extra, 0)? {
            return Err(Error::Fatal([b"bad revision '".as_slice(), extra, b"'"].concat()));
        }
    }

    let mut display = DisplayOptions::new();
    let mut show_notes = false;
    let mut show_notes_given = false;
    for note in options.notes {
        match note {
            NoteArg::NoNotes => {
                display.disable(&mut show_notes);
                show_notes_given = true;
            }
            NoteArg::Default => {
                display.enable_default(&mut show_notes);
                show_notes_given = true;
            }
            NoteArg::Ref(reference) => {
                display.enable_ref(&mut show_notes, reference);
                show_notes_given = true;
            }
        }
    }
    if !show_notes_given {
        display.enable_default(&mut show_notes);
    }

    let mut diff = DiffOptions::new();
    diff.read_config(request.config, request.environment)?;
    diff.recursive = true;
    diff.allow_textconv = true;
    diff.set_runtime(request.environment, request.repository, request.odb.notices())?;
    diff.set_no_prefix();
    diff.color = false;
    diff.submodule_log = false;
    diff.submodule_diff = false;
    diff.output_indicators = [b'>', b'<', b'#'];
    diff.output_format = diff::DIFF_FORMAT_PATCH;
    let configured = pretty::configured_abbrev(request.config, None)?;
    let hex_len = request.odb.hash().hex_len();
    diff.abbrev = if configured < 0 {
        diff::DEFAULT_ABBREV
    } else if configured as usize >= hex_len {
        hex_len
    } else {
        configured as usize
    };
    if has_paths {
        diff.pathspec = pathspec;
    }
    diff.finalize(request.odb.hash(), request.config)?;

    let format = pretty::parse_format(Some(b"medium"), request.config)?;
    let output_encoding = pretty::output_encoding(request.config, None)?;
    let show_root_diff = request.config.flag("log.showroot")?.unwrap_or(true);
    let show_signature = request.config.flag("log.showsignature")?.unwrap_or(false);

    let attributes = Attributes::load(
        request.environment,
        request.config,
        request.repository.work_tree.as_deref(),
        Some(&request.repository.common_dir),
    )?;
    let mut attributes = attributes;
    if request.repository.work_tree.is_none()
        && !request.config.flag("core.bare")?.unwrap_or(false)
    {
        attributes.set_direction(Direction::Index);
    }
    let index = Index::read(
        &Index::path(request.repository, request.environment, request.directory),
        request.odb.hash(),
        request.odb.notices(),
    )?;
    let names = ObjectNames::new(
        request.repository,
        request.environment,
        request.directory,
        request.refs,
        request.odb,
    );
    let notes = if show_notes {
        Some(Notes::new(
            request.repository,
            request.environment,
            request.refs,
            request.odb,
            request.directory,
        )?)
    } else {
        None
    };
    let display_notes = match notes.as_ref() {
        Some(notes) => Some(notes::load_display_notes(notes, Some(&display))?),
        None => None,
    };

    let log_options = LogTreeOptions {
        format: CommitFormat::Medium,
        user_format: Vec::new(),
        use_terminator: false,
        verbose_header: true,
        abbrev_commit: false,
        abbrev: None,
        print_parents: false,
        children: false,
        show_decorations: false,
        decoration_full: false,
        show_source: false,
        show_signature,
        use_color: false,
        date_mode: DateMode::default(),
        date_mode_explicit: false,
        expand_tabs_in_log: format.expand_tabs_default,
        output_encoding: output_encoding.clone(),
        line_termination: b'\n',
        always_show_header: true,
        show_root_diff,
        diff,
        diff_enabled: true,
        no_commit_id: false,
        show_log_size: false,
        left_right: false,
        cherry_mark: false,
        graph: false,
        track_linear: false,
        break_bar: Vec::new(),
        combine_merges: modes.combine,
        dense_combined_merges: modes.dense_combined,
        separate_merges: modes.separate,
        first_parent_merges: modes.first_parent,
        combined_all_paths: false,
        graph_indent: true,
        graph_max_lanes: 0,
        follow_renames: false,
        follow_merges: false,
        subject_prefix: b"PATCH".to_vec(),
        show_notes,
        merges_need_diff: modes.need_diff,
    };
    let mut tree = LogTree::new(
        log_options,
        request.repository,
        request.environment,
        request.directory,
        request.refs,
        request.odb,
        &names,
        request.config,
        None,
        None,
        None,
        None,
        notes.as_ref(),
        display_notes,
        &attributes,
        Some(&index),
        date::now(request.environment),
    )?;

    revision.prepare()?;
    let mut commits = Vec::new();
    while let Some(commit) = revision.next_commit()? {
        commits.push(commit);
    }
    commits.reverse();
    let mut out = Vec::new();
    for rev in &commits {
        if !include_merges && rev.parents.len() > 1 {
            continue;
        }
        let mut pretty = PrettyCommit::load(request.odb, rev.oid, rev.flags)?;
        pretty.parents = rev.parents.clone();
        pretty.tree = rev.tree;
        pretty.children = rev.children.clone();
        tree.show_commit(&pretty, &mut out)?;
    }
    Ok(out)
}
