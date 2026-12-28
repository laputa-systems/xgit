use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::config::Config;
use crate::durability::{Component, Durability};
use crate::error::{errno_text, message};
use crate::lockfile::{Lock, LockOptions};
use crate::object::{self, ObjectKind};
use crate::odb::Notices;
use crate::oid::{HashKind, Oid};
use crate::packidx::OidPrefix;
use crate::permissions::Sharing;
use crate::{Error, Result};

use super::convert;

const FILE: &str = "loose-object-idx";
const HEADER: &[u8] = b"# loose-object-idx\n";
const LOCK_TIMEOUT: Duration = Duration::from_secs(1);

/// The two ids of every object that has both, from the `loose-object-idx` file of each object
/// directory. Files are read when a lookup first needs them, and again when they have changed.
pub(crate) struct Mapping {
    native: HashKind,
    compat: HashKind,
    built_in: Pairs,
    /// Pairs written in an uncommitted object transaction, visible before commit as upstream's
    /// in-memory object map is, so a new tree can name a new subtree.
    pending: RefCell<Pairs>,
    /// The repository's own file first, then those of its alternates.
    files: RefCell<Vec<RefCell<MapFile>>>,
    notices: Notices,
}

/// How a new pair is made permanent.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Publishing {
    pub durability: Durability,
    pub sharing: Sharing,
    /// `core.lockfilePid`.
    pub record_pid: bool,
}

impl Publishing {
    pub fn from_config(config: &Config, durability: Durability) -> Result<Self> {
        let record_pid = config.flag("core.lockfilepid")?.unwrap_or(false);
        Ok(Self { durability, sharing: Sharing::from_config(config)?, record_pid })
    }
}

impl fmt::Debug for Mapping {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Mapping").field("native", &self.native).field("compat", &self.compat).finish_non_exhaustive()
    }
}

