use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::config::real_path;
use crate::environment::Environment;
use crate::error::message;
use crate::quote::unquote_c_style;
use crate::repository::Repository;
use crate::{Error, Result};

use super::Notices;

/// How many alternates files may lead from one object directory to another.
const MAX_DEPTH: usize = 5;

/// The object directories to search, in upstream's order: `objects` itself, those named by the
/// environment, then those in `info/alternates`, each followed by its own alternates.
pub(super) fn directories(
    objects: &Path,
    repository: &Repository,
    environment: &Environment,
    start: &Path,
    notices: &Notices,
) -> Result<Vec<PathBuf>> {
    let mut found = Alternates {
        directories: vec![objects.to_owned()],
        ignore_case: repository.config.flag("core.ignorecase")?.unwrap_or(false),
        notices,
    };
    if let Some(list) = environment.get("GIT_ALTERNATE_OBJECT_DIRECTORIES") {
        found.add_list(list.as_bytes(), b':', Base::Start(start), 0)?;
    }
    found.follow(objects, 0)?;
    Ok(found.directories)
}

/// Where the relative paths of a list start.
#[derive(Clone, Copy)]
enum Base<'a> {
    Start(&'a Path),
    Objects(&'a Path),
}

struct Alternates<'a> {
    directories: Vec<PathBuf>,
    ignore_case: bool,
    notices: &'a Notices,
}

impl Alternates<'_> {
    fn follow(&mut self, objects: &Path, depth: usize) -> Result<()> {
        let list = objects.join("info/alternates");
        match fs::read(&list) {
            Ok(text) => {
                let base = fs::canonicalize(objects).map_err(|e| Error::io("cannot access", objects, &e))?;
                self.add_list(&text, b'\n', Base::Objects(&base), depth)
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => Ok(()),
            Err(e) => Err(Error::io("unable to read", &list, &e)),
        }
    }

    fn add_list(&mut self, mut text: &[u8], separator: u8, base: Base<'_>, depth: usize) -> Result<()> {
        if let Base::Objects(base) = base
            && depth > MAX_DEPTH
        {
            let text: &[u8] = b": ignoring alternate object stores, nesting too deep";
            self.notices.error(message([&base as _, &text as _]));
            return Ok(());
        }
        while !text.is_empty() {
            let end = |text: &[u8]| text.iter().position(|&byte| byte == separator).unwrap_or(text.len());
            let (name, used) = match text[0] {
                b'#' => (Vec::new(), end(text)),
                b'"' => match unquote_c_style(text) {
                    Some((name, used)) => (name, used),
                    None => (text[..end(text)].to_vec(), end(text)),
                },
                _ => (text[..end(text)].to_vec(), end(text)),
            };
            text = text[used..].strip_prefix(&[separator]).unwrap_or(&text[used..]);
            if !name.is_empty() {
                self.add(Path::new(OsStr::from_bytes(&name)), base, depth)?;
            }
        }
        Ok(())
    }

    fn add(&mut self, named: &Path, base: Base<'_>, depth: usize) -> Result<()> {
        let (joined, shown) = match base {
            Base::Start(start) => (start.join(named), named.to_owned()),
            Base::Objects(objects) => (objects.join(named), objects.join(named)),
        };
        let Ok(path) = real_path(&joined) else {
            let shown = shown.as_path();
            self.notices.error(message([&"unable to normalize alternate object path: " as _, &shown as _]));
            return Ok(());
        };
        if !path.is_dir() {
            let name = path.as_path();
            self.notices.error(message([
                &"object directory " as _,
                &name as _,
                &" does not exist; check .git/objects/info/alternates" as _,
            ]));
            return Ok(());
        }
        if self.directories.iter().any(|known| self.is_same(known, &path)) {
            return Ok(());
        }
        self.directories.push(path.clone());
        self.follow(&path, depth + 1)
    }

    fn is_same(&self, a: &Path, b: &Path) -> bool {
        if self.ignore_case {
            return a.as_os_str().eq_ignore_ascii_case(b.as_os_str());
        }
        a == b
    }
}
