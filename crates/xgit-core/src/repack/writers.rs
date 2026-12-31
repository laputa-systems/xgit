//! The secondary `pack-objects` passes repack runs: promisor packs, cruft packs and filtered
//! packs.
//!
//! Ported from upstream Git `repack-promisor.c`, `repack-cruft.c` and `repack-filtered.c`.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use crate::environment::Environment;
use crate::oid::Oid;
use crate::repository::Repository;
use crate::{Error, Result};

use super::PackArgs;
use super::existing::ExistingPacks;
use super::geometry::Geometry;
use super::install::{self, GeneratedPack};
use super::spawn;

fn push_line(out: &mut Vec<u8>, text: &[u8], hash: &[u8], suffix: &[u8]) {
    out.extend_from_slice(text);
    out.extend_from_slice(hash);
    out.extend_from_slice(suffix);
    out.push(b'\n');
}

fn install_promisor_hashes(
    stdout: &[u8],
    hex_len: usize,
    packtmp: &Path,
    names: &mut BTreeMap<Vec<u8>, GeneratedPack>,
) -> Result<()> {
    for hash in spawn::parse_hex_lines(stdout, hex_len)? {
        let promisor = install::temp_path(packtmp, &hash, ".promisor");
        std::fs::write(&promisor, b"")
            .map_err(|error| Error::io("unable to write", &promisor, &error))?;
        let pack = install::populate(packtmp, &hash);
        names.insert(hash, pack);
    }
    Ok(())
}

pub fn repack_promisor_objects(
    args: &PackArgs,
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    existing: &ExistingPacks,
    packtmp: &Path,
    to_drop: Option<&HashSet<Oid>>,
    names: &mut BTreeMap<Vec<u8>, GeneratedPack>,
    stderr: &mut dyn std::io::Write,
) -> Result<()> {
    let hex_len = repository.format.hash.hex_len();
    let mut objects: Vec<Oid> = Vec::new();
    let mut seen: HashSet<Oid> = HashSet::new();
    for pack in &existing.packs {
        if !pack.promisor {
            continue;
        }
        for oid in pack.objects() {
            if to_drop.is_some_and(|drop| drop.contains(&oid)) {
                continue;
            }
            if seen.insert(oid) {
                objects.push(oid);
            }
        }
    }
    if objects.is_empty() {
        return Ok(());
    }
    let mut input = Vec::new();
    for oid in &objects {
        input.extend_from_slice(oid.to_string().as_bytes());
        input.push(b'\n');
    }
    let flags = spawn::output_base(args, packtmp);
    let (status, stdout) =
        spawn::spawn_process(environment, directory, &flags, Some(&input), stderr)?;
    if status != 0 {
        return Err(Error::Status(status as u8));
    }
    install_promisor_hashes(&stdout, hex_len, packtmp, names)
}

pub fn repack_promisor_geometry(
    args: &PackArgs,
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    existing: &ExistingPacks,
    geometry: &Geometry,
    packtmp: &Path,
    names: &mut BTreeMap<Vec<u8>, GeneratedPack>,
    stderr: &mut dyn std::io::Write,
) -> Result<()> {
    if geometry.promisor_split == 0 {
        return Ok(());
    }
    let hex_len = repository.format.hash.hex_len();
    let mut input = Vec::new();
    for &at in &geometry.promisor_pack[..geometry.promisor_split] {
        input.extend_from_slice(&existing.packs[at].name);
        input.push(b'\n');
    }
    for &at in &geometry.promisor_pack[geometry.promisor_split..] {
        input.push(b'^');
        input.extend_from_slice(&existing.packs[at].name);
        input.push(b'\n');
    }
    let mut flags = spawn::output_base(args, packtmp);
    spawn::arg(&mut flags, b"--stdin-packs");
    let (status, stdout) =
        spawn::spawn_process(environment, directory, &flags, Some(&input), stderr)?;
    if status != 0 {
        return Err(Error::Status(status as u8));
    }
    install_promisor_hashes(&stdout, hex_len, packtmp, names)
}

