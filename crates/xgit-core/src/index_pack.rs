//! Taking in a pack: `git index-pack`, which `fetch`, `receive-pack` and `verify-pack` use.
//!
//! The first pass reads the pack once, front to back, and never holds more than one object
//! of it. The second rebuilds deltas from the file. Files get their final names only after
//! every check has passed.

mod entries;
mod examine;
mod input;
mod links;
mod publish;
mod resolve;
mod statistics;
#[cfg(test)]
mod tests;
mod thin;

use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::durability::{Component, Durability};
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::fsck_object::{self, Checker};
use crate::loose::{self, Placement};
use crate::object::ObjectKind;
use crate::odb::{Notices, Odb, ReadError};
use crate::oid::{HashKind, Hasher, Oid};
use crate::pack::{self, HashFile, Pack, Trailer};
use crate::packidx::{Contents, Duplicates, IndexOptions, PackIndex, Packed};
use crate::progress::Progress;
use crate::refs::Refs;
use crate::repository::Repository;
use crate::{Error, Result};

use entries::{Base, Entries};
use examine::{Examiner, Received};
use crate::shallow::Grafts;
use input::Input;
use links::Graph;
use publish::{Destination, Part, Temporary, derive, write_note};
use resolve::{Deltas, Resolver};

const SIGNATURE: [u8; 4] = *b"PACK";

/// Where the pack comes from.
#[derive(Debug)]
pub enum Source {
    /// A finished file, which is only read.
    File(PathBuf),
    /// A stream. The pack is stored under `name`, or in the object database.
    Stream { input: File, name: Option<PathBuf>, thin: Thin },
}

/// What to do with deltas whose base the pack does not have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Thin {
    Refuse,
    /// Append the bases from the object database.
    Complete,
}

/// What verifying a pack prints about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Listing {
    Nothing,
    Summary,
    Objects,
}

/// What to do with the index files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    Write,
    /// Compare the files that exist with what would be written.
    Verify(Listing),
}

/// Checks beyond the integrity of the pack.
#[derive(Debug, Default)]
pub struct Checks {
    /// Every object that a received one refers to must be received too or exist.
    pub connectivity: bool,
    /// End with status 1 when such an object was not received.
    pub self_contained: bool,
    /// The format of every object.
    pub content: Option<fsck_object::Options>,
}

/// What to show on standard error.
#[derive(Debug, Default)]
pub struct Display {
    pub verbose: bool,
    /// Replaces the title of the first progress line.
    pub title: Option<Vec<u8>>,
    /// Show progress of the second pass, also when not verbose.
    pub resolving: bool,
    /// Write a NUL byte once the pack has been read.
    pub report_end_of_input: bool,
}

/// One request to take in a pack.
#[derive(Debug)]
pub struct Options {
    pub source: Source,
    /// Where the index goes, if not beside the pack.
    pub index: Option<PathBuf>,
    pub purpose: Purpose,
    pub hash: HashKind,
    pub format: IndexOptions,
    pub reverse_index: bool,
    pub checks: Checks,
    /// The text of a `.keep` file.
    pub keep: Option<Vec<u8>>,
    /// The text of a `.promisor` file, for a pack from a promisor remote.
    pub promisor: Option<Vec<u8>>,
    /// The start of the pack, when the caller has read it already.
    pub start: Vec<u8>,
    pub max_input_size: Option<u64>,
    pub display: Display,
}

/// The configuration that decides how a pack is taken in.
#[derive(Clone, Copy, Debug)]
pub struct Settings {
    big_file_threshold: u64,
    delta_base_cache_limit: u64,
    compression_level: i32,
    placement: Placement,
}

impl Settings {
    /// # Errors
    ///
    /// Fails when a setting has a value that upstream refuses.
    pub fn from_config(config: &Config) -> Result<Self> {
        const CACHE: u64 = 96 * 1024 * 1024;
        Ok(Self {
            big_file_threshold: config.big_file_threshold()?,
            delta_base_cache_limit: config.size("core.deltabasecachelimit")?.unwrap_or(CACHE),
            compression_level: loose::compression_level(config)?,
            placement: Placement::from_config(config)?,
        })
    }
}