impl Mapping {
    /// Each directory comes with its name in messages.
    pub fn new<'p>(
        native: HashKind,
        compat: HashKind,
        directories: impl Iterator<Item = (&'p Path, &'p Path)>,
        notices: Notices,
    ) -> Result<Self> {
        let mut built_in = Pairs::default();
        for kind in [ObjectKind::Tree, ObjectKind::Blob] {
            built_in.insert(object::hash_object(native, kind, b"")?, object::hash_object(compat, kind, b"")?);
        }
        built_in.insert(Oid::null(native), Oid::null(compat));
        let files = directories
            .map(|(path, shown)| RefCell::new(MapFile::new(path.join(FILE), shown.join(FILE))))
            .collect();
        Ok(Self {
            native,
            compat,
            built_in,
            pending: RefCell::new(Pairs::default()),
            files: RefCell::new(files),
            notices,
        })
    }

    pub fn compat(&self) -> HashKind {
        self.compat
    }

    /// The id in the hash `to` of the object that `oid` names. Upstream `repo_oid_to_algop`.
    pub fn translate(&self, oid: &Oid, to: HashKind) -> Option<Oid> {
        if oid.kind() == to {
            return Some(*oid);
        }
        if let Some(found) = self.built_in.get(oid) {
            return Some(found);
        }
        let files = self.files.borrow();
        let known = |file: &RefCell<MapFile>| file.borrow().pairs.get(oid);
        files.iter().find_map(known).or_else(|| {
            files.iter().find_map(|file| {
                self.refresh(&mut file.borrow_mut());
                known(file)
            })
        })
        .or_else(|| self.pending.borrow().get(oid))
    }

    /// Makes a pair from an uncommitted transaction visible, until it is committed or the
    /// transaction is dropped.
    pub fn stage(&self, native: Oid, compat: Oid) {
        self.pending.borrow_mut().insert(native, compat);
    }

    pub fn clear_pending(&self) {
        *self.pending.borrow_mut() = Pairs::default();
    }

    /// Every id in the compatibility hash that starts with `prefix`, sorted, each once.
    pub fn with_prefix(&self, prefix: &OidPrefix) -> Vec<Oid> {
        let matching = |pairs: &Pairs| -> Vec<Oid> {
            pairs.to_native.range(prefix.low()..).map(|(oid, _)| *oid).take_while(|oid| prefix.matches(oid)).collect()
        };
        let mut found = matching(&self.built_in);
        let files = self.files.borrow();
        for file in files.iter() {
            let file = &mut file.borrow_mut();
            self.refresh(file);
            found.extend(matching(&file.pairs));
        }
        found.extend(matching(&self.pending.borrow()));
        found.sort_unstable();
        found.dedup();
        found
    }

    /// The id that new content of the repository's own hash has in the other one.
    pub fn compat_id(&self, kind: ObjectKind, data: &[u8]) -> Result<Oid> {
        let known = |oid: &Oid| self.translate(oid, self.compat);
        object::hash_object(self.compat, kind, &convert(kind, data, self.native, self.compat, &known)?)
    }

    /// Fails when a pair that is added now could not be read again.
    pub fn check(&self) -> Result<()> {
        let files = self.files.borrow();
        let file = &mut files[0].borrow_mut();
        self.refresh(file);
        file.usable()
    }

    /// Adds the map file of an alternate that appeared after the mapping was opened.
    pub(crate) fn add_directory(&self, path: &Path, shown: &Path) {
        self.files.borrow_mut().push(RefCell::new(MapFile::new(path.join(FILE), shown.join(FILE))));
    }

    /// Adds the pair to the repository's own file. The object must already be stored: a reader
    /// may use the pair at once.
    pub fn add(&self, native: Oid, compat: Oid, how: Publishing) -> Result<()> {
        if self.built_in.get(&native).is_some() {
            return Ok(());
        }
        let files = self.files.borrow();
        let file = &mut files[0].borrow_mut();
        let options = LockOptions {
            timeout: Some(LOCK_TIMEOUT),
            sharing: how.sharing,
            record_pid: how.record_pid,
            ..LockOptions::default()
        };
        let lock = Lock::acquire(&file.path, options)?;
        self.refresh(file);
        file.usable()?;
        match file.pairs.get(&native) {
            Some(known) if known == compat => return Ok(()),
            Some(known) => {
                let text = format!(" maps {native} to {known}, not to {compat}");
                return Err(Error::failed(message([
                    &"loose object index " as _,
                    &file.shown.as_path() as _,
                    &text as _,
                ])));
            }
            None => {}
        }
        file.write(lock, &format!("{native} {compat}\n"), how).map_err(|error| {
            let reason = errno_text(&error);
            Error::failed(message([
                &"failed to write loose object index " as _,
                &file.shown.as_path() as _,
                &": " as _,
                &reason as _,
            ]))
        })?;
        file.pairs.insert(native, compat);
        Ok(())
    }

    fn refresh(&self, file: &mut MapFile) {
        if file.refresh(self.native, self.compat)
            && let Err(Error::Failed { message, .. }) = file.usable()
        {
            self.notices.warning(message);
        }
    }
}

/// Ids in both directions. The first pair with an id counts.
#[derive(Debug, Default, PartialEq, Eq)]
struct Pairs {
    to_compat: BTreeMap<Oid, Oid>,
    to_native: BTreeMap<Oid, Oid>,
}

impl Pairs {
    fn insert(&mut self, native: Oid, compat: Oid) {
        self.to_compat.entry(native).or_insert(compat);
        self.to_native.entry(compat).or_insert(native);
    }

    fn get(&self, oid: &Oid) -> Option<Oid> {
        self.to_compat.get(oid).or_else(|| self.to_native.get(oid)).copied()
    }
}

/// How the text of a file ends.
#[derive(Clone, Debug, PartialEq, Eq)]
enum End {
    /// After a line feed, or before the first line.
    Whole,
    /// In a line without a line feed, which starts here. An interrupted write leaves one.
    Unfinished { start: usize, is_pair: bool },
    /// At something that is no pair of ids. Nothing after it can be read.
    Damaged(Vec<u8>),
}

struct MapFile {
    path: PathBuf,
    shown: PathBuf,
    /// The file that `pairs` came from; `None` before the first look and while there is no file.
    stamp: Option<Stamp>,
    pairs: Pairs,
    end: End,
}

/// Tells one state of a file from the next. Every change makes the file longer or replaces it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
}

impl From<fs::Metadata> for Stamp {
    fn from(metadata: fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
        }
    }
}

