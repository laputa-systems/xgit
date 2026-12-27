//! Repack configuration and the `pack-objects` argument set it builds.
//!
//! Ported from upstream Git `builtin/repack.c` (`repack_config`).

use crate::config::Config;
use crate::{Error, Result};

use super::Options;

fn bit(value: bool) -> i32 {
    if value { 1 } else { 0 }
}

/// Settings from `repack.*` and `pack.writeBitmaps`, after the command line has been applied.
#[derive(Clone, Debug)]
pub struct Settings {
    pub write_bitmaps: i32,
    pub delta_base_offset: bool,
    pub delta_islands: bool,
    pub update_server_info: bool,
    pub pack_kept_objects: i32,
    pub midx_must_contain_cruft: bool,
    pub midx_split_factor: i64,
    pub midx_new_layer_threshold: i64,
    pub cruft_window: Option<Vec<u8>>,
    pub cruft_window_memory: Option<Vec<u8>>,
    pub cruft_depth: Option<Vec<u8>>,
    pub cruft_threads: Option<Vec<u8>>,
}

/// The options that `prepare_pack_objects` passes for one `pack-objects` invocation.
#[derive(Clone, Debug, Default)]
pub struct PackArgs {
    pub window: Option<Vec<u8>>,
    pub window_memory: Option<Vec<u8>>,
    pub depth: Option<Vec<u8>>,
    pub threads: Option<Vec<u8>>,
    pub max_pack_size: u64,
    pub no_reuse_delta: bool,
    pub no_reuse_object: bool,
    pub quiet: bool,
    pub local: bool,
    pub name_hash_version: i32,
    pub path_walk: bool,
    pub delta_base_offset: bool,
    pub pack_kept_objects: bool,
}

impl PackArgs {
    /// The arguments after `pack-objects`, ending with the output base name.
    pub fn prepare(&self, out: &[u8]) -> Vec<std::ffi::OsString> {
        use std::ffi::{OsStr, OsString};
        use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

        fn option(args: &mut Vec<OsString>, name: &[u8], value: &[u8]) {
            let mut text = Vec::with_capacity(name.len() + 1 + value.len());
            text.extend_from_slice(name);
            text.push(b'=');
            text.extend_from_slice(value);
            args.push(OsString::from_vec(text));
        }
        let mut args: Vec<OsString> = Vec::new();
        if let Some(value) = &self.window {
            option(&mut args, b"--window", value);
        }
        if let Some(value) = &self.window_memory {
            option(&mut args, b"--window-memory", value);
        }
        if let Some(value) = &self.depth {
            option(&mut args, b"--depth", value);
        }
        if let Some(value) = &self.threads {
            option(&mut args, b"--threads", value);
        }
        if self.max_pack_size != 0 {
            option(&mut args, b"--max-pack-size", self.max_pack_size.to_string().as_bytes());
        }
        if self.no_reuse_delta {
            args.push(OsString::from("--no-reuse-delta"));
        }
        if self.no_reuse_object {
            args.push(OsString::from("--no-reuse-object"));
        }
        if self.name_hash_version != 0 {
            option(&mut args, b"--name-hash-version", self.name_hash_version.to_string().as_bytes());
        }
        if self.path_walk {
            args.push(OsString::from("--path-walk"));
        }
        if self.local {
            args.push(OsString::from("--local"));
        }
        if self.quiet {
            args.push(OsString::from("--quiet"));
        }
        if self.delta_base_offset {
            args.push(OsString::from("--delta-base-offset"));
        }
        if !self.pack_kept_objects {
            args.push(OsString::from("--honor-pack-keep"));
        }
        args.push(OsString::from(OsStr::from_bytes(out)));
        args
    }
}

