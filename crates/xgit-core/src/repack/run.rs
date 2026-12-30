//! The `git repack` command flow.
//!
//! Ported from upstream Git `builtin/repack.c`.

use std::collections::{BTreeMap, HashSet};
use std::io::{IsTerminal as _, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::environment::Environment;
use crate::list_filter::parse_filter;
use crate::midx::{self, Context as MidxContext, WriteOptions};
use crate::odb::{Notices, Odb};
use crate::refs::Refs;
use crate::repository::Repository;
use crate::server_info::ServerInfo;
use crate::{Error, Result};

use super::config::{PackArgs, Settings};
use super::existing::ExistingPacks;
use super::geometry::{self, Geometry};
use super::install::{self, GeneratedPack};
use super::midx_write::{self, MidxRequest};
use super::spawn;
use super::writers;
use super::{Options, Output, WriteMidx};

const ALL_INTO_ONE: u8 = 1;
const LOOSEN_UNREACHABLE: u8 = 2;
const PACK_CRUFT: u8 = 4;

fn incompatible(first: &str, second: &str) -> Error {
    Error::fatal(format!("options '{first}' and '{second}' cannot be used together"))
}

pub fn run(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    options: &Options,
    out: Output<'_>,
    stderr: &mut dyn Write,
) -> Result<u8> {
    let settings = Settings::read(&repository.config, options)?;
    settings.validate()?;
    let mut flags = 0u8;
    if options.all {
        flags |= ALL_INTO_ONE;
    }
    if options.loosen_unreachable {
        flags |= LOOSEN_UNREACHABLE | ALL_INTO_ONE;
    }
    if options.pack_cruft {
        flags |= PACK_CRUFT;
    }
    let mut normalized_environment = environment.clone();
    if let Some(value) = environment.get("GIT_OBJECT_DIRECTORY") {
        let path = Path::new(value);
        let absolute = if path.is_absolute() { path.to_path_buf() } else { directory.join(path) };
        if let Ok(real) = std::fs::canonicalize(&absolute) {
            normalized_environment.set("GIT_OBJECT_DIRECTORY", real.as_os_str());
        }
    }
    let environment = &normalized_environment;
    let refs = Refs::open(repository)?;
    let notices = refs.notices().clone();
    let odb = Odb::open(repository, environment, directory, &refs)?.without_replacements();
    let hash = repository.format.hash;
    let hex_len = hash.hex_len();
    let objects_dir = odb.directory().0.to_path_buf();
    let packdir = objects_dir.join("pack");

    let mut write_bitmaps = settings.write_bitmaps;
    let write_midx = options.write_midx;
    let mut drop_limit: Option<u64> = None;
    if options.drop_filtered && options.filter_to.is_some() {
        return Err(incompatible("--drop-filtered", "--filter-to"));
    }
    if options.dry_run && !options.drop_filtered {
        return Err(Error::fatal("--dry-run only takes effect with --drop-filtered"));
    }
    if options.drop_filtered {
        if options.filters.is_empty() {
            return Err(Error::fatal("--drop-filtered requires --filter"));
        }
        if flags & ALL_INTO_ONE == 0 {
            return Err(Error::fatal("--drop-filtered requires -a"));
        }
        let mut parsed_filter = None;
        for spec in &options.filters {
            parse_filter(&mut parsed_filter, spec)?;
        }
        let Some(crate::list_filter::FilterOptions::BlobLimit(limit)) = parsed_filter else {
            return Err(Error::fatal(
                "--drop-filtered only supports --filter=blob:limit=<n> for now",
            ));
        };
        if options.write_bitmaps_given && write_bitmaps > 0 {
            return Err(incompatible("--drop-filtered", "--write-bitmap-index"));
        }
        if !odb.has_promisor_remote() {
            return Err(Error::fatal("--drop-filtered requires a promisor remote"));
        }
        if !repository.is_bare() && operation_in_progress(repository) {
            return Err(Error::fatal(
                "--drop-filtered cannot be used while another operation (merge, rebase, am, cherry-pick, revert, or bisect) is in progress",
            ));
        }
        drop_limit = Some(limit);
        write_bitmaps = 0;
    }
    if options.delete_redundant && repository.format.precious_objects {
        return Err(Error::fatal("cannot delete packs in a precious-objects repo"));
    }
    let has_unreachable_unpack =
        options.unpack_unreachable.is_some() || flags & LOOSEN_UNREACHABLE != 0;
    if has_unreachable_unpack && options.keep_unreachable {
        return Err(incompatible("-A", "-k/--keep-unreachable"));
    }
    if has_unreachable_unpack && flags & PACK_CRUFT != 0 {
        return Err(incompatible("-A", "--cruft"));
    }
    if options.keep_unreachable && flags & PACK_CRUFT != 0 {
        return Err(incompatible("-k/--keep-unreachable", "--cruft"));
    }
    if flags & PACK_CRUFT != 0 {
        flags |= ALL_INTO_ONE;
    }
    let mut delete_redundant = options.delete_redundant || options.drop_filtered;
    if write_bitmaps < 0
        && write_midx == WriteMidx::None
        && (flags & ALL_INTO_ONE == 0 || !repository.is_bare())
    {
        write_bitmaps = 0;
    }
    let mut pack_kept_objects = settings.pack_kept_objects;
    if pack_kept_objects < 0 {
        pack_kept_objects = if write_bitmaps > 0 && write_midx == WriteMidx::None { 1 } else { 0 };
    }
    if write_bitmaps != 0
        && flags & ALL_INTO_ONE == 0
        && write_midx == WriteMidx::None
    {
        return Err(Error::fatal(
            "Incremental repacks are incompatible with bitmap indexes.  Use\n\
             --no-write-bitmap-index or disable the pack.writeBitmaps configuration.",
        ));
    }
    if write_bitmaps != 0 && options.local && !odb.alternates().is_empty() {
        let _ = stderr.write_all(
            b"warning: disabling bitmap writing, as some objects are not being packed\n",
        );
        write_bitmaps = 0;
    }
    if options.filter_to.is_some() && options.filters.is_empty() {
        return Err(Error::fatal(
            "option '--filter-to' can only be used along with '--filter'",
        ));
    }
    let mut main_args_value = settings.main_pack_args(options);
    main_args_value.pack_kept_objects = pack_kept_objects > 0;
    let main_args = &main_args_value;
    let show_progress = !main_args.quiet && std::io::stderr().is_terminal();
    let mut keep_pack_list = options.keep_packs.clone();
    keep_pack_list.sort();
    let packtmp_name = format!(".tmp-{}-pack", std::process::id()).into_bytes();
    let packtmp = packdir.join(std::ffi::OsStr::from_bytes(&packtmp_name));

    let midx_loaded = midx::load_multi_pack_index(&objects_dir, hash, &notices)?;
    let had_midx = midx_loaded.is_some();
    let mut existing = ExistingPacks::collect(&odb, hash, midx_loaded.as_ref(), &keep_pack_list)?;
    let mut midx_must_contain_cruft = settings.midx_must_contain_cruft;
    let mut geometry: Option<Geometry> = None;
    if options.geometric != 0 {
        if flags != 0 {
            return Err(incompatible("--geometric", "-A/-a"));
        }
        let threshold = (write_midx == WriteMidx::Incremental)
            .then_some(settings.midx_new_layer_threshold);
        let mut geom = geometry::init(
            &existing,
            main_args.local,
            main_args.pack_kept_objects,
            midx_loaded.as_ref(),
            threshold,
        );
        geom.split_factor = i64::from(options.geometric);
        geom.split(&existing)?;
        geometry = Some(geom);
    }
    let refs_snapshot = if write_midx != WriteMidx::None && write_bitmaps > 0 {
        Some(midx_write::create_refs_snapshot(
            repository, environment, directory, &packdir, &odb,
        )?)
    } else {
        None
    };
    let mut names: BTreeMap<Vec<u8>, GeneratedPack> = BTreeMap::new();
    let result = run_inner(
        repository,
        environment,
        directory,
        options,
        &settings,
        main_args,
        &odb,
        &notices,
        hash,
        hex_len,
        &objects_dir,
        &packdir,
        &packtmp,
        &packtmp_name,
        &mut existing,
        &mut geometry,
        had_midx,
        &mut midx_must_contain_cruft,
        &keep_pack_list,
        drop_limit,
        flags,
        write_bitmaps,
        write_midx,
        &mut delete_redundant,
        show_progress,
        refs_snapshot.as_deref(),
        &mut names,
        out,
        stderr,
    );
    let outcome = match result {
        Ok(value) => Ok(value),
        Err(error) => {
            install::cleanup_temps(&packdir, &packtmp_name);
            Err(error)
        }
    };
    if let Some(path) = &refs_snapshot {
        let _ = std::fs::remove_file(path);
    }
    let _ = notices.write_to(stderr);
    outcome
}

fn operation_in_progress(repository: &Repository) -> bool {
    let dir = &repository.git_dir;
    ["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD", "BISECT_LOG"]
        .iter()
        .any(|name| dir.join(name).exists())
        || dir.join("rebase-merge").exists()
        || dir.join("rebase-apply").exists()
}

#[allow(clippy::too_many_arguments)]
fn run_inner(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    options: &Options,
    settings: &Settings,
    main_args: &PackArgs,
    odb: &Odb,
    notices: &Notices,
    hash: crate::oid::HashKind,
    hex_len: usize,
    objects_dir: &Path,
    packdir: &Path,
    packtmp: &Path,
    packtmp_name: &[u8],
    existing: &mut ExistingPacks,
    geometry: &mut Option<Geometry>,
    had_midx: bool,
    midx_must_contain_cruft: &mut bool,
    keep_pack_list: &[Vec<u8>],
    drop_limit: Option<u64>,
    flags: u8,
    write_bitmaps: i32,
    write_midx: WriteMidx,
    delete_redundant: &mut bool,
    show_progress: bool,
    refs_snapshot: Option<&Path>,
    names: &mut BTreeMap<Vec<u8>, GeneratedPack>,
    out: Output<'_>,
    stderr: &mut dyn Write,
) -> Result<u8> {
    let split_factor = geometry.as_ref().map_or(0, |geometry| geometry.split_factor);
    let mut drop_oids: Option<HashSet<crate::oid::Oid>> = None;
    if options.drop_filtered {
        let limit = drop_limit.ok_or_else(|| Error::fatal("--drop-filtered requires --filter"))?;
        let mut oids: Vec<crate::oid::Oid> = Vec::new();
        let mut seen: HashSet<crate::oid::Oid> = HashSet::new();
        for pack in &existing.packs {
            if !pack.promisor {
                continue;
            }
            for oid in pack.objects() {
                if !seen.insert(oid) {
                    continue;
                }
                match odb.info(&oid) {
                    Ok(Some(info))
                        if info.kind == crate::object::ObjectKind::Blob && info.size >= limit =>
                    {
                        oids.push(oid);
                    }
                    Ok(_) => {}
                    Err(crate::odb::ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                    Err(crate::odb::ReadError::Failed(error)) => return Err(error),
                }
            }
        }
        oids.sort();
        if !repository.is_bare() && !oids.is_empty() {
            let index_path = crate::index::Index::path(repository, environment, directory);
            let index = crate::index::Index::read(&index_path, hash, notices)?;
            for entry in index.entries() {
                if oids.contains(&entry.oid) {
                    let mut text = b"cannot drop '".to_vec();
                    text.extend_from_slice(&entry.path);
                    text.extend_from_slice(b"' (");
                    text.extend_from_slice(entry.oid.to_string().as_bytes());
                    text.extend_from_slice(b"): it is referenced by the current index");
                    return Err(Error::Fatal(text));
                }
            }
        }
        if options.dry_run {
            for oid in &oids {
                let mut line = oid.to_string().into_bytes();
                line.push(b'\n');
                out(&line)?;
            }
            return Ok(0);
        }
        drop_oids = Some(oids.into_iter().collect());
    }
    let mut flags_args = main_args.prepare(packtmp.as_os_str().as_bytes());
    spawn::arg(&mut flags_args, b"--keep-true-parents");
    if !(split_factor != 0 && !*midx_must_contain_cruft) {
        for keep in keep_pack_list.iter() {
            let mut value = b"--keep-pack=".to_vec();
            value.extend_from_slice(keep);
            spawn::arg(&mut flags_args, &value);
        }
    }
    spawn::arg(&mut flags_args, b"--non-empty");
    if split_factor == 0 {
        spawn::arg(&mut flags_args, b"--all");
        spawn::arg(&mut flags_args, b"--reflog");
        spawn::arg(&mut flags_args, b"--indexed-objects");
    }
    if odb.has_promisor_remote() {
        spawn::arg(&mut flags_args, b"--exclude-promisor-objects");
    }
    if write_midx == WriteMidx::None {
        if write_bitmaps > 0 {
            spawn::arg(&mut flags_args, b"--write-bitmap-index");
        } else if write_bitmaps < 0 {
            spawn::arg(&mut flags_args, b"--write-bitmap-index-quiet");
        }
    }
    if settings.delta_islands {
        spawn::arg(&mut flags_args, b"--delta-islands");
    }

    if flags & ALL_INTO_ONE != 0 {
        writers::repack_promisor_objects(
            main_args,
            repository,
            environment,
            directory,
            existing,
            packtmp,
            drop_oids.as_ref(),
            names,
            stderr,
        )?;
        if existing.has_non_kept() && *delete_redundant && flags & PACK_CRUFT == 0 {
            for hash in names.keys() {
                let mut value = b"--keep-pack=".to_vec();
                value.extend_from_slice(packtmp_name);
                value.push(b'-');
                value.extend_from_slice(hash);
                value.extend_from_slice(b".pack");
                spawn::arg(&mut flags_args, &value);
            }
            if let Some(date) = &options.unpack_unreachable {
                spawn::arg_eq(&mut flags_args, "--unpack-unreachable", date);
            } else if flags & LOOSEN_UNREACHABLE != 0 {
                spawn::arg(&mut flags_args, b"--unpack-unreachable");
            } else if options.keep_unreachable {
                spawn::arg(&mut flags_args, b"--keep-unreachable");
            }
        }
        if options.keep_unreachable && *delete_redundant && flags & PACK_CRUFT == 0 {
            spawn::arg(&mut flags_args, b"--pack-loose-unreachable");
        }
    } else if split_factor != 0 {
        if let Some(geom) = geometry.as_ref() {
            writers::repack_promisor_geometry(
                main_args,
                repository,
                environment,
                directory,
                existing,
                geom,
                packtmp,
                names,
                stderr,
            )?;
        }
        if *midx_must_contain_cruft {
            spawn::arg(&mut flags_args, b"--stdin-packs");
        } else {
            spawn::arg(&mut flags_args, b"--stdin-packs=follow");
        }
        spawn::arg(&mut flags_args, b"--unpacked");
    } else {
        *midx_must_contain_cruft = true;
        spawn::arg(&mut flags_args, b"--unpacked");
        spawn::arg(&mut flags_args, b"--incremental");
    }

    for filter in &options.filters {
        spawn::arg_eq(&mut flags_args, "--filter", filter);
    }

    let mut input: Option<Vec<u8>> = None;
    if let Some(geometry) = geometry.as_ref() {
        let mut bytes = Vec::new();
        for &at in &geometry.pack[..geometry.split] {
            bytes.extend_from_slice(&existing.packs[at].name);
            bytes.push(b'\n');
        }
        for &at in &geometry.pack[geometry.split..] {
            let name = &existing.packs[at].name;
            let in_midx = existing
                .midx_packs
                .iter()
                .any(|known| midx::cmp_idx_or_pack_name(known, name).is_eq());
            let marker = if !*midx_must_contain_cruft && !in_midx { b'!' } else { b'^' };
            bytes.push(marker);
            bytes.extend_from_slice(name);
            bytes.push(b'\n');
        }
        if !*midx_must_contain_cruft {
            for stem in &existing.kept_packs {
                let mut name = stem.clone();
                name.extend_from_slice(b".pack");
                if main_args.pack_kept_objects
                    && !keep_pack_list.iter().any(|keep| keep == &name)
                {
                    continue;
                }
                let in_midx = existing
                    .midx_packs
                    .iter()
                    .any(|known| midx::cmp_idx_or_pack_name(known, &name).is_eq());
                let marker = if !in_midx { b'!' } else { b'^' };
                bytes.push(marker);
                bytes.extend_from_slice(&name);
                bytes.push(b'\n');
            }
        }
        input = Some(bytes);
    }

    let (status, stdout) = spawn::spawn_process(
        environment,
        directory,
        &flags_args,
        input.as_deref(),
        stderr,
    )?;
    if status != 0 {
        return Err(Error::Status(status as u8));
    }
    spawn::finish_hex_output(&stdout, hex_len, true, packtmp, names)?;

    if names.is_empty() {
        if !main_args.quiet {
            out(b"Nothing new to pack.\n")?;
        }
        if !had_midx {
            *midx_must_contain_cruft = true;
        }
    }

    if flags & PACK_CRUFT != 0 {
        let cruft_args = settings.cruft_pack_args(options, main_args);
        writers::write_cruft_pack(
            &cruft_args,
            repository,
            environment,
            directory,
            packtmp,
            packtmp,
            packdir,
            options.cruft_expiration.as_deref(),
            options.combine_cruft_below_size,
            names,
            existing,
            stderr,
        )?;
        if *delete_redundant
            && let Some(expire_to) = options.expire_to.as_deref()
        {
            writers::write_cruft_pack(
                &cruft_args,
                repository,
                environment,
                directory,
                expire_to,
                packtmp,
                packdir,
                None,
                0,
                names,
                existing,
                stderr,
            )?;
        }
    }

    if !options.filters.is_empty() && !options.drop_filtered {
        let destination = options.filter_to.as_deref().unwrap_or(packtmp);
        writers::write_filtered_pack(
            main_args,
            repository,
            environment,
            directory,
            destination,
            packtmp,
            packdir,
            names,
            existing,
            stderr,
        )?;
    }

    let sorted_hashes: Vec<Vec<u8>> = names.keys().cloned().collect();
    for hash in &sorted_hashes {
        let pack = &names[hash];
        install::install(packtmp, packdir, hash, pack)?;
    }

    if *delete_redundant && flags & ALL_INTO_ONE != 0 {
        if write_midx == WriteMidx::Incremental {
            existing.retain_midx_packs();
        }
        let name_set: HashSet<Vec<u8>> = sorted_hashes.iter().cloned().collect();
        existing.mark_for_deletion(&name_set, hex_len);
    }

    if write_midx != WriteMidx::None {
        let request = MidxRequest {
            repository,
            environment,
            directory,
            objects_dir,
            packdir,
            hash,
            notices,
            existing,
            geometry: geometry.as_ref(),
            names,
            refs_snapshot,
            show_progress,
            write_bitmaps: write_bitmaps > 0,
            midx_must_contain_cruft: *midx_must_contain_cruft,
            mode: write_midx,
            split_factor: settings.midx_split_factor,
        };
        midx_write::write_midx(&request, stderr)?;
    }

    if *delete_redundant {
        let wrote_incremental = write_midx == WriteMidx::Incremental;
        let midx_after = midx::load_multi_pack_index(objects_dir, hash, notices)?;
        for state in &existing.non_kept {
            if !state.delete {
                continue;
            }
            install::remove_redundant_pack(
                packdir,
                objects_dir,
                &state.stem,
                wrote_incremental,
                midx_after.as_ref(),
                stderr,
            )?;
        }
        for state in &existing.cruft {
            if !state.delete {
                continue;
            }
            install::remove_redundant_pack(
                packdir,
                objects_dir,
                &state.stem,
                wrote_incremental,
                midx_after.as_ref(),
                stderr,
            )?;
        }
        if let Some(geometry) = geometry.as_ref() {
            let name_set: HashSet<Vec<u8>> = sorted_hashes.iter().cloned().collect();
            geometry.remove_redundant(
                existing,
                &name_set,
                packdir,
                objects_dir,
                wrote_incremental,
                midx_after.as_ref(),
                stderr,
            )?;
        }
        install::prune_packed(repository, environment, directory, show_progress, stderr)?;
        if !options.keep_unreachable
            && (flags & LOOSEN_UNREACHABLE == 0 || options.unpack_unreachable.is_some())
        {
            let refs = Refs::open(repository)?;
            let grafts_odb = Odb::open(repository, environment, directory, &refs)?;
            crate::shallow::prune_shallow_quick(repository, environment, directory, &grafts_odb)?;
        }
    }

    if settings.update_server_info {
        let server = ServerInfo::open(repository, environment, directory)?;
        let outcome = server.update(false);
        let _ = server.notices().write_to(stderr);
        let _ = outcome;
    }

    if environment.flag("GIT_TEST_MULTI_PACK_INDEX", false)? {
        let incremental =
            environment.flag("GIT_TEST_MULTI_PACK_INDEX_WRITE_INCREMENTAL", false)?;
        let midx_ctx = MidxContext {
            repository,
            environment,
            directory,
            hash,
            objects_dir: objects_dir.to_path_buf(),
            notices,
        };
        let write_options = WriteOptions {
            incremental,
            progress: false,
            ..WriteOptions::default()
        };
        let mut sink = Vec::new();
        let _ = midx::write(&midx_ctx, &write_options, stderr, &mut sink);
    }

    Ok(0)
}