/// Receives standard output.
pub type Output<'a> = &'a mut dyn FnMut(&[u8]) -> Result<()>;

/// Standard error, with the messages of the libraries in their place among progress lines.
struct Console<'a> {
    stderr: &'a mut dyn Write,
    notices: Notices,
}

impl Write for Console<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.notices.write_to(self.stderr)?;
        self.stderr.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.notices.write_to(self.stderr)?;
        self.stderr.flush()
    }
}

/// Takes in one pack and returns the exit status. Upstream `cmd_index_pack` after its options.
///
/// # Errors
///
/// Fails when the pack is damaged, a check does not pass or a file cannot be written. Nothing
/// has been published then, unless publishing itself failed.
pub fn run(
    options: &Options,
    settings: &Settings,
    repository: Option<&Repository>,
    environment: &Environment,
    directory: &Path,
    out: Output<'_>,
    stderr: &mut dyn Write,
) -> Result<u8> {
    let Prepared { mut console, odb, durability, grafts } = *prepare(repository, environment, directory, stderr)?;
    let alloc_limit = pack::alloc_limit(environment)?;
    let job = Job { options, settings, odb: odb.as_deref(), environment, durability, repository, alloc_limit };
    let result = job.run(grafts, out, &mut console);
    // There is no other place to report a failure of standard error.
    let _ = console.flush();
    result
}

struct Prepared<'a> {
    console: Console<'a>,
    odb: Option<Box<Odb>>,
    durability: Durability,
    grafts: Grafts,
}

fn prepare<'a>(
    repository: Option<&Repository>,
    environment: &Environment,
    directory: &Path,
    stderr: &'a mut dyn Write,
) -> Result<Box<Prepared<'a>>> {
    let mut console = Console { stderr, notices: Notices::default() };
    let odb = match repository {
        Some(repository) => {
            let refs = Refs::open(repository)?;
            let odb = Box::new(Odb::open(repository, environment, directory, &refs)?.without_replacements());
            console.notices = odb.notices().clone();
            Some(odb)
        }
        None => None,
    };
    let durability = match repository {
        Some(repository) => Durability::from_config(&repository.config, environment, &console.notices)?,
        None => Durability::from_config(&Config::default(), environment, &console.notices)?,
    };
    let grafts = repository.map(|repository| Grafts::new(repository, environment, directory)).unwrap_or_default();
    Ok(Box::new(Prepared { console, odb, durability, grafts }))
}

struct Job<'a> {
    options: &'a Options,
    settings: &'a Settings,
    odb: Option<&'a Odb>,
    environment: &'a Environment,
    durability: Durability,
    repository: Option<&'a Repository>,
    alloc_limit: Option<u64>,
}

/// The names of a pack's files.
struct Places<'a> {
    pack: Destination<'a>,
    index: Destination<'a>,
    reverse: Option<Destination<'a>>,
}

struct OpenedPack<'a> {
    places: Places<'a>,
    format: IndexOptions,
    file: File,
    temporary: Option<Temporary<'a>>,
    name: PathBuf,
}

impl<'a> Job<'a> {
    fn run(&self, grafts: Grafts, out: Output<'_>, console: &mut Console<'_>) -> Result<u8> {
        let options = self.options;
        let OpenedPack { places, format, file, temporary, name } = *self.open_pack(console)?;
        let mut input = Box::new(match &options.source {
            Source::File(_) => self.input(&file, None),
            Source::Stream { input, .. } => self.input(input, Some(&file)),
        });
        let mut examiner = Box::new(self.examiner(grafts, &console.notices));
        let mut entries = Box::new(Entries {
            file: &file,
            list: Vec::new(),
            end: 0,
            alloc_limit: self.alloc_limit,
        });
        let (deltas, mut checksum) = self.first_pass(&mut input, &mut entries, &mut examiner, console)?;
        if options.display.report_end_of_input {
            let _ = console.write_all(b"\0").and_then(|()| console.flush());
        }
        self.second_pass(&mut input, &mut entries, deltas, &mut examiner, &mut checksum, &name, console)?;
        self.finish_run(
            &places,
            format,
            &file,
            temporary,
            &name,
            &mut input,
            &entries,
            &mut examiner,
            checksum,
            out,
            console,
        )
    }

