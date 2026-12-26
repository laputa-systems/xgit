//! `git notes` and the notes tree: fanout layout, note blobs, display and rewrite.
//!
//! Behavior follows upstream `notes.c`, `notes-utils.c`, `notes-merge.c` and
//! `builtin/notes.c`.

mod display;
mod merge;
mod rewrite;
mod tree;
#[cfg(test)]
mod tests;

use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::environment::Environment;
use crate::loose;
use crate::object::ObjectKind;
use crate::object_name::{Answer, Hint, ObjectNames, Options as NameOptions};
use crate::odb::{Odb, ReadError};
use crate::oid::Oid;
use crate::refs::Refs;
use crate::repository::Repository;
use crate::{Error, Result};

pub use display::{
    DisplayNotes, DisplayOptions, add_refs_by_glob, add_refs_from_colon_sep, format_note,
    load_display_notes,
};
pub use merge::{
    MergeOptions, MergeOutcome, NotesMergeStrategy, find_merge_in_progress, merge_abort, merge_commit,
    merge_worktree_display, notes_merge, set_merge_ref, update_notes_ref, NOTES_MERGE_PARTIAL,
    NOTES_MERGE_REF, NOTES_MERGE_WORKTREE,
};
pub use rewrite::{RewriteConfig, RewriteTrees, init_copy_notes_for_rewrite};
pub use tree::{
    CombineNotes, NotesTree, NOTES_INIT_EMPTY, NOTES_INIT_WRITABLE, NOTES_PRUNE_DRYRUN, NOTES_PRUNE_VERBOSE,
    combine_notes_cat_sort_uniq, combine_notes_concatenate, combine_notes_ignore, combine_notes_overwrite,
    construct_path_with_fanout,
};

pub const GIT_NOTES_DEFAULT_REF: &[u8] = b"refs/notes/commits";
pub const GIT_NOTES_REF_ENVIRONMENT: &str = "GIT_NOTES_REF";
pub const GIT_NOTES_DISPLAY_REF_ENVIRONMENT: &str = "GIT_NOTES_DISPLAY_REF";
pub const GIT_NOTES_REWRITE_MODE_ENVIRONMENT: &str = "GIT_NOTES_REWRITE_MODE";
pub const GIT_NOTES_REWRITE_REF_ENVIRONMENT: &str = "GIT_NOTES_REWRITE_REF";

/// One notes tree and the object database operations it needs.
pub struct Notes<'a> {
    pub(crate) repository: &'a Repository,
    pub(crate) environment: &'a Environment,
    pub(crate) refs: &'a Refs,
    pub(crate) odb: &'a Odb,
    pub(crate) directory: PathBuf,
    pub(crate) writer: loose::Writer<'a>,
}

impl std::fmt::Debug for Notes<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Notes").field("directory", &self.directory).finish_non_exhaustive()
    }
}

impl<'a> Notes<'a> {
    pub fn new(
        repository: &'a Repository,
        environment: &'a Environment,
        refs: &'a Refs,
        odb: &'a Odb,
        directory: &Path,
    ) -> Result<Self> {
        let writer = loose::Writer::open(odb, &repository.config, environment)?;
        Ok(Self {
            repository,
            environment,
            refs,
            odb,
            directory: directory.to_owned(),
            writer,
        })
    }

