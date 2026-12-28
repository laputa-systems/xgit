//! `git pack-objects`: create a packed archive of objects. Ported from upstream
//! `builtin/pack-objects.c`.

use std::ffi::OsString;
use std::io::{self, IsTerminal as _};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::config;
use xgit_core::date;
use xgit_core::number::{Radix, strtoul};
use xgit_core::packwrite::{self, BitmapWrite, Missing, Options, Progress, StdinPacks};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{self, Event, Opt, Rules, Syntax};

const USAGE: &str = "\
git pack-objects [-q | --progress | --all-progress] [--all-progress-implied]
                 [--no-reuse-delta] [--delta-base-offset] [--non-empty]
                 [--local] [--incremental] [--window=<n>] [--depth=<n>]
                 [--revs [--unpacked | --all]] [--keep-pack=<pack-name>]
                 [--cruft] [--cruft-expiration=<time>]
                 [--stdout [--filter=<filter-spec>] | <base-name>]
                 [--shallow] [--keep-true-parents] [--[no-]sparse]
                 [--name-hash-version=<n>] [--path-walk] < <object-list>";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Quiet,
    Progress,
    AllProgress,
    AllProgressImplied,
    IndexVersion,
    MaxPackSize,
    Local,
    Incremental,
    Window,
    WindowMemory,
    Depth,
    ReuseDelta,
    ReuseObject,
    DeltaBaseOffset,
    Threads,
    NonEmpty,
    Revs,
    Unpacked,
    All,
    Reflog,
    IndexedObjects,
    StdinPacks,
    Stdout,
    IncludeTag,
    KeepUnreachable,
    PackLooseUnreachable,
    UnpackUnreachable,
    Cruft,
    CruftExpiration,
    Sparse,
    Thin,
    PathWalk,
    Shallow,
    HonorPackKeep,
    KeepPack,
    Compression,
    KeepTrueParents,
    UseBitmapIndex,
    WriteBitmapIndex,
    WriteBitmapIndexQuiet,
    Filter,
    Missing,
    ExcludePromisorObjects,
    ExcludePromisorObjectsBestEffort,
    DeltaIslands,
    UriProtocol,
    NameHashVersion,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[USAGE],
    options: &[
        Opt::new(Id::Quiet, "q", "quiet", "do not show progress meter"),
        Opt::new(Id::Progress, "", "progress", "show progress meter"),
        Opt::new(Id::AllProgress, "", "all-progress", "show progress meter during object writing phase"),
        Opt::new(Id::AllProgressImplied, "", "all-progress-implied", "similar to --all-progress when progress meter is shown"),
        Opt::new(Id::IndexVersion, "", "index-version", "write the pack index file in the specified idx format version").takes("<version>[,<offset>]").no_negation(),
        Opt::new(Id::MaxPackSize, "", "max-pack-size", "maximum size of each output pack file").takes("n"),
        Opt::new(Id::Local, "", "local", "ignore borrowed objects from alternate object store"),
        Opt::new(Id::Incremental, "", "incremental", "ignore packed objects"),
        Opt::new(Id::Window, "", "window", "limit pack window by objects").takes("n"),
        Opt::new(Id::WindowMemory, "", "window-memory", "limit pack window by memory in addition to object limit").takes("n"),
        Opt::new(Id::Depth, "", "depth", "maximum length of delta chain allowed in the resulting pack").takes("n"),
        Opt::new(Id::ReuseDelta, "", "reuse-delta", "reuse existing deltas"),
        Opt::new(Id::ReuseObject, "", "reuse-object", "reuse existing objects"),
        Opt::new(Id::DeltaBaseOffset, "", "delta-base-offset", "use OFS_DELTA objects"),
        Opt::new(Id::Threads, "", "threads", "use threads when searching for best delta matches").takes("n"),
        Opt::new(Id::NonEmpty, "", "non-empty", "do not create an empty pack output"),
        Opt::new(Id::Revs, "", "revs", "read revision arguments from standard input"),
        Opt::new(Id::Unpacked, "", "unpacked", "limit the objects to those that are not yet packed").no_negation(),
        Opt::new(Id::All, "", "all", "include objects reachable from any reference").no_negation(),
        Opt::new(Id::Reflog, "", "reflog", "include objects referred by reflog entries").no_negation(),
        Opt::new(Id::IndexedObjects, "", "indexed-objects", "include objects referred to by the index").no_negation(),
        Opt::new(Id::StdinPacks, "", "stdin-packs", "read packs from stdin").may_take("mode"),
        Opt::new(Id::Stdout, "", "stdout", "output pack to stdout"),
        Opt::new(Id::IncludeTag, "", "include-tag", "include tag objects that refer to objects to be packed"),
        Opt::new(Id::KeepUnreachable, "", "keep-unreachable", "keep unreachable objects"),
        Opt::new(Id::PackLooseUnreachable, "", "pack-loose-unreachable", "pack loose unreachable objects"),
        Opt::new(Id::UnpackUnreachable, "", "unpack-unreachable", "unpack unreachable objects newer than <time>").may_take("time"),
        Opt::new(Id::Cruft, "", "cruft", "create a cruft pack"),
        Opt::new(Id::CruftExpiration, "", "cruft-expiration", "expire cruft objects older than <time>").may_take("time"),
        Opt::new(Id::Sparse, "", "sparse", "use the sparse reachability algorithm"),
        Opt::new(Id::Thin, "", "thin", "create thin packs"),
        Opt::new(Id::PathWalk, "", "path-walk", "use the path-walk API to walk objects when possible"),
        Opt::new(Id::Shallow, "", "shallow", "create packs suitable for shallow fetches"),
        Opt::new(Id::HonorPackKeep, "", "honor-pack-keep", "ignore packs that have companion .keep file"),
        Opt::new(Id::KeepPack, "", "keep-pack", "ignore this pack").takes("name"),
        Opt::new(Id::Compression, "", "compression", "pack compression level").takes("n"),
        Opt::new(Id::KeepTrueParents, "", "keep-true-parents", "do not hide commits by grafts"),
        Opt::new(Id::UseBitmapIndex, "", "use-bitmap-index", "use a bitmap index if available to speed up counting objects"),
        Opt::new(Id::WriteBitmapIndex, "", "write-bitmap-index", "write a bitmap index together with the pack index"),
        Opt::new(Id::WriteBitmapIndexQuiet, "", "write-bitmap-index-quiet", "write a bitmap index if possible").hidden(),
        Opt::new(Id::Filter, "", "filter", "object filtering").takes("args").no_negation(),
        Opt::new(Id::Missing, "", "missing", "handling for missing objects").takes("action").no_negation(),
        Opt::new(Id::ExcludePromisorObjects, "", "exclude-promisor-objects", "do not pack objects in promisor packfiles"),
        Opt::new(Id::ExcludePromisorObjectsBestEffort, "", "exclude-promisor-objects-best-effort", "implies --missing=allow-any"),
        Opt::new(Id::DeltaIslands, "", "delta-islands", "respect islands during delta compression"),
        Opt::new(Id::UriProtocol, "", "uri-protocol", "protocol").takes("protocol"),
        Opt::new(Id::NameHashVersion, "", "name-hash-version", "use the specified name-hash function to group similar objects").takes("n"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let repository = context.repository()?;
    let config = &repository.config;
    let mut options = Options::from_config(config, &context.environment)?;
    options.progress = if io::stderr().is_terminal() { Progress::Normal } else { Progress::None };
    let now = date::now(&context.environment);
    for event in &parsed.events {
        apply_event(&mut options, event, now)?;
    }
    let mut leftovers = parsed.arguments.into_iter();
    if let Some(base) = leftovers.next() {
        options.base_name = Some(base.as_bytes().to_vec());
    }
    if leftovers.next().is_some() || options.stdout != options.base_name.is_none() {
        return Err(SYNTAX.misuse(None));
    }
    let mut stderr = io::stderr().lock();
    options.validate(&mut stderr)?;
    let environment = context.environment.clone();
    let directory = context.directory()?.to_path_buf();
    let mut out = |bytes: &[u8]| context.write(bytes);
    packwrite::run(&options, &repository, &environment, &directory, &mut out, &mut stderr)
}

fn apply_event(options: &mut Options, event: &Event<Id>, now: i64) -> Result<()> {
    let on = !event.negated;
    let text = event.value.as_ref().map(|value| value.as_bytes().to_vec());
    match event.id {
        Id::Quiet => {
            if on {
                options.progress = Progress::None;
            } else if options.progress == Progress::None {
                options.progress = Progress::Normal;
            }
        }
        Id::Progress => options.progress = if on { Progress::Normal } else { Progress::None },
        Id::AllProgress => options.progress = if on { Progress::All } else { Progress::None },
        Id::AllProgressImplied => options.all_progress_implied = on,
        Id::IndexVersion => {
            let value = text.ok_or_else(|| Error::fatal("--index-version requires a value"))?;
            let (version, mut rest) = strtoul(&value, Radix::Decimal);
            if version > 2 {
                return Err(Error::fatal(format!(
                    "unsupported index version {}",
                    String::from_utf8_lossy(&value)
                )));
            }
            options.index_version = version as u32;
            if let Some(limit_text) = rest.strip_prefix(b",")
                && !limit_text.is_empty()
            {
                let (limit, tail) = strtoul(limit_text, Radix::Detect);
                options.index_small_limit = limit as u32;
                rest = tail;
            }
            if !rest.is_empty() || options.index_small_limit & 0x8000_0000 != 0 {
                return Err(Error::fatal(format!(
                    "bad index version '{}'",
                    String::from_utf8_lossy(&value)
                )));
            }
        }
        Id::MaxPackSize => {
            options.pack_size_limit = unsigned("max-pack-size", text.as_deref())?;
            options.pack_size_limit_given = true;
        }
        Id::Local => options.local = on,
        Id::Incremental => options.incremental = on,
        Id::Window => {
            options.window = options::integer(
                "option `window'",
                event.value.as_deref().unwrap_or_default(),
            )?;
        }
        Id::WindowMemory => options.window_memory = unsigned("window-memory", text.as_deref())?,
        Id::Depth => {
            options.depth = options::integer(
                "option `depth'",
                event.value.as_deref().unwrap_or_default(),
            )?;
        }
        Id::ReuseDelta => options.reuse_delta = on,
        Id::ReuseObject => options.reuse_object = on,
        Id::DeltaBaseOffset => options.allow_ofs_delta = on,
        Id::Threads => {
            let value = options::integer("option `threads'", event.value.as_deref().unwrap_or_default())?;
            if value < 0 {
                return Err(Error::fatal(format!("invalid number of threads specified ({value})")));
            }
            options.threads = if value == 0 { 1 } else { value as usize };
        }
        Id::NonEmpty => options.non_empty = on,
        Id::Revs => options.revs = on,
        Id::Unpacked => options.rev_list_unpacked = true,
        Id::All => options.rev_list_all = true,
        Id::Reflog => options.rev_list_reflog = true,
        Id::IndexedObjects => options.rev_list_index = true,
        Id::StdinPacks => {
            if event.negated {
                options.stdin_packs = None;
            } else {
                match text.as_deref() {
                    None | Some(b"") => options.stdin_packs = Some(StdinPacks::Standard),
                    Some(b"follow") => options.stdin_packs = Some(StdinPacks::Follow),
                    Some(other) => {
                        return Err(Error::fatal(format!(
                            "invalid value for 'stdin-packs': '{}'",
                            String::from_utf8_lossy(other)
                        )));
                    }
                }
            }
        }
        Id::Stdout => options.stdout = on,
        Id::IncludeTag => options.include_tag = on,
        Id::KeepUnreachable => options.keep_unreachable = on,
        Id::PackLooseUnreachable => options.pack_loose_unreachable = on,
        Id::UnpackUnreachable => {
            if event.negated {
                options.unpack_unreachable = false;
                options.unpack_unreachable_expiration = 0;
            } else {
                options.unpack_unreachable = true;
                if let Some(value) = text.as_deref().filter(|value| !value.is_empty()) {
                    options.unpack_unreachable_expiration = date::approxidate(value, now);
                }
            }
        }
        Id::Cruft => options.cruft = on,
        Id::CruftExpiration => {
            if event.negated {
                options.cruft = false;
                options.cruft_expiration = None;
            } else {
                options.cruft = true;
                if let Some(value) = text.as_deref().filter(|value| !value.is_empty()) {
                    options.cruft_expiration = Some(date::approxidate(value, now));
                }
            }
        }
        Id::Sparse => options.sparse = on,
        Id::Thin => options.thin = on,
        Id::PathWalk => {
            options.path_walk = on;
            options.path_walk_from_config = on;
        }
        Id::Shallow => options.shallow = on,
        Id::HonorPackKeep => options.honor_pack_keep = on,
        Id::KeepPack => {
            if let Some(value) = text {
                options.keep_packs.push(value);
            }
        }
        Id::Compression => {
            let value = options::small_integer("option `compression'", event.value.as_deref())?;
            options.compression = value;
        }
        Id::KeepTrueParents => options.keep_true_parents = on,
        Id::UseBitmapIndex => options.use_bitmap_index = Some(on),
        Id::WriteBitmapIndex => {
            options.write_bitmap_index = if on { BitmapWrite::Yes } else { BitmapWrite::No };
        }
        Id::WriteBitmapIndexQuiet => {
            options.write_bitmap_index = if on { BitmapWrite::Quiet } else { BitmapWrite::No };
        }
        Id::Filter => {
            let value = text.ok_or_else(|| Error::fatal("--filter requires a value"))?;
            let mut filter = options.filter.take();
            xgit_core::list_filter::parse_filter(&mut filter, &value)?;
            options.filter = filter;
        }
        Id::Missing => {
            let value = text.unwrap_or_default();
            options.missing = match value.as_slice() {
                b"error" => Missing::Error,
                b"allow-any" => Missing::AllowAny,
                b"allow-promisor" => Missing::AllowPromisor,
                _ => {
                    return Err(Error::fatal(format!(
                        "invalid value for '--missing': '{}'",
                        String::from_utf8_lossy(&value)
                    )));
                }
            };
        }
        Id::ExcludePromisorObjects => options.exclude_promisor_objects = on,
        Id::ExcludePromisorObjectsBestEffort => options.exclude_promisor_best_effort = on,
        Id::DeltaIslands => options.delta_islands = on,
        Id::UriProtocol => {
            if let Some(value) = text {
                options.uri_protocols.push(value);
            }
        }
        Id::NameHashVersion => {
            let value = options::small_integer("option `name-hash-version'", event.value.as_deref())?;
            options.name_hash_version = value;
        }
    }
    Ok(())
}

fn unsigned(name: &str, text: Option<&[u8]>) -> Result<u64> {
    let Some(text) = text else {
        return Err(Error::fatal(format!("--{name} requires a value")));
    };
    let value = config::parse_integer(text)
        .filter(|value| *value >= 0)
        .ok_or_else(|| Error::fatal(format!("invalid value for '--{name}': {}", String::from_utf8_lossy(text))))?;
    Ok(value as u64)
}
