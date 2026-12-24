//! Writing loose objects: the `<type> <size>\0` header, DEFLATE and an atomic rename into
//! `objects/xx/yyyy...`.

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use crate::error::{errno_text, message};
use crate::interrupt::{create_temporary, finish_temporary};
use crate::object::ObjectKind;
use crate::oid::Oid;
use crate::permissions::Sharing;
use crate::zlib;
use crate::{Error, Result};

/// Writes `data` as the loose object `oid`, creating the fan-out directory when needed.
/// An existing object is left in place and still counts as success.
pub fn write(
    objects_dir: &Path,
    sharing: Sharing,
    level: i32,
    kind: ObjectKind,
    data: &[u8],
    oid: Oid,
) -> Result<()> {
    let target = path(objects_dir, oid);
    let shard = target.parent().unwrap_or(objects_dir);
    match fs::create_dir(shard) {
        Ok(()) => sharing.apply(shard).map_err(|error| permission_error(shard, &error))?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(create_error(objects_dir, &error)),
    }

    let (temp_path, file) = create_temp(shard, objects_dir)?;
    let mut temporary = Temporary { path: temp_path.clone(), armed: true };
    let mut writer = zlib::Writer::new(file, level);
    let header = format!("{} {}\0", kind.name(), data.len());
    writer.write_all(header.as_bytes()).map_err(|error| write_error(&error))?;
    writer.write_all(data).map_err(|error| write_error(&error))?;
    let _file = writer.finish().map_err(|error| write_error(&error))?;

    let linked = match fs::hard_link(&temp_path, &target) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(_) if target.exists() => Ok(()),
        Err(_) => fs::rename(&temp_path, &target),
    };
    match linked {
        Ok(()) => {
            temporary.armed = false;
            let _ = finish_temporary(&temp_path, || match fs::remove_file(&temp_path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                removed => removed,
            });
        }
        Err(error) => return Err(link_error(&target, &error)),
    }
    sharing.apply(&target).map_err(|error| permission_error(&target, &error))?;
    Ok(())
}

fn path(objects_dir: &Path, oid: Oid) -> PathBuf {
    let hex = oid.to_string();
    let (prefix, rest) = hex.split_at(2);
    objects_dir.join(prefix).join(rest)
}

struct Temporary {
    path: PathBuf,
    armed: bool,
}

impl Drop for Temporary {
    fn drop(&mut self) {
        if self.armed {
            let _ = finish_temporary(&self.path, || fs::remove_file(&self.path));
        }
    }
}

fn create_temp(shard: &Path, objects_dir: &Path) -> Result<(PathBuf, fs::File)> {
    let pid = std::process::id();
    for attempt in 0..10_000u32 {
        let mut name = OsString::from("tmp_obj_");
        name.push(format!("{pid}_{attempt}"));
        let path = shard.join(name);
        let open = || OpenOptions::new().write(true).create_new(true).mode(0o444).open(&path);
        match create_temporary(&path, open) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(create_error(objects_dir, &error)),
        }
    }
    Err(Error::Fatal(message([&"unable to create temporary file in " as _, &objects_dir as _])))
}

fn create_error(objects_dir: &Path, error: &io::Error) -> Error {
    if error.kind() == io::ErrorKind::PermissionDenied {
        return Error::Fatal(message([
            &"insufficient permission for adding an object to repository database " as _,
            &objects_dir as _,
        ]));
    }
    Error::Fatal(message([&"unable to create temporary file: " as _, &errno_text(error) as _]))
}

fn write_error(error: &io::Error) -> Error {
    Error::Fatal(message([&"unable to write loose object file: " as _, &errno_text(error) as _]))
}

fn link_error(target: &Path, error: &io::Error) -> Error {
    let mut text = b"unable to write file ".to_vec();
    text.extend_from_slice(target.as_os_str().as_bytes());
    text.extend_from_slice(format!(": {}", errno_text(error)).as_bytes());
    Error::Fatal(text)
}

fn permission_error(path: &Path, error: &io::Error) -> Error {
    let mut text = b"unable to set permission to '".to_vec();
    text.extend_from_slice(path.as_os_str().as_bytes());
    text.extend_from_slice(format!("': {}", errno_text(error)).as_bytes());
    Error::Fatal(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object;
    use crate::oid::HashKind;
    use std::io::Read as _;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("xgit-loose-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn writes_the_deflated_header_and_content_at_the_fanout_path() {
        let scratch = Scratch::new("write");
        let kind = ObjectKind::Blob;
        let data = b"Hello World";
        let oid = object::hash_object(HashKind::Sha1, kind, data).unwrap();
        write(&scratch.0, Sharing::Umask, -1, kind, data, oid).unwrap();
        let path = scratch.0.join("5e/1c309dae7f45e0f39b1bf3ac3cd9db12e7d689");
        let stored = fs::read(&path).unwrap();
        let mut reader = zlib::Reader::new(&stored[..]);
        let mut inflated = Vec::new();
        reader.read_to_end(&mut inflated).unwrap();
        assert!(reader.finished());
        assert_eq!(inflated, b"blob 11\0Hello World");
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn an_existing_object_stays_and_rewriting_succeeds() {
        let scratch = Scratch::new("exists");
        let kind = ObjectKind::Blob;
        let data = b"same";
        let oid = object::hash_object(HashKind::Sha256, kind, data).unwrap();
        write(&scratch.0, Sharing::Umask, -1, kind, data, oid).unwrap();
        write(&scratch.0, Sharing::Umask, 6, kind, data, oid).unwrap();
        let path = path(&scratch.0, oid);
        assert!(path.exists());
        let shard = path.parent().unwrap();
        assert_eq!(fs::read_dir(shard).unwrap().count(), 1);
    }
}
