//! The command stream: reading lines, `feature`/`option` handling, blobs, progress,
//! checkpoints and the main dispatch loop.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write as _;

use crate::error::message;
use crate::number::{Radix, strtoul};
use crate::object::ObjectKind;
use crate::oid::Oid;
use crate::{Error, Result};

use super::options::read_marks_file;
use super::parse::DataResult;
use super::Engine;

impl Engine<'_> {
    pub(super) fn read_next_command(&mut self) -> Result<bool> {
        if self.stdin_eof {
            self.unread_command = false;
            return Ok(false);
        }
        loop {
            if self.unread_command {
                self.unread_command = false;
            } else {
                let Some(line) = self.input.line()? else {
                    self.stdin_eof = true;
                    self.command_buf.clear();
                    return Ok(false);
                };
                self.command_buf = line;
                if !self.seen_data_command
                    && !self.command_buf.starts_with(b"feature ")
                    && !self.command_buf.starts_with(b"option ")
                {
                    self.parse_argv()?;
                }
            }
            if self.command_buf.first() == Some(&b'#') {
                continue;
            }
            return Ok(true);
        }
    }

    pub(super) fn parse_argv(&mut self) -> Result<()> {
        if self.seen_data_command {
            return Ok(());
        }
        self.seen_data_command = true;
        if let Some(parse) = self.parse_arguments.take() {
            parse(&mut self.options)?;
        }
        self.read_marks_requested()?;
        self.build_submodule_map()?;
        Ok(())
    }

    fn build_submodule_map(&mut self) -> Result<()> {
        if self.options.sub_marks_from.is_empty() && self.options.sub_marks_to.is_empty() {
            return Ok(());
        }
        let mut from_names: Vec<Vec<u8>> = Vec::new();
        let mut from: HashMap<Vec<u8>, Vec<(u64, Oid)>> = HashMap::new();
        for (name, path) in self.options.sub_marks_from.clone() {
            let entries = read_marks_file(&path, false)?.unwrap_or_default();
            if !from.contains_key(&name) {
                from_names.push(name.clone());
            }
            from.insert(name, entries);
        }
        let mut to: HashMap<Vec<u8>, Vec<(u64, Oid)>> = HashMap::new();
        for (name, path) in self.options.sub_marks_to.clone() {
            let entries = read_marks_file(&path, false)?.unwrap_or_default();
            to.insert(name, entries);
        }
        for name in from_names {
            let Some(from_entries) = from.get(&name) else { continue };
            let Some(to_entries) = to.get(&name) else {
                return Err(Error::fatal(message([
                    &"missing to marks for submodule '" as _,
                    &name as _,
                    &"'" as _,
                ])));
            };
            for (mark, from_oid) in from_entries {
                let Some((_, to_oid)) = to_entries.iter().find(|(other, _)| other == mark) else {
                    return Err(Error::fatal(format!("mark :{mark} not declared")));
                };
                self.sub_oid_map.entry(*from_oid).or_insert(*to_oid);
            }
        }
        Ok(())
    }

    pub(super) fn run_stream(&mut self) -> Result<u8> {
        while self.read_next_command()? {
            let line = self.command_buf.clone();
            if line == b"blob" {
                self.parse_new_blob()?;
            } else if let Some(v) = line.strip_prefix(b"commit ") {
                self.parse_new_commit(v.to_vec())?;
            } else if let Some(v) = line.strip_prefix(b"tag ") {
                self.parse_new_tag(v.to_vec())?;
            } else if let Some(v) = line.strip_prefix(b"reset ") {
                self.parse_reset_branch(v.to_vec())?;
            } else if let Some(v) = line.strip_prefix(b"ls ") {
                self.parse_ls_top(v.to_vec())?;
            } else if let Some(v) = line.strip_prefix(b"cat-blob ") {
                self.parse_cat_blob(v.to_vec())?;
            } else if let Some(v) = line.strip_prefix(b"get-mark ") {
                self.parse_get_mark(v.to_vec())?;
            } else if line == b"checkpoint" {
                self.parse_checkpoint()?;
            } else if line == b"done" {
                break;
            } else if line == b"alias" {
                self.parse_alias()?;
            } else if line.starts_with(b"progress ") {
                self.parse_progress()?;
            } else if let Some(v) = line.strip_prefix(b"feature ") {
                self.parse_feature(v.to_vec())?;
            } else if let Some(v) = line.strip_prefix(b"option git ") {
                self.parse_option(v.to_vec())?;
            } else if line.starts_with(b"option ") {
                // Options for other importers are ignored.
            } else {
                return Err(self.command_error(&[b"unsupported command: "]));
            }
            if self.checkpoint_requested {
                self.checkpoint()?;
            }
        }
        if !self.seen_data_command {
            self.parse_argv()?;
        }
        if self.options.require_explicit_termination && self.stdin_eof {
            return Err(Error::fatal("stream ends early"));
        }
        self.end_packfile()?;
        self.dump_branches()?;
        self.dump_tags()?;
        self.unkeep_all_packs();
        self.dump_marks()?;
        if let Some(file) = self.options.pack_edges.as_mut() {
            let _ = file.flush();
        }
        if self.options.show_stats {
            self.print_stats()?;
        }
        Ok(if self.failure { 1 } else { 0 })
    }

    fn parse_feature(&mut self, feature: Vec<u8>) -> Result<()> {
        if self.seen_data_command {
            return Err(Error::fatal(message([
                &"got feature command '" as _,
                &feature as _,
                &"' after data command" as _,
            ])));
        }
        if self.parse_one_feature(&feature)? {
            return Ok(());
        }
        Err(Error::fatal(message([
            &"this version of fast-import does not support feature " as _,
            &feature as _,
            &"." as _,
        ])))
    }

    fn parse_one_feature(&mut self, feature: &[u8]) -> Result<bool> {
        if let Some(arg) = feature.strip_prefix(b"date-format=") {
            self.options.option_date_format(arg)?;
        } else if let Some(arg) = feature.strip_prefix(b"import-marks=") {
            self.options.check_unsafe_feature(b"import-marks")?;
            self.options.option_import_marks(arg, true, false)?;
        } else if let Some(arg) = feature.strip_prefix(b"import-marks-if-exists=") {
            self.options.check_unsafe_feature(b"import-marks-if-exists")?;
            self.options.option_import_marks(arg, true, true)?;
        } else if let Some(arg) = feature.strip_prefix(b"export-marks=") {
            self.options.check_unsafe_feature(feature)?;
            self.options.option_export_marks(arg);
        } else if feature == b"alias" {
        } else if let Some(arg) = feature.strip_prefix(b"rewrite-submodules-to=") {
            self.options.check_unsafe_feature(b"rewrite-submodules-to")?;
            self.options.option_rewrite_submodules(arg, false)?;
        } else if let Some(arg) = feature.strip_prefix(b"rewrite-submodules-from=") {
            self.options.check_unsafe_feature(b"rewrite-submodules-from")?;
            self.options.option_rewrite_submodules(arg, true)?;
        } else if matches!(feature, b"get-mark" | b"cat-blob" | b"notes" | b"ls") {
        } else if feature == b"relative-marks" {
            self.options.option_relative_marks(true);
        } else if feature == b"no-relative-marks" {
            self.options.option_relative_marks(false);
        } else if feature == b"done" {
            self.options.option_done(true);
        } else if feature == b"force" {
            self.options.option_force(true);
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    fn parse_option(&mut self, option: Vec<u8>) -> Result<()> {
        if self.seen_data_command {
            return Err(Error::fatal(message([
                &"got option command '" as _,
                &option as _,
                &"' after data command" as _,
            ])));
        }
        if self.parse_one_option(&option)? {
            return Ok(());
        }
        Err(Error::fatal(message([
            &"this version of fast-import does not support option: " as _,
            &option as _,
        ])))
    }

    fn parse_one_option(&mut self, option: &[u8]) -> Result<bool> {
        if let Some(arg) = option.strip_prefix(b"max-pack-size=") {
            self.options.option_max_pack_size(arg)?;
        } else if let Some(arg) = option.strip_prefix(b"big-file-threshold=") {
            self.options.option_big_file_threshold(arg)?;
        } else if let Some(arg) = option.strip_prefix(b"depth=") {
            self.options.option_depth(arg)?;
        } else if let Some(arg) = option.strip_prefix(b"active-branches=") {
            self.options.option_active_branches(arg)?;
        } else if let Some(arg) = option.strip_prefix(b"export-pack-edges=") {
            self.options.check_unsafe_option(b"export-pack-edges")?;
            self.options.option_export_pack_edges(arg)?;
        } else if let Some(arg) = option.strip_prefix(b"signed-commits=") {
            self.options.option_signed_commits(arg)?;
        } else if let Some(arg) = option.strip_prefix(b"signed-tags=") {
            self.options.option_signed_tags(arg)?;
        } else if option == b"quiet" {
            self.options.option_quiet();
        } else if option == b"stats" {
            self.options.option_stats();
        } else if option == b"allow-unsafe-features" {
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    pub(super) fn parse_mark(&mut self) -> Result<()> {
        if let Some(rest) = self.command_buf.strip_prefix(b"mark :") {
            self.next_mark = strtoul(rest, Radix::Decimal).0;
            self.read_next_command()?;
        } else {
            self.next_mark = 0;
        }
        Ok(())
    }

    pub(super) fn parse_original_identifier(&mut self) -> Result<()> {
        if self.command_buf.starts_with(b"original-oid ") {
            self.read_next_command()?;
        }
        Ok(())
    }

    pub(super) fn parse_and_store_blob(&mut self, mark: u64) -> Result<Oid> {
        let mut buf = Vec::new();
        match self.parse_data(self.options.big_file_threshold, &mut buf)? {
            DataResult::Stored => {
                let mut last = std::mem::take(&mut self.last_blob);
                let result =
                    self.store_object_with_last(ObjectKind::Blob, &buf, mark, Some(&mut last));
                self.last_blob = last;
                let (oid, _) = result?;
                Ok(oid)
            }
            DataResult::Streamed(len) => {
                self.last_blob.clear();
                let bytes = match self.input.exact(len)? {
                    Ok(bytes) => bytes,
                    Err(remaining) => {
                        return Err(Error::fatal(format!("EOF in data ({remaining} bytes remaining)")));
                    }
                };
                self.input.skip_optional_lf()?;
                let (oid, _) = self.store_object(ObjectKind::Blob, &bytes, mark)?;
                Ok(oid)
            }
        }
    }

    fn parse_new_blob(&mut self) -> Result<()> {
        self.read_next_command()?;
        self.parse_mark()?;
        self.parse_original_identifier()?;
        let mark = self.next_mark;
        self.parse_and_store_blob(mark)?;
        Ok(())
    }

    fn parse_progress(&mut self) -> Result<()> {
        self.stdout
            .write_all(&self.command_buf)
            .and_then(|()| self.stdout.write_all(b"\n"))
            .and_then(|()| self.stdout.flush())
            .map_err(|error| Error::fatal(format!("write to stdout failed: {error}")))?;
        self.input.skip_optional_lf()?;
        Ok(())
    }

    fn parse_checkpoint(&mut self) -> Result<()> {
        self.checkpoint_requested = true;
        self.input.skip_optional_lf()?;
        Ok(())
    }

    pub(super) fn checkpoint(&mut self) -> Result<()> {
        self.checkpoint_requested = false;
        if !self.pack.entries.is_empty() {
            self.end_packfile()?;
        }
        self.dump_branches()?;
        self.dump_tags()?;
        self.dump_marks()?;
        Ok(())
    }

    pub(super) fn query_write(&mut self, bytes: &[u8]) -> Result<()> {
        if self.options.cat_blob_fd == 1 {
            self.stdout
                .write_all(bytes)
                .and_then(|()| self.stdout.flush())
                .map_err(|error| Error::fatal(format!("write to frontend failed: {error}")))?;
            return Ok(());
        }
        let fd = self.options.cat_blob_fd;
        if self.query_file.as_ref().is_none_or(|(number, _)| *number != fd) {
            let path = format!("/dev/fd/{fd}");
            let file = OpenOptions::new()
                .write(true)
                .open(&path)
                .map_err(|error| Error::fatal(format!("write to frontend failed: {error}")))?;
            self.query_file = Some((fd, file));
        }
        let Some((_, file)) = self.query_file.as_mut() else {
            return Err(Error::fatal("could not open frontend output"));
        };
        file.write_all(bytes)
            .and_then(|()| file.flush())
            .map_err(|error| Error::fatal(format!("write to frontend failed: {error}")))?;
        Ok(())
    }

    pub(super) fn warning(&mut self, text: &[u8]) -> Result<()> {
        self.stderr
            .write_all(b"warning: ")
            .and_then(|()| self.stderr.write_all(text))
            .and_then(|()| self.stderr.write_all(b"\n"))
            .and_then(|()| self.stderr.flush())
            .map_err(|error| Error::fatal(format!("write to stderr failed: {error}")))
    }

    pub(super) fn print_error(&mut self, text: &[u8]) -> Result<()> {
        self.stderr
            .write_all(b"error: ")
            .and_then(|()| self.stderr.write_all(text))
            .and_then(|()| self.stderr.write_all(b"\n"))
            .and_then(|()| self.stderr.flush())
            .map_err(|error| Error::fatal(format!("write to stderr failed: {error}")))
    }

    pub(super) fn report_error(&mut self, text: &[u8]) -> Result<()> {
        self.failure = true;
        self.print_error(text)
    }

    fn print_stats(&mut self) -> Result<()> {
        let total: u64 = self.object_count_by_type.iter().sum();
        let duplicates: u64 = self.duplicate_count.iter().sum();
        let mut out = Vec::new();
        out.extend_from_slice(b"git fast-import statistics:\n");
        out.extend_from_slice(b"---------------------------------------------------------------------\n");
        out.extend_from_slice(format!("Alloc'd objects: {:10}\n", self.alloc_count).as_bytes());
        out.extend_from_slice(
            format!("Total objects:   {:10} ({:10} duplicates                  )\n", total, duplicates).as_bytes(),
        );
        out.extend_from_slice(
            format!(
                "      blobs  :   {:10} ({:10} duplicates {:10} deltas of {:10} attempts)\n",
                self.object_count_by_type[2],
                self.duplicate_count[2],
                self.delta_count[2],
                self.delta_attempts[2]
            )
            .as_bytes(),
        );
        out.extend_from_slice(
            format!(
                "      trees  :   {:10} ({:10} duplicates {:10} deltas of {:10} attempts)\n",
                self.object_count_by_type[1],
                self.duplicate_count[1],
                self.delta_count[1],
                self.delta_attempts[1]
            )
            .as_bytes(),
        );
        out.extend_from_slice(
            format!(
                "      commits:   {:10} ({:10} duplicates {:10} deltas of {:10} attempts)\n",
                self.object_count_by_type[0],
                self.duplicate_count[0],
                self.delta_count[0],
                self.delta_attempts[0]
            )
            .as_bytes(),
        );
        out.extend_from_slice(
            format!(
                "      tags   :   {:10} ({:10} duplicates {:10} deltas of {:10} attempts)\n",
                self.object_count_by_type[3],
                self.duplicate_count[3],
                self.delta_count[3],
                self.delta_attempts[3]
            )
            .as_bytes(),
        );
        out.extend_from_slice(
            format!(
                "Total branches:  {:10} ({:10} loads     )\n",
                self.branch_count, self.branch_load_count
            )
            .as_bytes(),
        );
        out.extend_from_slice(format!("      marks:     {:10} ({:10} unique    )\n", 1024, self.marks_set_count).as_bytes());
        out.extend_from_slice(format!("      atoms:     {:10}\n", self.objects.len()).as_bytes());
        out.extend_from_slice(b"---------------------------------------------------------------------\n");
        self.stderr
            .write_all(&out)
            .and_then(|()| self.stderr.flush())
            .map_err(|error| Error::fatal(format!("write to stderr failed: {error}")))
    }
}

