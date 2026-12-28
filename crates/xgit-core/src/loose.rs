//! Writing loose objects: the `<type> <size>\0` header, DEFLATE and an atomic move into
//! `objects/xx/yyyy...`.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use crate::compat_object::{self, Publishing};
use crate::config::{Config, Entry};
use crate::durability::Durability;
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
    level: i32,
    pack_level: i32,
    pack_size_limit: u64,
    durability: Durability,
    placement: Placement,
    publishing: Publishing,
}

impl<'a> Writer<'a> {
    pub fn open(odb: &'a Odb, config: &Config, environment: &Environment) -> Result<Self> {
        let durability = Durability::from_config(config, environment, odb.notices())?;
        Ok(Self {
            odb,
            level: compression_level(config)?,
            pack_level: pack_compression_level(config)?,
            pack_size_limit: config.size("pack.packsizelimit")?.unwrap_or(0),
            durability,
            placement: Placement::from_config(config)?,
            publishing: Publishing::from_config(config, durability)?,
        })
    }

    /// Starts a transaction on the object database. Objects written through this writer or
    /// any other until the commit are found by lookups at once but stay in a temporary
    /// directory until the commit publishes them.
    pub fn begin_transaction(&self) -> Result<()> {
        self.odb.begin_transaction(self.placement)
    }

    /// Publishes the objects written since [`Self::begin_transaction`]. When publishing fails,
    /// objects moved before the failure keep their final names and the rest are discarded.
    pub fn commit_transaction(&self) -> Result<()> {
        self.odb.commit_transaction(self.durability)
    }

    /// Discards the pending transaction and every object not yet published.
    pub fn abort_transaction(&self) {
        self.odb.abort_transaction()
    }

    pub(crate) fn transaction_pending(&self) -> bool {
        self.odb.transaction_pending()
    }

    /// Stores an object and returns its id. One that is already there, loose or packed, only
    /// has its file's time renewed, which keeps a concurrent `gc` from pruning it.
    ///
    /// Where objects also have an id in another hash, that id is recorded after the object is
    /// stored. An interruption between the two is repaired when the object is written again.
    /// Nothing is stored when the object refers to one whose other id is not known.
    ///
    /// When the object cannot be added, the reason goes to the notices of the database and the
    /// result is `failure`: upstream callers each end with a message of their own.
    pub fn write(&self, kind: ObjectKind, data: &[u8], failure: impl FnOnce() -> Error) -> Result<Oid> {
        let oid = object::hash_object(self.odb.hash(), kind, data)?;
        let written = if self.odb.freshen(&oid) {
            self.repair_mapping(kind, data, oid)
        } else {
            self.store_and_map(kind, data, oid)
        };
        match written {
            Ok(()) => Ok(oid),
            Err(Error::Failed { message, .. }) => {
                self.odb.notices().error(message);
                Err(failure())
            }
            Err(error) => Err(error),
        }
    }

    /// Stores a blob read from a file, streaming it into the transaction's packfile as
    /// upstream `index_fd` does above `core.bigFileThreshold`. A transaction is started and
    /// committed around the write unless one is already pending.
    pub fn write_blob_file(
        &self,
        source: &mut File,
        size: u64,
        failure: impl FnOnce() -> Error,
    ) -> Result<Oid> {
        let started = !self.odb.transaction_pending();
        if started {
            self.begin_transaction()?;
        }
        let mapping = self.odb.mapping();
        let outcome = (|| -> Result<Oid> {
            if let Some(mapping) = mapping {
                mapping.check()?;
            }
            let compat = mapping.map(|mapping| mapping.compat());
            let (oid, compat_oid) = match self.odb.stream_object(
                ObjectKind::Blob,
                source,
                size,
                self.pack_level,
                self.pack_size_limit,
                compat,
            ) {
                Ok(found) => found,
                Err(Error::Failed { message, .. }) => {
                    self.odb.notices().error(message);
                    return Err(failure());
                }
                Err(error) => return Err(error),
            };
            if let (Some(mapping), Some(compat_oid)) = (mapping, compat_oid)
                && !self.odb.stage_mapping(oid, compat_oid, self.publishing)
            {
                mapping.add(oid, compat_oid, self.publishing)?;
            }
            Ok(oid)
        })();
        if started {
            match outcome {
                Ok(oid) => {
                    self.commit_transaction()?;
                    Ok(oid)
                }
                Err(error) => {
                    self.abort_transaction();
                    Err(error)
                }
            }
        } else {
            outcome
        }
    }

