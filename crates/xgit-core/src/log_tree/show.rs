//! The commit and diff walk of `log-tree.c`.

use std::collections::HashMap;

use crate::attributes::Attributes;
use crate::config::Config;
use crate::date::DateMode;
use crate::diff::{self, Options as DiffOptions};
use crate::diffcore;
use crate::environment::Environment;
use crate::grep::GrepOptions;
use crate::index::Index;
use crate::log_tree::{
    diff_color, format_decorations, DecorationOptions, Decorations,
};
use crate::mailmap::Mailmap;
use crate::object::ObjectKind;
use crate::object_name::ObjectNames;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::pretty::{
    self, CommitFormat, PrettyCommit, PrettyContext, ReflogView,
};
use crate::refs::Refs;
use crate::repository::Repository;
use crate::{Error, Result};

#[derive(Clone, Debug)]
pub struct LogTreeOptions {
    pub format: CommitFormat,
    pub user_format: Vec<u8>,
    pub use_terminator: bool,
    pub verbose_header: bool,
    pub abbrev_commit: bool,
    /// `None` asks `core.abbrev`; `Some(0)` is `--no-abbrev`.
    pub abbrev: Option<usize>,
    pub print_parents: bool,
    pub children: bool,
    pub show_decorations: bool,
    pub decoration_full: bool,
    pub show_source: bool,
    pub show_signature: bool,
    pub use_color: bool,
    pub date_mode: DateMode,
    pub date_mode_explicit: bool,
    pub expand_tabs_in_log: usize,
    pub output_encoding: Vec<u8>,
    pub line_termination: u8,
    pub always_show_header: bool,
    pub show_root_diff: bool,
    pub diff: DiffOptions,
    pub diff_enabled: bool,
    pub no_commit_id: bool,
    pub show_log_size: bool,
    pub left_right: bool,
    pub cherry_mark: bool,
    pub graph: bool,
    pub track_linear: bool,
    pub break_bar: Vec<u8>,
    pub combine_merges: bool,
    pub dense_combined_merges: bool,
    pub separate_merges: bool,
    pub first_parent_merges: bool,
    pub combined_all_paths: bool,
    pub graph_indent: bool,
    pub graph_max_lanes: i64,
}

impl Default for LogTreeOptions {
    fn default() -> Self {
        Self {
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
            show_signature: false,
            use_color: false,
            date_mode: DateMode::default(),
            date_mode_explicit: false,
            expand_tabs_in_log: 0,
            output_encoding: b"UTF-8".to_vec(),
            line_termination: b'\n',
            always_show_header: true,
            show_root_diff: true,
            diff: DiffOptions::default(),
            diff_enabled: false,
            no_commit_id: false,
            show_log_size: false,
            left_right: false,
            cherry_mark: false,
            graph: false,
            track_linear: false,
            break_bar: Vec::new(),
            combine_merges: false,
            dense_combined_merges: false,
            separate_merges: false,
            first_parent_merges: false,
            combined_all_paths: false,
            graph_indent: true,
            graph_max_lanes: 0,
        }
    }
}

pub struct LogTree<'a> {
    pub options: LogTreeOptions,
    pub repository: &'a Repository,
    pub environment: &'a Environment,
    pub directory: &'a std::path::Path,
    pub refs: &'a Refs,
    pub odb: &'a Odb,
    pub names: &'a ObjectNames<'a>,
    pub config: &'a Config,
    pub mailmap: Option<&'a Mailmap>,
    pub decorations: Option<&'a Decorations>,
    pub sources: Option<&'a HashMap<Oid, Vec<u8>>>,
    pub grep: Option<&'a GrepOptions>,
    pub attributes: &'a Attributes,
    pub index: Option<&'a Index>,
    pub now: i64,
    pub shown_one: bool,
    pub missing_newline: bool,
    pub shown_dashes: bool,
    pub rev_nr: usize,
    pub rev_total: usize,
    pub max_depth: i64,
    pub linear: bool,
    pub graph: Option<crate::graph::Graph>,
    pub shown_diff: bool,
}

