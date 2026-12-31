//! Installing the packs a repack wrote, removing redundant packs and loose duplicates.
//!
//! Ported from upstream Git `repack.c` (`generated_pack_*`, `repack_remove_redundant_pack`),
//! `packfile.c` (`unlink_pack_path`, `clear_midx_file`) and `prune-packed.c`.

use std::fs;
use std::io;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use crate::environment::Environment;
use crate::midx::MultiPackIndex;
use crate::odb::Odb;
use crate::progress::Progress;
use crate::refs::Refs;
use crate::repository::Repository;
use crate::{Error, Result};

pub const EXTS: [(&str, bool); 6] = [
    (".pack", false),
    (".rev", true),
    (".mtimes", true),
    (".bitmap", true),
    (".promisor", true),
    (".idx", false),
];

#[derive(Clone, Debug, Default)]
pub struct GeneratedPack {
    pub present: [bool; 6],
}

impl GeneratedPack {
    pub fn has_ext(&self, ext: &str) -> bool {
        EXTS.iter()
            .position(|(name, _)| *name == ext)
            .is_some_and(|index| self.present[index])
    }
}

pub fn temp_path(packtmp: &Path, hash: &[u8], ext: &str) -> PathBuf {
    let mut name = packtmp.as_os_str().as_bytes().to_vec();
    name.push(b'-');
    name.extend_from_slice(hash);
    name.extend_from_slice(ext.as_bytes());
    PathBuf::from(std::ffi::OsString::from_vec(name))
}

pub fn populate(packtmp: &Path, hash: &[u8]) -> GeneratedPack {
    let mut pack = GeneratedPack::default();
    for (index, (ext, _)) in EXTS.iter().enumerate() {
        pack.present[index] = temp_path(packtmp, hash, ext).is_file();
    }
    pack
}

pub fn install(packtmp: &Path, packdir: &Path, hash: &[u8], pack: &GeneratedPack) -> Result<()> {
    for (index, (ext, optional)) in EXTS.iter().enumerate() {
        let mut final_name = b"pack-".to_vec();
        final_name.extend_from_slice(hash);
        final_name.extend_from_slice(ext.as_bytes());
        let final_path = packdir.join(std::ffi::OsStr::from_bytes(&final_name));
        if pack.present[index] {
            let from = temp_path(packtmp, hash, ext);
            if let Ok(metadata) = fs::metadata(&from) {
                let mode = metadata.permissions().mode() & !0o222;
                let _ = fs::set_permissions(&from, fs::Permissions::from_mode(mode));
            }
            fs::rename(&from, &final_path)
                .map_err(|error| Error::io("renaming pack to", &final_path, &error))?;
        } else if !*optional {
            return Err(Error::fatal(format!(
                "pack-objects did not write a '{}' file for pack {}-{}",
                ext,
                String::from_utf8_lossy(packtmp.as_os_str().as_bytes()),
                String::from_utf8_lossy(hash)
            )));
        } else {
            match fs::remove_file(&final_path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(Error::io("could not unlink", &final_path, &error)),
            }
        }
    }
    Ok(())
}

pub fn cleanup_temps(packdir: &Path, packtmp_name: &[u8]) {
    let mut prefix = packtmp_name.to_vec();
    prefix.push(b'-');
    let Ok(entries) = fs::read_dir(packdir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.as_bytes().starts_with(&prefix) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn clear_matching(directory: &Path, ext: &str) -> Result<()> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(Error::io("unable to open directory", directory, &error)),
    };
    let suffix = format!(".{ext}");
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let bytes = name.as_bytes();
        if !bytes.starts_with(b"multi-pack-index-") || !bytes.ends_with(suffix.as_bytes()) {
            continue;
        }
        let path = entry.path();
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(Error::io("failed to remove", &path, &error)),
        }
    }
    Ok(())
}

pub fn clear_root_midx_files(packdir: &Path) -> Result<()> {
    let root = packdir.join("multi-pack-index");
    match fs::remove_file(&root) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(Error::io("failed to clear multi-pack-index at", &root, &error)),
    }
    clear_matching(packdir, "bitmap")?;
    clear_matching(packdir, "rev")?;
    Ok(())
}

pub fn clear_incremental_midx_files(packdir: &Path) -> Result<()> {
    let chain_dir = packdir.join("multi-pack-index.d");
    let chain = chain_dir.join("multi-pack-index-chain");
    match fs::remove_file(&chain) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(Error::io("failed to clear multi-pack-index chain at", &chain, &error))
        }
    }
    clear_matching(&chain_dir, "bitmap")?;
    clear_matching(&chain_dir, "rev")?;
    clear_matching(&chain_dir, "midx")?;
    Ok(())
}

fn unlink_pack_path(packdir: &Path, stem: &[u8]) {
    for ext in ["idx", "pack", "rev", "keep", "bitmap", "promisor", "mtimes"] {
        let mut name = stem.to_vec();
        name.push(b'.');
        name.extend_from_slice(ext.as_bytes());
        let _ = fs::remove_file(packdir.join(std::ffi::OsStr::from_bytes(&name)));
    }
}

pub fn remove_redundant_pack(
    packdir: &Path,
    _objects_dir: &Path,
    stem: &[u8],
    wrote_incremental_midx: bool,
    midx_after: Option<&MultiPackIndex>,
    _stderr: &mut dyn io::Write,
) -> Result<()> {
    let mut pack_name = stem.to_vec();
    pack_name.extend_from_slice(b".pack");
    if let Some(midx) = midx_after
        && midx.contains_pack(&pack_name)
    {
        clear_root_midx_files(packdir)?;
        if !wrote_incremental_midx {
            clear_incremental_midx_files(packdir)?;
        }
    }
    unlink_pack_path(packdir, stem);
    Ok(())
}

pub fn prune_packed(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    verbose: bool,
    stderr: &mut dyn io::Write,
) -> Result<()> {
    let refs = Refs::open(repository)?;
    let odb = Odb::open(repository, environment, directory, &refs)?;
    let mut progress = verbose
        .then(|| Progress::start_delayed(environment, "Removing duplicate objects", Some(256)))
        .transpose()?;
    let mut failure: Option<Error> = None;
    odb.loose_files(&mut |file| {
        if failure.is_some() {
            return;
        }
        let Some(oid) = &file.oid else { return };
        match odb.packed(oid) {
            Ok(true) => {
                if let Err(error) = fs::remove_file(&file.path)
                    && error.kind() != io::ErrorKind::NotFound
                {
                    let mut text = b"warning: unable to unlink '".to_vec();
                    text.extend_from_slice(file.display.as_os_str().as_bytes());
                    text.extend_from_slice(b"': ");
                    text.extend_from_slice(format!("{error}").as_bytes());
                    text.push(b'\n');
                    let _ = stderr.write_all(&text);
                }
            }
            Ok(false) => {}
            Err(problem) => failure = Some(problem.into()),
        }
    });
    if failure.is_none() {
        for shard in 0..=u8::MAX {
            let directory = odb.directory().0.join(format!("{shard:02x}"));
            if fs::read_dir(&directory).is_ok() {
                if let Some(bar) = progress.as_mut() {
                    bar.update(stderr, u64::from(shard) + 1);
                }
                let _ = fs::remove_dir(&directory);
            }
        }
    }
    if let Some(mut bar) = progress {
        bar.update(stderr, 256);
        bar.stop(stderr);
    }
    if let Some(problem) = failure {
        return Err(problem);
    }
    Ok(())
}

