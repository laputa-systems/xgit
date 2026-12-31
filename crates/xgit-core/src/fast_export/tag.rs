//! Tag export of `git fast-export`, ported from upstream `builtin/fast-export.c`.

use crate::gpg;
use crate::object::ObjectKind;
use crate::odb::{ReadError, Tag};
use crate::oid::Oid;
use crate::refspec::Refspec;
use crate::revwalk::{Revision, UNINTERESTING};
use crate::{Error, Result};

use super::commit::find_subslice;
use super::options::{SignMode, TagOfFilteredMode};
use super::Engine;

#[derive(Clone, Debug)]
pub(super) struct CmdlineEntry {
    pub name: Vec<u8>,
    pub oid: Oid,
    pub kind: ObjectKind,
    pub flags: u32,
}

#[derive(Clone, Debug)]
pub(crate) struct ExtraRef {
    pub name: Vec<u8>,
    pub oid: Oid,
}

#[derive(Clone, Debug)]
pub(super) struct PendingEntry {
    pub name: Vec<u8>,
    pub oid: Oid,
    pub kind: ObjectKind,
}

#[derive(Clone, Debug)]
pub(crate) struct TagRef {
    pub name: Vec<u8>,
    pub oid: Oid,
}

fn line_end(data: &[u8], start: usize) -> usize {
    data[start..].iter().position(|&byte| byte == b'\n').map_or(data.len(), |offset| start + offset)
}

