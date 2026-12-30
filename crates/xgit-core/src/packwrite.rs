//! Choosing and writing the contents of a pack, as `git pack-objects` does.
//!
//! Ported from upstream `builtin/pack-objects.c`, `pack-write.c` and `pack-objects.c`.

mod delta_islands;
mod delta_search;
mod entry;
mod input;
mod packs;
mod modes;
mod path_walk;
mod reuse;
mod select;
mod sparse;
mod write;

use std::io::Write;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::config::{Config, parse_bool};
use crate::environment::Environment;
use crate::list_filter::FilterOptions;
use crate::object::ObjectKind;
use crate::odb::Odb;
use crate::oid::{HashKind, Oid};
use crate::packidx::{IndexOptions, Version};
use crate::progress::Progress as Meter;
use crate::refs::Refs;
use crate::repository::Repository;
use crate::{Error, Result};

use entry::EntrySet;
use packs::Packs;
use reuse::ReusePlan;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Missing {
    Error,
    AllowAny,
    AllowPromisor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StdinPacks {
    Standard,
    Follow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    None,
    Normal,
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackReuse {
    None,
    Single,
    Multi,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BitmapWrite {
    No,
    Yes,
    Quiet,
}

/// Every setting that decides what `pack-objects` does, from configuration and the command
/// line together.
#[derive(Clone, Debug)]
pub struct Options {
    pub base_name: Option<Vec<u8>>,
    pub stdout: bool,
    pub window: i64,
    pub depth: i64,
    pub window_memory: u64,
    pub pack_size_limit: u64,
    /// Whether `--max-pack-size` gave the limit, rather than configuration.
    pub pack_size_limit_given: bool,
    pub compression: i32,
    pub reuse_delta: bool,
    pub reuse_object: bool,
    pub allow_ofs_delta: bool,
    pub thin: bool,
    pub shallow: bool,
    pub include_tag: bool,
    pub non_empty: bool,
    pub local: bool,
    pub incremental: bool,
    pub honor_pack_keep: bool,
    pub keep_packs: Vec<Vec<u8>>,
    pub revs: bool,
    pub rev_list_unpacked: bool,
    pub rev_list_all: bool,
    pub rev_list_reflog: bool,
    pub rev_list_index: bool,
    pub stdin_packs: Option<StdinPacks>,
    pub cruft: bool,
    pub cruft_expiration: Option<i64>,
    pub keep_unreachable: bool,
    pub unpack_unreachable: bool,
    pub unpack_unreachable_expiration: i64,
    pub pack_loose_unreachable: bool,
    pub sparse: bool,
    pub path_walk: bool,
    pub name_hash_version: i32,
    pub filter: Option<FilterOptions>,
    pub missing: Missing,
    pub exclude_promisor_objects: bool,
    pub exclude_promisor_best_effort: bool,
    pub delta_islands: bool,
    pub uri_protocols: Vec<Vec<u8>>,
    pub index_version: u32,
    pub index_small_limit: u32,
    pub index_anomalies: Vec<u32>,
    pub write_reverse_index: bool,
    pub write_bitmap_index: BitmapWrite,
    pub keep_true_parents: bool,
    pub progress: Progress,
    pub all_progress_implied: bool,
    pub use_bitmap_index: Option<bool>,
    pub pack_reuse: PackReuse,
    pub threads: usize,
    /// Whether config set `pack.useSparse`, before `--sparse`/`--no-sparse`.
    pub sparse_from_config: bool,
    pub path_walk_from_config: bool,
}

fn config_integer(config: &Config, key: &str) -> Result<Option<i64>> {
    match config.get(key) {
        Some(entry) => Ok(Some(entry.integer()?)),
        None => Ok(None),
    }
}

fn parse_size(text: &[u8]) -> Option<u64> {
    let mut digits = 0usize;
    while digits < text.len() && text[digits].is_ascii_digit() {
        digits += 1;
    }
    if digits == 0 {
        return None;
    }
    let value: u64 = std::str::from_utf8(&text[..digits]).ok()?.parse().ok()?;
    let rest = &text[digits..];
    if rest.is_empty() {
        return Some(value);
    }
    let factor = match rest[0].to_ascii_lowercase() {
        b'k' => 1024u64,
        b'm' => 1024 * 1024,
        b'g' => 1024 * 1024 * 1024,
        _ => return None,
    };
    if rest.len() != 1 {
        return None;
    }
    value.checked_mul(factor)
}

impl Options {
    pub fn from_config(config: &Config, environment: &Environment) -> Result<Self> {
        let compression = crate::loose::pack_compression_level(config)?;
        let window = config_integer(config, "pack.window")?.unwrap_or(10);
        let depth = config_integer(config, "pack.depth")?.unwrap_or(50);
        let window_memory = config
            .string("pack.windowmemory")?
            .and_then(parse_size)
            .unwrap_or(0);
        let pack_size_limit = config
            .string("pack.packsizelimit")?
            .and_then(parse_size)
            .unwrap_or(0);
        let index_version = config_integer(config, "pack.indexversion")?.unwrap_or(2);
        if index_version > 2 {
            return Err(Error::fatal(format!("bad pack.indexVersion={index_version}")));
        }
        let write_reverse_index = config.flag("pack.writereverseindex")?.unwrap_or(true)
            && !environment.flag("GIT_TEST_NO_WRITE_REV_INDEX", false)?;
        let manyfiles = config.flag("feature.manyfiles")?.unwrap_or(false);
        let experimental = config.flag("feature.experimental")?.unwrap_or(false);
        let sparse_from_config = config.flag("pack.usesparse")?.unwrap_or(true);
        let path_walk_from_config =
            config.flag("pack.usepathwalk")?.unwrap_or(manyfiles || experimental)
                || environment.flag("GIT_TEST_PACK_PATH_WALK", false)?;
        let sparse = match environment.get("GIT_TEST_PACK_SPARSE") {
            Some(value) => parse_bool(value.as_bytes()).ok_or_else(|| {
                let mut text = b"bad boolean environment value '".to_vec();
                text.extend_from_slice(value.as_bytes());
                text.extend_from_slice(b"' for 'GIT_TEST_PACK_SPARSE'");
                Error::fatal(text)
            })?,
            None => sparse_from_config,
        };
        if let Some(entry) = config.get("pack.threads") {
            let threads = entry.integer()?;
            if threads < 0 {
                return Err(Error::fatal(format!("invalid number of threads specified ({threads})")));
            }
        }
        let mut use_bitmap_index = None;
        if let Some(entry) = config.get("pack.usebitmaps") {
            if !entry.flag()? {
                use_bitmap_index = Some(false);
            }
        }
        let mut pack_reuse = if config.flag("feature.experimental")?.unwrap_or(false) {
            PackReuse::Multi
        } else {
            PackReuse::Single
        };
        if let Some(entry) = config.get("pack.allowpackreuse") {
            let value = entry.string()?;
            if let Some(flag) = parse_bool(value) {
                pack_reuse = if flag { PackReuse::Single } else { PackReuse::None };
            } else if value.eq_ignore_ascii_case(b"single") {
                pack_reuse = PackReuse::Single;
            } else if value.eq_ignore_ascii_case(b"multi") {
                pack_reuse = PackReuse::Multi;
            } else {
                let mut text = b"invalid pack.allowPackReuse value: '".to_vec();
                text.extend_from_slice(value);
                text.push(b'\'');
                return Err(Error::fatal(text));
            }
        }
        Ok(Self {
            base_name: None,
            stdout: false,
            window,
            depth,
            window_memory,
            pack_size_limit,
            pack_size_limit_given: false,
            compression,
            reuse_delta: true,
            reuse_object: true,
            allow_ofs_delta: false,
            thin: false,
            shallow: false,
            include_tag: false,
            non_empty: false,
            local: false,
            incremental: false,
            honor_pack_keep: false,
            keep_packs: Vec::new(),
            revs: false,
            rev_list_unpacked: false,
            rev_list_all: false,
            rev_list_reflog: false,
            rev_list_index: false,
            stdin_packs: None,
            cruft: false,
            cruft_expiration: None,
            keep_unreachable: false,
            unpack_unreachable: false,
            unpack_unreachable_expiration: 0,
            pack_loose_unreachable: false,
            sparse,
            path_walk: false,
            name_hash_version: -1,
            filter: None,
            missing: Missing::Error,
            exclude_promisor_objects: false,
            exclude_promisor_best_effort: false,
            delta_islands: false,
            uri_protocols: Vec::new(),
            index_version: index_version as u32,
            index_small_limit: (1u32 << 31) - 1,
            index_anomalies: Vec::new(),
            write_reverse_index,
            write_bitmap_index: BitmapWrite::No,
            keep_true_parents: false,
            progress: Progress::None,
            all_progress_implied: false,
            use_bitmap_index,
            pack_reuse,
            threads: 1,
            sparse_from_config,
            path_walk_from_config,
        })
    }

    pub fn validate(&mut self, stderr: &mut dyn Write) -> Result<()> {
        if self.depth < 0 {
            self.depth = 0;
        }
        if self.depth >= 1 << 12 {
            let forced = (1 << 12) - 1;
            let _ = writeln!(stderr, "warning: delta chain depth {} is too deep, forcing {}", self.depth, forced);
            self.depth = forced;
        }
        if self.window < 0 {
            self.window = 0;
        }
        if self.compression == -1 {
            self.compression = -1;
        } else if !(0..=9).contains(&self.compression) {
            return Err(Error::fatal(format!("bad pack compression level {}", self.compression)));
        }
        if self.stdout && !self.pack_size_limit_given {
            self.pack_size_limit = 0;
        }
        if self.stdout && self.pack_size_limit != 0 {
            return Err(Error::fatal("--max-pack-size cannot be used to build a pack for transfer"));
        }
        if self.pack_size_limit != 0 && self.pack_size_limit < 1024 * 1024 {
            let _ = writeln!(stderr, "warning: minimum pack size limit is 1 MiB");
            self.pack_size_limit = 1024 * 1024;
        }
        if !self.stdout && self.thin {
            return Err(Error::fatal("--thin cannot be used to build an indexable pack"));
        }
        if !self.reuse_object {
            self.reuse_delta = false;
        }
        if self.keep_unreachable && self.unpack_unreachable {
            return Err(Error::fatal(
                "options '--keep-unreachable' and '--unpack-unreachable' cannot be used together",
            ));
        }
        if !self.rev_list_all || !self.rev_list_reflog || !self.rev_list_index {
            self.unpack_unreachable_expiration = 0;
        }
        if self.thin {
            self.revs = true;
        }
        if self.rev_list_all || self.rev_list_reflog || self.rev_list_index {
            self.revs = true;
        }
        if self.rev_list_unpacked && self.stdin_packs.is_none() {
            self.revs = true;
        }
        if self.exclude_promisor_objects && self.stdin_packs.is_none() {
            self.revs = true;
        }
        if self.exclude_promisor_best_effort {
            self.revs = true;
        }
        if self.keep_unreachable || self.unpack_unreachable || self.pack_loose_unreachable {
            self.revs = true;
        }
        if self.stdin_packs.is_some() && self.filter.is_some() {
            return Err(Error::fatal("options '--stdin-packs' and '--filter' cannot be used together"));
        }
        if self.stdin_packs.is_some() && self.revs {
            return Err(Error::fatal("cannot use internal rev list with --stdin-packs"));
        }
        if self.cruft {
            if self.revs {
                return Err(Error::fatal("cannot use internal rev list with --cruft"));
            }
            if self.stdin_packs.is_some() {
                return Err(Error::fatal("options '--stdin-packs' and '--cruft' cannot be used together"));
            }
        }
        if !self.revs
            || (!self.stdout && self.write_bitmap_index != BitmapWrite::No)
            || self.shallow
        {
            self.use_bitmap_index = Some(false);
        } else if self.use_bitmap_index.is_none() && !self.stdout {
            self.use_bitmap_index = Some(false);
        }
        if self.stdout || !self.rev_list_all {
            self.write_bitmap_index = BitmapWrite::No;
        }
        if self.name_hash_version < 0 {
            self.name_hash_version = 1;
        }
        if !(1..=2).contains(&self.name_hash_version) {
            return Err(Error::fatal(format!(
                "invalid --name-hash-version option: {}",
                self.name_hash_version
            )));
        }
        if self.write_bitmap_index != BitmapWrite::No && self.name_hash_version != 1 {
            let _ = writeln!(
                stderr,
                "warning: currently, --write-bitmap-index requires --name-hash-version=1"
            );
            self.name_hash_version = 1;
        }
        if !self.path_walk
            && self.path_walk_from_config
            && self.use_bitmap_index != Some(true)
            && self.revs
        {
            self.path_walk = true;
        }
        if self.path_walk && !self.revs {
            self.path_walk = false;
        }
        if self.path_walk && !crate::list_filter::path_walk_compatible(&self.filter) {
            let _ = writeln!(stderr, "warning: cannot use --filter with --path-walk");
            self.path_walk = false;
        }
        if !self.revs && !self.path_walk {
            self.path_walk = false;
        }
        if self.progress == Progress::Normal && self.all_progress_implied {
            self.progress = Progress::All;
        }
        Ok(())
    }
}

pub type Output<'a> = &'a mut dyn FnMut(&[u8]) -> Result<()>;

/// Upstream `configured_exclusions`: the `uploadpack.blobpackfileuri` entries whose URI
/// matches one of the protocols the client accepts, keyed by the object they move out of
/// the pack, with the line that names the pack and URI.
fn configured_exclusions(
    config: &Config,
    hash: HashKind,
    uri_protocols: &[Vec<u8>],
) -> Result<std::collections::HashMap<Oid, Vec<u8>>> {
    let hex_len = hash.hex_len();
    let mut seen: std::collections::HashSet<Oid> = std::collections::HashSet::new();
    let mut active = std::collections::HashMap::new();
    for entry in config.entries() {
        if entry.key.as_slice() != b"uploadpack.blobpackfileuri" {
            continue;
        }
        let Some(value) = entry.value.as_deref() else {
            return Err(Error::failed(b"missing value for 'uploadpack.blobpackfileuri'".to_vec()));
        };
        let malformed = || {
            let mut text = b"value of uploadpack.blobpackfileuri must be of the form '<object-hash> <pack-hash> <uri>' (got '".to_vec();
            text.extend_from_slice(value);
            text.extend_from_slice(b"')");
            Error::fatal(text)
        };
        let object = Oid::from_hex(hash, value.get(..hex_len).unwrap_or_default());
        let packed = Oid::from_hex(hash, value.get(hex_len + 1..2 * hex_len + 1).unwrap_or_default());
        let (Some(oid), Some(_pack)) = (object, packed) else { return Err(malformed()) };
        if value.get(hex_len) != Some(&b' ') || value.get(2 * hex_len + 1) != Some(&b' ') {
            return Err(malformed());
        }
        if !seen.insert(oid) {
            let mut text = b"object already configured in another uploadpack.blobpackfileuri (got '".to_vec();
            text.extend_from_slice(value);
            text.extend_from_slice(b"')");
            return Err(Error::fatal(text));
        }
        let uri = &value[2 * hex_len + 2..];
        if uri_protocols.iter().any(|protocol| {
            uri.strip_prefix(protocol.as_slice()).is_some_and(|rest| rest.first() == Some(&b':'))
        }) {
            let mut line = value[hex_len + 1..2 * hex_len + 1].to_vec();
            line.push(b' ');
            line.extend_from_slice(uri);
            active.insert(oid, line);
        }
    }
    Ok(active)
}

/// Writes a pack from the object list, revisions or pack names on standard input, as
/// `git pack-objects` does, and returns the command status.
///
/// # Errors
///
/// Fails when an option is unsupported or conflicts with another, or a pack cannot be
/// written.
pub fn run(
    options: &Options,
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    out: Output<'_>,
    stderr: &mut dyn Write,
) -> Result<u8> {
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    run_with_input(options, repository, environment, directory, &mut input, out, stderr)
}

/// As [`run`], reading the object list, revisions or pack names from `input` rather than
/// standard input. Used where the caller is itself the one a child `pack-objects` would
/// otherwise have served.
///
/// # Errors
///
/// Fails as [`run`] does, when an option is unsupported or a pack cannot be written.
pub(crate) fn run_with_input(
    options: &Options,
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    input: &mut dyn std::io::BufRead,
    out: Output<'_>,
    stderr: &mut dyn Write,
) -> Result<u8> {
    let refs = Refs::open(repository)?;
    let mut odb = Odb::open(repository, environment, directory, &refs)?.without_replacements();
    if options.exclude_promisor_objects || options.missing != Missing::Error {
        odb = odb.without_lazy_fetch();
    }
    let packs = Packs::load(&odb)?;
    let mut exclusions = Exclusions::default();
    if !options.uri_protocols.is_empty() {
        exclusions.by_oid = configured_exclusions(&repository.config, repository.format.hash, &options.uri_protocols)?;
    }
    let mut packer = PackWrite {
        options,
        repository,
        odb: &odb,
        environment,
        directory,
        refs: &refs,
        hash: repository.format.hash,
        packs,
        entries: EntrySet::default(),
        seen: 0,
        islands: None,
        regions: Vec::new(),
        attributes: None,
        pbase_trees: Vec::new(),
        pbase_paths: std::collections::HashSet::new(),
        stdin_packs_found: 0,
        stdin_packs_hints: 0,
        recent_hook_oids: None,
        recent_oids: std::collections::HashSet::new(),
        warnings: Vec::new(),
        bitmap_commits: Vec::new(),
        bitmap_roots: None,
        write_bitmap_index: options.write_bitmap_index,
        reuse: None,
        input,
        exclusions,
    };
    let mut enumerating = (options.progress != Progress::None && !options.cruft)
        .then(|| Meter::start(environment, "Enumerating objects", None));
    packer.select()?;
    packer.plan_reuse()?;
    let reuse_count = packer.reuse.as_ref().map_or(0usize, |plan| plan.objects as usize);
    if let Some(progress) = enumerating.as_mut() {
        let total = packer.seen + reuse_count as u64;
        if total > 0 {
            progress.update(stderr, total);
        }
    }
    if let Some(progress) = enumerating {
        progress.stop(stderr);
    }
    let empty = options.non_empty && packer.entries.nr_result == 0;
    let mut excluded = packer.exclusions.excluded.clone();
    excluded.sort_unstable();
    excluded.dedup();
    for oid in excluded {
        if let Some(line) = packer.exclusions.by_oid.get(&oid) {
            let mut bytes = line.clone();
            bytes.push(b'\n');
            out(&bytes)?;
        }
    }
    let outcome = write::write_pack(&mut packer, out, &mut *stderr)?;
    if options.progress != Progress::None && !empty {
        let _ = writeln!(
            stderr,
            "Total {} (delta {}), reused 0 (delta 0), pack-reused {} (from {})",
            outcome.written, outcome.deltas, outcome.pack_reused, outcome.packs_reused
        );
    }
    for line in &packer.warnings {
        let _ = stderr.write_all(line);
        let _ = stderr.write_all(b"\n");
    }
    let events = [
        ("written", outcome.written),
        ("written/delta", outcome.deltas),
        ("reused", 0usize),
        ("reused/delta", 0usize),
        ("pack-reused", outcome.pack_reused as usize),
        ("packs-reused", outcome.packs_reused as usize),
        ("write_pack_file/wrote", outcome.written),
        ("write_pack_file/wrote_bytes", outcome.bytes),
    ];
    for (key, value) in events {
        crate::trace2::data_integer(
            "pack-objects",
            Some(crate::trace2::RepositoryId::of(repository)),
            key,
            value as i64,
        );
    }
    let _ = packer.odb.notices().write_to(stderr);
    Ok(0)
}

pub(super) struct PackWrite<'a> {
    pub options: &'a Options,
    pub repository: &'a Repository,
    pub odb: &'a Odb,
    pub environment: &'a Environment,
    pub directory: &'a Path,
    pub refs: &'a Refs,
    pub hash: HashKind,
    pub packs: Packs,
    pub entries: EntrySet,
    /// Upstream `nr_seen`: every `add_object_entry` call, including preferred bases.
    pub seen: u64,
    pub islands: Option<delta_islands::Islands>,
    pub regions: Vec<(usize, usize)>,
    pub attributes: Option<crate::attributes::Attributes>,
    pub pbase_trees: Vec<Oid>,
    pub pbase_paths: std::collections::HashSet<u32>,
    pub stdin_packs_found: i64,
    pub stdin_packs_hints: i64,
    pub recent_hook_oids: Option<std::collections::HashSet<Oid>>,
    pub recent_oids: std::collections::HashSet<Oid>,
    pub warnings: Vec<Vec<u8>>,
    pub bitmap_commits: Vec<Oid>,
    /// The bitmap roots the revision input named, when the bitmap walk can use them.
    pub bitmap_roots: Option<crate::bitmap::BitmapRootWalk>,
    pub write_bitmap_index: BitmapWrite,
    pub(super) reuse: Option<ReusePlan>,
    pub input: &'a mut dyn std::io::BufRead,
    /// `uploadpack.blobpackfileuri` exclusions this run applies, and the objects they took out.
    pub exclusions: Exclusions,
}

/// Objects a `packfile-uris` response moves out of the pack, and the lines describing them.
#[derive(Default, Debug)]
pub(crate) struct Exclusions {
    pub by_oid: std::collections::HashMap<Oid, Vec<u8>>,
    pub excluded: Vec<Oid>,
}

impl PackWrite<'_> {
    pub(super) fn warn(&mut self, text: impl Into<Vec<u8>>) {
        let mut line = b"warning: ".to_vec();
        line.extend_from_slice(&text.into());
        self.warnings.push(line);
    }

    pub(super) fn skip_bitmap(&mut self, warning: &str) {
        if self.write_bitmap_index != BitmapWrite::No {
            if self.write_bitmap_index != BitmapWrite::Quiet {
                self.warn(warning);
            }
            self.write_bitmap_index = BitmapWrite::No;
        }
    }
}

pub(super) fn index_options(options: &Options) -> IndexOptions {
    IndexOptions {
        version: match options.index_version {
            1 => Version::One,
            _ => Version::Two,
        },
        small_limit: options.index_small_limit,
        anomalies: options.index_anomalies.clone(),
        duplicates: crate::packidx::Duplicates::Allow,
    }
}

pub(super) fn object_kind_rank(kind: ObjectKind) -> u8 {
    match kind {
        ObjectKind::Commit => 1,
        ObjectKind::Tree => 2,
        ObjectKind::Blob => 3,
        ObjectKind::Tag => 4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> Options {
        Options::from_config(
            &Config::default(),
            &Environment::new(Vec::<(std::ffi::OsString, std::ffi::OsString)>::new()),
        )
        .unwrap()
    }

    fn validated(modify: impl FnOnce(&mut Options)) -> (Options, Vec<u8>) {
        let mut options = options();
        options.revs = true;
        modify(&mut options);
        let mut stderr = Vec::new();
        options.validate(&mut stderr).unwrap();
        (options, stderr)
    }

    #[test]
    fn bitmap_writing_is_cleared_unless_rev_list_all_writes_a_pack_file() {
        for requested in [BitmapWrite::Yes, BitmapWrite::Quiet] {
            let (options, stderr) = validated(|options| options.write_bitmap_index = requested);
            assert_eq!(options.write_bitmap_index, BitmapWrite::No);
            assert!(stderr.is_empty());

            let (options, stderr) = validated(|options| {
                options.stdout = true;
                options.rev_list_all = true;
                options.write_bitmap_index = requested;
            });
            assert_eq!(options.write_bitmap_index, BitmapWrite::No);
            assert!(stderr.is_empty());

            let (options, stderr) = validated(|options| {
                options.rev_list_all = true;
                options.write_bitmap_index = requested;
            });
            assert_eq!(options.write_bitmap_index, requested);
            assert!(stderr.is_empty());
        }
    }

    #[test]
    fn active_bitmap_writing_forces_name_hash_version_one_with_a_warning() {
        let (options, stderr) = validated(|options| {
            options.rev_list_all = true;
            options.name_hash_version = 2;
            options.write_bitmap_index = BitmapWrite::Quiet;
        });
        assert_eq!(options.name_hash_version, 1);
        assert_eq!(
            stderr,
            b"warning: currently, --write-bitmap-index requires --name-hash-version=1\n"
        );

        let (options, stderr) = validated(|options| {
            options.name_hash_version = 2;
            options.write_bitmap_index = BitmapWrite::Quiet;
        });
        assert_eq!(options.name_hash_version, 2);
        assert!(stderr.is_empty());
    }

    #[test]
    fn config_pack_size_limit_is_ignored_when_writing_to_stdout() {
        let (ignored, stderr) = validated(|options| {
            options.stdout = true;
            options.pack_size_limit = 1;
        });
        assert_eq!(ignored.pack_size_limit, 0);
        assert!(stderr.is_empty());

        let mut explicit = options();
        explicit.revs = true;
        explicit.stdout = true;
        explicit.pack_size_limit = 1;
        explicit.pack_size_limit_given = true;
        let mut stderr = Vec::new();
        let error = explicit.validate(&mut stderr).unwrap_err();
        assert_eq!(
            error,
            Error::fatal("--max-pack-size cannot be used to build a pack for transfer")
        );
        assert!(stderr.is_empty());
    }

    #[test]
    fn config_pack_size_limit_below_one_mebibyte_is_raised_to_it() {
        let (options, stderr) = validated(|options| options.pack_size_limit = 1);
        assert_eq!(options.pack_size_limit, 1024 * 1024);
        assert_eq!(stderr, b"warning: minimum pack size limit is 1 MiB\n");
    }

    #[test]
    fn configured_path_walk_turns_off_for_an_incompatible_filter() {
        let (options, stderr) = validated(|options| {
            options.path_walk_from_config = true;
            options.filter = Some(crate::list_filter::FilterOptions::TreeDepth(1));
        });
        assert!(!options.path_walk);
        assert_eq!(stderr, b"warning: cannot use --filter with --path-walk\n");

        let (options, stderr) = validated(|options| options.path_walk_from_config = true);
        assert!(options.path_walk);
        assert!(stderr.is_empty());
    }
}