    fn open_pack(&self, console: &mut Console<'_>) -> Result<Box<OpenedPack<'a>>> {
        let options = self.options;
        let places = self.places()?;
        let format = match (&places.index, options.purpose) {
            (_, Purpose::Write) => self.index_options(options.format.clone()),
            (Destination::Path(index), Purpose::Verify(_)) => {
                self.index_options(existing_format(index, options.hash, &console.notices)?)
            }
            (Destination::Database(_), Purpose::Verify(_)) => {
                return Err(Error::fatal("--verify with no packfile name given"));
            }
        };
        let (file, temporary) = match &options.source {
            Source::File(path) => (pack::open_for_reading(path)?, None),
            Source::Stream { .. } => {
                let (temporary, file) = Temporary::pack(places.pack.clone())?;
                (file, Some(temporary))
            }
        };
        let name = match (&temporary, &options.source) {
            (Some(temporary), _) => temporary.shown.clone(),
            (None, Source::File(path)) => path.clone(),
            (None, Source::Stream { .. }) => PathBuf::new(),
        };
        Ok(Box::new(OpenedPack { places, format, file, temporary, name }))
    }

    fn finish_run(
        &self,
        places: &Places<'a>,
        format: IndexOptions,
        file: &File,
        temporary: Option<Temporary<'a>>,
        name: &Path,
        input: &mut Input<'_>,
        entries: &Entries<'_>,
        examiner: &mut Examiner<'a>,
        checksum: Oid,
        out: Output<'_>,
        console: &mut Console<'_>,
    ) -> Result<u8> {
        let options = self.options;
        let foreign = self.count_foreign(examiner, console)?;
        if let Purpose::Verify(listing @ (Listing::Summary | Listing::Objects)) = options.purpose {
            statistics::show(entries, listing, out)?;
        }

        let packed = entries.list.iter().map(|entry| Packed {
            oid: entry.oid,
            offset: entry.offset,
            crc32: entry.crc32,
        });
        let contents = Contents::new(packed.collect(), checksum)?;
        if temporary.is_some() {
            self.durability
                .sync(Component::Pack, file)
                .map_err(|error| Error::io("fsync error on", name, &error))?;
        }
        let pack_path = temporary.as_ref().map_or(name, |temporary| temporary.path.as_path());
        if let Purpose::Verify(_) = options.purpose {
            let index = self.verify_indexes(places, &contents, &format)?;
            self.finish_checks(examiner, pack_path, index)?;
        } else {
            let (index, reverse) = self.write_indexes(places, &contents, &format)?;
            let index_path = index.path.clone();
            self.finish_checks(examiner, pack_path, index.path.clone())?;
            let received = match &examiner.outgoing {
                Some(_) => Some(PackIndex::open(&index_path, self.options.hash)?),
                None => None,
            };
            let mut keep = write_note(&places.pack, &checksum, Part::Keep, options.keep.as_deref())?;
            let mut promisor = write_note(&places.pack, &checksum, Part::Promisor, options.promisor.as_deref())?;
            let streamed = temporary.is_some();
            let publish = |file: Temporary<'_>| file.publish(&checksum, self.settings.placement, &console.notices);
            if let Some(pack) = temporary {
                publish(pack)?;
            }
            for note in [&mut keep, &mut promisor].into_iter().flatten() {
                note.confirm();
            }
            // Readers look for the index, so it comes last.
            if let Some(reverse) = reverse {
                publish(reverse)?;
            }
            publish(index)?;
            if streamed {
                let word = if keep.is_some() { "keep" } else { "pack" };
                out(format!("{word}\t{checksum}\n").as_bytes())?;
                out(input.rest())?;
            } else {
                out(format!("{checksum}\n").as_bytes())?;
            }
            if let Some(outgoing) = &examiner.outgoing
                && let Some(received) = &received
                && let Some(odb) = examiner.odb
                && let Some(repository) = self.repository
            {
                let mut links: Vec<Oid> = outgoing.iter().copied().collect();
                links.sort_unstable();
                links::repack_local_links(repository, self.environment, odb, &links, received)?;
            }
        }
        for oid in &examiner.missing_modules {
            out(format!("{oid}\n").as_bytes())?;
        }
        Ok(u8::from(options.checks.self_contained && foreign > 0))
    }

    fn places(&self) -> Result<Places<'a>> {
        let database = || {
            self.odb.map(Destination::Database).ok_or_else(|| Error::fatal("--stdin requires a git repository"))
        };
        let name = match &self.options.source {
            Source::File(path) => Some(path),
            Source::Stream { name, .. } => name.as_ref(),
        };
        let index = match (&self.options.index, name) {
            (Some(index), _) => Some(index.clone()),
            (None, Some(name)) => Some(derive(name, Part::Pack, Part::Index)?),
            (None, None) => None,
        };
        let place = |path: Option<PathBuf>| path.map_or_else(database, |path| Ok(Destination::Path(path)));
        let reverse = if self.options.reverse_index {
            let path = index.as_ref().map(|index| derive(index, Part::Index, Part::Reverse)).transpose()?;
            Some(place(path)?)
        } else {
            None
        };
        Ok(Places { pack: place(name.cloned())?, index: place(index)?, reverse })
    }

