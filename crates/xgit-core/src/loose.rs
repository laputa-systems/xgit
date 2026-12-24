//! Writing loose objects: the `<type> <size>\0` header, DEFLATE and an atomic move into
//! `objects/xx/yyyy...`.

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use crate::config::{Config, Entry};
use crate::durability::{Component, Durability};
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::interrupt::{create_temporary, finish_temporary};
use crate::object::{self, ObjectKind};
use crate::odb::Odb;
use crate::oid::Oid;
use crate::permissions::Sharing;
use crate::zlib;
use crate::{Error, Result};

const BEST_SPEED: i32 = 1;

/// Adds objects to a repository, with every setting that decides how.
pub struct Writer<'a> {
    odb: &'a Odb,
    sharing: Sharing,
    level: i32,
    durability: Durability,
    /// `core.createObject=rename`, for file systems without hard links.
    rename: bool,
}

impl<'a> Writer<'a> {
    pub fn open(odb: &'a Odb, config: &Config, environment: &Environment) -> Result<Self> {
        Ok(Self {
            odb,
            sharing: Sharing::from_config(config)?,
            level: compression_level(config)?,
            durability: Durability::from_config(config, environment, odb.notices())?,
            rename: creates_by_rename(config)?,
        })
    }

    /// Stores an object and returns its id. One that is already there, loose or packed, only
    /// has its file's time renewed, which keeps a concurrent `gc` from pruning it.
    ///
    /// When the object cannot be added, the reason goes to the notices of the database and the
    /// result is `failure`: upstream callers each end with a message of their own.
    pub fn write(&self, kind: ObjectKind, data: &[u8], failure: impl FnOnce() -> Error) -> Result<Oid> {
        let oid = object::hash_object(self.odb.hash(), kind, data)?;
        if self.odb.freshen(&oid) {
            return Ok(oid);
        }
        match self.store(kind, data, oid) {
            Ok(()) => Ok(oid),
            Err(Error::Failed { message, .. }) => {
                self.odb.notices().error(message);
                Err(failure())
            }
            Err(error) => Err(error),
        }
    }

    fn store(&self, kind: ObjectKind, data: &[u8], oid: Oid) -> Result<()> {
        let (objects, objects_shown) = self.odb.directory();
        let target = path(objects, oid);
        let shown = path(objects_shown, oid);
        let shard = target.parent().unwrap_or(objects);
        match fs::create_dir(shard) {
            Ok(()) => self.sharing.apply(shard).map_err(|_| permission_error(&shown))?,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(create_error(objects_shown, &error)),
        }

        let (temp_path, file) = create_temp(shard, objects_shown)?;
        let _temporary = Temporary { path: &temp_path };
        let mut writer = zlib::Writer::new(file, self.level);
        let header = format!("{} {}\0", kind.name(), data.len());
        writer.write_all(header.as_bytes()).map_err(|error| write_error(&error))?;
        writer.write_all(data).map_err(|error| write_error(&error))?;
        let file = writer.finish().map_err(|error| write_error(&error))?;
        self.durability
            .sync(Component::LooseObject, &file)
            .map_err(|error| Error::io("fsync error on", &temp_path, &error))?;
        drop(file);

        let linked = !self.rename && fs::hard_link(&temp_path, &target).is_ok();
        if !linked && !target.exists() {
            finish_temporary(&temp_path, || fs::rename(&temp_path, &target))
                .map_err(|error| link_error(&shown, &error))?;
        }
        self.sharing.apply(&target).map_err(|_| permission_error(&shown))
    }
}

/// `core.looseCompression`, else `core.compression`, else the fastest level.
fn compression_level(config: &Config) -> Result<i32> {
    let mut level = BEST_SPEED;
    let mut own = false;
    for entry in config.entries() {
        match entry.key.as_slice() {
            b"core.loosecompression" => {
                level = parse_level(entry)?;
                own = true;
            }
            b"core.compression" => {
                let shared = parse_level(entry)?;
                if !own {
                    level = shared;
                }
            }
            _ => {}
        }
    }
    Ok(level)
}

fn parse_level(entry: &Entry) -> Result<i32> {
    match entry.integer()? {
        level @ -1..=9 => Ok(level as i32),
        level => Err(Error::fatal(format!("bad zlib compression level {level}"))),
    }
}

fn creates_by_rename(config: &Config) -> Result<bool> {
    let mut rename = false;
    for entry in config.get_all("core.createobject") {
        rename = match entry.string()? {
            b"rename" => true,
            b"link" => false,
            other => {
                return Err(Error::Fatal(message([
                    &"invalid mode for object creation: " as _,
                    &other as _,
                ])));
            }
        };
    }
    Ok(rename)
}

fn path(objects_dir: &Path, oid: Oid) -> PathBuf {
    let hex = oid.to_string();
    let (prefix, rest) = hex.split_at(2);
    objects_dir.join(prefix).join(rest)
}

struct Temporary<'a> {
    path: &'a Path,
}

impl Drop for Temporary<'_> {
    fn drop(&mut self) {
        let _ = finish_temporary(self.path, || match fs::remove_file(self.path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            removed => removed,
        });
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
    Err(Error::failed(message([&"unable to create temporary file in " as _, &objects_dir as _])))
}