    /// Stores the object under its loose name even when a pack already holds it. Upstream
    /// `force_object_loose` uses this to unpack unreachable objects.
    pub fn write_unpacked(&self, kind: ObjectKind, data: &[u8], failure: impl FnOnce() -> Error) -> Result<Oid> {
        let oid = object::hash_object(self.odb.hash(), kind, data)?;
        match self.store_and_map(kind, data, oid) {
            Ok(()) => Ok(oid),
            Err(Error::Failed { message, .. }) => {
                self.odb.notices().error(message);
                Err(failure())
            }
            Err(error) => Err(error),
        }
    }

    fn store_and_map(&self, kind: ObjectKind, data: &[u8], oid: Oid) -> Result<()> {
        let Some(mapping) = self.odb.mapping() else { return self.store(kind, data, oid) };
        let compat = mapping.compat_id(kind, data).map_err(|error| match error {
            Error::Failed { message, .. } => {
                self.odb.notices().error(message);
                Error::Fatal(compat_object::failure(self.odb.hash(), mapping.compat()))
            }
            error => error,
        })?;
        mapping.check()?;
        self.store(kind, data, oid)?;
        if self.odb.stage_mapping(oid, compat, self.publishing) {
            Ok(())
        } else {
            mapping.add(oid, compat, self.publishing)
        }
    }

    /// Records the other id of a stored object if it has none yet. Like upstream, accepts an
    /// object that cannot have one, because it refers to an object without one.
    fn repair_mapping(&self, kind: ObjectKind, data: &[u8], oid: Oid) -> Result<()> {
        let Some(mapping) = self.odb.mapping() else { return Ok(()) };
        if mapping.translate(&oid, mapping.compat()).is_some() {
            return Ok(());
        }
        match mapping.compat_id(kind, data) {
            Ok(compat) if self.odb.stage_mapping(oid, compat, self.publishing) => Ok(()),
            Ok(compat) => mapping.add(oid, compat, self.publishing),
            Err(_) => Ok(()),
        }
    }

    fn store(&self, kind: ObjectKind, data: &[u8], oid: Oid) -> Result<()> {
        let (objects, objects_shown) = self.odb.write_directory();
        let target = path(&objects, oid);
        let shown = path(&objects_shown, oid);
        let shard = target.parent().unwrap_or(&objects);
        match fs::create_dir(shard) {
            Ok(()) => self.placement.sharing.apply(shard).map_err(|_| permission_error(&shown))?,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(create_error(&objects_shown, &error)),
        }

        let (temp_path, file) = create_temp(shard, &objects_shown)?;
        let _temporary = Temporary { path: &temp_path };
        let mut writer = zlib::Writer::new(file, self.level);
        let header = format!("{} {}\0", kind.name(), data.len());
        writer.write_all(header.as_bytes()).map_err(|error| write_error(&error))?;
        writer.write_all(data).map_err(|error| write_error(&error))?;
        let file = writer.finish().map_err(|error| write_error(&error))?;
        self.durability
            .sync_loose(&file, self.odb.transaction_pending(), self.odb.notices())
            .map_err(|error| Error::io("fsync error on", &temp_path, &error))?;
        drop(file);

        self.placement.finalize(
            Named { path: &temp_path, shown: &temp_path },
            Named { path: &target, shown: &shown },
            Existing::Trust,
        )
    }
}