    fn index_options(&self, format: IndexOptions) -> IndexOptions {
        let refuse = self.options.checks.connectivity || self.options.purpose != Purpose::Write;
        let duplicates = if refuse { Duplicates::Refuse } else { Duplicates::Allow };
        IndexOptions { duplicates, small_limit: self.options.format.small_limit, ..format }
    }

    fn input<'f>(&self, source: &'f File, copy: Option<&'f File>) -> Input<'f> {
        Input::new(source, copy, &self.options.start, self.options.hash, self.options.max_input_size)
    }

    fn examiner(&self, grafts: Grafts, notices: &Notices) -> Examiner<'a> {
        let checks = &self.options.checks;
        Examiner {
            // A pack of another hash function has nothing in common with the repository.
            odb: self.odb.filter(|odb| odb.hash() == self.options.hash),
            in_repository: self.odb.is_some(),
            notices: notices.clone(),
            connectivity: checks.connectivity,
            content: checks.content.clone().map(|options| Checker::new(options, notices.clone())),
            outgoing: self.options.promisor.as_ref().map(|_| Default::default()),
            graph: Graph::new(grafts),
            missing_modules: Vec::new(),
        }
    }

    /// Reads the whole pack, and checks what is not stored as a delta. Upstream
    /// `parse_pack_objects`.
    fn first_pass(
        &self,
        input: &mut Input<'_>,
        entries: &mut Entries<'_>,
        examiner: &mut Examiner<'_>,
        console: &mut Console<'_>,
    ) -> Result<(Deltas, Oid)> {
        let count = read_header(input)?;
        let display = &self.options.display;
        let stream = matches!(self.options.source, Source::Stream { .. });
        input.received();
        let mut progress = display.verbose.then(|| {
            let default = if stream { "Receiving objects" } else { "Indexing objects" };
            let title = display.title.clone().unwrap_or_else(|| default.into());
            Progress::start(self.environment, title, Some(count.into()))
        });
        let mut deltas = Deltas::default();
        let mut large = Vec::new();
        for position in 0..count as usize {
            let (entry, base, content) = entries::read_entry(
                input,
                self.options.hash,
                self.settings.big_file_threshold,
                &console.notices,
                self.alloc_limit,
            )?;
            match (base, content, entry.kind) {
                (Base::Offset(offset), ..) => deltas.by_offset.push((offset, position)),
                (Base::Ref(oid), ..) => deltas.by_oid.push((oid, position)),
                (Base::None, Some(content), Some(kind)) => {
                    examiner.examine(Received { oid: entry.oid, kind, size: entry.size }, &content)?;
                }
                (Base::None, ..) => large.push(position),
            }
            entries.list.push(entry);
            if let Some(progress) = &mut progress {
                if stream && let Some(total) = input.received() {
                    progress.received(total);
                }
                progress.update(console, position as u64 + 1);
            }
        }
        entries.end = input.position();
        if let Some(progress) = progress {
            progress.stop(console);
        }
        let checksum = input.take_trailer()?;
        if input.has_junk()? {
            return Err(Error::fatal("pack has junk at the end"));
        }
        for position in large {
            let entry = entries.list[position];
            let received = Received { oid: entry.oid, kind: ObjectKind::Blob, size: entry.size };
            examiner.examine_large(received, entries, position)?;
        }
        Ok((deltas, checksum))
    }

    /// Resolves all deltas and completes a thin pack. Upstream `resolve_deltas` and
    /// `conclude_pack`.
    fn second_pass(
        &self,
        input: &mut Input<'_>,
        entries: &mut Entries<'_>,
        mut deltas: Deltas,
        examiner: &mut Examiner<'_>,
        checksum: &mut Oid,
        name: &Path,
        console: &mut Console<'_>,
    ) -> Result<()> {
        if deltas.len() == 0 {
            return input.flush();
        }
        deltas.sort();
        let display = &self.options.display;
        let mut progress = (display.verbose || display.resolving)
            .then(|| Progress::start(self.environment, "Resolving deltas", Some(deltas.len() as u64)));
        let notices = console.notices.clone();
        let mut show = |resolved: usize| {
            if let Some(progress) = &mut progress {
                progress.update(console, resolved as u64);
            }
        };
        show(0);
        let mut resolver =
            Resolver::new(deltas, self.settings.delta_base_cache_limit, notices, &mut show);
        let arrived = entries.list.len();
        for root in 0..arrived {
            if entries.list[root].stored == entries::Stored::Whole {
                resolver.resolve_from(root, entries, examiner)?;
            }
        }
        let mut ending = "done".to_owned();
        if resolver.deltas.unresolved() == 0 {
            input.flush()?;
        } else if let (Source::Stream { thin: Thin::Complete, .. }, Some(odb)) = (&self.options.source, self.odb) {
            let level = self.settings.compression_level;
            *checksum = thin::complete(entries, &mut resolver, examiner, odb, level, name, *checksum)?;
            let added = entries.list.len() - arrived;
            let plural = if added == 1 { "" } else { "s" };
            ending = format!("completed with {added} local object{plural}");
        }
        let unresolved = resolver.deltas.unresolved();
        if let Some(progress) = progress
            && (unresolved == 0 || ending != "done")
        {
            progress.stop_with(console, &ending);
        }
        if unresolved > 0 {
            let plural = if unresolved == 1 { "" } else { "s" };
            return Err(Error::fatal(format!("pack has {unresolved} unresolved delta{plural}")));
        }
        Ok(())
    }

    fn count_foreign(&self, examiner: &Examiner<'_>, console: &mut Console<'_>) -> Result<u64> {
        if !examiner.connectivity {
            return Ok(1);
        }
        let total = Some(examiner.graph.len() as u64);
        let mut progress = (self.options.display.verbose)
            .then(|| Progress::start_delayed(self.environment, "Checking objects", total))
            .transpose()?;
        let foreign = examiner.graph.count_foreign(examiner.odb, |done| {
            if let Some(progress) = &mut progress {
                progress.update(console, done);
            }
        })?;
        if let Some(progress) = progress {
            progress.stop(console);
        }
        Ok(foreign)
    }

    /// Writes the index files under temporary names.
    fn write_indexes(
        &self,
        places: &Places<'a>,
        contents: &Contents,
        format: &IndexOptions,
    ) -> Result<(Temporary<'a>, Option<Temporary<'a>>)> {
        let write = |destination: &Destination<'a>, part, put: &dyn Fn(&mut HashFile) -> Result<()>| -> Result<Temporary<'a>> {
            let (temporary, file) = Temporary::beside(destination.clone(), part)?;
            let mut file = HashFile::write(file, &temporary.shown, self.options.hash);
            put(&mut file)?;
            if let (_, Some(file)) = file.finish(Trailer::Append)? {
                self.durability
                    .sync(Component::PackMetadata, &file)
                    .map_err(|error| Error::io("fsync error on", &temporary.shown, &error))?;
            }
            Ok(temporary)
        };
        let index = write(&places.index, Part::Index, &|file| contents.write_index(file, format))?;
        let Some(reverse) = &places.reverse else { return Ok((index, None)) };
        let reverse = write(reverse, Part::Reverse, &|file| contents.write_reverse(file))?;
        self.settings.placement.sharing.apply(&reverse.path).map_err(|_| {
            let name = reverse.shown.as_path();
            Error::Fatal(message([&"failed to make " as _, &name as _, &" readable" as _]))
        })?;
        Ok((index, Some(reverse)))
    }

    /// Compares the index files with what they should hold, and returns the index's path.
    fn verify_indexes(&self, places: &Places<'a>, contents: &Contents, format: &IndexOptions) -> Result<PathBuf> {
        let Destination::Path(index) = &places.index else {
            return Err(Error::fatal("--verify with no packfile name given"));
        };
        let mut file = HashFile::check(index, self.options.hash)?;
        contents.write_index(&mut file, format)?;
        file.finish(Trailer::Append)?;
        if let Some(Destination::Path(reverse)) = &places.reverse {
            match std::fs::metadata(reverse) {
                // A pack is complete without this file.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    let (name, reason) = (reverse.as_path(), errno_text(&error));
                    let text = message([&"could not stat: " as _, &name as _, &": " as _, &reason as _]);
                    return Err(Error::Fatal(text));
                }
                Ok(_) => {
                    let mut file = HashFile::check(reverse, self.options.hash)?;
                    contents.write_reverse(&mut file)?;
                    file.finish(Trailer::Append)?;
                }
            }
        }
        Ok(index.clone())
    }

    /// Runs the checks that need the whole pack. Upstream runs them after publishing it.
    fn finish_checks(&self, examiner: &mut Examiner<'_>, pack: &Path, index: PathBuf) -> Result<()> {
        let open = || PackIndex::open(&index, self.options.hash);
        if examiner.content.as_ref().is_some_and(Checker::has_queued) {
            let pack = Pack::new(pack.to_owned(), open()?, examiner.notices.clone());
            examiner.finish_content(|oid| match pack.index().find(oid) {
                Some(position) => match pack.read(position, &|_| Ok(None)) {
                    Ok(object) => Ok(Some(object)),
                    Err(ReadError::Corrupt(_)) => Ok(None),
                    Err(ReadError::Failed(error)) => Err(error),
                },
                None => Ok(None),
            })?;
        }
        Ok(())
    }
}