fn create_error(objects_dir: &Path, error: &io::Error) -> Error {
    if error.kind() == io::ErrorKind::PermissionDenied {
        return Error::failed(message([
            &"insufficient permission for adding an object to repository database " as _,
            &objects_dir as _,
        ]));
    }
    Error::failed(message([&"unable to create temporary file: " as _, &errno_text(error) as _]))
}

fn write_error(error: &io::Error) -> Error {
    Error::Fatal(message([&"unable to write loose object file: " as _, &errno_text(error) as _]))
}

fn link_error(target: &Path, error: &io::Error) -> Error {
    let reason = errno_text(error);
    Error::failed(message([&"unable to write file " as _, &target as _, &": " as _, &reason as _]))
}

fn permission_error(path: &Path) -> Error {
    Error::failed(message([&"unable to set permission to '" as _, &path as _, &"'" as _]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::odb::tests::Fixture;
    use crate::odb::Notice;
    use crate::oid::HashKind;
    use std::os::unix::fs::MetadataExt as _;
    use std::time::{Duration, SystemTime};

    fn writer<'a>(fixture: &Fixture, odb: &'a Odb) -> Result<Writer<'a>> {
        Writer::open(odb, &fixture.repository.config, &fixture.environment)
    }

    fn unexpected() -> Error {
        Error::fatal("unexpected failure")
    }

    fn age(path: &Path) -> SystemTime {
        let old = SystemTime::now() - Duration::from_secs(100_000);
        fs::File::open(path).unwrap().set_modified(old).unwrap();
        old
    }

    #[test]
    fn a_new_object_is_deflated_at_its_fanout_path() {
        for settings in ["", "[core]\n\tcreateObject = rename\n\tfsync = all\n\tcompression = 9\n"] {
            let mut fixture = Fixture::new("loose-write", HashKind::Sha1);
            fixture.configure(settings);
            let odb = fixture.odb();
            let oid = writer(&fixture, &odb).unwrap().write(ObjectKind::Blob, b"Hello World", unexpected).unwrap();
            let file = fixture.objects().join("5e/1c309dae7f45e0f39b1bf3ac3cd9db12e7d689");
            assert_eq!(oid.to_string(), "5e1c309dae7f45e0f39b1bf3ac3cd9db12e7d689");
            assert_eq!(fs::metadata(&file).unwrap().mode() & 0o333, 0);
            assert_eq!(fs::read_dir(file.parent().unwrap()).unwrap().count(), 1);
            let object = odb.read_verified(&oid).unwrap().unwrap();
            assert_eq!((object.kind, object.data), (ObjectKind::Blob, b"Hello World".to_vec()));
        }
    }

    #[test]
    fn writing_an_existing_loose_object_only_renews_it() {
        let fixture = Fixture::new("loose-renew", HashKind::Sha256);
        let odb = fixture.odb();
        let writer = writer(&fixture, &odb).unwrap();
        let oid = writer.write(ObjectKind::Blob, b"same", unexpected).unwrap();
        let file = path(&fixture.objects(), oid);
        let inode = fs::metadata(&file).unwrap().ino();
        let old = age(&file);
        assert_eq!(writer.write(ObjectKind::Blob, b"same", unexpected).unwrap(), oid);
        let metadata = fs::metadata(&file).unwrap();
        assert_eq!(metadata.ino(), inode);
        assert!(metadata.modified().unwrap() > old + Duration::from_secs(1000));
    }

    #[test]
    fn a_failure_reports_its_reason_and_ends_as_the_caller_says() {
        let fixture = Fixture::new("loose-fail", HashKind::Sha1);
        fs::remove_dir_all(fixture.objects()).unwrap();
        fs::write(fixture.objects(), b"not a directory").unwrap();
        let odb = fixture.odb();
        let writer = writer(&fixture, &odb).unwrap();
        odb.notices().take();
        let error = writer.write(ObjectKind::Blob, b"x", || Error::fatal("no luck")).unwrap_err();
        assert_eq!(error, Error::fatal("no luck"));
        let reason = b"unable to create temporary file: Not a directory".to_vec();
        assert_eq!(odb.notices().take().last(), Some(&Notice::Error(reason)));
    }

    #[test]
    fn settings_choose_the_level_and_bad_ones_are_fatal() {
        let level = |text: &str| {
            let mut fixture = Fixture::new("loose-level", HashKind::Sha1);
            fixture.configure(text);
            compression_level(&fixture.repository.config)
        };
        assert_eq!(level(""), Ok(1));
        assert_eq!(level("[core]\n\tcompression = 5\n"), Ok(5));
        assert_eq!(level("[core]\n\tlooseCompression = -1\n\tcompression = 5\n"), Ok(-1));
        assert_eq!(level("[core]\n\tcompression = 10\n"), Err(Error::fatal("bad zlib compression level 10")));

        let mut fixture = Fixture::new("loose-create", HashKind::Sha1);
        fixture.configure("[core]\n\tcreateObject = copy\n");
        let odb = fixture.odb();
        let error = writer(&fixture, &odb).err();
        assert_eq!(error, Some(Error::fatal("invalid mode for object creation: copy")));
    }
}
