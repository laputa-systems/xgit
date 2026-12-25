//! `git unpack-file`: write a blob's content to a new temporary file named
//! `.merge_file_XXXXXX` in the current directory and print its path.
//!
//! Ported from upstream Git `builtin/unpack-file.c` and the temporary file naming in
//! `wrapper.c`.

use std::ffi::OsString;
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use xgit_core::error::errno_text;
use xgit_core::object::ObjectKind;
use xgit_core::object_name::{Answer, ObjectNames, Options};
use xgit_core::odb::{Odb, ReadError};
use xgit_core::refs::Refs;
use xgit_core::tempfile;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{usage, usage_if_asked};

const USAGE: &str = "git unpack-file <blob>";

const PREFIX: &[u8] = b".merge_file_";

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    usage_if_asked(arguments, USAGE)?;
    if arguments.len() != 1 {
        return Err(usage(USAGE));
    }
    let name = arguments[0].as_bytes();
    let repository = context.repository()?;

    // Upstream `setup_git_directory` moves to the worktree root when the current directory is
    // inside it; a bare repository keeps its current directory.
    let original_directory = context.directory()?.to_owned();
    if repository.prefix(&original_directory).is_some()
        && let Some(root) = repository.work_tree.clone()
        && root != original_directory
    {
        context.change_directory(&root)?;
    }
    let directory = context.directory()?.to_owned();

    let data = {
        let refs = Refs::open(&repository)?;
        let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
        let names = ObjectNames::new(&repository, &context.environment, &original_directory, &refs, &odb);
        let data = blob_data(&odb, &names, name);
        let _ = odb.notices().write_to(&mut io::stderr().lock());
        data?
    };

    let mut line = create_temp_file(&data, &directory)?;
    line.push(b'\n');
    context.write(&line)?;
    Ok(0)
}

fn blob_data(odb: &Odb, names: &ObjectNames<'_>, name: &[u8]) -> Result<Vec<u8>> {
    let oid = match names.resolve(name, &Options::default())? {
        Answer::Found(named) => named.oid,
        _ => return Err(not_a_name(name)),
    };
    let hex = oid.to_string();
    let unreadable = || {
        let mut text = b"unable to read blob object ".to_vec();
        text.extend_from_slice(hex.as_bytes());
        Error::Fatal(text)
    };
    let object = match odb.read(&oid) {
        Ok(Some(object)) => object,
        Ok(None) | Err(ReadError::Corrupt(_)) => return Err(unreadable()),
        Err(ReadError::Failed(error)) => return Err(error),
    };
    if object.kind != ObjectKind::Blob {
        return Err(unreadable());
    }
    Ok(object.data)
}

fn not_a_name(name: &[u8]) -> Error {
    let mut text = b"Not a valid object name ".to_vec();
    text.extend_from_slice(name);
    Error::Fatal(text)
}

fn create_temp_file(data: &[u8], directory: &Path) -> Result<Vec<u8>> {
    let (name, mut file) = tempfile::create(PREFIX).map_err(|error| create_error(directory, &error))?;
    file.write_all(data).map_err(|error| {
        Error::Fatal([b"unable to write temp-file: ", errno_text(&error).as_bytes()].concat())
    })?;
    Ok(name)
}

fn create_error(directory: &Path, error: &io::Error) -> Error {
    let absolute = absolute_path(directory, &[PREFIX, b"XXXXXX"].concat());
    let mut message = b"Unable to create temporary file '".to_vec();
    message.extend_from_slice(&absolute);
    message.extend_from_slice(b"': ");
    message.extend_from_slice(errno_text(error).as_bytes());
    Error::Fatal(message)
}

fn absolute_path(directory: &Path, path: &[u8]) -> Vec<u8> {
    if path.first() == Some(&b'/') {
        return path.to_vec();
    }
    let mut absolute = directory.as_os_str().as_bytes().to_vec();
    if absolute.last() != Some(&b'/') {
        absolute.push(b'/');
    }
    absolute.extend_from_slice(path);
    absolute
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_paths_prepend_the_working_directory_unless_already_absolute() {
        let directory = Path::new("/work/tree");
        assert_eq!(absolute_path(directory, b".merge_file_abc123"), b"/work/tree/.merge_file_abc123");
        assert_eq!(absolute_path(directory, b"/tmp/x"), b"/tmp/x");
        assert_eq!(absolute_path(Path::new("/"), b".merge_file_abc123"), b"/.merge_file_abc123");
    }
}