impl<'a> LogTree<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        options: LogTreeOptions,
        repository: &'a Repository,
        environment: &'a Environment,
        directory: &'a std::path::Path,
        refs: &'a Refs,
        odb: &'a Odb,
        names: &'a ObjectNames<'a>,
        config: &'a Config,
        mailmap: Option<&'a Mailmap>,
        decorations: Option<&'a Decorations>,
        sources: Option<&'a HashMap<Oid, Vec<u8>>>,
        grep: Option<&'a GrepOptions>,
        attributes: &'a Attributes,
        index: Option<&'a Index>,
        now: i64,
    ) -> Result<Self> {
        let max_depth = config.integer("core.maxtreedepth")?.unwrap_or(2048);
        Ok(Self {
            options,
            repository,
            environment,
            directory,
            refs,
            odb,
            names,
            config,
            mailmap,
            decorations,
            sources,
            grep,
            attributes,
            index,
            now,
            shown_one: false,
            missing_newline: false,
            shown_dashes: false,
            rev_nr: 0,
            rev_total: 0,
            max_depth,
            linear: true,
            graph: None,
            shown_diff: false,
        })
    }

    fn abbrev_len(&self, oid: Oid) -> Result<usize> {
        match self.options.abbrev {
            Some(0) => Ok(oid.kind().hex_len()),
            Some(digits) => Ok(self.odb.unique_digits(&oid, digits.clamp(4, oid.kind().hex_len()))?),
            None => Ok(self.default_digits(oid)?),
        }
    }

    fn default_digits(&self, oid: Oid) -> Result<usize> {
        let default = self.config.string("core.abbrev")?;
        if let Some(value) = default {
            if value.eq_ignore_ascii_case(b"auto") {
                return Ok(self.odb.unique_digits(&oid, 7)?);
            }
            if let Some(flag) = crate::config::parse_bool(value)
                && !flag
            {
                return Ok(oid.kind().hex_len());
            }
            if let Some(number) = crate::config::parse_integer(value) {
                let digits = number.clamp(4, oid.kind().hex_len() as i64) as usize;
                return Ok(self.odb.unique_digits(&oid, digits)?);
            }
        }
        Ok(self.odb.unique_digits(&oid, 7)?)
    }

    fn format_oid(&self, oid: Oid, abbrev_commit: bool) -> Result<Vec<u8>> {
        if !abbrev_commit {
            return Ok(oid.to_string().into_bytes());
        }
        let digits = self.abbrev_len(oid)?;
        let full = oid.to_string();
        Ok(full.as_bytes()[..digits.min(full.len())].to_vec())
    }

    fn pretty_context(&self) -> PrettyContext<'_> {
        PrettyContext {
            format: self.options.format,
            user_format: &self.options.user_format,
            date_mode: self.options.date_mode.clone(),
            date_mode_explicit: self.options.date_mode_explicit,
            abbrev: self.options.abbrev.unwrap_or(7),
            use_color: self.options.use_color,
            expand_tabs_in_log: self.options.expand_tabs_in_log,
            output_encoding: self.options.output_encoding.clone(),
            graph_width: self.graph.as_ref().map_or(0, |graph| graph.width()),
            mailmap: self.mailmap,
            decorations: self.decorations,
            decoration_full: self.options.decoration_full,
            sources: self.sources,
            grep: self.grep,
            config: self.config,
            repository: self.repository,
            environment: self.environment,
            directory: self.directory,
            odb: self.odb,
            refs: self.refs,
            names: self.names,
            now: self.now,
            rev_nr: Some((self.rev_nr, self.rev_total)),
            shows_signature: self.options.show_signature,
        }
    }

    fn write_decorations(&self, oid: Oid, out: &mut Vec<u8>) {
        if self.options.show_source
            && let Some(sources) = self.sources
            && let Some(source) = sources.get(&oid)
            && !source.is_empty()
        {
            out.push(b'\t');
            out.extend_from_slice(source);
        }
        if !self.options.show_decorations {
            return;
        }
        format_decorations(
            out,
            oid,
            self.decorations,
            self.options.decoration_full,
            self.options.use_color,
            self.config,
            &DecorationOptions::default(),
            self.refs,
        );
    }

    fn show_log(&mut self, commit: &PrettyCommit, out: &mut Vec<u8>) -> Result<()> {
        if self.shown_one && !self.options.use_terminator {
            if self.options.line_termination == b'\n' && !self.missing_newline {
                self.graph_show_padding(out);
            }
            out.push(self.options.line_termination);
        }
        self.shown_one = true;
        self.graph_show_commit(out);
        let format = self.options.format;
        if format.is_mail() {
            let mut line = b"From ".to_vec();
            line.extend_from_slice(commit.oid.to_string().as_bytes());
            line.extend_from_slice(b" Mon Sep 17 00:00:00 2001\n");
            out.extend_from_slice(&line);
            self.graph_show_oneline(out);
        } else if format != CommitFormat::UserFormat {
            out.extend_from_slice(&diff_color(self.config, self.options.use_color, b"commit"));
            if format != CommitFormat::Oneline {
                out.extend_from_slice(b"commit ");
            }
            if !self.options.graph {
                let mark = pretty::revision_mark(
                    commit.flags,
                    self.options.graph,
                    self.options.left_right,
                    self.options.cherry_mark,
                );
                if !mark.is_empty() {
                    out.extend_from_slice(mark);
                    out.push(b' ');
                }
            }
            let abbrev_commit = self.options.abbrev_commit;
            out.extend_from_slice(&self.format_oid(commit.oid, abbrev_commit)?);
            if self.options.print_parents {
                for parent in &commit.parents {
                    out.push(b' ');
                    out.extend_from_slice(&self.format_oid(*parent, abbrev_commit)?);
                }
            }
            if self.options.children {
                for child in &commit.children {
                    out.push(b' ');
                    out.extend_from_slice(&self.format_oid(*child, abbrev_commit)?);
                }
            }
            out.extend_from_slice(&diff_color(self.config, self.options.use_color, b"reset"));
            self.write_decorations(commit.oid, out);
            if format == CommitFormat::Oneline {
                out.push(b' ');
            } else {
                out.push(b'\n');
                self.graph_show_oneline(out);
            }
            if let Some(reflog) = &commit.reflog {
                self.show_reflog_message(reflog, out);
                if format == CommitFormat::Oneline {
                    return Ok(());
                }
            }
        }
        if self.options.show_signature {
            return Err(Error::Unsupported(
                b"--show-signature needs the gpg module".to_vec(),
            ));
        }
        if self.options.show_log_size {
            out.extend_from_slice(b"log size 0\n");
            self.graph_show_oneline(out);
        }
        let mut msgbuf = Vec::new();
        {
            let context = self.pretty_context();
            pretty::render_commit(&context, commit, &mut msgbuf)?;
        }
        self.missing_newline = msgbuf.last() != Some(&b'\n');
        if self.options.show_log_size {
            let text = format!("log size {}\n", msgbuf.len());
            msgbuf = [text.into_bytes(), msgbuf].concat();
        }
        self.graph_show_commit_msg(out, &msgbuf);
        if self.options.use_terminator && !(format == CommitFormat::UserFormat && self.options.user_format.is_empty()) {
            if !self.missing_newline {
                self.graph_show_padding(out);
            }
            out.push(self.options.line_termination);
        }
        Ok(())
    }

    fn show_reflog_message(&self, reflog: &ReflogView, out: &mut Vec<u8>) {
        let mut selector = reflog.display_ref.clone();
        selector.extend_from_slice(b"@{");
        if reflog.selector_is_date {
            if let Ok(text) = crate::date::show_date(
                reflog.entry.time,
                reflog.entry.zone,
                &self.options.date_mode,
                self.now,
            ) {
                selector.extend_from_slice(&text);
            }
        } else {
            selector.extend_from_slice(reflog.selector_index.to_string().as_bytes());
        }
        selector.push(b'}');
        let mut msg = reflog.entry.message.clone();
        if msg.last() == Some(&b'\n') {
            msg.pop();
        }
        if self.options.format == CommitFormat::Oneline {
            out.extend_from_slice(&selector);
            out.extend_from_slice(b": ");
            out.extend_from_slice(&msg);
            out.push(b'\n');
        } else {
            out.extend_from_slice(b"Reflog: ");
            out.extend_from_slice(&selector);
            out.extend_from_slice(b" (");
            out.extend_from_slice(&reflog.entry.committer);
            out.extend_from_slice(b")\nReflog message: ");
            out.extend_from_slice(&msg);
            out.push(b'\n');
        }
    }

    fn line_prefix(&self, out: &mut Vec<u8>) {
        if !self.options.diff.line_prefix.is_empty() {
            out.extend_from_slice(&self.options.diff.line_prefix);
        }
    }

    fn graph_show_commit(&mut self, out: &mut Vec<u8>) {
        self.line_prefix(out);
        let prefix = self.options.diff.line_prefix.clone();
        let Some(graph) = self.graph.as_mut() else { return };
        if graph.is_finished() {
            if !prefix.is_empty() {
                out.extend_from_slice(&prefix);
            }
            graph.padding_line(out);
            return;
        }
        let mut shown = false;
        while !shown && !graph.is_finished() {
            shown = graph.next_line(out);
            if !shown {
                out.push(b'\n');
                if !prefix.is_empty() {
                    out.extend_from_slice(&prefix);
                }
            }
        }
    }

    fn graph_show_oneline(&mut self, out: &mut Vec<u8>) {
        self.line_prefix(out);
        if let Some(graph) = self.graph.as_mut() {
            graph.next_line(out);
        }
    }

    fn graph_show_padding(&mut self, out: &mut Vec<u8>) {
        self.line_prefix(out);
        if let Some(graph) = self.graph.as_mut() {
            graph.padding_line(out);
        }
    }

    fn graph_show_remainder(&mut self, out: &mut Vec<u8>) {
        let prefix = self.options.diff.line_prefix.clone();
        if !prefix.is_empty() {
            out.extend_from_slice(&prefix);
        }
        let Some(graph) = self.graph.as_mut() else { return };
        if graph.is_finished() {
            return;
        }
        loop {
            graph.next_line(out);
            if !graph.is_finished() {
                out.push(b'\n');
                if !prefix.is_empty() {
                    out.extend_from_slice(&prefix);
                }
            } else {
                break;
            }
        }
    }

    fn graph_show_commit_msg(&mut self, out: &mut Vec<u8>, msg: &[u8]) {
        let mut at = 0usize;
        while at < msg.len() {
            match msg[at..].iter().position(|&byte| byte == b'\n') {
                Some(offset) => {
                    let end = at + offset + 1;
                    out.extend_from_slice(&msg[at..end]);
                    at = end;
                    if at < msg.len() {
                        self.graph_show_oneline(out);
                    }
                }
                None => {
                    out.extend_from_slice(&msg[at..]);
                    break;
                }
            }
        }
        if self.graph.is_none() {
            return;
        }
        let newline_terminated = msg.last() == Some(&b'\n');
        let finished = self.graph.as_ref().is_some_and(|graph| graph.is_finished());
        if !finished {
            if !newline_terminated {
                out.push(b'\n');
            }
            self.graph_show_remainder(out);
            if newline_terminated {
                out.push(b'\n');
            }
        }
    }

    fn parent_tree(&self, oid: Oid) -> Result<Option<Oid>> {
        let Some((_, object)) = self.odb.read_peeled(&oid, ObjectKind::Commit)? else {
            return Ok(None);
        };
        let headers = crate::commit_object::Headers::parse(&oid, &object.data)?;
        Ok(Some(headers.tree))
    }

    fn diff_pairs(&mut self, old_tree: Option<Oid>, new_tree: Option<Oid>) -> Result<Vec<diff::FilePair>> {
        let mut pairs = Vec::new();
        diff::diff_trees(
            self.odb,
            &mut pairs,
            old_tree,
            new_tree,
            b"",
            &mut self.options.diff,
            self.max_depth,
        )?;
        diffcore::standard(&mut self.options.diff, &mut pairs, self.odb)?;
        Ok(pairs)
    }

    fn flush_pairs(&mut self, pairs: &[diff::FilePair], out: &mut Vec<u8>) -> Result<()> {
        let sources = crate::attributes::Sources {
            repository: Some(self.repository),
            odb: Some(self.odb),
            index: self.index,
        };
        let quote_path = self.config.flag("core.quotepath")?.unwrap_or(true);
        let env = diff::DiffEnv {
            odb: self.odb,
            config: self.config,
            attributes: Some(self.attributes),
            sources,
            quote_path,
            ellipsis: false,
        };
        if self.options.graph {
            let saved_prefix = std::mem::take(&mut self.options.diff.line_prefix);
            let mut scratch = Vec::new();
            diff::flush(&mut self.options.diff, pairs, &env, &mut scratch)?;
            self.options.diff.line_prefix = saved_prefix.clone();
            let mut padding = Vec::new();
            if let Some(graph) = self.graph.as_mut() {
                graph.padding_line(&mut padding);
            }
            let mut combined = saved_prefix;
            combined.extend_from_slice(&padding);
            for line in scratch.split_inclusive(|&byte| byte == b'\n') {
                out.extend_from_slice(&combined);
                out.extend_from_slice(line);
            }
        } else {
            diff::flush(&mut self.options.diff, pairs, &env, out)?;
        }
        Ok(())
    }


    fn log_tree_diff_flush(&mut self, pairs: &[diff::FilePair], out: &mut Vec<u8>) -> Result<bool> {
        self.shown_dashes = false;
        if pairs.is_empty() {
            return Ok(false);
        }
        if !self.options.no_commit_id {
            // The header is shown by the caller before flushing.
        }
        let format = self.options.format;
        if self.options.verbose_header
            && format != CommitFormat::Oneline
            && self.options.diff.output_format & !diff::DIFF_FORMAT_NO_OUTPUT != 0
            && !(format == CommitFormat::UserFormat && self.options.user_format.is_empty())
        {
            if self.options.graph {
                out.extend_from_slice(&self.options.diff.line_prefix);
                let mut padding = Vec::new();
                if let Some(graph) = self.graph.as_mut() {
                    graph.padding_line(&mut padding);
                }
                out.extend_from_slice(&padding);
            } else {
                out.extend_from_slice(&self.options.diff.line_prefix);
            }
            let pch = diff::DIFF_FORMAT_DIFFSTAT | diff::DIFF_FORMAT_PATCH;
            if self.options.diff.output_format & pch == pch && !self.shown_dashes {
                out.extend_from_slice(b"---");
            }
            out.push(b'\n');
        }
        self.flush_pairs(pairs, out)?;
        Ok(true)
    }

    fn combined_diff(
        &mut self,
        commit: &PrettyCommit,
        parents: &[Oid],
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        if parents.is_empty() {
            return Ok(false);
        }
        if self.options.diff.pickaxe.is_some() {
            return Err(Error::fatal(
                "combined diff and '--ignore-matching-lines' cannot be used together",
            ));
        }
        self.show_log(commit, out)?;
        if self.options.verbose_header
            && self.options.diff.output_format != 0
            && self.options.diff.output_format != diff::DIFF_FORMAT_NO_OUTPUT
            && !(self.options.format == CommitFormat::UserFormat
                && self.options.user_format.is_empty())
        {
            out.extend_from_slice(&self.options.diff.line_prefix);
            out.push(self.options.diff.line_termination);
        }
        let output_format = self.options.diff.output_format;
        let recursive = self.options.diff.recursive;
        self.options.diff.recursive = true;
        let mut paths: Vec<diff::combine::CombinedPath> = Vec::new();
        let mut any = false;
        for (index, parent) in parents.iter().enumerate() {
            let Some(parent_tree) = self.parent_tree(*parent)? else { continue };
            let stat_opt = output_format & diff::STAT_FORMAT_MASK;
            if index == 0 && stat_opt != 0 {
                self.options.diff.output_format = stat_opt;
            } else {
                self.options.diff.output_format = diff::DIFF_FORMAT_NO_OUTPUT;
            }
            let pairs = self.diff_pairs(Some(parent_tree), Some(commit.tree))?;
            diff::combine::intersect_paths(
                &mut paths,
                &pairs,
                index,
                parents.len(),
                self.options.combined_all_paths,
                self.odb.hash(),
            );
            if !pairs.is_empty() {
                self.flush_pairs(&pairs, out)?;
                any = true;
            }
        }
        self.options.diff.output_format = output_format;
        self.options.diff.recursive = recursive;
        if paths.is_empty() {
            return Ok(any);
        }
        let mut needsep = false;
        if output_format
            & (diff::DIFF_FORMAT_RAW | diff::DIFF_FORMAT_NAME | diff::DIFF_FORMAT_NAME_STATUS)
            != 0
        {
            let sources = crate::attributes::Sources {
                repository: Some(self.repository),
                odb: Some(self.odb),
                index: self.index,
            };
            let quote_path = self.config.flag("core.quotepath")?.unwrap_or(true);
            let env = diff::DiffEnv {
                odb: self.odb,
                config: self.config,
                attributes: Some(self.attributes),
                sources,
                quote_path,
                ellipsis: false,
            };
            let options: &diff::Options = &self.options.diff;
            diff::combine::show_raw(
                &paths,
                options,
                &env,
                self.options.combined_all_paths,
                out,
            )?;
            needsep = true;
        }
        if output_format & diff::DIFF_FORMAT_PATCH != 0 {
            if needsep {
                out.extend_from_slice(&self.options.diff.line_prefix);
                out.push(self.options.diff.line_termination);
            }
            let sources = crate::attributes::Sources {
                repository: Some(self.repository),
                odb: Some(self.odb),
                index: self.index,
            };
            let quote_path = self.config.flag("core.quotepath")?.unwrap_or(true);
            let env = diff::DiffEnv {
                odb: self.odb,
                config: self.config,
                attributes: Some(self.attributes),
                sources,
                quote_path,
                ellipsis: false,
            };
            let options: &diff::Options = &self.options.diff;
            diff::combine::show_patch(
                &paths,
                options,
                &env,
                self.options.dense_combined_merges,
                self.options.combined_all_paths,
                out,
            )?;
        }
        Ok(true)
    }

    fn log_tree_diff(
        &mut self,
        commit: &PrettyCommit,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        let merges_need_diff = self.options.combine_merges || self.options.separate_merges;
        let all_need_diff = self.options.diff_enabled || self.options.diff.exit_with_status;
        if !all_need_diff && !merges_need_diff {
            return Ok(false);
        }
        let parents = &commit.parents;
        let is_merge = parents.len() > 1;
        if !is_merge && !all_need_diff {
            return Ok(false);
        }
        if parents.is_empty() {
            if !self.options.show_root_diff {
                return Ok(false);
            }
            let pairs = self.diff_pairs(None, Some(commit.tree))?;
            if pairs.is_empty() {
                return Ok(false);
            }
            self.show_log(commit, out)?;
            self.log_tree_diff_flush(&pairs, out)?;
            return Ok(true);
        }
        if is_merge {
            if self.options.combine_merges {
                return self.combined_diff(commit, parents, out);
            }
            if !self.options.separate_merges {
                return Ok(false);
            }
        }
        let mut shown = false;
        let limit = if self.options.first_parent_merges { 1 } else { parents.len() };
        for (index, parent) in parents[..limit].iter().copied().enumerate() {
            let Some(parent_tree) = self.parent_tree(parent)? else { continue };
            let pairs = self.diff_pairs(Some(parent_tree), Some(commit.tree))?;
            if pairs.is_empty() {
                continue;
            }
            let mut commit_for_parent = commit.clone();
            if index > 0 {
                commit_for_parent.parent_label = Some(parent);
            } else {
                commit_for_parent.parent_label = None;
            }
            self.show_log(&commit_for_parent, out)?;
            self.log_tree_diff_flush(&pairs, out)?;
            shown = true;
        }
        Ok(shown)
    }

    /// Upstream `log_tree_commit`.
    pub fn show_commit(
        &mut self,
        commit: &PrettyCommit,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        let mut commit = commit.clone();
        if commit.parent_label.is_none() && commit.parents.len() > 1 && !self.options.separate_merges {
            commit.parent_label = None;
        }
        if self.options.track_linear && !self.linear {
            out.extend_from_slice(b"\n");
            out.extend_from_slice(&self.options.break_bar);
            out.extend_from_slice(b"\n");
        }
        let shown = self.log_tree_diff(&commit, out)?;
        if !shown && self.options.always_show_header {
            let mut single = commit.clone();
            single.parent_label = None;
            self.show_log(&single, out)?;
            return Ok(true);
        }
        Ok(shown)
    }
}