impl Engine<'_> {
    pub(super) fn parse_tag_at(&mut self, oid: &Oid) -> Result<Tag> {
        let buffer = self.read_object(oid)?;
        match Tag::parse(oid, &buffer)? {
            Some(tag) => Ok(tag),
            None => Err(Error::fatal(format!("bogus tag object {oid}"))),
        }
    }

    /// Upstream `handle_tag`.
    pub(super) fn handle_tag(&mut self, name: &[u8], tag_oid: Oid, revision: &Revision<'_>) -> Result<()> {
        let buffer = self.read_object(&tag_oid)?;
        let outer = match Tag::parse(&tag_oid, &buffer)? {
            Some(tag) => tag,
            None => return Err(Error::fatal(format!("bogus tag object {tag_oid}"))),
        };
        let mut final_oid = outer.target;
        let mut final_kind = outer.kind;
        while final_kind == ObjectKind::Tag {
            let inner = self.parse_tag_at(&final_oid)?;
            final_oid = inner.target;
            final_kind = inner.kind;
        }
        if final_kind == ObjectKind::Tree {
            let text = format!(
                "omitting tag {tag_oid},\nsince tags of trees (or tags of tags of trees, etc.) are not supported."
            );
            self.warn(text.as_bytes())?;
            return Ok(());
        }
        let _ = final_oid;

        let message_position = find_subslice(&buffer, b"\n\n");
        let (message_start, initial_size) = match message_position {
            Some(at) => (Some(at + 2), buffer.len() - (at + 2)),
            None => (None, 0),
        };
        let mut message: Option<Vec<u8>> =
            message_start.map(|start| buffer[start..start + initial_size].to_vec());
        let mut message_size = initial_size;
        let header_end = message_start.map_or(buffer.len(), |start| start - 2);
        let tagger = find_subslice(&buffer[..header_end], b"\ntagger ");
        let fake_tagger = b"tagger Unspecified Tagger <unspecified-tagger> 0 +0000";
        let tagger_bytes: Vec<u8> = match tagger {
            Some(at) => {
                let start = at + 1;
                let end = line_end(&buffer, start);
                let raw = &buffer[start..end];
                if self.options.anonymize {
                    self.anonymizer.ident_line(raw)
                } else {
                    raw.to_vec()
                }
            }
            None if self.options.fake_missing_tagger => fake_tagger.to_vec(),
            None => Vec::new(),
        };
        let name = if self.options.anonymize {
            self.anonymizer.refname(name)
        } else {
            name.to_vec()
        };
        if self.options.anonymize && let Some(current) = message.take() {
            let mapped = self.anonymizer.tag_message(&current);
            message_size = mapped.len();
            message = Some(mapped);
        }

        if let Some(current) = message.as_deref() {
            let sig_offset = gpg::parse_signed_buffer(current);
            if sig_offset < message_size {
                match self.options.signed_tag_mode {
                    SignMode::WarnVerbatim => {
                        let text = format!("exporting signed tag {tag_oid}");
                        self.warn(text.as_bytes())?;
                    }
                    SignMode::Verbatim => {}
                    SignMode::WarnStrip => {
                        let text = format!("stripping signature from tag {tag_oid}");
                        self.warn(text.as_bytes())?;
                        message_size = sig_offset;
                    }
                    SignMode::Strip => message_size = sig_offset,
                    SignMode::Abort => {
                        return Err(Error::fatal(format!(
                            "encountered signed tag {tag_oid}; use --signed-tags=<mode> to handle it"
                        )));
                    }
                }
            }
        }

        let mut tagged_mark = self.marks.get(&outer.target).copied().unwrap_or(0);
        if tagged_mark == 0 {
            match self.options.tag_of_filtered_mode {
                TagOfFilteredMode::Abort => {
                    return Err(Error::fatal(format!(
                        "tag {tag_oid} tags unexported object; use --tag-of-filtered-object=<mode> to handle it"
                    )));
                }
                TagOfFilteredMode::Drop => return Ok(()),
                TagOfFilteredMode::Rewrite => {
                    if outer.kind == ObjectKind::Tag && !self.options.mark_tags {
                        return Err(Error::fatal(
                            "cannot export nested tags unless --mark-tags is specified.",
                        ));
                    } else if outer.kind == ObjectKind::Commit {
                        match self.rewrite_commit(&outer.target, revision) {
                            Some(commit) => {
                                tagged_mark = self.marks.get(&commit).copied().unwrap_or(0);
                            }
                            None => {
                                let mut line = b"reset ".to_vec();
                                line.extend_from_slice(&name);
                                line.extend_from_slice(b"\nfrom ");
                                line.extend_from_slice(Oid::null(self.hash).to_string().as_bytes());
                                line.extend_from_slice(b"\n\n");
                                self.write(&line)?;
                                return Ok(());
                            }
                        }
                    } else {
                        tagged_mark = self.marks.get(&outer.target).copied().unwrap_or(0);
                    }
                }
            }
        }

        if outer.kind == ObjectKind::Tag {
            let mut line = b"reset ".to_vec();
            line.extend_from_slice(&name);
            line.extend_from_slice(b"\nfrom ");
            line.extend_from_slice(Oid::null(self.hash).to_string().as_bytes());
            line.extend_from_slice(b"\n\n");
            self.write(&line)?;
        }
        let short_name = name.strip_prefix(b"refs/tags/").unwrap_or(&name);
        let mut out = b"tag ".to_vec();
        out.extend_from_slice(short_name);
        out.push(b'\n');
        self.write(&out)?;
        if self.options.mark_tags {
            let mark = self.mark_next_object(tag_oid);
            self.write_commit_line(b"mark :", mark.to_string().as_bytes())?;
        }
        let from = if tagged_mark != 0 {
            format!(":{tagged_mark}")
        } else {
            outer.target.to_string()
        };
        self.write_commit_line(b"from ", from.as_bytes())?;
        if self.options.show_original_ids {
            let mut line = b"original-oid ".to_vec();
            line.extend_from_slice(tag_oid.to_string().as_bytes());
            line.push(b'\n');
            self.write(&line)?;
        }
        let mut tail = tagger_bytes;
        if !tail.is_empty() {
            tail.push(b'\n');
        }
        tail.extend_from_slice(b"data ");
        tail.extend_from_slice(message_size.to_string().as_bytes());
        tail.push(b'\n');
        if let Some(current) = message.as_deref() {
            tail.extend_from_slice(&current[..message_size]);
        }
        tail.push(b'\n');
        self.write(&tail)
    }

    /// Upstream `get_tags_and_duplicates`.
    pub(super) fn get_tags_and_duplicates(
        &mut self,
        cmdline: &[CmdlineEntry],
        refspecs: &Refspec,
    ) -> Result<()> {
        for entry in cmdline {
            if entry.flags & UNINTERESTING != 0 {
                continue;
            }
            let found = self.names.dwim_ref(&entry.name)?;
            if found.len() != 1 {
                continue;
            }
            let mut full_name = found[0].0.clone();
            if !refspecs.is_empty()
                && let Some(private) = refspecs.apply(&full_name)?
            {
                full_name = private;
            }
            let object = match entry.kind {
                ObjectKind::Commit => Some((entry.oid, ObjectKind::Commit)),
                ObjectKind::Tag => {
                    let mut current = entry.oid;
                    let mut kind = entry.kind;
                    while kind == ObjectKind::Tag {
                        self.tag_refs.push(TagRef { name: full_name.clone(), oid: current });
                        let tag = match self.parse_tag_at(&current) {
                            Ok(tag) => tag,
                            Err(_) => {
                                return Err(Error::fatal(format!(
                                    "tag {} points nowhere?",
                                    String::from_utf8_lossy(&entry.name)
                                )));
                            }
                        };
                        current = tag.target;
                        kind = match self.object_kind(&current)? {
                            Some(kind) => kind,
                            None => {
                                return Err(Error::fatal(format!(
                                    "tag {} points nowhere?",
                                    String::from_utf8_lossy(&entry.name)
                                )));
                            }
                        };
                    }
                    Some((current, kind))
                }
                _ => None,
            };
            let Some((commit_oid, commit_kind)) = object else {
                let text = format!(
                    "{}: unexpected object of type {}, skipping.",
                    String::from_utf8_lossy(&entry.name),
                    entry.kind.name()
                );
                self.warn(text.as_bytes())?;
                continue;
            };
            match commit_kind {
                ObjectKind::Commit => {}
                ObjectKind::Blob => {
                    self.export_blob(&commit_oid)?;
                    continue;
                }
                other => {
                    let text = format!(
                        "tag points to object of unexpected type {}, skipping.",
                        other.name()
                    );
                    self.warn(text.as_bytes())?;
                    continue;
                }
            }
            if entry.kind != ObjectKind::Tag {
                self.extra_refs.push(ExtraRef { name: full_name.clone(), oid: commit_oid });
            }
            if !self.sources.contains_key(&commit_oid) {
                self.sources.insert(commit_oid, full_name);
            }
        }
        self.extra_refs.sort_by(|a, b| a.name.cmp(&b.name));
        self.extra_refs.dedup_by(|a, b| a.name == b.name);
        Ok(())
    }

    /// Upstream `handle_tags_and_duplicates` for the extra refs of command-line names.
    pub(super) fn handle_extra_refs(&mut self, revision: &Revision<'_>) -> Result<()> {
        let extra = self.extra_refs.clone();
        for entry in extra.iter().rev() {
            let name = if self.options.anonymize {
                self.anonymizer.refname(&entry.name)
            } else {
                entry.name.clone()
            };
            let rewritten = self.rewrite_commit(&entry.oid, revision);
            let Some(commit) = rewritten else {
                let mut line = b"reset ".to_vec();
                line.extend_from_slice(&name);
                line.extend_from_slice(b"\nfrom ");
                line.extend_from_slice(Oid::null(self.hash).to_string().as_bytes());
                line.extend_from_slice(b"\n\n");
                self.write(&line)?;
                continue;
            };
            let mark = self.marks.get(&commit).copied().unwrap_or(0);
            let mut line = b"reset ".to_vec();
            line.extend_from_slice(&name);
            line.extend_from_slice(b"\nfrom ");
            if mark != 0 {
                line.push(b':');
                line.extend_from_slice(mark.to_string().as_bytes());
                line.extend_from_slice(b"\n\n");
                self.write(&line)?;
                self.show_progress()?;
            } else if !self.options.reference_excluded_parents {
                line.extend_from_slice(Oid::null(self.hash).to_string().as_bytes());
                line.extend_from_slice(b"\n\n");
                self.write(&line)?;
            } else {
                line.extend_from_slice(commit.to_string().as_bytes());
                line.extend_from_slice(b"\n\n");
                self.write(&line)?;
            }
        }
        let tags = self.tag_refs.clone();
        for entry in tags.iter().rev() {
            self.handle_tag(&entry.name, entry.oid, revision)?;
        }
        Ok(())
    }

    /// Upstream `handle_deletes`: refspecs whose source is empty delete their destination.
    pub(super) fn handle_deletes(&mut self, refspecs: &Refspec) -> Result<()> {
        for item in refspecs.items() {
            if !item.src.as_deref().unwrap_or_default().is_empty() {
                continue;
            }
            let Some(dst) = item.dst.as_deref() else { continue };
            let mut line = b"reset ".to_vec();
            line.extend_from_slice(dst);
            line.extend_from_slice(b"\nfrom ");
            line.extend_from_slice(Oid::null(self.hash).to_string().as_bytes());
            line.extend_from_slice(b"\n\n");
            self.write(&line)?;
        }
        Ok(())
    }

    fn object_kind(&self, oid: &Oid) -> Result<Option<ObjectKind>> {
        match self.odb.info(oid) {
            Ok(info) => Ok(info.map(|info| info.kind)),
            Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => Err(error),
        }
    }
}
