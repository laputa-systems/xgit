//! Reachability bitmaps: writing `.bitmap` files and the MIDX pseudo-pack order they use.
//!
//! Ported from upstream Git `pack-bitmap.c`, `pack-bitmap-write.c` and `ewah/`.

mod ewah;
mod pseudo;
mod read;
mod write;

pub(crate) use ewah::Words;

use std::path::Path;

use crate::config::Config;
use crate::environment::Environment;
use crate::oid::Oid;
use crate::Result;

pub use read::{
    BitmapEntry, BitmapIndex, BitmapRootWalk, BitmapSource, BitmapWalkCounters, BitmapWalkSummary,
    PseudoCommitEntry, PseudoCommitTarget, PseudoMerge, bitmap_walk_counters,
    open_bitmap, test_bitmap_walk, walk_bitmap_roots,
};
pub(crate) use read::BitmappedPack;
pub use write::{BitmapInput, bitmap_bytes, write_midx_bitmap};

pub fn midx_bitmap_exists(objects_dir: &Path, has_chain: bool, checksum: &Oid) -> bool {
    let path = crate::midx::midx_sidecar_path(objects_dir, checksum, has_chain, "bitmap");
    path.is_file()
}

/// Whether the bitmap walk uses the boundary-based traversal, as upstream `prepare_bitmap_walk`.
///
/// # Errors
///
/// Returns an error when the test environment variable is not a boolean or configuration cannot
/// be read.
pub fn boundary_traversal(environment: &Environment, config: &Config) -> Result<bool> {
    if environment.get("GIT_TEST_PACK_USE_BITMAP_BOUNDARY_TRAVERSAL").is_some() {
        return environment.flag("GIT_TEST_PACK_USE_BITMAP_BOUNDARY_TRAVERSAL", true);
    }
    let experimental = config.flag("feature.experimental")?.unwrap_or(false);
    Ok(config.flag("pack.usebitmapboundarytraversal")?.unwrap_or(experimental))
}

