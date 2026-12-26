//! Copying notes across `git commit --amend`, as upstream `commit_post_rewrite` does.

use std::path::Path;

use crate::environment::Environment;
use crate::notes::{Notes, init_copy_notes_for_rewrite};
use crate::odb::Odb;
use crate::oid::Oid;
use crate::refs::Refs;
use crate::repository::Repository;
use crate::Result;

const MESSAGE: &[u8] = b"Notes added by 'git commit --amend'";

/// Copies `from`'s notes to `to` in every notes ref that `notes.rewrite.*` selects.
#[allow(clippy::too_many_arguments)]
pub fn copy_notes_rewrite(
    repository: &Repository,
    environment: &Environment,
    refs: &Refs,
    odb: &Odb,
    directory: &Path,
    from: &Oid,
    to: &Oid,
) -> Result<()> {
    let notes = Notes::new(repository, environment, refs, odb, directory)?;
    let Some(mut trees) = init_copy_notes_for_rewrite(&notes, b"amend")? else {
        return Ok(());
    };
    let _ = trees.copy_note_for_rewrite(&notes, from, to)?;
    trees.finish_copy_notes_for_rewrite(&notes, MESSAGE)
}