/// A file and the way messages name it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Named<'a> {
    pub path: &'a Path,
    pub shown: &'a Path,
}

/// What to do when the final name is already taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Existing {
    /// Its name vouches for its content: keep it.
    Trust,
    /// Keep it only when it holds the same bytes.
    Compare,
}

/// How a finished temporary file becomes a permanent part of the object database.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Placement {
    pub sharing: Sharing,
    /// `core.createObject=rename`, for file systems without hard links.
    rename: bool,
}

impl Placement {
    pub fn from_config(config: &Config) -> Result<Self> {
        Ok(Self { sharing: Sharing::from_config(config)?, rename: creates_by_rename(config)? })
    }

    pub(crate) fn create_directory(self, path: &Path) -> io::Result<()> {
        match fs::create_dir(path) {
            Ok(()) => self.sharing.apply(path),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Moves `temporary` to `target` without ever replacing a file that is there. The
    /// temporary name is gone afterwards, except when the contents differ. Upstream
    /// `finalize_object_file_flags`.
    pub fn finalize(self, temporary: Named<'_>, target: Named<'_>, existing: Existing) -> Result<()> {
        const RETRIES: u32 = 6;
        let mut attempt = 0;
        while !self.place(temporary, target)? {
            if existing == Existing::Trust || same_content(temporary, target)? {
                discard(temporary.path);
                break;
            }
            if attempt == RETRIES {
                return Err(Error::failed(message([
                    &"unable to write repeatedly vanishing file " as _,
                    &target.shown as _,
                ])));
            }
            attempt += 1;
        }
        self.sharing.apply(target.path).map_err(|_| permission_error(target.shown))
    }

    /// False when `target` exists.
    fn place(self, temporary: Named<'_>, target: Named<'_>) -> Result<bool> {
        if !self.rename {
            match fs::hard_link(temporary.path, target.path) {
                Ok(()) => {
                    discard(temporary.path);
                    return Ok(true);
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
                Err(_) => {}
            }
        }
        if fs::metadata(target.path).is_ok() {
            return Ok(false);
        }
        finish_temporary(temporary.path, || fs::rename(temporary.path, target.path)).map(|()| true).map_err(
            |error| {
                discard(temporary.path);
                link_error(target.shown, &error)
            },
        )
    }
}

/// False when `target` has vanished; files that differ are an error. Upstream
/// `check_collision`.
fn same_content(temporary: Named<'_>, target: Named<'_>) -> Result<bool> {
    let failed = |action: &str, name: &Path, error: &io::Error| {
        let reason = errno_text(error);
        Error::failed(message([&action as _, &name as _, &": " as _, &reason as _]))
    };
    let mut left =
        File::open(temporary.path).map_err(|error| failed("unable to open ", temporary.shown, &error))?;
    let mut right = match File::open(target.path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(failed("unable to open ", target.shown, &error)),
    };
    let (mut ours, mut theirs) = (Vec::new(), Vec::new());
    loop {
        chunk(&mut left, &mut ours).map_err(|error| failed("unable to read ", temporary.shown, &error))?;
        chunk(&mut right, &mut theirs).map_err(|error| failed("unable to read ", target.shown, &error))?;
        if ours != theirs {
            return Err(Error::failed(message([
                &"files '" as _,
                &temporary.shown as _,
                &"' and '" as _,
                &target.shown as _,
                &"' differ in contents" as _,
            ])));
        }
        if ours.is_empty() {
            return Ok(true);
        }
    }
}

fn chunk(file: &mut File, buffer: &mut Vec<u8>) -> io::Result<()> {
    const SIZE: u64 = 64 * 1024;
    buffer.clear();
    file.take(SIZE).read_to_end(buffer).map(|_| ())
}

fn discard(path: &Path) {
    let _ = finish_temporary(path, || match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    });
}

/// `core.looseCompression`, else `core.compression`, else the fastest level.
pub(crate) fn compression_level(config: &Config) -> Result<i32> {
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

/// `pack.compression`, else `core.compression`, else the library default.
pub(crate) fn pack_compression_level(config: &Config) -> Result<i32> {
    let mut level = -1_i32;
    let mut pack_seen = false;
    for entry in config.entries() {
        match entry.key.as_slice() {
            b"core.compression" => {
                let value = entry.integer()?;
                if !(-1..=9).contains(&value) {
                    return Err(Error::fatal(format!("bad zlib compression level {value}")));
                }
                if !pack_seen {
                    level = value as i32;
                }
            }
            b"pack.compression" => {
                let value = entry.integer()?;
                if !(-1..=9).contains(&value) {
                    return Err(Error::fatal(format!("bad pack compression level {value}")));
                }
                level = value as i32;
                pack_seen = true;
            }
            _ => {}
        }
    }
    Ok(level)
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
        discard(self.path);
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
    fn finalizing_moves_compares_and_never_replaces() {
        for settings in ["", "[core]\n\tcreateObject = rename\n"] {
            let mut fixture = Fixture::new("loose-finalize", HashKind::Sha1);
            fixture.configure(settings);
            let placement = Placement::from_config(&fixture.repository.config).unwrap();
            let (temporary, target) = (fixture.root().join("tmp"), fixture.root().join("final"));
            let finalize = |content: &str, existing| {
                fs::write(&temporary, content).unwrap();
                let shown = |path| Named { path, shown: Path::new(path.file_name().unwrap()) };
                placement.finalize(shown(&temporary), shown(&target), existing)
            };
            assert_eq!(finalize("one", Existing::Compare), Ok(()));
            assert_eq!(finalize("one", Existing::Compare), Ok(()));
            assert!(!temporary.exists());
            assert_eq!(finalize("two", Existing::Trust), Ok(()));
            assert!(!temporary.exists());
            let differ = Error::failed("files 'tmp' and 'final' differ in contents");
            assert_eq!(finalize("two", Existing::Compare), Err(differ));
            assert_eq!(fs::read(&target).unwrap(), b"one");
        }
    }

    #[test]
    fn finalizing_into_a_missing_directory_fails_and_cleans_up() {
        let fixture = Fixture::new("loose-nowhere", HashKind::Sha1);
        let placement = Placement::from_config(&fixture.repository.config).unwrap();
        let (temporary, target) = (fixture.root().join("tmp"), fixture.root().join("none/final"));
        fs::write(&temporary, "x").unwrap();
        let named = |path| Named { path, shown: Path::new("none/final") };
        let error = placement.finalize(named(&temporary), named(&target), Existing::Compare).unwrap_err();
        assert_eq!(error, Error::failed("unable to write file none/final: No such file or directory"));
        assert!(!temporary.exists());
    }

    #[test]
    fn pack_compression_follows_pack_then_core() {
        let level = |text: &str| {
            let mut fixture = Fixture::new("loose-pack-level", HashKind::Sha1);
            fixture.configure(text);
            pack_compression_level(&fixture.repository.config)
        };
        assert_eq!(level(""), Ok(-1));
        assert_eq!(level("[core]\n\tcompression = 5\n"), Ok(5));
        assert_eq!(level("[pack]\n\tcompression = 7\n"), Ok(7));
        assert_eq!(level("[pack]\n\tcompression = 7\n[core]\n\tcompression = 5\n"), Ok(7));
        assert_eq!(level("[pack]\n\tcompression = -1\n"), Ok(-1));
        assert_eq!(
            level("[pack]\n\tcompression = 10\n"),
            Err(Error::fatal("bad pack compression level 10"))
        );
        assert_eq!(
            level("[core]\n\tcompression = 10\n"),
            Err(Error::fatal("bad zlib compression level 10"))
        );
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
