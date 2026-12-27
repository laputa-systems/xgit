//! `git repack`: pack unpacked objects and reorganize existing packs.
//!
//! Ported from upstream Git `builtin/repack.c`, `repack.c`, `repack-geometry.c`,
//! `repack-midx.c`, `repack-cruft.c`, `repack-promisor.c` and `repack-filtered.c`.

mod config;
mod existing;
mod geometry;
mod install;
mod midx_write;
mod midx_incremental;
mod run;
mod spawn;
mod writers;

use std::path::PathBuf;

use crate::environment::Environment;
use crate::repository::Repository;
use crate::Result;

pub use config::{PackArgs, Settings};

/// What `--write-midx` asks for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WriteMidx {
    #[default]
    None,
    Default,
    Incremental,
}

/// The parsed command line before configuration and defaults are applied.
#[derive(Clone, Debug, Default)]
pub struct Options {
    pub all: bool,
    pub loosen_unreachable: bool,
    pub pack_cruft: bool,
    pub cruft_expiration: Option<Vec<u8>>,
    pub combine_cruft_below_size: u64,
    pub max_cruft_size: Option<u64>,
    pub delete_redundant: bool,
    pub no_reuse_delta: bool,
    pub no_reuse_object: bool,
    pub name_hash_version: Option<i32>,
    pub path_walk: bool,
    pub update_server_info: Option<bool>,
    pub quiet: bool,
    pub local: bool,
    pub write_bitmaps: bool,
    pub write_bitmaps_given: bool,
    pub delta_islands: Option<bool>,
    pub unpack_unreachable: Option<Vec<u8>>,
    pub keep_unreachable: bool,
    pub window: Option<Vec<u8>>,
    pub window_memory: Option<Vec<u8>>,
    pub depth: Option<Vec<u8>>,
    pub threads: Option<Vec<u8>>,
    pub max_pack_size: Option<u64>,
    pub filters: Vec<Vec<u8>>,
    pub pack_kept_objects: Option<bool>,
    pub keep_packs: Vec<Vec<u8>>,
    pub geometric: i32,
    pub write_midx: WriteMidx,
    pub expire_to: Option<PathBuf>,
    pub filter_to: Option<PathBuf>,
    pub drop_filtered: bool,
    pub dry_run: bool,
}

/// Standard output of a command.
pub type Output<'a> = &'a mut dyn FnMut(&[u8]) -> Result<()>;

pub fn run(
    repository: &Repository,
    environment: &Environment,
    directory: &std::path::Path,
    options: &Options,
    out: Output<'_>,
    stderr: &mut dyn std::io::Write,
) -> Result<u8> {
    run::run(repository, environment, directory, options, out, stderr)
}