/// Returns the number of objects. Upstream `parse_pack_header`.
fn read_header(input: &mut Input<'_>) -> Result<u32> {
    let header: [u8; 12] = input.take()?;
    let field = |at: usize| u32::from_be_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]]);
    if !header.starts_with(&SIGNATURE) {
        return Err(Error::fatal("pack signature mismatch"));
    }
    if !matches!(field(4), 2 | 3) {
        return Err(Error::fatal(format!("pack version {} unsupported", field(4))));
    }
    Ok(field(8))
}

/// The options that reproduce an index that exists. Upstream `read_idx_option`.
fn existing_format(index: &Path, hash: HashKind, notices: &Notices) -> Result<IndexOptions> {
    let failed = |what: &str| {
        Error::Fatal(message([&what as _, &" '" as _, &index as _, &"'" as _]))
    };
    let pack = derive(index, Part::Index, Part::Pack).ok();
    if !pack.is_some_and(|pack| pack.is_file()) {
        return Err(failed("Cannot open existing pack file"));
    }
    let unusable = || failed("Cannot open existing pack idx file for");
    if !index.exists() {
        return Err(unusable());
    }
    let index = PackIndex::open(index, hash).map_err(|error| {
        notices.report(error);
        unusable()
    })?;
    Ok(IndexOptions {
        version: index.version(),
        anomalies: index.anomalous_offsets()?,
        ..IndexOptions::default()
    })
}

fn object_hasher(hash: HashKind, kind: ObjectKind, size: u64) -> Hasher {
    let mut hasher = hash.hasher();
    hasher.update(format!("{} {size}\0", kind.name()).as_bytes());
    hasher
}

fn finish_hash(hasher: Hasher) -> Result<Oid> {
    hasher.finish().map_err(|_| Error::fatal("SHA-1 appears to be part of a collision attack"))
}
