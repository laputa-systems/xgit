//! Temporary files and the final names that they get when everything is known to be good.

use std::collections::hash_map::RandomState;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, Permissions};
use std::hash::{BuildHasher as _, Hasher as _};
use std::io::{self, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use crate::error::{errno_text, message};
use crate::interrupt::{create_temporary, finish_temporary};
use crate::loose::{Existing, Named, Placement};
use crate::odb::{Notices, Odb};
use crate::oid::Oid;
use crate::{Error, Result};

const READ_ONLY: u32 = 0o444;

/// The files that make up a pack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Part {
    Pack,
    Reverse,
    Index,
    Keep,
    Promisor,
}

impl Part {
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Pack => "pack",
            Self::Reverse => "rev",
            Self::Index => "idx",
            Self::Keep => "keep",
            Self::Promisor => "promisor",
        }
    }
}

/// The name of another part of the same pack. Upstream `derive_filename`.
pub(super) fn derive(name: &Path, from: Part, to: Part) -> Result<PathBuf> {
    let stem = name.as_os_str().as_bytes().strip_suffix(from.extension().as_bytes());
    let Some(stem) = stem.filter(|stem| stem.ends_with(b".")) else {
        return Err(Error::Fatal(message([
            &"packfile name '" as _,
            &name as _,
            &format!("' does not end with '.{}'", from.extension()) as _,
        ])));
    };
    Ok(OsString::from_vec([stem, to.extension().as_bytes()].concat()).into())
}

/// Where a finished file goes.
#[derive(Clone, Debug)]
pub(super) enum Destination<'a> {
    /// The name the user gave or one derived from it.
    Path(PathBuf),
    /// `pack-<checksum>` in the object database.
    Database(&'a Odb),
}

/// A file that is removed again unless it gets its final name.
#[derive(Debug)]
pub(super) struct Temporary<'a> {
    pub path: PathBuf,
    /// The path as messages show it.
    pub shown: PathBuf,
    destination: Destination<'a>,
    part: Part,
}

impl Drop for Temporary<'_> {
    fn drop(&mut self) {
        let _ = finish_temporary(&self.path, || match fs::remove_file(&self.path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            removed => removed,
        });
    }
}

impl<'a> Temporary<'a> {
    /// Creates the pack itself. One with a given name is written in place, and must not exist.
    pub fn pack(destination: Destination<'a>) -> Result<(Self, File)> {
        let Destination::Path(path) = &destination else { return Self::beside(destination, Part::Pack) };
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true).mode(0o600);
        let file = create_temporary(path, || options.open(path))
            .map_err(|error| Error::io("unable to create", path, &error))?;
        let (path, shown) = (path.clone(), path.clone());
        Ok((Self { path, shown, destination, part: Part::Pack }, file))
    }

    /// Creates a file under a name of its own in the directory it is meant for. A destination
    /// that exists stays as it is until the new file is complete.
    pub fn beside(destination: Destination<'a>, part: Part) -> Result<(Self, File)> {
        let (directory, shown, mode) = match &destination {
            Destination::Path(path) => {
                let parent = path.parent().unwrap_or(Path::new("")).to_owned();
                (parent.clone(), parent, 0o600)
            }
            Destination::Database(odb) => {
                let (path, shown) = odb.directory();
                (path.join("pack"), shown.join("pack"), READ_ONLY)
            }
        };
        let failed = |error: &io::Error| match &destination {
            Destination::Path(path) => Error::io("unable to create", path, error),
            Destination::Database(_) => {
                let name = directory.join(format!("tmp_{}_XXXXXX", part.extension()));
                Error::io("Unable to create temporary file", &name, error)
            }
        };
        if let Destination::Database(_) = &destination {
            fs::create_dir_all(&directory).map_err(|error| failed(&error))?;
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true).mode(mode);
        loop {
            let name = format!("tmp_{}_{}", part.extension(), random_suffix());
            let path = directory.join(&name);
            match create_temporary(&path, || options.open(&path)) {
                Ok(file) => {
                    let shown = shown.join(name);
                    return Ok((Self { path, shown, destination, part }, file));
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(failed(&error)),
            }
        }
    }

    /// Gives the file its final name. In the object database that name may be taken by a file
    /// with the same content. Upstream `rename_tmp_packfile`.
    pub fn publish(self, checksum: &Oid, placement: Placement, notices: &Notices) -> Result<()> {
        match &self.destination {
            Destination::Path(path) => {
                // Upstream only tries to set the mode.
                let _ = fs::set_permissions(&self.path, Permissions::from_mode(READ_ONLY));
                let rename = || if *path == self.path { Ok(()) } else { fs::rename(&self.path, path) };
                finish_temporary(&self.path, rename)
                    .map_err(|error| Error::io("unable to create", path, &error))?;
                if *path == self.path {
                    std::mem::forget(self);
                }
                Ok(())
            }
            Destination::Database(odb) => {
                let (path, shown) = database_name(odb, checksum, self.part);
                let temporary = Named { path: &self.path, shown: &self.shown };
                let target = Named { path: &path, shown: &shown };
                placement.finalize(temporary, target, Existing::Compare).map_err(|error| match error {
                    Error::Failed { message: text, .. } => {
                        notices.error(text);
                        let extension = self.part.extension();
                        Error::Fatal(message([
                            &format!("unable to rename temporary '*.{extension}' file to '") as _,
                            &shown.as_path() as _,
                            &"'" as _,
                        ]))
                    }
                    error => error,
                })
            }
        }
    }
}

