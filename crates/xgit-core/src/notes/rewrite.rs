use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;

use crate::oid::Oid;
use crate::Result;

use super::display::add_refs_by_glob;
use super::display::add_refs_from_colon_sep;
use super::tree::CombineNotes;
use super::{
    GIT_NOTES_REWRITE_MODE_ENVIRONMENT, GIT_NOTES_REWRITE_REF_ENVIRONMENT, NOTES_INIT_WRITABLE, Notes,
    NotesTree, commit_notes, warning,
};

/// Loaded notes trees that a rewriting command copies notes across.
#[derive(Debug)]
pub struct RewriteTrees {
    combine: Option<CombineNotes>,
    trees: Vec<NotesTree>,
}

pub type RewriteConfig = RewriteTrees;

fn error_line(text: &[u8]) {
    let mut line = b"error: ".to_vec();
    line.extend_from_slice(text);
    line.push(b'\n');
    let _ = std::io::stderr().lock().write_all(&line);
}

/// Upstream `init_copy_notes_for_rewrite`. `None` when rewriting is disabled or no ref matches.
pub fn init_copy_notes_for_rewrite(notes: &Notes<'_>, command: &[u8]) -> Result<Option<RewriteTrees>> {
    let mut enabled = true;
    let mut combine = Some(CombineNotes::Concatenate);
    let mut refs: Vec<Vec<u8>> = Vec::new();
    let mut refs_from_env = false;
    let mut mode_from_env = false;

    if let Some(value) = notes.environment.get(GIT_NOTES_REWRITE_MODE_ENVIRONMENT) {
        mode_from_env = true;
        combine = CombineNotes::parse(value.as_bytes());
        if combine.is_none() {
            let mut text = b"Bad GIT_NOTES_REWRITE_MODE value: '".to_vec();
            text.extend_from_slice(value.as_bytes());
            text.push(b'\'');
            error_line(&text);
        }
    }
    if let Some(value) = notes.environment.get(GIT_NOTES_REWRITE_REF_ENVIRONMENT) {
        refs_from_env = true;
        add_refs_from_colon_sep(notes, &mut refs, value.as_bytes())?;
    }
    for entry in notes.repository.config.entries() {
        let rest = entry.key.strip_prefix(b"notes.rewrite.").filter(|rest| *rest == command);
        if rest.is_some() {
            enabled = entry.flag()?;
            continue;
        }
        if !mode_from_env && entry.key == b"notes.rewritemode" {
            let value = entry.string()?.to_vec();
            combine = CombineNotes::parse(&value);
            if combine.is_none() {
                let mut text = b"Bad notes.rewriteMode value: '".to_vec();
                text.extend_from_slice(&value);
                text.push(b'\'');
                error_line(&text);
            }
            continue;
        }
        if !refs_from_env && entry.key == b"notes.rewriteref" {
            let value = entry.string()?.to_vec();
            if value.starts_with(b"refs/notes/") {
                add_refs_by_glob(notes, &mut refs, &value)?;
            } else {
                let mut text = b"Refusing to rewrite notes in ".to_vec();
                text.extend_from_slice(&value);
                text.extend_from_slice(b" (outside of refs/notes/)");
                warning(&text);
            }
        }
    }
    if !enabled || refs.is_empty() {
        return Ok(None);
    }
    let mut trees = Vec::with_capacity(refs.len());
    for reference in refs {
        trees.push(NotesTree::init(
            notes,
            Some(&reference),
            Some(CombineNotes::Ignore),
            NOTES_INIT_WRITABLE,
        )?);
    }
    Ok(Some(RewriteTrees { combine, trees }))
}

impl RewriteTrees {
    /// Upstream `copy_note_for_rewrite`.
    pub fn copy_note_for_rewrite(&mut self, notes: &Notes<'_>, from: &Oid, to: &Oid) -> Result<bool> {
        let mut failed = false;
        for tree in &mut self.trees {
            if tree.copy_note(notes, from, to, true, self.combine)? {
                failed = true;
            }
        }
        Ok(failed)
    }

    /// Upstream `finish_copy_notes_for_rewrite`.
    pub fn finish_copy_notes_for_rewrite(self, notes: &Notes<'_>, msg: &[u8]) -> Result<()> {
        for mut tree in self.trees {
            commit_notes(notes, &mut tree, msg)?;
        }
        Ok(())
    }
}