impl Settings {
    pub fn read(config: &Config, options: &Options) -> Result<Self> {
        let mut write_bitmaps = -1i32;
        let mut delta_base_offset = true;
        let mut delta_islands = false;
        let mut update_server_info = true;
        let mut pack_kept_objects = -1i32;
        let mut midx_must_contain_cruft = true;
        let mut midx_split_factor = 2i64;
        let mut midx_new_layer_threshold = 8i64;
        let mut cruft_window = None;
        let mut cruft_window_memory = None;
        let mut cruft_depth = None;
        let mut cruft_threads = None;
        for entry in config.entries() {
            match entry.key.as_slice() {
                b"repack.usedeltabaseoffset" => delta_base_offset = entry.flag()?,
                b"repack.packkeptobjects" => pack_kept_objects = bit(entry.flag()?),
                b"repack.writebitmaps" | b"pack.writebitmaps" => {
                    write_bitmaps = bit(entry.flag()?)
                }
                b"repack.usedeltaislands" => delta_islands = entry.flag()?,
                b"repack.updateserverinfo" => update_server_info = entry.flag()?,
                b"repack.cruftwindow" => cruft_window = Some(entry.string()?.to_vec()),
                b"repack.cruftwindowmemory" => cruft_window_memory = Some(entry.string()?.to_vec()),
                b"repack.cruftdepth" => cruft_depth = Some(entry.string()?.to_vec()),
                b"repack.cruftthreads" => cruft_threads = Some(entry.string()?.to_vec()),
                b"repack.midxmustcontaincruft" => midx_must_contain_cruft = entry.flag()?,
                b"repack.midxsplitfactor" => midx_split_factor = entry.integer()?,
                b"repack.midxnewlayerthreshold" => midx_new_layer_threshold = entry.integer()?,
                _ => {}
            }
        }
        if options.write_bitmaps_given {
            write_bitmaps = bit(options.write_bitmaps);
        }
        if let Some(value) = options.delta_islands {
            delta_islands = value;
        }
        if let Some(value) = options.update_server_info {
            update_server_info = value;
        }
        if let Some(value) = options.pack_kept_objects {
            pack_kept_objects = bit(value);
        }
        Ok(Self {
            write_bitmaps,
            delta_base_offset,
            delta_islands,
            update_server_info,
            pack_kept_objects,
            midx_must_contain_cruft,
            midx_split_factor,
            midx_new_layer_threshold,
            cruft_window,
            cruft_window_memory,
            cruft_depth,
            cruft_threads,
        })
    }

    pub fn main_pack_args(&self, options: &Options) -> PackArgs {
        PackArgs {
            window: options.window.clone(),
            window_memory: options.window_memory.clone(),
            depth: options.depth.clone(),
            threads: options.threads.clone(),
            max_pack_size: options.max_pack_size.unwrap_or(0),
            no_reuse_delta: options.no_reuse_delta,
            no_reuse_object: options.no_reuse_object,
            quiet: options.quiet,
            local: options.local,
            name_hash_version: options.name_hash_version.unwrap_or(0),
            path_walk: options.path_walk,
            delta_base_offset: self.delta_base_offset,
            pack_kept_objects: self.pack_kept_objects > 0,
        }
    }

    pub fn cruft_pack_args(
        &self,
        options: &Options,
        main: &PackArgs,
    ) -> PackArgs {
        PackArgs {
            window: self.cruft_window.clone().or_else(|| main.window.clone()),
            window_memory: self
                .cruft_window_memory
                .clone()
                .or_else(|| main.window_memory.clone()),
            depth: self.cruft_depth.clone().or_else(|| main.depth.clone()),
            threads: self.cruft_threads.clone().or_else(|| main.threads.clone()),
            max_pack_size: options.max_cruft_size.unwrap_or(main.max_pack_size),
            no_reuse_delta: false,
            no_reuse_object: false,
            quiet: main.quiet,
            local: main.local,
            name_hash_version: 0,
            path_walk: false,
            delta_base_offset: main.delta_base_offset,
            pack_kept_objects: false,
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.midx_split_factor < 2 {
            return Err(Error::fatal(format!(
                "invalid value for --midx-split-factor: {}",
                self.midx_split_factor
            )));
        }
        if self.midx_new_layer_threshold < 1 {
            return Err(Error::fatal(format!(
                "invalid value for --midx-new-layer-threshold: {}",
                self.midx_new_layer_threshold
            )));
        }
        Ok(())
    }
}