/// The path of a part of the pack with this checksum, and how messages show it.
fn database_name(odb: &Odb, checksum: &Oid, part: Part) -> (PathBuf, PathBuf) {
    let (path, shown) = odb.directory();
    let name = format!("pack/pack-{checksum}.{}", part.extension());
    (path.join(&name), shown.join(name))
}

/// A file that says something about the pack beside it. It exists before the pack does, and
/// is removed again if the pack never gets its name.
#[derive(Debug)]
pub(super) struct Note {
    path: PathBuf,
    confirmed: bool,
}

impl Note {
    pub fn confirm(&mut self) {
        self.confirmed = true;
        let _ = finish_temporary(&self.path, || Ok(()));
    }
}

impl Drop for Note {
    fn drop(&mut self) {
        if !self.confirmed {
            let _ = finish_temporary(&self.path, || fs::remove_file(&self.path));
        }
    }
}

/// None without a text and when the file exists already. Upstream `write_special_file`.
pub(super) fn write_note(
    pack: &Destination<'_>,
    checksum: &Oid,
    part: Part,
    text: Option<&[u8]>,
) -> Result<Option<Note>> {
    let Some(text) = text else { return Ok(None) };
    let (path, shown) = match pack {
        Destination::Path(name) => {
            let path = derive(name, Part::Pack, part)?;
            (path.clone(), path)
        }
        Destination::Database(odb) => database_name(odb, checksum, part),
    };
    let extension = part.extension();
    let mut options = OpenOptions::new();
    options.write(true).create_new(true).mode(0o600);
    let mut file = match create_temporary(&path, || options.open(&path)) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(None),
        Err(error) => return Err(Error::io(&format!("cannot write {extension} file"), &shown, &error)),
    };
    let note = Note { path, confirmed: false };
    if !text.is_empty() {
        file.write_all(&[text, b"\n"].concat())
            .map_err(|error| Error::fatal(format!("write error: {}", errno_text(&error))))?;
    }
    Ok(Some(note))
}

fn random_suffix() -> String {
    const LETTERS: &[u8; 62] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut value = RandomState::new().build_hasher().finish();
    let mut suffix = String::new();
    for _ in 0..6 {
        suffix.push(char::from(LETTERS[(value % 62) as usize]));
        value /= 62;
    }
    suffix
}