    pub fn odb(&self) -> &'a Odb {
        self.odb
    }

    pub fn refs(&self) -> &'a Refs {
        self.refs
    }

    pub fn repository(&self) -> &'a Repository {
        self.repository
    }

    pub fn environment(&self) -> &'a Environment {
        self.environment
    }

    pub fn writer(&self) -> &loose::Writer<'a> {
        &self.writer
    }

    pub(crate) fn names(&self) -> ObjectNames<'_> {
        ObjectNames::new(
            self.repository,
            self.environment,
            &self.directory,
            self.refs,
            self.odb,
        )
    }

    /// Resolves `name` the way `repo_get_oid` does, or `None` when it names no object.
    pub fn resolve_oid(&self, name: &[u8]) -> Result<Option<Oid>> {
        let names = self.names();
        match names.resolve(name, &NameOptions::default()) {
            Ok(Answer::Found(named)) => Ok(Some(named.oid)),
            Ok(_) => Ok(None),
            Err(error @ Error::Unsupported(_)) => Err(error),
            Err(_) => Ok(None),
        }
    }

    /// Resolves `name` the way `repo_get_oid_treeish` does.
    pub fn resolve_treeish(&self, name: &[u8]) -> Result<Option<Oid>> {
        let names = self.names();
        let options = NameOptions { hint: Hint::Treeish, ..NameOptions::default() };
        match names.resolve(name, &options) {
            Ok(Answer::Found(named)) => Ok(Some(named.oid)),
            Ok(_) => Ok(None),
            Err(error @ Error::Unsupported(_)) => Err(error),
            Err(_) => Ok(None),
        }
    }

    /// The notes ref used when none is selected: `GIT_NOTES_REF`, `core.notesRef`, default.
    pub fn default_ref(&self) -> Result<Vec<u8>> {
        default_notes_ref(self.environment, &self.repository.config)
    }

    /// Initializes a notes tree from `notes_ref`, or from the default ref when `None`.
    pub fn init_notes(
        &self,
        notes_ref: Option<&[u8]>,
        combine: Option<CombineNotes>,
        flags: u32,
    ) -> Result<NotesTree> {
        NotesTree::init(self, notes_ref, combine, flags)
    }

    /// Upstream `init_notes_check`.
    pub fn init_notes_check(&self, subcommand: &[u8], flags: u32) -> Result<NotesTree> {
        let tree = self.init_notes(None, None, flags)?;
        let reference = if flags & NOTES_INIT_WRITABLE != 0 {
            tree.update_ref()
        } else {
            tree.ref_name()
        };
        if !reference.is_some_and(|name| name.starts_with(b"refs/notes/")) {
            let reference = reference.unwrap_or_default();
            let mut text = b"refusing to ".to_vec();
            text.extend_from_slice(subcommand);
            text.extend_from_slice(b" notes in ");
            text.extend_from_slice(reference);
            text.extend_from_slice(b" (outside of refs/notes/)");
            return Err(Error::fatal(text));
        }
        Ok(tree)
    }

    /// Writes a notes tree and its commit object, then updates the notes ref.
    pub fn commit_notes(&self, tree: &mut NotesTree, msg: &[u8]) -> Result<()> {
        commit_notes(self, tree, msg)
    }

    pub fn read_blob(&self, oid: &Oid) -> Result<Option<Vec<u8>>> {
        match self.odb.read(oid) {
            Ok(Some(object)) if object.kind == ObjectKind::Blob => Ok(Some(object.data)),
            Ok(_) => Ok(None),
            Err(ReadError::Failed(error)) => Err(error),
            Err(ReadError::Corrupt(summary)) => Err(Error::Fatal(summary)),
        }
    }

    pub fn has_object(&self, oid: &Oid) -> Result<bool> {
        match self.odb.exists(oid) {
            Ok(found) => Ok(found),
            Err(ReadError::Failed(error)) => Err(error),
            Err(ReadError::Corrupt(summary)) => Err(Error::Fatal(summary)),
        }
    }
}

/// Upstream `default_notes_ref`.
pub fn default_notes_ref(environment: &Environment, config: &Config) -> Result<Vec<u8>> {
    if let Some(value) = environment.get(GIT_NOTES_REF_ENVIRONMENT) {
        return Ok(value.as_bytes().to_vec());
    }
    if let Some(value) = config.string("core.notesref")? {
        return Ok(value.to_vec());
    }
    Ok(GIT_NOTES_DEFAULT_REF.to_vec())
}

/// Upstream `expand_notes_ref`.
pub fn expand_notes_ref(name: &mut Vec<u8>) {
    if name.starts_with(b"refs/notes/") {
        return;
    }
    if name.starts_with(b"notes/") {
        name.splice(0..0, b"refs/".iter().copied());
    } else {
        name.splice(0..0, b"refs/notes/".iter().copied());
    }
}

/// Upstream `expand_loose_notes_ref`: an existing revision stays as it is.
pub fn expand_loose_notes_ref(notes: &Notes<'_>, name: &mut Vec<u8>) -> Result<()> {
    let is_object = notes.resolve_oid(name)?.is_some();
    if !is_object {
        expand_notes_ref(name);
    }
    Ok(())
}

/// Upstream `create_notes_commit`.
pub(crate) fn create_notes_commit(
    notes: &Notes<'_>,
    tree: &mut NotesTree,
    parents: Option<Vec<Oid>>,
    msg: &[u8],
) -> Result<Oid> {
    let tree_oid = tree.write(notes)?;
    let parents = match parents {
        Some(parents) => parents,
        None => {
            let mut found = Vec::new();
            if let Some(reference) = tree.ref_name()
                && let crate::refs::Resolution::Found { oid, .. } = notes.refs.resolve(reference)?
            {
                match notes.odb.commit(&oid) {
                    Ok(Some(_)) => found.push(oid),
                    Ok(None) => {
                        let mut text = b"Failed to find/parse commit ".to_vec();
                        text.extend_from_slice(reference);
                        return Err(Error::fatal(text));
                    }
                    Err(ReadError::Failed(error)) => return Err(error),
                    Err(ReadError::Corrupt(summary)) => return Err(Error::Fatal(summary)),
                }
            }
            found
        }
    };
    commit_tree_object(notes, &tree_oid, &parents, msg)
}

