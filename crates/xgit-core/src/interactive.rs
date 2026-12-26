//! `git add -i`, `git add -p` and `git add -e`.

use std::io::{BufRead, Write};
use std::path::Path;

use crate::environment::Environment;
use crate::odb::Odb;
use crate::pathspec::Pathspec;
use crate::repository::Repository;
use crate::{Error, Result};

#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub context: i32,
    pub interhunkcontext: i32,
    pub auto_advance: bool,
}

#[allow(clippy::too_many_arguments)]
pub fn run_add_i(
    _environment: &Environment,
    _repository: &Repository,
    _odb: &Odb,
    _directory: &Path,
    _prefix: &[u8],
    _pathspec: &Pathspec,
    _options: Options,
    _input: &mut dyn BufRead,
    _out: &mut dyn Write,
    _err: &mut dyn Write,
) -> Result<u8> {
    Err(Error::unsupported("interactive add"))
}

#[allow(clippy::too_many_arguments)]
pub fn run_edit(
    _environment: &Environment,
    _repository: &Repository,
    _odb: &Odb,
    _directory: &Path,
    _prefix: &[u8],
    _pathspec: &Pathspec,
    _out: &mut dyn Write,
    _err: &mut dyn Write,
) -> Result<u8> {
    Err(Error::unsupported("add --edit"))
}
