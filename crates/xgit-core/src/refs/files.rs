mod directory;
mod log;
mod update;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, Metadata};
use std::io::{self, ErrorKind};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::ctype;
use crate::error::message;
use crate::lockfile::Lock;
use crate::odb::Notices;
use crate::oid::{HashKind, Oid};
use crate::permissions::Sharing;
use crate::reflog::Reflog;
use crate::repo::create_directory;
use crate::wildmatch::{self, Flags};
use crate::{Error, Result};

use super::name::{self, Owner};
use super::packed::{PackedRefs, Rewrite};
use super::transaction::{
    Change, LogPolicy, NewValue, OldValue, PreparedTransaction, RefUpdate, ReflogWrite, Rejected, SymbolicPolicy,
    TransactionFailure, UpdateContext, check, check_available, permit, refuse_hook,
};
use super::{Backend, Duplication, Effort, OptimizeOptions, Original, Peeled, ReflogExpiry, Stored, Target};
use update::{Purpose, Settings, reason};

/// Creates the empty ref storage of a new repository.
pub(super) fn create(git_dir: &Path, common_dir: &Path, sharing: Sharing, notices: &Notices) -> Result<()> {
    let refs = git_dir.join("refs");
    create_directory(&refs, sharing, notices)?;
    // One that exists gets the permissions too, if this user may change them.
    let _ = sharing.apply(&refs);
    create_directory(&common_dir.join("refs/heads"), sharing, notices)?;
    create_directory(&common_dir.join("refs/tags"), sharing, notices)
}

/// What is stored under one name.
struct Raw {
    target: Option<Target>,
    /// It comes from `packed-refs`, and there is no loose file.
    is_packed: bool,
}

/// Loose ref files over `packed-refs`. Upstream `refs/files-backend.c`.
pub(super) struct Files {
    git_dir: PathBuf,
    common_dir: PathBuf,
    /// How upstream names those directories in messages, when they are not relocated.
    shown: Option<Shown>,
    hash: HashKind,
    packed: RefCell<Option<(Stamp, Rc<PackedRefs>)>>,
}

#[derive(Clone, Debug)]
struct Shown {
    git_dir: PathBuf,
    common_dir: PathBuf,
}

/// Tells whether `packed-refs` was replaced since it was read.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    inode: u64,
    size: u64,
    modified: (i64, i64),
}

impl Stamp {
    fn of(metadata: &Metadata) -> Self {
        let modified = (metadata.mtime(), metadata.mtime_nsec());
        Self { inode: metadata.ino(), size: metadata.size(), modified }
    }
}

