//! `git repack`: pack unpacked objects and reorganize existing packs.
//!
//! Ported from upstream Git `builtin/repack.c` (option table only; behavior lives in
//! `xgit-core::repack`).

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

use xgit_core::repack::{self, Options, WriteMidx};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{self, Opt, Rules, Syntax};

const USAGE: &str = "\
git repack [-a] [-A] [-d] [-f] [-F] [-l] [-n] [-q] [-b] [-m]
           [--window=<n>] [--depth=<n>] [--threads=<n>] [--keep-pack=<pack-name>]
           [--write-midx[=<mode>]] [--name-hash-version=<n>] [--path-walk]
           [--filter=<filter-spec>] [--drop-filtered [--dry-run]]";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    All,
    AllUnpack,
    Cruft,
    CruftExpiration,
    CombineCruftBelowSize,
    MaxCruftSize,
    Delete,
    NoReuseDelta,
    NoReuseObject,
    NameHashVersion,
    PathWalk,
    NoUpdateServerInfo,
    Quiet,
    Local,
    WriteBitmapIndex,
    DeltaIslands,
    UnpackUnreachable,
    KeepUnreachable,
    Window,
    WindowMemory,
    Depth,
    Threads,
    MaxPackSize,
    Filter,
    PackKeptObjects,
    KeepPack,
    Geometric,
    WriteMidx,
    WriteMidxShort,
    ExpireTo,
    FilterTo,
    DropFiltered,
    DryRun,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[USAGE],
    options: &[
        Opt::new(Id::All, "a", "", "pack everything in a single pack"),
        Opt::new(Id::AllUnpack, "A", "", "same as -a, and turn unreachable objects loose"),
        Opt::new(Id::Cruft, "", "cruft", "same as -a, pack unreachable cruft objects separately"),
        Opt::new(Id::CruftExpiration, "", "cruft-expiration", "with --cruft, expire objects older than this").takes("approxidate"),
        Opt::new(Id::CombineCruftBelowSize, "", "combine-cruft-below-size", "with --cruft, only repack cruft packs smaller than this").takes("n"),
        Opt::new(Id::MaxCruftSize, "", "max-cruft-size", "with --cruft, limit the size of new cruft packs").takes("n"),
        Opt::new(Id::Delete, "d", "", "remove redundant packs, and run git-prune-packed"),
        Opt::new(Id::NoReuseDelta, "f", "", "pass --no-reuse-delta to git-pack-objects"),
        Opt::new(Id::NoReuseObject, "F", "", "pass --no-reuse-object to git-pack-objects"),
        Opt::new(Id::NameHashVersion, "", "name-hash-version", "specify the name hash version to use for grouping similar objects by path").takes("n"),
        Opt::new(Id::PathWalk, "", "path-walk", "pass --path-walk to git-pack-objects"),
        Opt::new(Id::NoUpdateServerInfo, "n", "", "do not run git-update-server-info"),
        Opt::new(Id::Quiet, "q", "quiet", "be quiet"),
        Opt::new(Id::Local, "l", "local", "pass --local to git-pack-objects"),
        Opt::new(Id::WriteBitmapIndex, "b", "write-bitmap-index", "write bitmap index"),
        Opt::new(Id::DeltaIslands, "i", "delta-islands", "pass --delta-islands to git-pack-objects"),
        Opt::new(Id::UnpackUnreachable, "", "unpack-unreachable", "with -A, do not loosen objects older than this").takes("approxidate"),
        Opt::new(Id::KeepUnreachable, "k", "keep-unreachable", "with -a, repack unreachable objects"),
        Opt::new(Id::Window, "", "window", "size of the window used for delta compression").takes("n"),
        Opt::new(Id::WindowMemory, "", "window-memory", "same as the above, but limit memory size instead of entries count").takes("bytes"),
        Opt::new(Id::Depth, "", "depth", "limits the maximum delta depth").takes("n"),
        Opt::new(Id::Threads, "", "threads", "limits the maximum number of threads").takes("n"),
        Opt::new(Id::MaxPackSize, "", "max-pack-size", "maximum size of each packfile").takes("n"),
        Opt::new(Id::Filter, "", "filter", "object filtering").takes("args").no_negation(),
        Opt::new(Id::PackKeptObjects, "", "pack-kept-objects", "repack objects in packs marked with .keep"),
        Opt::new(Id::KeepPack, "", "keep-pack", "do not repack this pack").takes("name"),
        Opt::new(Id::Geometric, "g", "geometric", "find a geometric progression with factor <N>").takes("n"),
        Opt::new(Id::WriteMidx, "", "write-midx", "write a multi-pack index of the resulting packs").may_take("mode"),
        Opt::new(Id::WriteMidxShort, "m", "", "write a multi-pack index of the resulting packs").hidden(),
        Opt::new(Id::ExpireTo, "", "expire-to", "pack prefix to store a pack containing pruned objects").takes("dir"),
        Opt::new(Id::FilterTo, "", "filter-to", "pack prefix to store a pack containing filtered out objects").takes("dir"),
        Opt::new(Id::DropFiltered, "", "drop-filtered", "delete filtered out objects (requires --filter)"),
        Opt::new(Id::DryRun, "", "dry-run", "only show which objects would be dropped"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn parse_unsigned(name: &str, value: &std::ffi::OsStr) -> Result<u64> {
    let text = value.as_bytes();
    let parsed = xgit_core::config::parse_integer(text)
        .filter(|number| *number >= 0)
        .ok_or_else(|| {
            Error::fatal(format!(
                "invalid value for '{name}': {}",
                String::from_utf8_lossy(text)
            ))
        })?;
    Ok(parsed as u64)
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut options = Options::default();
    for event in &parsed.events {
        let on = !event.negated;
        let value = event.value.as_ref();
        match event.id {
            Id::All => options.all = on,
            Id::AllUnpack => options.loosen_unreachable = on,
            Id::Cruft => options.pack_cruft = on,
            Id::CruftExpiration => {
                options.cruft_expiration = if on {
                    value.map(|value| value.as_bytes().to_vec())
                } else {
                    None
                };
            }
            Id::CombineCruftBelowSize => {
                options.combine_cruft_below_size = if on {
                    parse_unsigned("combine-cruft-below-size", value.ok_or_else(|| Error::fatal("--combine-cruft-below-size requires a value"))?)?
                } else {
                    0
                };
            }
            Id::MaxCruftSize => {
                options.max_cruft_size = if on {
                    Some(parse_unsigned("max-cruft-size", value.ok_or_else(|| Error::fatal("--max-cruft-size requires a value"))?)?)
                } else {
                    None
                };
            }
            Id::Delete => options.delete_redundant = on,
            Id::NoReuseDelta => options.no_reuse_delta = on,
            Id::NoReuseObject => options.no_reuse_object = on,
            Id::NameHashVersion => {
                options.name_hash_version = if on {
                    Some(options::small_integer(
                        "option `name-hash-version'",
                        event.value.as_deref(),
                    )?)
                } else {
                    None
                };
            }
            Id::PathWalk => options.path_walk = on,
            Id::NoUpdateServerInfo => {
                if on {
                    options.update_server_info = Some(false);
                }
            }
            Id::Quiet => options.quiet = on,
            Id::Local => options.local = on,
            Id::WriteBitmapIndex => {
                options.write_bitmaps = on;
                options.write_bitmaps_given = true;
            }
            Id::DeltaIslands => options.delta_islands = Some(on),
            Id::UnpackUnreachable => {
                options.unpack_unreachable = if on {
                    value.map(|value| value.as_bytes().to_vec())
                } else {
                    None
                };
            }
            Id::KeepUnreachable => options.keep_unreachable = on,
            Id::Window => options.window = if on { value.map(|v| v.as_bytes().to_vec()) } else { None },
            Id::WindowMemory => {
                options.window_memory = if on { value.map(|v| v.as_bytes().to_vec()) } else { None }
            }
            Id::Depth => options.depth = if on { value.map(|v| v.as_bytes().to_vec()) } else { None },
            Id::Threads => options.threads = if on { value.map(|v| v.as_bytes().to_vec()) } else { None },
            Id::MaxPackSize => {
                options.max_pack_size = if on {
                    Some(parse_unsigned("max-pack-size", value.ok_or_else(|| Error::fatal("--max-pack-size requires a value"))?)?)
                } else {
                    None
                };
            }
            Id::Filter => {
                if let Some(value) = value {
                    options.filters.push(value.as_bytes().to_vec());
                }
            }
            Id::PackKeptObjects => options.pack_kept_objects = Some(on),
            Id::KeepPack => {
                if on && let Some(value) = value {
                    options.keep_packs.push(value.as_bytes().to_vec());
                }
            }
            Id::Geometric => {
                options.geometric = if on {
                    options::small_integer("option `geometric'", event.value.as_deref())?
                } else {
                    0
                };
            }
            Id::WriteMidx => {
                if !on {
                    options.write_midx = WriteMidx::None;
                } else {
                    options.write_midx = match value.map(|value| value.as_bytes()) {
                        None | Some(b"") => WriteMidx::Default,
                        Some(b"incremental") => WriteMidx::Incremental,
                        Some(other) => {
                            return Err(Error::failed(format!(
                                "unknown value for write-midx: {}",
                                String::from_utf8_lossy(other)
                            )));
                        }
                    };
                }
            }
            Id::WriteMidxShort => {
                if on {
                    options.write_midx = WriteMidx::Default;
                }
            }
            Id::ExpireTo => {
                options.expire_to = if on {
                    value.map(|value| std::path::PathBuf::from(OsString::from_vec(value.as_bytes().to_vec())))
                } else {
                    None
                };
            }
            Id::FilterTo => {
                options.filter_to = if on {
                    value.map(|value| std::path::PathBuf::from(OsString::from_vec(value.as_bytes().to_vec())))
                } else {
                    None
                };
            }
            Id::DropFiltered => options.drop_filtered = on,
            Id::DryRun => options.dry_run = on,
        }
    }
    let repository = context.repository()?;
    let environment = context.environment.clone();
    let directory = context.directory()?.to_owned();
    let mut stderr = io::stderr().lock();
    let mut out = |bytes: &[u8]| context.write(bytes);
    repack::run(
        &repository,
        &environment,
        &directory,
        &options,
        &mut out,
        &mut stderr,
    )
}