impl MapFile {
    fn new(path: PathBuf, shown: PathBuf) -> Self {
        Self { path, shown, stamp: None, pairs: Pairs::default(), end: End::Whole }
    }

    /// Reads the file if it is not the one that was read last, and returns whether it
    /// now ends differently.
    fn refresh(&mut self, native: HashKind, compat: HashKind) -> bool {
        let stamp = fs::metadata(&self.path).ok().map(Stamp::from);
        if stamp.is_some() && stamp == self.stamp {
            return false;
        }
        let read = || -> io::Result<(Stamp, Vec<u8>)> {
            let mut file = File::open(&self.path)?;
            let stamp = file.metadata()?.into();
            let mut data = Vec::new();
            file.read_to_end(&mut data)?;
            Ok((stamp, data))
        };
        let end;
        match read() {
            Ok((stamp, data)) => {
                self.stamp = Some(stamp);
                (self.pairs, end) = parse(&data, native, compat);
            }
            Err(error) => {
                self.stamp = stamp;
                self.pairs = Pairs::default();
                end = match error.kind() {
                    io::ErrorKind::NotFound => End::Whole,
                    _ => End::Damaged(format!("cannot be read: {}", errno_text(&error)).into_bytes()),
                };
            }
        }
        let differs = end != self.end;
        self.end = end;
        differs
    }

    fn usable(&self) -> Result<()> {
        let End::Damaged(problem) = &self.end else { return Ok(()) };
        Err(Error::failed(message([
            &"loose object index " as _,
            &self.shown.as_path() as _,
            &" " as _,
            problem as _,
        ])))
    }

    /// Adds a line. Text of an interrupted write goes first, or the line would become part of it.
    fn write(&mut self, mut lock: Lock, line: &str, how: Publishing) -> io::Result<()> {
        if let End::Unfinished { start, is_pair } = self.end {
            let data = fs::read(&self.path)?;
            lock.write_all(if start == 0 { HEADER } else { &data[..start] })?;
            if is_pair {
                lock.write_all(&data[start..])?;
                lock.write_all(b"\n")?;
            }
            lock.write_all(line.as_bytes())?;
            if how.durability.covers(Component::ObjectMap) {
                lock.sync()?;
            }
            lock.commit()?;
            self.end = End::Whole;
            self.stamp = Some(fs::metadata(&self.path)?.into());
            return Ok(());
        }
        let mut file = OpenOptions::new().append(true).create(true).mode(0o666).open(&self.path)?;
        let size = file.metadata()?.len();
        let text = [if size == 0 { HEADER } else { b"" }, line.as_bytes()].concat();
        if let Err(error) = file.write_all(&text) {
            let _ = file.set_len(size);
            return Err(error);
        }
        how.durability.sync(Component::ObjectMap, &file)?;
        if size == 0 {
            how.sharing.apply(&self.path)?;
        }
        self.stamp = Some(file.metadata()?.into());
        Ok(())
    }
}

fn parse(data: &[u8], native: HashKind, compat: HashKind) -> (Pairs, End) {
    let mut pairs = Pairs::default();
    let Some(body) = data.strip_prefix(HEADER) else {
        let end = match data {
            [] => End::Whole,
            data if HEADER.starts_with(data) => End::Unfinished { start: 0, is_pair: false },
            _ => End::Damaged(b"is damaged at line 1".to_vec()),
        };
        return (pairs, end);
    };
    let pair = |line: &[u8]| {
        let (first, second) = line.split_at_checked(native.hex_len())?;
        Some((Oid::from_hex(native, first)?, Oid::from_hex(compat, second.strip_prefix(b" ")?)?))
    };
    let mut start = HEADER.len();
    for (index, line) in body.split_inclusive(|&byte| byte == b'\n').enumerate() {
        let text = line.strip_suffix(b"\n");
        let found = pair(text.unwrap_or(line));
        if let Some((native, compat)) = found {
            pairs.insert(native, compat);
        }
        if text.is_none() {
            return (pairs, End::Unfinished { start, is_pair: found.is_some() });
        }
        if found.is_none() {
            return (pairs, End::Damaged(format!("is damaged at line {}", index + 2).into_bytes()));
        }
        start += line.len();
    }
    (pairs, End::Whole)
}