pub fn write_cruft_pack(
    args: &PackArgs,
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    destination: &Path,
    packtmp: &Path,
    packdir: &Path,
    cruft_expiration: Option<&[u8]>,
    combine_below_size: u64,
    names: &mut BTreeMap<Vec<u8>, GeneratedPack>,
    existing: &mut ExistingPacks,
    stderr: &mut dyn std::io::Write,
) -> Result<()> {
    let mut flags = spawn::output_base(args, destination);
    spawn::arg(&mut flags, b"--cruft");
    if let Some(expiration) = cruft_expiration {
        spawn::arg_eq(&mut flags, "--cruft-expiration", expiration);
    }
    spawn::arg(&mut flags, b"--non-empty");

    let prefix = spawn::pack_prefix(packtmp, packdir)?;
    let mut input = Vec::new();
    for hash in names.keys() {
        input.extend_from_slice(&prefix);
        input.push(b'-');
        input.extend_from_slice(hash);
        input.extend_from_slice(b".pack\n");
    }
    if combine_below_size != 0 && cruft_expiration.is_none() {
        let mut cruft_inputs: Vec<(bool, Vec<u8>, Vec<u8>)> = Vec::new();
        for pack in &existing.packs {
            if !(pack.cruft && pack.local) {
                continue;
            }
            if !existing.cruft.iter().any(|state| state.stem == pack.stem) {
                continue;
            }
            cruft_inputs.push((pack.pack_size < combine_below_size, pack.name.clone(), pack.stem.clone()));
        }
        for (discard, name, stem) in cruft_inputs {
            if discard {
                input.push(b'-');
                input.extend_from_slice(&name);
                input.push(b'\n');
            } else {
                existing.retain_cruft(&stem);
                input.extend_from_slice(&name);
                input.push(b'\n');
            }
        }
        for state in &existing.non_kept {
            input.push(b'-');
            push_line(&mut input, &state.stem, b"", b".pack");
        }
    } else {
        for state in &existing.non_kept {
            input.push(b'-');
            push_line(&mut input, &state.stem, b"", b".pack");
        }
        for state in &existing.cruft {
            input.push(b'-');
            push_line(&mut input, &state.stem, b"", b".pack");
        }
    }
    for stem in &existing.kept_packs {
        push_line(&mut input, stem, b"", b".pack");
    }

    let (status, stdout) = spawn::spawn_process(environment, directory, &flags, Some(&input), stderr)?;
    if status != 0 {
        return Err(Error::Status(status as u8));
    }
    let local = spawn::destination_is_local(destination, packdir);
    spawn::finish_hex_output(
        &stdout,
        repository.format.hash.hex_len(),
        local,
        packtmp,
        names,
    )
}

pub fn write_filtered_pack(
    args: &PackArgs,
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    destination: &Path,
    packtmp: &Path,
    packdir: &Path,
    names: &mut BTreeMap<Vec<u8>, GeneratedPack>,
    existing: &ExistingPacks,
    stderr: &mut dyn std::io::Write,
) -> Result<()> {
    let mut flags = spawn::output_base(args, destination);
    spawn::arg(&mut flags, b"--stdin-packs");
    for stem in &existing.kept_packs {
        let mut value = b"--keep-pack=".to_vec();
        value.extend_from_slice(stem);
        spawn::arg(&mut flags, &value);
    }

    let prefix = spawn::pack_prefix(packtmp, packdir)?;
    let mut input = Vec::new();
    for hash in names.keys() {
        input.push(b'^');
        input.extend_from_slice(&prefix);
        input.push(b'-');
        input.extend_from_slice(hash);
        input.extend_from_slice(b".pack\n");
    }
    for state in &existing.non_kept {
        push_line(&mut input, &state.stem, b"", b".pack");
    }
    for state in &existing.cruft {
        push_line(&mut input, &state.stem, b"", b".pack");
    }
    if !args.pack_kept_objects {
        for stem in &existing.kept_packs {
            input.push(b'^');
            push_line(&mut input, stem, b"", b".pack");
        }
    } else {
        for stem in &existing.kept_packs {
            push_line(&mut input, stem, b"", b".pack");
        }
    }

    let (status, stdout) = spawn::spawn_process(environment, directory, &flags, Some(&input), stderr)?;
    if status != 0 {
        return Err(Error::Status(status as u8));
    }
    let local = spawn::destination_is_local(destination, packdir);
    spawn::finish_hex_output(
        &stdout,
        repository.format.hash.hex_len(),
        local,
        packtmp,
        names,
    )
}
