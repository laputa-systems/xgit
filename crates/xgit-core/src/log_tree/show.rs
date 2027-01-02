//! The commit and diff walk of `log-tree.c`.

use std::collections::HashMap;

use crate::attributes::Attributes;
use crate::config::Config;
use crate::date::DateMode;
use crate::diff::{self, Options as DiffOptions};
use crate::diffcore;
use crate::environment::Environment;
use crate::grep::{self, GrepOptions};
use crate::index::Index;
use crate::log_tree::{
    diff_color, format_decorations, DecorationOptions, Decorations,
};
use crate::mailmap::Mailmap;
use crate::object::ObjectKind;
use crate::object_name::ObjectNames;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::pathspec::{AttrLookup, Magic, ParseFlags, ParseOptions, Pathspec};
use crate::pretty::{
    self, CommitFormat, PrettyCommit, PrettyContext, ReflogView,
};
use crate::refs::Refs;
use crate::repository::Repository;
use crate::{Error, Result};

/// Naming settings for one patch file.
#[derive(Clone, Debug, Default)]
pub struct PatchNaming {
    pub suffix: Vec<u8>,
    pub patch_name_max: i64,
    pub reroll_count: Option<Vec<u8>>,
}

/// What format-patch adds to an email-format commit.
#[derive(Clone, Debug)]
pub struct PatchMailOptions {
    pub extra_headers: Option<Vec<u8>>,
    pub message_id: Option<Vec<u8>>,
    pub ref_message_ids: Vec<Vec<u8>>,
    pub mime_boundary: Option<Vec<u8>>,
    pub no_inline: bool,
    pub zero_commit: bool,
    pub from_ident: Option<pretty::OwnedIdent>,
    pub force_in_body_from: bool,
    pub preserve_subject: bool,
    pub encode_email_headers: bool,
    pub need_8bit_cte: i32,
    pub add_signoff: bool,
    pub signoff_ident: Vec<u8>,
    pub comment_line: Vec<u8>,
    pub naming: PatchNaming,
    pub numbered_files: bool,
    pub mime_part: Option<Vec<u8>>,
}

impl Default for PatchMailOptions {
    fn default() -> Self {
        Self {
            extra_headers: None,
            message_id: None,
            ref_message_ids: Vec::new(),
            mime_boundary: None,
            no_inline: false,
            zero_commit: false,
            from_ident: None,
            force_in_body_from: false,
            preserve_subject: false,
            encode_email_headers: true,
            need_8bit_cte: 0,
            add_signoff: false,
            signoff_ident: Vec::new(),
            comment_line: b"#".to_vec(),
            naming: PatchNaming { suffix: b".patch".to_vec(), patch_name_max: 64, reroll_count: None },
            numbered_files: false,
            mime_part: None,
        }
    }
}

const MIME_BOUNDARY_LEADER: &[u8] = b"------------";

/// Upstream `fmt_output_subject`.
pub fn fmt_output_subject(
    out: &mut Vec<u8>,
    subject: &[u8],
    nr: usize,
    naming: &PatchNaming,
) {
    let start_len = out.len();
    let max_len = start_len + naming.patch_name_max as usize - (naming.suffix.len() + 1);
    if let Some(reroll) = &naming.reroll_count {
        let mut temp = b"v".to_vec();
        temp.extend_from_slice(reroll);
        pretty::format_sanitized_subject(out, &temp);
        out.push(b'-');
    }
    out.extend_from_slice(format!("{nr:04}-").as_bytes());
    out.extend_from_slice(subject);
    if out.len() > max_len {
        out.truncate(max_len);
    }
    out.extend_from_slice(&naming.suffix);
}

