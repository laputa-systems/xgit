use std::os::unix::ffi::OsStrExt as _;

use crate::object::ObjectKind;
use crate::oid::Oid;
use crate::wildmatch::{self, Flags};
use crate::{Error, Result};

use super::tree::CombineNotes;
use super::{GIT_NOTES_DEFAULT_REF, GIT_NOTES_DISPLAY_REF_ENVIRONMENT, Notes, NotesTree, expand_notes_ref, warning};

#[derive(Clone, Debug)]
pub struct DisplayOptions {
    /// Less than zero is unset: show default notes when nothing else is selected.
    pub use_default_notes: i32,
    pub extra_notes_refs: Vec<Vec<u8>>,
}

impl Default for DisplayOptions {
    fn default() -> Self {
        Self { use_default_notes: -1, extra_notes_refs: Vec::new() }
    }
}

impl DisplayOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn enable_default(&mut self, show_notes: &mut bool) {
        self.use_default_notes = 1;
        *show_notes = true;
    }

    pub fn enable_ref(&mut self, show_notes: &mut bool, reference: &[u8]) {
        let mut expanded = reference.to_vec();
        expand_notes_ref(&mut expanded);
        self.extra_notes_refs.push(expanded);
        *show_notes = true;
    }

    pub fn disable(&mut self, show_notes: &mut bool) {
        self.use_default_notes = -1;
        self.extra_notes_refs.clear();
        *show_notes = false;
    }
}

#[derive(Debug)]
pub struct DisplayNotes {
    trees: Vec<NotesTree>,
}

fn has_glob_specials(text: &[u8]) -> bool {
    text.iter().any(|&byte| matches!(byte, b'?' | b'*' | b'['))
}

fn push_unique(list: &mut Vec<Vec<u8>>, name: Vec<u8>) {
    if !list.iter().any(|existing| existing == &name) {
        list.push(name);
    }
}

/// Upstream `string_list_add_refs_by_glob`.
pub fn add_refs_by_glob(notes: &Notes<'_>, list: &mut Vec<Vec<u8>>, glob: &[u8]) -> Result<()> {
    if has_glob_specials(glob) {
        let mut pattern = Vec::with_capacity(glob.len() + 6);
        if !glob.starts_with(b"refs/") {
            pattern.extend_from_slice(b"refs/");
        }
        pattern.extend_from_slice(glob);
        for reference in notes.refs.list(b"refs/")? {
            if wildmatch::matches(&pattern, &reference.name, Flags::default()) {
                push_unique(list, reference.name);
            }
        }
    } else {
        if notes.resolve_oid(glob)?.is_none() {
            let mut text = b"notes ref ".to_vec();
            text.extend_from_slice(glob);
            text.extend_from_slice(b" is invalid");
            warning(&text);
        }
        push_unique(list, glob.to_vec());
    }
    Ok(())
}

/// Upstream `string_list_add_refs_from_colon_sep`.
pub fn add_refs_from_colon_sep(notes: &Notes<'_>, list: &mut Vec<Vec<u8>>, globs: &[u8]) -> Result<()> {
    for part in globs.split(|&byte| byte == b':') {
        if !part.is_empty() {
            add_refs_by_glob(notes, list, part)?;
        }
    }
    Ok(())
}

/// Upstream `load_display_notes`.
pub fn load_display_notes(notes: &Notes<'_>, options: Option<&DisplayOptions>) -> Result<DisplayNotes> {
    let mut display_refs: Vec<Vec<u8>> = Vec::new();
    let mut load_config_refs = false;
    let use_default = options.is_none()
        || options.is_some_and(|opt| {
            opt.use_default_notes > 0
                || (opt.use_default_notes == -1 && opt.extra_notes_refs.is_empty())
        });
    if use_default {
        push_unique(&mut display_refs, notes.default_ref()?);
        if let Some(value) = notes.environment.get(GIT_NOTES_DISPLAY_REF_ENVIRONMENT) {
            add_refs_from_colon_sep(notes, &mut display_refs, value.as_bytes())?;
        } else {
            load_config_refs = true;
        }
    }
    if load_config_refs {
        for entry in notes.repository.config.entries() {
            if entry.key == b"notes.displayref" {
                let value = entry.string()?.to_vec();
                add_refs_by_glob(notes, &mut display_refs, &value)?;
            }
        }
    }
    if let Some(options) = options {
        for extra in &options.extra_notes_refs {
            add_refs_by_glob(notes, &mut display_refs, extra)?;
        }
    }
    let mut trees = Vec::with_capacity(display_refs.len());
    for reference in display_refs {
        trees.push(NotesTree::init(notes, Some(&reference), Some(CombineNotes::Ignore), 0)?);
    }
    Ok(DisplayNotes { trees })
}

impl DisplayNotes {
    /// Upstream `format_display_notes`.
    pub fn format(
        &mut self,
        notes: &Notes<'_>,
        object: &Oid,
        out: &mut Vec<u8>,
        output_encoding: Option<&[u8]>,
        raw: bool,
    ) -> Result<()> {
        for tree in &mut self.trees {
            format_note(notes, tree, object, out, output_encoding, raw)?;
        }
        Ok(())
    }
}

/// Upstream `format_note`.
pub fn format_note(
    notes: &Notes<'_>,
    tree: &mut NotesTree,
    object: &Oid,
    out: &mut Vec<u8>,
    output_encoding: Option<&[u8]>,
    raw: bool,
) -> Result<()> {
    let Some(note) = tree.get_note(notes, object)? else { return Ok(()) };
    let Some(mut data) = notes.read_blob(&note)? else { return Ok(()) };
    if let Some(encoding) = output_encoding
        && !encoding.is_empty()
        && !crate::commit_object::is_utf8_encoding(Some(encoding))
    {
        return Err(Error::unsupported(format!(
            "re-encoding a note to {}",
            String::from_utf8_lossy(encoding)
        )));
    }
    if data.last() == Some(&b'\n') {
        data.pop();
    }
    if !raw {
        let reference = tree.ref_name();
        match reference {
            Some(reference) if reference != GIT_NOTES_DEFAULT_REF => {
                let mut short = reference;
                if let Some(rest) = short.strip_prefix(b"refs/") {
                    short = rest;
                }
                if let Some(rest) = short.strip_prefix(b"notes/") {
                    short = rest;
                }
                out.extend_from_slice(b"\nNotes (");
                out.extend_from_slice(short);
                out.extend_from_slice(b"):\n");
            }
            _ => out.extend_from_slice(b"\nNotes:\n"),
        }
    }
    let mut position = 0usize;
    while position < data.len() {
        let end = data[position..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(data.len(), |offset| position + offset);
        if !raw {
            out.extend_from_slice(b"    ");
        }
        out.extend_from_slice(&data[position..end]);
        out.push(b'\n');
        position = end + 1;
    }
    Ok(())
}

#[allow(dead_code)]
fn kind_is_blob(kind: ObjectKind) -> bool {
    kind == ObjectKind::Blob
}
