//! Reachability bitmaps: writing `.bitmap` files and the MIDX pseudo-pack order they use.
//!
//! Ported from upstream Git `pack-bitmap.c`, `pack-bitmap-write.c` and `ewah/`.

mod ewah;
mod write;

use std::path::Path;

use crate::oid::Oid;

pub use write::{BitmapInput, bitmap_bytes, write_midx_bitmap};

pub fn midx_bitmap_exists(objects_dir: &Path, has_chain: bool, checksum: &Oid) -> bool {
    let path = crate::midx::midx_sidecar_path(objects_dir, checksum, has_chain, "bitmap");
    path.is_file()
}
