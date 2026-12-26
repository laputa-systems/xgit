//! `git add -i`, `git add -p`, `git add -e` and the hunk selector that other commands share.

mod add_i;
mod apply;
mod config;
mod patch;
mod session;
mod stats;

use std::io::{BufRead, Write};
use std::path::Path;

use crate::environment::Environment;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::pathspec::Pathspec;
use crate::repository::Repository;
use crate::Result;

use session::Session;

/// The options of the interactive commands.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub context: i32,
    pub interhunkcontext: i32,
    pub auto_advance: bool,
}

#[allow(clippy::too_many_arguments)]
pub fn run_add_i(
    environment: &Environment,
    repository: &Repository,
    odb: &Odb,
    directory: &Path,
    prefix: &[u8],
    pathspec: &Pathspec,
    options: Options,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8> {
    let session = Session::new(environment, repository, odb, directory, prefix);
    add_i::run_add_i(
        &session,
        pathspec,
        patch::Options {
            context: options.context,
            interhunkcontext: options.interhunkcontext,
            auto_advance: options.auto_advance,
        },
        input,
        out,
        err,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn run_add_p(
    environment: &Environment,
    repository: &Repository,
    odb: &Odb,
    directory: &Path,
    prefix: &[u8],
    pathspec: &Pathspec,
    options: Options,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8> {
    patch::run_add_p(
        environment,
        repository,
        odb,
        directory,
        prefix,
        pathspec,
        patch::Options {
            context: options.context,
            interhunkcontext: options.interhunkcontext,
            auto_advance: options.auto_advance,
        },
        input,
        out,
        err,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn run_edit(
    environment: &Environment,
    repository: &Repository,
    odb: &Odb,
    directory: &Path,
    prefix: &[u8],
    pathspec: &Pathspec,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8> {
    patch::run_edit(environment, repository, odb, directory, prefix, pathspec, out, err)
}

/// Select hunks of the change between `tree` and the index and unstage them, as
/// `git reset -p [<revision>]` does. `revision` is the text the user gave, `tree` its resolved
/// tree; `git reset -p HEAD` and no revision display the unstaged change with `HEAD` as the old
/// side.
#[allow(clippy::too_many_arguments)]
pub fn run_reset_p(
    environment: &Environment,
    repository: &Repository,
    odb: &Odb,
    directory: &Path,
    prefix: &[u8],
    revision: &[u8],
    tree: &Oid,
    pathspec: &Pathspec,
    options: Options,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8> {
    patch::run_reset_p(
        environment,
        repository,
        odb,
        directory,
        prefix,
        revision,
        tree,
        pathspec,
        patch::Options {
            context: options.context,
            interhunkcontext: options.interhunkcontext,
            auto_advance: options.auto_advance,
        },
        input,
        out,
        err,
    )
}