pub(super) fn is_missing(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

impl Files {
    pub fn new(git_dir: PathBuf, common_dir: PathBuf, hash: HashKind, shown: Option<(PathBuf, PathBuf)>) -> Self {
        let shown = shown.map(|(git_dir, common_dir)| Shown { git_dir, common_dir });
        Self { git_dir, common_dir, shown, hash, packed: RefCell::default() }
    }

    /// The path of a ref as a message names it: the way the repository was found, not
    /// the absolute directory, unless the ref store is relocated.
    fn shown_path(&self, below: &str, name: &[u8]) -> PathBuf {
        let Some(shown) = &self.shown else { return self.path(below, name) };
        let (root, name) = match name::owner(name) {
            Owner::Current => (&shown.git_dir, name),
            Owner::Shared => (&shown.common_dir, name),
            Owner::Main { name } => (&shown.common_dir, name),
            Owner::Linked { id, name } => {
                (&shown.common_dir.join("worktrees").join(OsStr::from_bytes(id)), name)
            }
        };
        let mut path = if root == Path::new(".") { PathBuf::new() } else { root.to_owned() };
        if !below.is_empty() {
            path.push(below);
        }
        path.push(OsStr::from_bytes(name));
        path
    }

    fn path(&self, below: &str, name: &[u8]) -> PathBuf {
        let (root, name) = match name::owner(name) {
            Owner::Current => (self.git_dir.clone(), name),
            Owner::Shared => (self.common_dir.clone(), name),
            Owner::Main { name } => (self.common_dir.clone(), name),
            Owner::Linked { id, name } => (self.common_dir.join("worktrees").join(OsStr::from_bytes(id)), name),
        };
        root.join(below).join(OsStr::from_bytes(name))
    }

    fn packed(&self) -> Result<Rc<PackedRefs>> {
        let path = self.common_dir.join("packed-refs");
        let shown = self.shown_path("", b"packed-refs");
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(e) if is_missing(&e) => return Ok(Rc::default()),
            Err(e) => return Err(Error::io("couldn't stat", &shown, &e)),
        };
        let stamp = Stamp::of(&metadata);
        if let Some((known, packed)) = &*self.packed.borrow() && *known == stamp {
            return Ok(packed.clone());
        }
        let text = match fs::read(&path) {
            Ok(text) => text,
            Err(e) if is_missing(&e) => return Ok(Rc::default()),
            Err(e) => return Err(Error::io("couldn't read", &shown, &e)),
        };
        let packed = Rc::new(PackedRefs::parse(&shown, text, self.hash)?);
        self.packed.replace(Some((stamp, packed.clone())));
        Ok(packed)
    }

    /// Reads a ref as it is stored. The inner error is that of its loose file.
    fn read_raw(&self, name: &[u8]) -> Result<io::Result<Raw>> {
        let loose = |found: Option<Target>| Raw { target: found, is_packed: false };
        match self.read_loose(name) {
            Ok(None) => {}
            found => return Ok(found.map(loose)),
        }
        if let Some(oid) = self.packed()?.find(name) {
            return Ok(Ok(Raw { target: Some(Target::Oid(oid)), is_packed: true }));
        }
        // `git pack-refs` may have moved the ref between the two reads, or back.
        Ok(self.read_loose(name).map(loose))
    }

    fn unreadable(&self, name: &[u8], error: &io::Error) -> Error {
        Error::io("unable to read ref", &self.path("", name), error)
    }

    /// Reads the loose file of a ref. `None` when there is none.
    fn read_loose(&self, name: &[u8]) -> io::Result<Option<Target>> {
        let path = self.path("", name);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(e) if is_missing(&e) => return Ok(None),
            Err(e) => return Err(e),
        };
        if metadata.is_symlink() {
            let link = fs::read_link(&path)?;
            let link = link.as_os_str().as_bytes();
            if link.starts_with(b"refs/") && name::is_valid(link) {
                return Ok(Some(Target::Symbolic(link.to_vec())));
            }
        }
        match fs::read(&path) {
            Ok(text) => Ok(Some(parse_loose(&text, self.hash))),
            Err(e) if is_missing(&e) || e.kind() == ErrorKind::IsADirectory => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Appends the loose refs below `directory`, which ends with a slash.
    fn list_loose(&self, directory: &[u8], prefix: &[u8], found: &mut Vec<Stored>) -> Result<()> {
        let path = self.path("", directory);
        let fail = |e: &io::Error| Error::io("unable to read ref directory", &path, e);
        let entries = match fs::read_dir(&path) {
            Ok(entries) => entries,
            Err(e) if is_missing(&e) => return Ok(()),
            Err(e) => return Err(fail(&e)),
        };
        for entry in entries {
            let entry = entry.map_err(|e| fail(&e))?;
            let file_name = entry.file_name();
            let file_name = file_name.as_bytes();
            if file_name.starts_with(b".") || file_name.ends_with(b".lock") {
                continue;
            }
            let mut name = [directory, file_name].concat();
            let is_directory = match fs::metadata(self.path("", &name)) {
                Ok(metadata) => metadata.is_dir(),
                Err(e) if is_missing(&e) => false,
                Err(e) => return Err(fail(&e)),
            };
            if is_directory {
                name.push(b'/');
                if !is_own_directory(&name) && (name.starts_with(prefix) || prefix.starts_with(&name)) {
                    self.list_loose(&name, prefix, found)?;
                }
                continue;
            }
            if !name.starts_with(prefix) {
                continue;
            }
            let valid = name::is_valid(&name);
            if !valid && !name::is_safe(&name) {
                return Err(Error::Fatal(message([&"loose refname is dangerous: " as _, &name as _])));
            }
            let target = self.read_loose(&name).map_err(|e| self.unreadable(&name, &e))?;
            if let Some(target) = target {
                let target = if valid { target } else { Target::Broken };
                found.push(Stored { name, target, peeled: Peeled::Unknown });
            }
        }
        Ok(())
    }

    /// Locks a ref by itself, outside of a transaction. Upstream `lock_ref_oid_basic`.
    fn lock_existing(&self, settings: &Settings<'_>, name: &[u8]) -> Result<Lock, Vec<u8>> {
        let others = BTreeSet::new();
        let packed = self.packed().map_err(reason)?;
        check_available(&*packed, name, &others, None).map_err(|failure| reason(failure.into_error()))?;
        self.lock_ref(settings, name, &others, false, false).map_err(|(_, text)| text)
    }

    fn change_one(&self, settings: &Settings<'_>, change: Change, purpose: Purpose) -> Result<()> {
        let names = BTreeSet::from([change.name.clone()]);
        update::run(self, settings, vec![change], names, purpose)
    }

    /// Gives `to` the value of the ref that is being renamed or copied.
    fn place_copy(&self, settings: &Settings<'_>, change: &Change, oid: Oid) -> Result<(), Vec<u8>> {
        let to = &change.name;
        let mut lock = self.lock_existing(settings, to)?;
        let unwritten = |reason: &[u8]| [b"unable to write current sha1 into ", &to[..], b": ", reason].concat();
        let lock_path = lock.path().to_owned();
        settings.write(&mut lock, format!("{oid}\n").as_bytes()).map_err(|_| {
            unwritten(&message([&"couldn't write '" as _, &lock_path.as_path() as _, &"'" as _]))
        })?;
        self.write_log(settings, change, (oid, oid)).map_err(|reason| {
            unwritten(&[b"cannot update the ref '", &to[..], b"': ", &reason].concat())
        })?;
        if to != b"HEAD" && self.head_leads_to(to).map_err(reason)? {
            let head = Change { name: b"HEAD".to_vec(), ..change.clone() };
            if let Err(reason) = self.write_log(settings, &head, (oid, oid)) {
                settings.context.odb.notices().error(reason);
            }
        }
        update::commit_ref(lock, &self.path("", to), to).map_err(|error| unwritten(&reason(error)))
    }

    /// The loose refs that `packed-refs` can hold, with their ids. Upstream `should_pack_ref`.
    fn packable(&self, options: &OptimizeOptions<'_>, context: &UpdateContext<'_>) -> Result<Vec<(Vec<u8>, Oid)>> {
        let mut loose = Vec::new();
        self.list_loose(b"refs/", b"refs/", &mut loose)?;
        loose.sort_by(|a, b| a.name.cmp(&b.name));
        let matches = |patterns: &[&[u8]], name: &[u8]| {
            patterns.iter().any(|pattern| wildmatch::matches(pattern, name, Flags::default()))
        };
        let mut found = Vec::new();
        for Stored { name, target, .. } in loose {
            let Target::Oid(oid) = target else { continue };
            if name::owner(&name) != Owner::Shared || oid.is_null() {
                continue;
            }
            if context.odb.exists(&oid)? {
                if matches(options.excludes, &name) || !matches(options.includes, &name) {
                    continue;
                }
                found.push((name, oid));
            } else {
                context.odb.notices().error([&name[..], b" does not point to a valid object!"].concat());
            }
        }
        Ok(found)
    }
}

/// How many loose refs are worth a new `packed-refs` file of about the current `size`. Upstream
/// `should_pack_refs`.
fn packing_limit(size: u64) -> usize {
    let digits = (size / 100).checked_ilog2().unwrap_or(0);
    usize::try_from(digits * 5).unwrap_or(usize::MAX).max(16)
}

/// The directories below `refs/` that each worktree has for itself.
const OWN: [&[u8]; 3] = [b"refs/bisect/", b"refs/rewritten/", b"refs/worktree/"];

fn is_own_directory(name: &[u8]) -> bool {
    OWN.contains(&name)
}

impl Backend for Files {
    fn list_root(&self) -> Result<Vec<Stored>> {
        let mut found = Vec::new();
        let path = self.path("", b"");
        let entries = match fs::read_dir(&path) {
            Ok(entries) => entries,
            Err(error) if is_missing(&error) => return Ok(found),
            Err(error) => return Err(Error::io("unable to read ref directory", &path, &error)),
        };
        for entry in entries {
            let entry = entry.map_err(|error| Error::io("unable to read ref directory", &path, &error))?;
            let name = entry.file_name();
            let name = name.as_bytes().to_vec();
            if name.first() == Some(&b'.') || name.ends_with(b".lock") || !crate::reflog::write::is_root_ref(&name) {
                continue;
            }
            if !fs::metadata(entry.path()).is_ok_and(|metadata| metadata.is_file()) {
                continue;
            }
            if let Some(target) = self.read_loose(&name).map_err(|error| self.unreadable(&name, &error))? {
                found.push(Stored { name, target, peeled: Peeled::Unknown });
            }
        }
        found.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(found)
    }

    fn read(&self, name: &[u8]) -> Result<Option<Target>> {
        let raw = self.read_raw(name)?.map_err(|e| self.unreadable(name, &e))?;
        Ok(raw.target)
    }

    fn list(&self, prefix: &[u8]) -> Result<Vec<Stored>> {
        let mut found = Vec::new();
        self.list_loose(b"refs/", prefix, &mut found)?;
        for own in OWN {
            if own.starts_with(prefix) || prefix.starts_with(own) {
                self.list_loose(own, prefix, &mut found)?;
            }
        }
        found.extend(self.packed()?.with_prefix(prefix).cloned());
        found.sort_by(|a, b| a.name.cmp(&b.name));
        found.dedup_by(|a, b| a.name == b.name);
        Ok(found)
    }

    fn read_log(&self, name: &[u8]) -> Result<Option<Reflog>> {
        let path = self.path("logs", name);
        match fs::read(&path) {
            Ok(text) => Ok(Some(Reflog::parse(&text, self.hash))),
            Err(e) if is_missing(&e) || e.kind() == ErrorKind::IsADirectory => Ok(None),
            Err(e) => Err(Error::io("unable to read reflog", &path, &e)),
        }
    }

    fn log_names(&self) -> Result<Vec<Vec<u8>>> {
        self.list_logs()
    }

    fn append_log(
        &self,
        name: &[u8],
        old: Oid,
        new: Oid,
        message: &[u8],
        context: &UpdateContext<'_>,
    ) -> Result<()> {
        let settings = Settings::load(context)?;
        let change = Change {
            name: name.to_vec(),
            new: None,
            old: None,
            peeled: None,
            symbolic: SymbolicPolicy::Replace,
            log: LogPolicy::Always,
            message: message.to_vec(),
        };
        self.write_log(&settings, &change, (old, new)).map_err(Error::Fatal)
    }

    fn prepare<'a>(
        &'a self,
        changes: Vec<Change>,
        reflogs: Vec<ReflogWrite>,
        names: BTreeSet<Vec<u8>>,
        context: &'a UpdateContext<'a>,
        allow_failure: bool,
    ) -> std::result::Result<(Box<dyn PreparedTransaction + 'a>, Vec<Rejected>, Vec<Change>), TransactionFailure> {
        let settings = Settings::load(context).map_err(TransactionFailure::generic)?;
        update::prepare(self, settings, changes, reflogs, names, Purpose::Change, allow_failure)
    }

    /// Upstream `files_transaction_finish_initial`: ordinary refs go to `packed-refs`, while
    /// root and symbolic refs are left to the loose transaction.
    fn create_initial(&self, updates: Vec<RefUpdate>, context: &UpdateContext<'_>) -> Result<Vec<RefUpdate>> {
        let mut packed_updates = Vec::new();
        let mut loose_updates = Vec::new();
        for update in updates {
            let symbolic = matches!(update.new, Some(NewValue::Symbolic(_)));
            let root = update.name == b"HEAD"
                || !update.name.starts_with(b"refs/")
                || crate::reflog::write::is_root_ref(&update.name);
            if symbolic || root {
                loose_updates.push(update);
            } else {
                packed_updates.push(update);
            }
        }
        if packed_updates.is_empty() {
            return Ok(loose_updates);
        }
        permit(context)?;
        refuse_hook(context)?;
        let settings = Settings::load(context)?;
        let names: BTreeSet<Vec<u8>> = packed_updates.iter().map(|update| update.name.clone()).collect();
        let mut changes = BTreeMap::new();
        for update in packed_updates {
            let name = update.name.clone();
            if self.read(&name)?.is_some() {
                return Err(Error::fatal(message([
                    &"cannot lock ref '" as _,
                    &name as _,
                    &"': reference already exists" as _,
                ])));
            }
            check_available(self, &name, &names, None).map_err(TransactionFailure::into_error)?;
            let change = check(update, context).map_err(TransactionFailure::into_error)?;
            let Some(NewValue::Oid(oid)) = change.new else {
                return Err(Error::fatal("initial ref transaction without an object id"));
            };
            changes.insert(name, Rewrite::Set { oid, peeled: change.peeled });
        }
        let (lock, packed) = self.lock_packed(&settings)?;
        let replacement = settings.replace_packed(&lock, &packed.rewritten(&changes));
        replacement.and_then(super::packed::Replacement::commit).map_err(|error| {
            super::transaction::fatal(&[b"unable to write new packed-refs: ", &reason(error)])
        })?;
        drop(lock);
        Ok(loose_updates)
    }

    /// Upstream `files_copy_or_rename_ref`.
    fn duplicate(&self, change: Duplication<'_>, context: &UpdateContext<'_>) -> Result<()> {
        let Duplication { from, to, message, original } = change;
        let failed = |parts: &[&[u8]]| Error::failed(parts.concat());
        let settings = &Settings::load(context)?;
        let copies = original == Original::Keep;
        let verb = if copies { "copy" } else { "rename" };
        if !copies {
            permit(context)?;
            refuse_hook(context)?;
        }
        let oid = match self.read(from)? {
            Some(Target::Oid(oid)) => oid,
            Some(Target::Symbolic(_)) => {
                let doing: &[u8] = if copies { b"copying" } else { b"renaming" };
                return Err(failed(&[b"refname ", from, b" is a symbolic ref, ", doing, b" it is not supported"]));
            }
            Some(Target::Broken) | None => return Err(failed(&[b"refname ", from, b" not found"])),
        };
        check_available(self, to, &BTreeSet::new(), Some(from))
            .map_err(|failure| Error::failed(reason(failure.into_error())))?;

        let change = |name: &[u8], new, old, message: &[u8]| Change {
            name: name.to_vec(),
            new: Some(new),
            old,
            peeled: None,
            symbolic: SymbolicPolicy::Replace,
            log: LogPolicy::Configured,
            message: message.to_vec(),
        };
        let mut log = self.detach_log(settings, from, copies)?;
        let moved = (|| {
            if !copies {
                let deletion = change(from, NewValue::Deleted, Some(OldValue::Oid(oid)), message);
                self.change_one(settings, deletion, Purpose::Change).map_err(|error| {
                    context.odb.notices().report(error);
                    failed(&[b"unable to delete old ", from])
                })?;
                if self.read(to)?.is_some() {
                    let deletion = change(to, NewValue::Deleted, None, b"");
                    self.change_one(settings, deletion, Purpose::Change).map_err(|error| {
                        context.odb.notices().report(error);
                        failed(&[b"unable to delete existing ", to])
                    })?;
                }
            }
            if let Some(log) = &mut log {
                self.attach_log(settings, log, to)?;
            }
            let creation = change(to, NewValue::Oid(oid), None, message);
            self.place_copy(settings, &creation, oid).map_err(|reason| log::unmade(verb, from, to, &reason))
        })();
        let Err(problem) = moved else { return Ok(()) };

        let restore = || {
            let creation = Change { log: LogPolicy::Never, ..change(from, NewValue::Oid(oid), None, b"") };
            self.place_copy(settings, &creation, oid)
        };
        if !copies && let Err(reason) = restore() {
            context.odb.notices().error([b"unable to restore ", from, b": ", &reason].concat());
        }
        if let Some(Err(error)) = log.map(log::MovingLog::put_back) {
            let error = crate::error::errno_text(&error);
            context.odb.notices().error([b"unable to restore logfile ", from, b": ", error.as_bytes()].concat());
        }
        Err(problem)
    }

    fn create_log(&self, name: &[u8], context: &UpdateContext<'_>) -> Result<()> {
        self.make_log(&Settings::load(context)?, name)
    }

    fn delete_log(&self, name: &[u8], _context: &UpdateContext<'_>) -> Result<()> {
        self.remove_log(name)
    }

    fn expire_log(&self, name: &[u8], expiry: ReflogExpiry<'_>, context: &UpdateContext<'_>) -> Result<()> {
        self.expire(&Settings::load(context)?, name, expiry)
    }

    /// Moves loose refs to `packed-refs`. Upstream `files_optimize`.
    fn optimize(&self, options: &OptimizeOptions<'_>, context: &UpdateContext<'_>) -> Result<()> {
        if !self.needs_optimizing(options, context)? {
            return Ok(());
        }
        permit(context)?;
        refuse_hook(context)?;
        let settings = Settings::load(context)?;
        let (lock, packed) = self.lock_packed(&settings)?;
        let refs = self.packable(options, context)?;
        let mut changes = BTreeMap::new();
        for (name, oid) in &refs {
            let update = RefUpdate {
                name: name.clone(),
                new: Some(NewValue::Oid(*oid)),
                old: None,
                symbolic: SymbolicPolicy::Replace,
                log: LogPolicy::Never,
                message: Vec::new(),
            };
            let Change { peeled, .. } = check(update, context).map_err(|failure| {
                let start = b"failure preparing to create packed reference ";
                super::transaction::fatal(&[start, name, b": ", &reason(failure.into_error())])
            })?;
            changes.insert(name.clone(), Rewrite::Set { oid: *oid, peeled });
        }
        let replacement = settings.replace_packed(&lock, &packed.rewritten(&changes));
        replacement.and_then(super::packed::Replacement::commit).map_err(|error| {
            super::transaction::fatal(&[b"unable to write new packed-refs: ", &reason(error)])
        })?;
        drop(lock);

        if !options.prune {
            return Ok(());
        }
        // Only refs that nobody changed since then lose their loose file.
        for (name, oid) in refs.into_iter().rev() {
            let change = Change {
                name,
                new: Some(NewValue::Deleted),
                old: Some(OldValue::Oid(oid)),
                peeled: None,
                symbolic: SymbolicPolicy::Replace,
                log: LogPolicy::Never,
                message: Vec::new(),
            };
            if let Err(error) = self.change_one(&settings, change, Purpose::Prune) {
                context.odb.notices().report(error);
            }
        }
        Ok(())
    }

    fn needs_optimizing(&self, options: &OptimizeOptions<'_>, context: &UpdateContext<'_>) -> Result<bool> {
        if options.effort == Effort::Full {
            return Ok(true);
        }
        let path = self.common_dir.join("packed-refs");
        let size = match fs::metadata(&path) {
            Ok(metadata) => metadata.len(),
            Err(e) if e.kind() == ErrorKind::NotFound => 0,
            Err(_) => return Err(Error::fatal("cannot determine packed-refs size")),
        };
        Ok(self.packable(options, context)?.len() >= packing_limit(size))
    }
}

/// The content of a loose ref, or of a file such as `FETCH_HEAD` that starts with an id.
pub(super) fn parse_loose(text: &[u8], hash: HashKind) -> Target {
    let text = ctype::trim_end(text);
    if let Some(name) = text.strip_prefix(b"ref:") {
        return Target::Symbolic(ctype::trim_start(name).to_vec());
    }
    let (hex, rest) = text.split_at(text.len().min(hash.hex_len()));
    match Oid::from_hex(hash, hex) {
        Some(oid) if rest.first().is_none_or(|&byte| ctype::is_space(byte)) => Target::Oid(oid),
        _ => Target::Broken,
    }
}

#[cfg(test)]
mod tests;
