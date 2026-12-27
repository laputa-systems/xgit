//! Counting objects and packs, and the repack and prune steps of `git gc`.
//!
//! Ported from upstream Git `odb/source-files.c` (`odb_source_files_optimize`,
//! `odb_source_files_optimize_required`, `too_many_packs`, `too_many_loose_objects`,
//! `find_base_packs`, `add_repack_all_option`) and `builtin/gc.c`.

use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::config::Config;
use crate::odb::{GarbageKind, Odb, PackFile};
use crate::refs::Refs;
use crate::repository::Repository;
use crate::{Error, Result};

use super::spawn::{self, prefixed};
use super::{config_int, GcConfig, Run};

fn open_odb(repository: &Repository, environment: &crate::environment::Environment, directory: &Path) -> Result<Odb> {
    let refs = Refs::open(repository)?;
    Ok(Odb::open(repository, environment, directory, &refs)?.without_replacements())
}

fn pack_keep(pack: &PackFile) -> bool {
    pack.path.with_extension("keep").is_file()
}

fn pack_cruft(pack: &PackFile) -> bool {
    pack.path.with_extension("mtimes").is_file()
}

fn pack_name(pack: &PackFile) -> Option<Vec<u8>> {
    pack.path.file_name().map(|name| name.as_bytes().to_vec())
}

fn loose_object_count(objects: &Path, hash: crate::oid::HashKind) -> u64 {
    let shard = objects.join("17");
    let entries = match fs::read_dir(&shard) {
        Ok(entries) => entries,
        Err(_) => return 0,
    };
    let wanted = hash.hex_len() - 2;
    let mut count = 0u64;
    for entry in entries {
        let Ok(entry) = entry else { return 0 };
        let name = entry.file_name();
        let bytes = name.as_bytes();
        if bytes.len() == wanted && bytes.iter().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')) {
            count += 1;
        }
    }
    count * 256
}

fn too_many_loose_objects(objects: &Path, hash: crate::oid::HashKind, limit: i64) -> bool {
    if limit <= 0 {
        return false;
    }
    let limit = limit as u64;
    let rounded = limit.div_ceil(256) * 256;
    loose_object_count(objects, hash) > rounded
}

fn too_many_packs(packs: &[PackFile], limit: i64) -> bool {
    if limit <= 0 {
        return false;
    }
    let count = packs.iter().filter(|pack| !pack_keep(pack)).count() as i64;
    limit < count
}

fn find_base_packs(packs: &[PackFile], limit: u64) -> Vec<Vec<u8>> {
    let mut kept = Vec::new();
    let mut base: Option<&PackFile> = None;
    for pack in packs {
        if pack_cruft(pack) {
            continue;
        }
        if limit != 0 {
            if pack.pack_size >= limit
                && let Some(name) = pack_name(pack)
            {
                kept.push(name);
            }
        } else if base.is_none_or(|current| current.pack_size < pack.pack_size) {
            base = Some(pack);
        }
    }
    if let Some(base) = base
        && let Some(name) = pack_name(base)
    {
        kept.push(name);
    }
    kept
}

pub(super) fn optimize_required(run: &mut Run<'_>) -> Result<bool> {
    let auto = config_int(&run.repository.config, "gc.auto", 6700)?;
    let pack_limit = config_int(&run.repository.config, "gc.autopacklimit", 50)?;
    if auto <= 0 {
        return Ok(false);
    }
    let odb = open_odb(run.repository, run.environment, run.directory)?;
    let (packs, _) = odb.packs(false)?;
    if too_many_packs(&packs, pack_limit) {
        return Ok(true);
    }
    Ok(too_many_loose_objects(odb.directory().0, run.repository.format.hash, auto))
}

fn add_repack_all(
    arguments: &mut Vec<Vec<u8>>,
    config: &Config,
    cfg: &GcConfig,
    keep_packs: &[Vec<u8>],
) -> Result<()> {
    let prune = cfg.prune_expire.as_deref();
    let expire_to = cfg.repack_expire_to.as_deref();
    if prune == Some(b"now") && !(cfg.cruft_packs && expire_to.is_some()) {
        arguments.push(b"-a".to_vec());
    } else if cfg.cruft_packs {
        arguments.push(b"--cruft".to_vec());
        if let Some(prune) = prune {
            arguments.push(prefixed(b"--cruft-expiration=", prune));
        }
        if cfg.max_cruft_size != 0 {
            arguments.push(format!("--max-cruft-size={}", cfg.max_cruft_size).into_bytes());
        }
        if let Some(expire_to) = expire_to {
            arguments.push(prefixed(b"--expire-to=", expire_to));
        }
    } else {
        arguments.push(b"-A".to_vec());
        if let Some(prune) = prune {
            arguments.push(prefixed(b"--unpack-unreachable=", prune));
        }
    }
    for keep in keep_packs {
        arguments.push(prefixed(b"--keep-pack=", keep));
    }
    if let Some(filter) = config.string("gc.repackfilter")?
        && !filter.is_empty()
    {
        arguments.push(prefixed(b"--filter=", filter));
    }
    if let Some(filter_to) = config.string("gc.repackfilterto")?
        && !filter_to.is_empty()
    {
        arguments.push(prefixed(b"--filter-to=", filter_to));
    }
    Ok(())
}