/// Upstream `fmt_output_commit`: the sanitized first subject line names the file.
pub fn fmt_output_commit(
    out: &mut Vec<u8>,
    commit: &PrettyCommit,
    nr: usize,
    naming: &PatchNaming,
) -> Result<()> {
    let (raw, _) = pretty::logmsg_reencode(&commit.raw, Some(b"UTF-8"));
    let message_start = pretty::find_header_end(&raw).map_or(raw.len(), |at| at + 1);
    let skip = pretty::skip_blank_lines(&raw[message_start..]);
    let subject_start = message_start + skip;
    let subject_end = raw[subject_start..]
        .iter()
        .position(|&byte| byte == b'\n')
        .map_or(raw.len(), |offset| subject_start + offset);
    let mut subject = Vec::new();
    pretty::format_sanitized_subject(&mut subject, &raw[subject_start..subject_end]);
    fmt_output_subject(out, &subject, nr, naming);
    Ok(())
}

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
    pub follow_renames: bool,
    pub follow_merges: bool,
    pub subject_prefix: Vec<u8>,
    pub show_notes: bool,
    pub merges_need_diff: bool,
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
            follow_renames: false,
            follow_merges: false,
            subject_prefix: b"PATCH".to_vec(),
            show_notes: false,
            merges_need_diff: false,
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
    pub sources: Option<HashMap<Oid, Vec<u8>>>,
    pub grep: Option<&'a GrepOptions>,
    pub notes: Option<&'a crate::notes::Notes<'a>>,
    pub display_notes: Option<crate::notes::DisplayNotes>,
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
    pub follow_paths: HashMap<Oid, Vec<u8>>,
    pub abbrev_value: i32,
    pub mail: Option<PatchMailOptions>,
    pub line_log_pairs: Option<super::line_log::Displays>,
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
        sources: Option<HashMap<Oid, Vec<u8>>>,
        grep: Option<&'a GrepOptions>,
        notes: Option<&'a crate::notes::Notes<'a>>,
        display_notes: Option<crate::notes::DisplayNotes>,
        attributes: &'a Attributes,
        index: Option<&'a Index>,
        now: i64,
    ) -> Result<Self> {
        let max_depth = config.integer("core.maxtreedepth")?.unwrap_or(2048);
        let abbrev_value = crate::pretty::configured_abbrev(config, options.abbrev)?;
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
            notes,
            display_notes,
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
            follow_paths: HashMap::new(),
            abbrev_value,
            mail: None,
            line_log_pairs: None,
        })
    }

    fn abbrev_len(&self, oid: Oid) -> Result<usize> {
        Ok(crate::pretty::abbreviate_for(self.names, &oid, self.abbrev_value)?.len())
    }

    fn format_oid(&self, oid: Oid, abbrev_commit: bool) -> Result<Vec<u8>> {
        if !abbrev_commit {
            return Ok(oid.to_string().into_bytes());
        }
        let digits = self.abbrev_len(oid)?;
        let full = oid.to_string();
        Ok(full.as_bytes()[..digits.min(full.len())].to_vec())
    }

    /// Returns whether a commit matches the configured grep patterns.
    ///
    /// Searches the commit message together with the mailmapped headers, reflog message
    /// and raw notes that upstream `commit_match` adds.
    ///
    /// # Errors
    ///
    /// Fails when the commit cannot be read, notes cannot be formatted, or the grep
    /// patterns cannot be compiled or matched.
    pub fn commit_matches(
        &mut self,
        oid: &Oid,
        reflog_message: Option<&[u8]>,
        output_encoding: &[u8],
    ) -> Result<bool> {
        commit_matches(
            self.grep,
            self.odb,
            self.mailmap,
            self.options.show_notes,
            self.notes,
            self.display_notes.as_mut(),
            self.environment,
            oid,
            reflog_message,
            output_encoding,
        )
    }

    fn pretty_context(&self) -> PrettyContext<'_> {
        PrettyContext {
            format: self.options.format,
            user_format: &self.options.user_format,
            date_mode: self.options.date_mode.clone(),
            date_mode_explicit: self.options.date_mode_explicit,
            abbrev: self.abbrev_value,
            use_color: self.options.use_color,
            expand_tabs_in_log: self.options.expand_tabs_in_log,
            output_encoding: self.options.output_encoding.clone(),
            graph_width: self.graph.as_ref().map_or(0, |graph| graph.width()),
            mailmap: self.mailmap,
            decorations: self.decorations,
            decoration_full: self.options.decoration_full,
            sources: self.sources.as_ref(),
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
            subject_prefix: self.options.subject_prefix.clone(),
        }
    }

    fn write_decorations(&self, oid: Oid, out: &mut Vec<u8>) {
        if self.options.show_source
            && let Some(sources) = self.sources.as_ref()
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
        let mut notes_message = Vec::new();
        if self.options.show_notes {
            let notes = self.notes;
            if let (Some(display), Some(notes)) = (self.display_notes.as_mut(), notes) {
                display.format(
                    notes,
                    &commit.oid,
                    &mut notes_message,
                    Some(&self.options.output_encoding),
                    format == CommitFormat::UserFormat,
                )?;
            }
        }
        let mut mail_headers: Option<Vec<u8>> = None;
        if format.is_mail() && self.mail.is_some() {
            let mail = self.mail.as_ref().map(Clone::clone).unwrap_or_default();
            let oid = if mail.zero_commit { Oid::null(self.odb.hash()) } else { commit.oid };
            let mut line = b"From ".to_vec();
            line.extend_from_slice(oid.to_string().as_bytes());
            line.extend_from_slice(b" Mon Sep 17 00:00:00 2001\n");
            out.extend_from_slice(&line);
            self.graph_show_oneline(out);
            if let Some(id) = &mail.message_id {
                out.extend_from_slice(b"Message-ID: <");
                out.extend_from_slice(id);
                out.extend_from_slice(b">\n");
                self.graph_show_oneline(out);
            }
            if !mail.ref_message_ids.is_empty() {
                let last = mail.ref_message_ids.last().cloned().unwrap_or_default();
                out.extend_from_slice(b"In-Reply-To: <");
                out.extend_from_slice(&last);
                out.extend_from_slice(b">\n");
                for (index, id) in mail.ref_message_ids.iter().enumerate() {
                    if index > 0 {
                        out.push(b'\t');
                    } else {
                        out.extend_from_slice(b"References: ");
                    }
                    out.push(b'<');
                    out.extend_from_slice(id);
                    out.extend_from_slice(b">\n");
                }
                self.graph_show_oneline(out);
            }
            let mut headers = mail.extra_headers.clone().unwrap_or_default();
            if let Some(boundary) = &mail.mime_boundary {
                if let Some(state) = self.mail.as_mut() {
                    state.need_8bit_cte = -1;
                }
                let mut full_boundary = MIME_BOUNDARY_LEADER.to_vec();
                full_boundary.extend_from_slice(boundary);
                headers.extend_from_slice(b"MIME-Version: 1.0\nContent-Type: multipart/mixed; boundary=\"");
                headers.extend_from_slice(&full_boundary);
                headers.extend_from_slice(b"\"\n\nThis is a multi-part message in MIME format.\n--");
                headers.extend_from_slice(&full_boundary);
                headers.extend_from_slice(b"\nContent-Type: text/plain; charset=UTF-8; format=fixed\nContent-Transfer-Encoding: 8bit\n\n");
                let mut filename = Vec::new();
                if mail.numbered_files {
                    filename.extend_from_slice(self.rev_nr.to_string().as_bytes());
                } else {
                    fmt_output_commit(&mut filename, commit, self.rev_nr, &mail.naming)?;
                }
                let mut part = Vec::new();
                part.extend_from_slice(b"\n--");
                part.extend_from_slice(&full_boundary);
                part.extend_from_slice(b"\nContent-Type: text/x-patch; name=\"");
                part.extend_from_slice(&filename);
                part.extend_from_slice(b"\"\nContent-Transfer-Encoding: 8bit\nContent-Disposition: ");
                part.extend_from_slice(if mail.no_inline { b"attachment" } else { b"inline" });
                part.extend_from_slice(b"; filename=\"");
                part.extend_from_slice(&filename);
                part.extend_from_slice(b"\"\n\n");
                if let Some(state) = self.mail.as_mut() {
                    state.mime_part = Some(part);
                }
            }
            if !headers.is_empty() {
                mail_headers = Some(headers);
            }
        } else if format.is_mail() {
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
            if let Some(parent) = commit.parent_label {
                out.extend_from_slice(b" (from ");
                out.extend_from_slice(&self.format_oid(parent, abbrev_commit)?);
                out.push(b')');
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
            self.show_signature(commit, out)?;
        }
        if self.options.show_log_size {
            out.extend_from_slice(b"log size 0\n");
            self.graph_show_oneline(out);
        }
        let mut msgbuf = Vec::new();
        {
            let mut with_notes;
            let rendered = if format == CommitFormat::UserFormat {
                with_notes = commit.clone();
                if self.options.show_notes {
                    with_notes.notes_message = Some(notes_message.clone());
                }
                &with_notes
            } else {
                commit
            };
            let context = self.pretty_context();
            if format.is_mail() {
                if let Some(mail) = self.mail.as_ref() {
                    let options = pretty::MailRenderOptions {
                        after_subject: mail_headers,
                        preserve_subject: mail.preserve_subject,
                        encode_email_headers: mail.encode_email_headers,
                        from_ident: mail.from_ident.clone(),
                        force_in_body_from: mail.force_in_body_from,
                        need_8bit_cte: mail.need_8bit_cte,
                    };
                    pretty::render_mail_commit(&context, rendered, &options, &mut msgbuf)?;
                } else {
                    pretty::render_commit(&context, rendered, &mut msgbuf)?;
                }
            } else {
                pretty::render_commit(&context, rendered, &mut msgbuf)?;
            }
        }
        if format.is_mail()
            && let Some(mail) = self.mail.as_ref()
            && mail.add_signoff
        {
            crate::trailer::append_signoff(
                &mut msgbuf,
                0,
                true,
                self.config,
                self.environment,
                &mail.comment_line,
                &mail.signoff_ident,
            )?;
        }
        if format != CommitFormat::UserFormat && !notes_message.is_empty() {
            if format.is_mail() {
                let block: &[u8] = if self.shown_dashes { b"\n" } else { b"---\n" };
                msgbuf.extend_from_slice(block);
                self.shown_dashes = true;
            }
            msgbuf.extend_from_slice(&notes_message);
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

    fn sha1_ellipsis(&self) -> bool {
        self.environment
            .get("GIT_PRINT_SHA1_ELLIPSIS")
            .is_some_and(|value| value.as_encoded_bytes().eq_ignore_ascii_case(b"yes"))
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

    /// Upstream `show_signature`: prints the verifier's output under the current graph lane.
    fn show_signature(&mut self, commit: &PrettyCommit, out: &mut Vec<u8>) -> Result<()> {
        let check = crate::gpg::check_commit_signature(
            &commit.raw,
            self.odb.hash(),
            self.config,
            self.environment,
            self.odb.notices(),
        )?;
        let output: &[u8] = match check.output.as_deref() {
            Some(output) => output,
            None if !check.verified && check.payload.is_some() => b"No signature\n",
            None => return Ok(()),
        };
        let failed = !check.verified;
        let slot: &[u8] = if failed { b"whitespace" } else { b"frag" };
        let color = diff_color(self.config, self.options.use_color, slot);
        let reset = diff_color(self.config, self.options.use_color, b"reset");
        let mut at = 0usize;
        while at < output.len() {
            let end = output[at..]
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(output.len(), |offset| at + offset);
            out.extend_from_slice(&color);
            out.extend_from_slice(&output[at..end]);
            out.extend_from_slice(&reset);
            if end < output.len() {
                out.push(b'\n');
            }
            self.graph_show_oneline(out);
            at = if end < output.len() { end + 1 } else { end };
        }
        Ok(())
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
        let mut pathspec = self.options.diff.pathspec.clone();
        // `diff::diff_trees` tests no attributes, so walk with the same patterns minus attr
        // conditions and keep the pairs the full pathspec selects. Remove once
        // `diff::diff_trees` takes attributes as `diff_lib::collect_at` does.
        let attr_conditions = pathspec.magic.contains(Magic::ATTR);
        if attr_conditions {
            self.options.diff.pathspec = pathspec_without_attr(&pathspec);
        }
        let walked = diff::diff_trees(
            self.odb,
            &mut pairs,
            old_tree,
            new_tree,
            b"",
            &mut self.options.diff,
            self.max_depth,
        );
        if attr_conditions {
            self.options.diff.pathspec = pathspec.clone();
        }
        walked?;
        if attr_conditions {
            let attrs = Some(self.attr_lookup());
            let mut selected = Vec::with_capacity(pairs.len());
            for pair in pairs {
                let path = if pair.two.is_valid() { &pair.two.path } else { &pair.one.path };
                if pathspec.match_pathspec_with_attrs(path, 0, None, false, attrs)?.is_matched() {
                    selected.push(pair);
                }
            }
            pairs = selected;
        }
        let mut followed = false;
        if self.options.follow_renames {
            followed = try_to_follow_renames(
                self.odb,
                self.max_depth,
                &self.options.diff,
                old_tree,
                new_tree,
                &mut pairs,
                &mut pathspec,
            )?;
            self.options.diff.pathspec = pathspec;
        }
        if followed {
            let mut options = self.options.diff.clone();
            options.detect_rename = 0;
            options.break_opt = -1;
            let saved: Vec<(u8, i32, bool, bool, i32, i32)> = pairs
                .iter()
                .map(|pair| {
                    (
                        pair.status,
                        pair.score,
                        pair.renamed_pair,
                        pair.broken_pair,
                        pair.one.rename_used.get(),
                        pair.two.rename_used.get(),
                    )
                })
                .collect();
            diffcore::standard(&mut options, &mut pairs, self.odb)?;
            if pairs.len() == saved.len() {
                for (pair, state) in pairs.iter_mut().zip(saved) {
                    pair.status = state.0;
                    pair.score = state.1;
                    pair.renamed_pair = state.2;
                    pair.broken_pair = state.3;
                    pair.one.rename_used.set(state.4);
                    pair.two.rename_used.set(state.5);
                }
            }
            self.options.diff.has_changes = options.has_changes;
            self.options.diff.check_failed = options.check_failed;
        } else {
            diffcore::standard(&mut self.options.diff, &mut pairs, self.odb)?;
        }
        Ok(pairs)
    }

    fn record_follow_paths(&mut self, commit: &PrettyCommit) -> Result<()> {
        let parents = commit.diff_parents.as_deref().unwrap_or(&commit.parents);
        if parents.len() > 1 {
            for &parent in parents {
                self.propagate_follow_path(commit, parent)?;
            }
        } else if let Some(parent) = parents.first().copied()
            && let Some(path) = single_path(&self.options.diff.pathspec)
        {
            self.follow_paths.insert(parent, path);
        }
        Ok(())
    }

    fn propagate_follow_path(&mut self, commit: &PrettyCommit, parent: Oid) -> Result<()> {
        let Some(parent_tree) = self.parent_tree(parent)? else { return Ok(()) };
        let mut options = diff::Options::new();
        options.pathspec = self.options.diff.pathspec.clone();
        options.recursive = true;
        options.detect_rename = 1;
        options.rename_score = self.options.diff.rename_score;
        options.rename_limit = self.options.diff.rename_limit;
        let mut pairs = Vec::new();
        diff::diff_trees(
            self.odb,
            &mut pairs,
            Some(parent_tree),
            Some(commit.tree),
            b"",
            &mut options,
            self.max_depth,
        )?;
        let mut pathspec = options.pathspec.clone();
        try_to_follow_renames(
            self.odb,
            self.max_depth,
            &options,
            Some(parent_tree),
            Some(commit.tree),
            &mut pairs,
            &mut pathspec,
        )?;
        if let Some(path) = single_path(&pathspec) {
            self.follow_paths.insert(parent, path);
        }
        Ok(())
    }

    fn flush_pairs(&mut self, pairs: &[diff::FilePair], out: &mut Vec<u8>) -> Result<()> {
        if let Some(part) = self.mail.as_ref().and_then(|mail| mail.mime_part.clone()) {
            let original = self.options.diff.output_format;
            let stat_bits = original & !diff::DIFF_FORMAT_PATCH;
            if stat_bits != 0 {
                self.options.diff.output_format = stat_bits;
                self.flush_pairs_formatted(pairs, out)?;
                out.extend_from_slice(&self.options.diff.line_prefix);
                out.push(self.options.diff.line_termination);
                out.extend_from_slice(&part);
                self.options.diff.output_format = diff::DIFF_FORMAT_PATCH;
                self.flush_pairs_formatted(pairs, out)?;
                self.options.diff.output_format = original;
                return Ok(());
            }
        }
        self.flush_pairs_formatted(pairs, out)
    }

    fn attribute_sources(&self) -> crate::attributes::Sources<'a> {
        crate::attributes::Sources {
            repository: Some(self.repository),
            odb: Some(self.odb),
            index: self.index,
        }
    }

    fn attr_lookup(&self) -> AttrLookup<'a> {
        AttrLookup { attributes: self.attributes, sources: self.attribute_sources() }
    }

    fn flush_pairs_formatted(&mut self, pairs: &[diff::FilePair], out: &mut Vec<u8>) -> Result<()> {
        let sources = self.attribute_sources();
        let quote_path = self.config.flag("core.quotepath")?.unwrap_or(true);
        let env = diff::DiffEnv {
            odb: self.odb,
            config: self.config,
            attributes: Some(self.attributes),
            sources,
            quote_path,
            ellipsis: self.sha1_ellipsis(),
        };
        let saved_stat_width = self.options.diff.stat_width;
        if self.options.graph {
            let saved_prefix = std::mem::take(&mut self.options.diff.line_prefix);
            let mut padding = Vec::new();
            if let Some(graph) = self.graph.as_mut() {
                graph.padding_line(&mut padding);
            }
            if saved_stat_width.is_none() {
                let prefix_width = pretty::utf8_strnwidth(&saved_prefix, true)
                    + pretty::utf8_strnwidth(&padding, true);
                let width = diff::terminal_columns(self.environment).saturating_sub(prefix_width).max(1);
                self.options.diff.stat_width = Some(width);
            }
            let mut scratch = Vec::new();
            diff::flush(&mut self.options.diff, pairs, &env, &mut scratch)?;
            self.options.diff.stat_width = saved_stat_width;
            self.options.diff.line_prefix = saved_prefix.clone();
            let mut combined = saved_prefix;
            combined.extend_from_slice(&padding);
            for line in scratch.split_inclusive(|&byte| byte == b'\n') {
                out.extend_from_slice(&combined);
                out.extend_from_slice(line);
            }
        } else {
            if saved_stat_width.is_none() {
                let prefix_width = pretty::utf8_strnwidth(&self.options.diff.line_prefix, true);
                let width = diff::terminal_columns(self.environment).saturating_sub(prefix_width).max(1);
                self.options.diff.stat_width = Some(width);
            }
            diff::flush(&mut self.options.diff, pairs, &env, out)?;
            self.options.diff.stat_width = saved_stat_width;
        }
        Ok(())
    }


    fn log_tree_diff_flush(&mut self, pairs: &[diff::FilePair], out: &mut Vec<u8>) -> Result<bool> {
        if pairs.is_empty() && !self.options.diff.include_conflict_headers() {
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
        // Upstream `diff_tree_combined` intersects the multitree paths and filters them with
        // `combined_objfind`, unless another diffcore transformation forces a per-parent scan.
        let generic_pathscan = diff::combine::needs_generic_pathscan(&self.options.diff)
            || self.options.follow_renames;
        let find_object = self.options.diff.find_object;
        let combined_objfind = find_object.filter(|_| !generic_pathscan);
        if combined_objfind.is_some() {
            self.options.diff.find_object = None;
        }
        let mut paths: Vec<diff::combine::CombinedPath> = Vec::new();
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
            }
        }
        self.options.diff.output_format = output_format;
        self.options.diff.recursive = recursive;
        self.options.diff.find_object = find_object;
        if let Some(object) = combined_objfind {
            paths = diff::combine::objfind_paths(paths, &object);
        }
        if paths.is_empty() {
            return Ok(true);
        }
        let mut needsep = output_format & diff::STAT_FORMAT_MASK != 0;
        if output_format
            & (diff::DIFF_FORMAT_RAW | diff::DIFF_FORMAT_NAME | diff::DIFF_FORMAT_NAME_STATUS)
            != 0
        {
            let sources = self.attribute_sources();
            let quote_path = self.config.flag("core.quotepath")?.unwrap_or(true);
            let env = diff::DiffEnv {
                odb: self.odb,
                config: self.config,
                attributes: Some(self.attributes),
                sources,
                quote_path,
                ellipsis: self.sha1_ellipsis(),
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
            let sources = self.attribute_sources();
            let quote_path = self.config.flag("core.quotepath")?.unwrap_or(true);
            let env = diff::DiffEnv {
                odb: self.odb,
                config: self.config,
                attributes: Some(self.attributes),
                sources,
                quote_path,
                ellipsis: self.sha1_ellipsis(),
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

    /// Upstream `log_tree_diff`'s `line_level_traverse` branch: queue the pairs recorded
    /// by the line-log walk, let diffcore apply the user's filters, then show the commit
    /// and its line-filtered patch.
    fn log_tree_diff_line_log(&mut self, commit: &PrettyCommit, out: &mut Vec<u8>) -> Result<bool> {
        let entries: Vec<super::line_log::LineLogPair> = self
            .line_log_pairs
            .as_ref()
            .and_then(|map| map.get(&commit.oid))
            .cloned()
            .unwrap_or_default();
        if entries.is_empty() {
            if !self.options.always_show_header {
                return Ok(false);
            }
            let mut single = commit.clone();
            single.parent_label = None;
            self.show_log(&single, out)?;
            return Ok(true);
        }
        let mut pairs: Vec<diff::FilePair> = entries.iter().map(|entry| entry.pair.clone()).collect();
        diffcore::standard(&mut self.options.diff, &mut pairs, self.odb)?;
        if pairs.is_empty() {
            if !self.options.always_show_header {
                return Ok(false);
            }
            let mut single = commit.clone();
            single.parent_label = None;
            self.show_log(&single, out)?;
            return Ok(true);
        }
        let ranged: Vec<(diff::FilePair, Vec<(i64, i64)>)> = pairs
            .into_iter()
            .map(|pair| {
                let ranges = entries
                    .iter()
                    .find(|entry| {
                        entry.pair.one.path == pair.one.path && entry.pair.two.path == pair.two.path
                    })
                    .or_else(|| entries.iter().find(|entry| entry.pair.two.path == pair.two.path))
                    .map(|entry| entry.ranges.clone())
                    .unwrap_or_default();
                (pair, ranges)
            })
            .collect();
        self.show_log(commit, out)?;
        if self.options.verbose_header
            && self.options.format != CommitFormat::Oneline
            && self.options.diff.output_format & !diff::DIFF_FORMAT_NO_OUTPUT != 0
            && !(self.options.format == CommitFormat::UserFormat
                && self.options.user_format.is_empty())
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
            out.push(b'\n');
        }
        self.flush_line_log_pairs(&ranged, out)?;
        Ok(true)
    }

    fn flush_line_log_pairs(
        &mut self,
        entries: &[(diff::FilePair, Vec<(i64, i64)>)],
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let sources = self.attribute_sources();
        let quote_path = self.config.flag("core.quotepath")?.unwrap_or(true);
        let env = diff::DiffEnv {
            odb: self.odb,
            config: self.config,
            attributes: Some(self.attributes),
            sources,
            quote_path,
            ellipsis: self.sha1_ellipsis(),
        };
        let saved_stat_width = self.options.diff.stat_width;
        if self.options.graph {
            let saved_prefix = std::mem::take(&mut self.options.diff.line_prefix);
            let mut padding = Vec::new();
            if let Some(graph) = self.graph.as_mut() {
                graph.padding_line(&mut padding);
            }
            let mut scratch = Vec::new();
            self.flush_line_log_formatted(&env, entries, &mut scratch)?;
            self.options.diff.stat_width = saved_stat_width;
            self.options.diff.line_prefix = saved_prefix.clone();
            let mut combined = saved_prefix;
            combined.extend_from_slice(&padding);
            for line in scratch.split_inclusive(|&byte| byte == b'\n') {
                out.extend_from_slice(&combined);
                out.extend_from_slice(line);
            }
        } else {
            self.flush_line_log_formatted(&env, entries, out)?;
            self.options.diff.stat_width = saved_stat_width;
        }
        Ok(())
    }

    fn flush_line_log_formatted(
        &mut self,
        env: &diff::DiffEnv<'_>,
        entries: &[(diff::FilePair, Vec<(i64, i64)>)],
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let format = self.options.diff.output_format;
        let patch = format & diff::DIFF_FORMAT_PATCH != 0;
        let other = format & !diff::DIFF_FORMAT_PATCH;
        let mut separator = false;
        if other != 0 {
            let pairs: Vec<diff::FilePair> = entries.iter().map(|(pair, _)| pair.clone()).collect();
            let saved = self.options.diff.output_format;
            self.options.diff.output_format = other;
            let result = diff::flush(&mut self.options.diff, &pairs, env, out);
            self.options.diff.output_format = saved;
            result?;
            if other
                & (diff::DIFF_FORMAT_RAW
                    | diff::DIFF_FORMAT_NAME
                    | diff::DIFF_FORMAT_NAME_STATUS
                    | diff::DIFF_FORMAT_SUMMARY)
                != 0
            {
                separator = true;
            }
        }
        if patch {
            if separator {
                out.extend_from_slice(&self.options.diff.line_prefix);
                out.push(self.options.diff.line_termination);
            }
            self.options.diff.diff_path_total = entries.len();
            let tracked = self.options.diff.color_moved != diff::ColorMoved::No
                && self.options.diff.want_color();
            if tracked {
                diff::patch::begin_color_moved(&mut self.options.diff);
            }
            let mut any = false;
            let mut outcome: Result<()> = Ok(());
            for (pair, ranges) in entries {
                if tracked {
                    diff::patch::color_moved_other(&self.options.diff);
                }
                match diff::patch::process_pair_ranged(
                    &mut self.options.diff,
                    pair,
                    env,
                    out,
                    ranges,
                ) {
                    Ok(changed) => any = any || changed,
                    Err(error) => {
                        outcome = Err(error);
                        break;
                    }
                }
            }
            if tracked {
                diff::patch::finish_color_moved(&mut self.options.diff, out);
            }
            outcome?;
            if any {
                self.options.diff.found_changes = true;
            }
        }
        Ok(())
    }

    fn remerge_diff(
        &mut self,
        commit: &PrettyCommit,
        parents: &[Oid],
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        if parents.len() > 2 {
            self.show_log(commit, out)?;
            out.extend_from_slice(b"diff: warning: Skipping remerge-diff for octopus merges.\n");
            return Ok(true);
        }
        let request = super::remerge::Request {
            repository: self.repository,
            environment: self.environment,
            directory: self.directory,
            odb: self.odb,
            names: self.names,
            config: self.config,
            refs: self.refs,
            now: self.now,
        };
        let writer = crate::loose::Writer::open(self.odb, self.config, self.environment)?;
        writer.begin_transaction()?;
        let saved_headers = self.options.diff.additional_path_headers.take();
        let pathspec = self.options.diff.pathspec.clone();
        let attr_conditions = pathspec.magic.contains(Magic::ATTR);
        // `remerge` filters conflict headers with the non-attr matcher; when the pathspec tests
        // attributes, collect every header and filter them here with the shared matcher.
        let passed = if attr_conditions { Pathspec::default() } else { pathspec.clone() };
        let outcome = (|| -> Result<bool> {
            let mut result = super::remerge::remerge(&request, parents, &passed)?;
            if attr_conditions && let Some(headers) = result.headers.take() {
                let attrs = Some(self.attr_lookup());
                let mut selected = std::collections::BTreeMap::new();
                for (path, lines) in headers {
                    if pathspec.match_pathspec_with_attrs(&path, 0, None, false, attrs)?.is_matched() {
                        selected.insert(path, lines);
                    }
                }
                result.headers = (!selected.is_empty()).then_some(selected);
            }
            self.options.diff.additional_path_headers = result.headers;
            let pairs = self.diff_pairs(Some(result.tree), Some(commit.tree))?;
            let show = !pairs.is_empty() || self.options.diff.include_conflict_headers();
            if show {
                self.shown_dashes = false;
                self.show_log(commit, out)?;
                self.log_tree_diff_flush(&pairs, out)?;
            }
            Ok(show)
        })();
        self.options.diff.additional_path_headers = saved_headers;
        writer.abort_transaction();
        outcome
    }

    fn log_tree_diff(
        &mut self,
        commit: &PrettyCommit,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        let merges_need_diff = self.options.merges_need_diff;
        let all_need_diff = self.options.diff_enabled || self.options.diff.exit_with_status;
        if !all_need_diff && !merges_need_diff {
            return Ok(false);
        }
        let parents = commit.diff_parents.as_deref().unwrap_or(&commit.parents);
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
            self.shown_dashes = false;
            self.show_log(commit, out)?;
            self.log_tree_diff_flush(&pairs, out)?;
            return Ok(true);
        }
        if is_merge {
            if self.options.diff.remerge_diff {
                return self.remerge_diff(commit, parents, out);
            }
            if self.options.combine_merges {
                return self.combined_diff(commit, parents, out);
            }
            if !self.options.separate_merges {
                return Ok(false);
            }
        }
        let mut shown = false;
        let limit = if self.options.first_parent_merges { 1 } else { parents.len() };
        let label_first = is_merge && self.options.separate_merges && !self.options.first_parent_merges;
        for (index, parent) in parents[..limit].iter().copied().enumerate() {
            let Some(parent_tree) = self.parent_tree(parent)? else { continue };
            let pairs = self.diff_pairs(Some(parent_tree), Some(commit.tree))?;
            if pairs.is_empty() {
                continue;
            }
            let mut commit_for_parent = commit.clone();
            commit_for_parent.parent_label = if index > 0 || label_first { Some(parent) } else { None };
            self.shown_dashes = false;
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
        if self.options.follow_renames
            && self.options.follow_merges
            && let Some(stored) = self.follow_paths.get(&commit.oid).cloned()
        {
            let current = single_path(&self.options.diff.pathspec);
            if current.as_deref() != Some(stored.as_slice()) {
                self.options.diff.pathspec = literal_pathspec(&stored)?;
            }
        }
        if commit.parent_label.is_none() && commit.parents.len() > 1 && !self.options.separate_merges {
            commit.parent_label = None;
        }
        if self.options.track_linear && !self.linear {
            out.extend_from_slice(b"\n");
            out.extend_from_slice(&self.options.break_bar);
            out.extend_from_slice(b"\n");
        }
        let shown = if self.line_log_pairs.is_some() {
            self.log_tree_diff_line_log(&commit, out)?
        } else {
            self.log_tree_diff(&commit, out)?
        };
        let mut shown = shown;
        if !shown && self.options.always_show_header {
            let mut single = commit.clone();
            single.parent_label = None;
            self.show_log(&single, out)?;
            shown = true;
        }
        if self.options.follow_renames && self.options.follow_merges {
            self.record_follow_paths(&commit)?;
        }
        Ok(shown)
    }
}

/// Upstream `commit_match`: searches a commit's message, rewritten headers, reflog line
/// and raw notes with `grep`, failing when the object cannot be read.
///
/// # Errors
///
/// Fails when the commit cannot be read, notes cannot be formatted, or the grep patterns
/// cannot be compiled or matched.
pub(crate) fn commit_matches(
    grep: Option<&GrepOptions>,
    odb: &Odb,
    mailmap: Option<&Mailmap>,
    show_notes: bool,
    notes: Option<&crate::notes::Notes<'_>>,
    display_notes: Option<&mut crate::notes::DisplayNotes>,
    environment: &Environment,
    oid: &Oid,
    reflog_message: Option<&[u8]>,
    output_encoding: &[u8],
) -> Result<bool> {
    let Some(grep) = grep else { return Ok(true) };
    if grep.patterns.is_empty() && grep.header_patterns.is_empty() {
        return Ok(true);
    }
    let Some(object) = odb.read(oid)? else { return Ok(false) };
    let (message, _) = pretty::logmsg_reencode(&object.data, Some(output_encoding));
    let mut buffer: Option<Vec<u8>> = None;
    if let Some(reflog_message) = reflog_message {
        let mut text = b"reflog ".to_vec();
        text.extend_from_slice(reflog_message);
        text.push(b'\n');
        text.extend_from_slice(&message);
        buffer = Some(text);
    }
    if !grep.header_patterns.is_empty()
        && let Some(mailmap) = mailmap
    {
        let base = buffer.as_deref().unwrap_or(&message);
        buffer = Some(mailmap.rewrite_headers(base, &[b"author ", b"committer "]));
    }
    if show_notes {
        let mut text = buffer.take().unwrap_or_else(|| message.clone());
        if let (Some(display), Some(notes)) = (display_notes, notes) {
            display.format(notes, oid, &mut text, Some(output_encoding), true)?;
        }
        buffer = Some(text);
    }
    let data = buffer.as_deref().unwrap_or(&message);
    let mut options = rebuild_grep(grep, environment)?;
    let mut out = Vec::new();
    grep::grep_buffer(&mut options, data, &mut out)
}

fn rebuild_grep(source: &GrepOptions, environment: &Environment) -> Result<GrepOptions> {
    let mut fresh = GrepOptions::new(environment)?;
    fresh.pattern_type = source.pattern_type;
    fresh.extended_regexp = source.extended_regexp;
    fresh.ignore_case = source.ignore_case;
    fresh.word_regexp = source.word_regexp;
    fresh.invert = source.invert;
    fresh.all_match = source.all_match;
    fresh.no_body_match = source.no_body_match;
    fresh.utf8 = source.utf8;
    fresh.colors = source.colors.clone();
    fresh.patterns = source.patterns.clone();
    fresh.header_patterns = source.header_patterns.clone();
    fresh.expression = source.expression.clone();
    fresh.header_expression = source.header_expression.clone();
    Ok(fresh)
}

fn single_path(pathspec: &Pathspec) -> Option<Vec<u8>> {
    match pathspec.items.as_slice() {
        [item] => Some(item.pattern.clone()),
        _ => None,
    }
}

fn pathspec_without_attr(pathspec: &Pathspec) -> Pathspec {
    let mut plain = pathspec.clone();
    // An attr-tested exclude item only narrows the result; drop it for the walk and let the
    // full pathspec's post-filter apply it.
    plain.items.retain(|item| item.attr_match.is_empty() || !item.magic.contains(Magic::EXCLUDE));
    let mut magic = Magic::NONE;
    for item in &mut plain.items {
        item.magic = item.magic.without(Magic::ATTR);
        item.attr_match.clear();
        magic |= item.magic;
    }
    plain.magic = magic;
    plain
}

fn literal_pathspec(path: &[u8]) -> Result<Pathspec> {
    let options = ParseOptions {
        flags: ParseFlags { literal_path: true, ..Default::default() },
        ..Default::default()
    };
    Pathspec::parse(&options, Magic::NONE, &[path])
}

#[allow(clippy::too_many_arguments)]
fn try_to_follow_renames(
    odb: &Odb,
    max_depth: i64,
    options: &diff::Options,
    old_tree: Option<Oid>,
    new_tree: Option<Oid>,
    pairs: &mut Vec<diff::FilePair>,
    pathspec: &mut Pathspec,
) -> Result<bool> {
    if pairs.len() != 1 || pairs[0].one.is_valid() {
        return Ok(false);
    }
    let Some(current_path) = single_path(pathspec) else { return Ok(false) };
    let Some(choice) = pairs.pop() else { return Ok(false) };
    let mut search = diff::Options::new();
    search.recursive = true;
    search.find_copies_harder = true;
    search.detect_rename = 2;
    search.rename_score = options.rename_score;
    search.rename_limit = options.rename_limit;
    search.break_opt = options.break_opt;
    let mut all = Vec::new();
    diff::diff_trees(odb, &mut all, old_tree, new_tree, b"", &mut search, max_depth)?;
    all.retain(|pair| pair.one.is_valid() || pair.two.path == current_path);
    diffcore::standard(&mut search, &mut all, odb)?;
    if let Some(index) = all.iter().position(|pair| {
        (pair.status == diff::STATUS_RENAMED || pair.status == diff::STATUS_COPIED)
            && pair.two.path == current_path
    }) {
        let renamed = all.swap_remove(index);
        let old_path = renamed.one.path.clone();
        *pathspec = literal_pathspec(&old_path)?;
        pairs.push(renamed);
        return Ok(true);
    }
    pairs.push(choice);
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grep::{self, HeaderField, PatternToken};

    #[test]
    fn rebuilt_grep_keeps_union_of_greps_with_author_intersection() {
        let environment = Environment::default();
        let mut options = GrepOptions::new(&environment).unwrap();
        grep::append_header_pattern(&mut options, HeaderField::Author, b"A U Thor");
        grep::append_pattern(&mut options, b"s", None, 0, PatternToken::PatternBody);
        grep::append_pattern(&mut options, b"l", None, 0, PatternToken::PatternBody);
        grep::compile_patterns(&mut options).unwrap();

        let matches = |message: &[u8]| {
            let mut fresh = rebuild_grep(&options, &environment).unwrap();
            let mut out = Vec::new();
            grep::grep_buffer(&mut fresh, message, &mut out).unwrap()
        };
        let first = b"tree 0000\nauthor A U Thor <author@example.com> 1 +0000\ncommitter A U Thor <author@example.com> 1 +0000\n\ninitial\n";
        let second = b"tree 0000\nauthor With * Asterisk <xyzzy@frotz.com> 1 +0000\ncommitter A U Thor <author@example.com> 1 +0000\n\nsecond\n";
        let third = b"tree 0000\nauthor A U Thor <author@example.com> 1 +0000\ncommitter A U Thor <author@example.com> 1 +0000\n\nthird\n";
        assert!(matches(first));
        assert!(!matches(second));
        assert!(!matches(third));
    }

    #[test]
    fn walk_pathspec_drops_attr_conditions_and_attr_tested_excludes() {
        let parsed = Pathspec::parse_with_attrs(
            &ParseOptions::default(),
            Magic::NONE,
            &[
                b":(attr:label)dir".as_slice(),
                b":(exclude,attr:-hidden)skip",
                b":(exclude)gone",
            ],
        )
        .unwrap();
        let plain = pathspec_without_attr(&parsed);
        assert_eq!(plain.items.len(), 2);
        assert_eq!(plain.items[0].pattern, b"dir");
        assert!(plain.items[0].magic.is_empty());
        assert!(plain.items[0].attr_match.is_empty());
        assert_eq!(plain.items[1].pattern, b"gone");
        assert!(plain.items[1].magic.contains(Magic::EXCLUDE));
        assert!(plain.magic.contains(Magic::EXCLUDE));
        assert!(!plain.magic.contains(Magic::ATTR));
    }
}