fn commit_tree_object(notes: &Notes<'_>, tree: &Oid, parents: &[Oid], msg: &[u8]) -> Result<Oid> {
    use crate::commit_object::{self, Commit};
    use crate::ident::{self, IdentFlags, IdentSettings};

    if msg.contains(&0) {
        return Err(Error::failed(b"a NUL byte in commit log message not allowed.".to_vec()));
    }
    for parent in parents {
        match notes.odb.info(parent) {
            Ok(Some(info)) if info.kind == ObjectKind::Commit => {}
            Ok(_) => {
                return Err(Error::fatal(format!(
                    "Failed to find/parse commit {}",
                    parent
                )));
            }
            Err(ReadError::Failed(error)) => return Err(error),
            Err(ReadError::Corrupt(summary)) => return Err(Error::Fatal(summary)),
        }
    }
    let settings = IdentSettings::from_config(&notes.repository.config)?;
    let author = ident::author_info(notes.environment, &settings, IdentFlags::STRICT)
        .map_err(ident::report_failure)?;
    let committer = ident::committer_info(notes.environment, &settings, IdentFlags::STRICT)
        .map_err(ident::report_failure)?;
    let configured_encoding =
        notes.repository.config.string("i18n.commitencoding")?.map(|value| value.to_vec());
    let encoding_is_utf8 = commit_object::is_utf8_encoding(configured_encoding.as_deref());
    let encoding = if encoding_is_utf8 { None } else { configured_encoding };
    let commit = Commit {
        tree: *tree,
        parents: parents.to_vec(),
        author,
        committer,
        encoding,
        extra_headers: Vec::new(),
        message: msg.to_vec(),
    };
    let data = commit.to_bytes();
    notes.writer.write(ObjectKind::Commit, &data, || {
        Error::fatal("Failed to commit notes tree to database")
    })
}

/// Upstream `commit_notes`.
fn commit_notes(notes: &Notes<'_>, tree: &mut NotesTree, msg: &[u8]) -> Result<()> {
    if !tree.is_initialized() || tree.update_ref().is_none_or(|reference| reference.is_empty()) {
        return Err(Error::fatal("Cannot commit uninitialized/unreferenced notes tree"));
    }
    if !tree.is_dirty() {
        return Ok(());
    }
    let mut buffer = msg.to_vec();
    if !buffer.is_empty() && buffer.last() != Some(&b'\n') {
        buffer.push(b'\n');
    }
    let commit_oid = create_notes_commit(notes, tree, None, &buffer)?;
    let mut	log = b"notes: ".to_vec();
    log.extend_from_slice(&buffer);
    let reference = tree.update_ref().unwrap_or_default().to_vec();
    update_ref(notes, &reference, &commit_oid, &log)
}

/// Updates a ref as `refs_update_ref(..., UPDATE_REFS_DIE_ON_ERR)` does.
pub(crate) fn update_ref(notes: &Notes<'_>, name: &[u8], oid: &Oid, message: &[u8]) -> Result<()> {
    use crate::refs::{LogPolicy, NewValue, RefUpdate, SymbolicPolicy, UpdateContext};
    let context = UpdateContext {
        repository: notes.repository,
        environment: notes.environment,
        odb: notes.odb,
    };
    let update = RefUpdate {
        name: name.to_vec(),
        new: Some(NewValue::Oid(*oid)),
        old: None,
        symbolic: SymbolicPolicy::Follow,
        log: LogPolicy::Configured,
        message: message.to_vec(),
    };
    notes.refs.update(vec![update], &context)
}

fn stderr(bytes: &[u8]) {
    let _ = std::io::stderr().lock().write_all(bytes);
}

/// Prints `warning: <text>` as upstream `warning()` does.
pub(crate) fn warning(text: &[u8]) {
    let mut line = b"warning: ".to_vec();
    line.extend_from_slice(text);
    line.push(b'\n');
    stderr(&line);
}

pub(crate) fn error_text(error: &Error) -> Vec<u8> {
    match error {
        Error::Fatal(text) | Error::Unsupported(text) => text.clone(),
        Error::Failed { message, .. } => message.clone(),
        Error::Usage { text, .. } => text.clone(),
        Error::Status(status) => format!("status {status}").into_bytes(),
        Error::ClosedOutput => b"closed output".to_vec(),
    }
}