fn failed_run(stderr: &mut dyn Write, name: &[u8]) -> Result<()> {
    let mut line = b"error: failed to run ".to_vec();
    line.extend_from_slice(name);
    line.push(b'\n');
    let _ = stderr.write_all(&line);
    Ok(())
}

pub(super) fn task_odb(run: &mut Run<'_>) -> Result<()> {
    let repository = run.repository;
    if repository.format.precious_objects {
        return Ok(());
    }
    let config = &repository.config;
    let auto = config_int(config, "gc.auto", 6700)?;
    let pack_limit = config_int(config, "gc.autopacklimit", 50)?;
    let big_pack_threshold = config
        .get("gc.bigpackthreshold")
        .map(|entry| entry.size())
        .transpose()?
        .unwrap_or(0);
    let options = run.options;
    let cfg = run.config.clone();
    let mut arguments: Vec<Vec<u8>> = vec![b"repack".to_vec(), b"-d".to_vec(), b"-l".to_vec()];
    if options.aggressive {
        arguments.push(b"-f".to_vec());
        if cfg.aggressive_depth > 0 {
            arguments.push(format!("--depth={}", cfg.aggressive_depth).into_bytes());
        }
        if cfg.aggressive_window > 0 {
            arguments.push(format!("--window={}", cfg.aggressive_window).into_bytes());
        }
    }
    if options.quiet {
        arguments.push(b"-q".to_vec());
    }
    let odb = open_odb(run.repository, run.environment, run.directory)?;
    let (packs, _) = odb.packs(false)?;
    if !options.auto {
        let mut keep_packs = Vec::new();
        if let Some(keep_largest) = options.keep_largest_pack {
            if keep_largest {
                keep_packs = find_base_packs(&packs, 0);
            }
        } else if big_pack_threshold != 0 {
            keep_packs = find_base_packs(&packs, big_pack_threshold);
        }
        add_repack_all(&mut arguments, config, &cfg, &keep_packs)?;
    } else if too_many_packs(&packs, pack_limit) {
        let mut keep_packs = Vec::new();
        if big_pack_threshold != 0 {
            keep_packs = find_base_packs(&packs, big_pack_threshold);
            if keep_packs.len() >= pack_limit as usize {
                keep_packs = find_base_packs(&packs, 0);
            }
        }
        add_repack_all(&mut arguments, config, &cfg, &keep_packs)?;
    } else {
        arguments.push(b"--no-write-bitmap-index".to_vec());
    }
    if spawn::git(run.environment, run.directory, &arguments)? != 0 {
        failed_run(&mut *run.stderr, b"repack")?;
        return Err(Error::Status(128));
    }
    if let Some(expire) = &cfg.prune_expire {
        let mut prune_arguments: Vec<Vec<u8>> =
            vec![b"prune".to_vec(), b"--expire".to_vec(), expire.clone()];
        if options.quiet {
            prune_arguments.push(b"--no-progress".to_vec());
        }
        if odb.has_promisor_remote() {
            prune_arguments.push(b"--exclude-promisor-objects".to_vec());
        }
        if spawn::git(run.environment, run.directory, &prune_arguments)? != 0 {
            failed_run(&mut *run.stderr, b"prune")?;
            return Err(Error::Status(128));
        }
    }
    if options.auto && too_many_loose_objects(odb.directory().0, repository.format.hash, auto) {
        let _ = run.stderr.write_all(
            b"warning: There are too many unreachable loose objects; run 'git prune' to remove them.\n",
        );
    }
    Ok(())
}

pub(super) fn clean_pack_garbage(run: &mut Run<'_>) -> Result<()> {
    let odb = open_odb(run.repository, run.environment, run.directory)?;
    let (_, garbage) = odb.packs(true)?;
    for entry in garbage {
        if entry.kind != GarbageKind::NoPack {
            continue;
        }
        match fs::remove_file(&entry.path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                let message = format!(
                    "warning: unable to unlink '{}': {error}\n",
                    entry.display.display()
                );
                let _ = run.stderr.write_all(message.as_bytes());
            }
        }
    }
    Ok(())
}
