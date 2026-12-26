use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use crate::error::{errno_text, message};
use crate::interrupt;
use crate::odb::Notices;
use crate::permissions::Sharing;
use crate::repo::create_parents;
use crate::tempfile::random_suffix;
use crate::Result;

const ATTEMPTS: usize = 16384;

struct Temporary {
    path: PathBuf,
}

impl Temporary {
    fn create(path: &Path) -> io::Result<(Self, File)> {
        let mut template = path.as_os_str().as_bytes().to_vec();
        template.push(b'_');
        let mut last = io::Error::from(io::ErrorKind::AlreadyExists);
        for _ in 0..ATTEMPTS {
            let mut name = template.clone();
            name.extend_from_slice(random_suffix().as_bytes());
            let candidate = PathBuf::from(OsStr::from_bytes(&name));
            let opened = interrupt::create_temporary(&candidate, || {
                OpenOptions::new().write(true).create_new(true).mode(0o666).open(&candidate)
            });
            match opened {
                Ok(file) => return Ok((Self { path: candidate }, file)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => last = error,
                Err(error) => return Err(error),
            }
        }
        Err(last)
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn persist(mut self, target: &Path) -> io::Result<()> {
        interrupt::finish_temporary(&self.path, || fs::rename(&self.path, target))?;
        self.path = PathBuf::new();
        Ok(())
    }

    fn discard(mut self) {
        let path = std::mem::take(&mut self.path);
        if !path.as_os_str().is_empty() {
            let _ = interrupt::finish_temporary(&path, || fs::remove_file(&path));
        }
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        if !self.path.as_os_str().is_empty() {
            let _ = interrupt::finish_temporary(&self.path, || fs::remove_file(&self.path));
        }
    }
}

fn warn_inaccessible(path: &Path, error: &io::Error, notices: &Notices) {
    notices.warning(message([
        &"unable to access '" as _,
        &path as _,
        &"': " as _,
        &errno_text(error) as _,
    ]));
}

fn read_old(path: &Path, notices: &Notices) -> Option<Vec<u8>> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
            return None;
        }
        Err(error) => {
            warn_inaccessible(path, &error, notices);
            return None;
        }
    };
    let mut content = Vec::new();
    match file.read_to_end(&mut content) {
        Ok(_) => Some(content),
        Err(_) => None,
    }
}

fn unable(notices: &Notices, display: &Path, error: Option<&io::Error>) {
    let mut text = message([&"unable to update " as _, &display as _]);
    if let Some(error) = error {
        text.extend_from_slice(b": ");
        text.extend_from_slice(errno_text(error).as_bytes());
    }
    notices.error(text);
}

/// Writes `path` through a temporary file in the same directory. Without `force`, identical
/// content leaves the old file, and its mtime, alone. Upstream `update_info_file`.
pub(super) fn update_info_file(
    path: &Path,
    display: &Path,
    sharing: Sharing,
    force: bool,
    notices: &Notices,
    generate: impl FnOnce(&mut Vec<u8>) -> Result<bool>,
) -> Result<bool> {
    let _ = create_parents(path, sharing);
    let (temporary, mut file) = match Temporary::create(path) {
        Ok(created) => created,
        Err(error) => {
            unable(notices, display, Some(&error));
            return Ok(false);
        }
    };
    let mut content = Vec::new();
    match generate(&mut content) {
        Ok(true) => {}
        Ok(false) => {
            unable(notices, display, None);
            return Ok(false);
        }
        Err(error) => return Err(error),
    }
    if let Err(error) = file.write_all(&content) {
        unable(notices, display, Some(&error));
        return Ok(false);
    }
    drop(file);
    let old = if force { None } else { read_old(path, notices) };
    let stale = force || old.as_deref() != Some(content.as_slice());
    if !stale {
        temporary.discard();
        return Ok(true);
    }
    if let Err(error) = sharing.apply(temporary.path()) {
        unable(notices, display, Some(&error));
        return Ok(false);
    }
    if let Err(error) = temporary.persist(path) {
        unable(notices, display, Some(&error));
        return Ok(false);
    }
    Ok(true)
}
