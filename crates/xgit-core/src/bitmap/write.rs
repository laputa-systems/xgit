use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::durability::{Component, Durability};
use crate::environment::Environment;
use crate::lockfile::{Lock, LockOptions};
use crate::permissions::Sharing;
use crate::object::ObjectKind;
use crate::odb::{Notices, Odb, ReadError};
use crate::oid::{HashKind, Oid};
use crate::refs::Refs;
use crate::repository::Repository;
use crate::tree;
use crate::{Error, Result};

use super::ewah::{Ewah, Words};

const BITMAP_MAGIC: [u8; 4] = *b"BITM";
const BITMAP_VERSION: u16 = 1;
const BITMAP_OPT_FULL_DAG: u16 = 0x1;
const BITMAP_OPT_HASH_CACHE: u16 = 0x4;
const BITMAP_OPT_LOOKUP_TABLE: u16 = 0x10;
const BITMAP_OPT_PSEUDO_MERGES: u16 = 0x20;
const XOR_ROW_NONE: u32 = 0xffff_ffff;
const MAX_XOR_OFFSET: usize = 10;
const MUST_REGION: usize = 100;
const MIN_COMMITS: usize = 100;
const MAX_COMMITS: usize = 5000;
const MIN_REGION: usize = 20000;

/// The objects a bitmap index covers, their bitmap order, and where the index is written.
pub struct BitmapInput<'a> {
    pub repository: &'a Repository,
    pub environment: &'a Environment,
    pub directory: &'a Path,
    pub hash: HashKind,
    pub notices: &'a Notices,
    pub target: PathBuf,
    pub checksum: Oid,
    /// Objects in lexicographic order: oid, pack id, offset.
    pub entries: Vec<(Oid, u32, u64)>,
    /// Bitmap order: rank to index in `entries`.
    pub pack_order: Vec<u32>,
    pub base_objects: u32,
    pub base: Option<&'a crate::midx::MultiPackIndex>,
    pub refs_snapshot: Option<&'a [u8]>,
    /// Commits to index instead of deriving them from refs and `pack.preferBitmapTips`.
    pub commits: Option<Vec<Oid>>,
    pub hash_cache: bool,
    pub lookup_table: bool,
}

#[derive(Clone, Copy)]
struct CommitInfo {
    oid: Oid,
    date: i64,
    parents: usize,
    preferred: bool,
    lex_pos: u32,
}

struct Builder<'a> {
    input: &'a BitmapInput<'a>,
    odb: Odb,
    hash: HashKind,
    oid_to_pos: HashMap<Oid, u32>,
}

fn next_commit_index(index: usize) -> usize {
    if index <= MUST_REGION {
        return 0;
    }
    if index <= MIN_REGION {
        let offset = index - MUST_REGION;
        return if offset < MIN_COMMITS { offset } else { MIN_COMMITS };
    }
    let offset = index - MIN_REGION;
    let next = if offset < MAX_COMMITS { offset } else { MAX_COMMITS };
    if next > MIN_COMMITS { next } else { MIN_COMMITS }
}

fn base_position(base: &crate::midx::MultiPackIndex, oid: &Oid) -> Option<u32> {
    for layer in base.layers.iter().rev() {
        let Some(local) = layer.find_in_layer(oid) else { continue };
        let (start, size) = layer.revindex_chunk()?;
        let count = size / 4;
        let global = layer.num_objects_in_base + local;
        for index in 0..count {
            let value = crate::midx::be32(&layer.data, start + index * 4)?;
            if value == global {
                return Some(layer.num_objects_in_base + index as u32);
            }
        }
        return None;
    }
    None
}

impl<'a> Builder<'a> {
    fn open(input: &'a BitmapInput<'a>) -> Result<Self> {
        let refs = Refs::open(input.repository)?;
        let odb = Odb::open(input.repository, input.environment, input.directory, &refs)?
            .without_replacements()
            .without_lazy_fetch();
        let mut oid_to_pos = HashMap::new();
        for (rank, &entry_index) in input.pack_order.iter().enumerate() {
            let oid = input.entries[entry_index as usize].0;
            oid_to_pos.insert(oid, input.base_objects + rank as u32);
        }
        Ok(Self { input, odb, hash: input.hash, oid_to_pos })
    }

    fn bitmap_pos(&self, oid: &Oid) -> Option<u32> {
        if let Some(&pos) = self.oid_to_pos.get(oid) {
            return Some(pos);
        }
        let base = self.input.base?;
        base_position(base, oid)
    }

    fn required_pos(&self, oid: &Oid) -> Result<u32> {
        self.bitmap_pos(oid).ok_or_else(|| {
            Error::fatal(format!(
                "Failed to write bitmap index. Packfile doesn't have full closure (object {oid} is missing)"
            ))
        })
    }

    fn commit_object(&self, oid: &Oid) -> Result<Option<crate::odb::Commit>> {
        match self.odb.commit(oid) {
            Ok(commit) => Ok(commit),
            Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => Err(error),
        }
    }

    fn object_kind(&self, oid: &Oid) -> Result<ObjectKind> {
        match self.odb.info(oid) {
            Ok(Some(info)) => Ok(info.kind),
            Ok(None) => match self.odb.read(oid) {
                Ok(Some(object)) => Ok(object.kind),
                Ok(None) => Err(Error::fatal(format!("Missing type information for {oid}"))),
                Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
                Err(ReadError::Failed(error)) => Err(error),
            },
            Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => Err(error),
        }
    }

    fn preferred_patterns(&self, config: &crate::config::Config) -> Result<Vec<Vec<u8>>> {
        let mut patterns = Vec::new();
        for entry in config.get_all("pack.preferbitmaptips") {
            match &entry.value {
                Some(value) => patterns.push(value.clone()),
                None => {
                    let mut text = b"missing value for '".to_vec();
                    text.extend_from_slice(&entry.key);
                    text.push(b'\'');
                    self.input.notices.error(text);
                }
            }
        }
        Ok(patterns)
    }

    fn preferred_tips(
        &self,
        refs: &Refs,
        config: &crate::config::Config,
    ) -> Result<HashSet<Oid>> {
        let patterns = self.preferred_patterns(config)?;
        let mut preferred = HashSet::new();
        if patterns.is_empty() {
            return Ok(preferred);
        }
        for reference in refs.list(b"")? {
            let maybe_peeled = match refs.peel(&reference, &self.odb) {
                Ok(Some(oid)) => oid,
                Ok(None) => reference.oid,
                Err(_) => continue,
            };
            if !patterns.iter().any(|pattern| {
                let mut effective = pattern.clone();
                if !effective.ends_with(b"/") {
                    effective.push(b'/');
                }
                reference.name.starts_with(&effective)
            }) {
                continue;
            }
            if let Some(commit) = self.resolve_commit(&maybe_peeled)? {
                preferred.insert(commit);
            }
        }
        Ok(preferred)
    }

    fn collect_roots(
        &self,
        refs: &Refs,
        config: &crate::config::Config,
    ) -> Result<(Vec<Oid>, HashSet<Oid>)> {
        let mut roots = Vec::new();
        let mut preferred = HashSet::new();
        if let Some(snapshot) = self.input.refs_snapshot {
            let snapshot = std::ffi::OsStr::from_bytes(snapshot);
            let snapshot = if std::path::Path::new(snapshot).is_absolute() {
                std::path::PathBuf::from(snapshot)
            } else {
                self.input.directory.join(snapshot)
            };
            let bytes = fs::read(&snapshot)
                .map_err(|error| Error::io("could not open", &snapshot, &error))?;
            for line in bytes.split(|&byte| byte == b'\n') {
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                if line.is_empty() {
                    continue;
                }
                let (is_preferred, hex) = match line.strip_prefix(b"+") {
                    Some(rest) => (true, rest),
                    None => (false, line),
                };
                let Some(oid) = Oid::from_hex(self.hash, hex) else {
                    let mut text = b"could not parse line: ".to_vec();
                    text.extend_from_slice(line);
                    return Err(Error::fatal(text));
                };
                let resolved = self.resolve_commit(&oid)?;
                if let Some(commit) = resolved {
                    if is_preferred {
                        preferred.insert(commit);
                    }
                    roots.push(commit);
                }
            }
            return Ok((roots, preferred));
        }
        let patterns = self.preferred_patterns(config)?;
        let references = refs.list(b"")?;
        for reference in references {
            let maybe_peeled = match refs.peel(&reference, &self.odb) {
                Ok(Some(oid)) => oid,
                Ok(None) => reference.oid,
                Err(_) => continue,
            };
            let Some(commit) = self.resolve_commit(&maybe_peeled)? else { continue };
            if patterns.iter().any(|pattern| {
                let mut effective = pattern.clone();
                if !effective.ends_with(b"/") {
                    effective.push(b'/');
                }
                reference.name.starts_with(&effective)
            }) {
                preferred.insert(commit);
            }
            roots.push(commit);
        }
        Ok((roots, preferred))
    }

    fn resolve_commit(&self, oid: &Oid) -> Result<Option<Oid>> {
        match self.odb.info(oid) {
            Ok(Some(info)) if info.kind == ObjectKind::Commit => return Ok(Some(*oid)),
            Ok(Some(info)) if info.kind == ObjectKind::Tag => {
                match self.odb.peel_tags(oid) {
                    Ok(Some((peeled, object)))
                        if object.kind == ObjectKind::Commit =>
                    {
                        return Ok(Some(peeled));
                    }
                    Ok(_) => return Ok(None),
                    Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                    Err(ReadError::Failed(error)) => return Err(error),
                }
            }
            Ok(Some(_)) => return Ok(None),
            Ok(None) => {
                return Err(Error::fatal(format!("unable to parse object: {oid}")));
            }
            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => return Err(error),
        }
    }
}

impl<'a> Builder<'a> {
    fn select_commits(
        &self,
        roots: &[Oid],
        preferred: &HashSet<Oid>,
        lex: &HashMap<Oid, u32>,
    ) -> Result<Vec<CommitInfo>> {
        let mut seen: HashSet<Oid> = HashSet::new();
        let mut queue: VecDeque<Oid> = VecDeque::new();
        for &root in roots {
            if seen.insert(root) {
                queue.push_back(root);
            }
        }
        let mut indexed: Vec<CommitInfo> = Vec::new();
        let mut order: Vec<Oid> = Vec::new();
        let mut dates: HashMap<Oid, (i64, usize)> = HashMap::new();
        while let Some(oid) = queue.pop_front() {
            let Some(commit) = self.commit_object(&oid)? else { continue };
            let parent_count = commit.parents.len();
            dates.insert(oid, (commit.date, parent_count));
            if let Some(&lex_pos) = lex.get(&oid) {
                indexed.push(CommitInfo {
                    oid,
                    date: commit.date,
                    parents: parent_count,
                    preferred: preferred.contains(&oid),
                    lex_pos,
                });
            }
            order.push(oid);
            for parent in commit.parents {
                if seen.insert(parent) {
                    queue.push_back(parent);
                }
            }
        }
        indexed.sort_by(|a, b| b.date.cmp(&a.date));
        if indexed.len() < 100 {
            return Ok(indexed);
        }
        let mut selected = Vec::new();
        let mut i = 0usize;
        loop {
            let next = next_commit_index(i);
            if i + next >= indexed.len() {
                break;
            }
            let mut chosen = i + next;
            if next == 0 {
                chosen = i;
            } else {
                let mut picked = chosen;
                let mut has_preferred = false;
                for j in 0..=next {
                    let candidate = i + j;
                    if indexed[candidate].preferred {
                        picked = candidate;
                        has_preferred = true;
                        break;
                    }
                    if indexed[candidate].parents > 1 {
                        picked = candidate;
                    }
                }
                chosen = picked;
                let _ = has_preferred;
            }
            selected.push(CommitInfo {
                oid: indexed[chosen].oid,
                date: indexed[chosen].date,
                parents: indexed[chosen].parents,
                preferred: indexed[chosen].preferred,
                lex_pos: indexed[chosen].lex_pos,
            });
            i += next + 1;
        }
        Ok(selected)
    }
}

struct Reach<'a, 'b> {
    builder: &'a Builder<'b>,
    trees: HashMap<Oid, Words>,
    commits: HashMap<Oid, Words>,
}

impl Reach<'_, '_> {
    fn tree_bits(&mut self, oid: &Oid) -> Result<Words> {
        if let Some(words) = self.trees.get(oid) {
            return Ok(words.clone());
        }
        let pos = self.builder.required_pos(oid)?;
        let mut words = Words::new();
        words.set(pos as usize);
        let object = match self.builder.odb.read(oid) {
            Ok(Some(object)) => object,
            Ok(None) => {
                return Err(Error::fatal(format!("unable to load tree object {oid}")));
            }
            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => return Err(error),
        };
        for entry in tree::entries(&object.data, self.builder.hash) {
            let entry = entry?;
            if entry.mode.is_directory() {
                let child = self.tree_bits(&entry.oid)?;
                words.or(&child);
            } else if entry.mode == tree::Mode::GITLINK {
                continue;
            } else {
                let child_pos = self.builder.required_pos(&entry.oid)?;
                words.set(child_pos as usize);
            }
        }
        self.trees.insert(*oid, words.clone());
        Ok(words)
    }

    fn commit_bits(&mut self, oid: &Oid) -> Result<Words> {
        if let Some(words) = self.commits.get(oid) {
            return Ok(words.clone());
        }
        let commit = self
            .builder
            .commit_object(oid)?
            .ok_or_else(|| Error::fatal(format!("unable to parse commit {oid}")))?;
        let pos = self.builder.required_pos(oid)?;
        let mut words = Words::new();
        words.set(pos as usize);
        let tree_words = self.tree_bits(&commit.tree)?;
        words.or(&tree_words);
        for parent in commit.parents {
            let parent_words = self.commit_bits(&parent)?;
            words.or(&parent_words);
        }
        self.commits.insert(*oid, words.clone());
        Ok(words)
    }
}

fn maximal_commit_count(builder: &Builder, selected: &[CommitInfo]) -> Result<usize> {
    if selected.is_empty() {
        return Ok(0);
    }
    let word_count = selected.len().div_ceil(64);
    let mut masks: HashMap<Oid, Vec<u64>> = HashMap::with_capacity(selected.len());
    let mut maximal: HashMap<Oid, bool> = HashMap::with_capacity(selected.len());
    for (index, info) in selected.iter().enumerate() {
        let mut mask = vec![0u64; word_count];
        mask[index / 64] |= 1u64 << (index % 64);
        masks.insert(info.oid, mask);
        maximal.insert(info.oid, true);
    }
    let mut parent_of: HashMap<Oid, Option<Oid>> = HashMap::new();
    let mut queue: VecDeque<Oid> = selected.iter().map(|info| info.oid).collect();
    while let Some(oid) = queue.pop_front() {
        if parent_of.contains_key(&oid) {
            continue;
        }
        let commit = builder
            .commit_object(&oid)?
            .ok_or_else(|| Error::fatal(format!("unable to parse commit {oid}")))?;
        let parent = commit.parents.first().copied();
        parent_of.insert(oid, parent);
        if let Some(parent) = parent {
            queue.push_back(parent);
        }
    }
    let mut depths: HashMap<Oid, usize> = HashMap::new();
    let mut order: Vec<Oid> = parent_of.keys().copied().collect();
    for &start in &order {
        if depths.contains_key(&start) {
            continue;
        }
        let mut chain: Vec<Oid> = Vec::new();
        let mut current = start;
        while !depths.contains_key(&current) {
            chain.push(current);
            match parent_of
                .get(&current)
                .copied()
                .flatten()
                .filter(|parent| parent_of.contains_key(parent))
            {
                Some(parent) => current = parent,
                None => break,
            }
        }
        const DEPTH_UNSET: usize = usize::MAX;
        let mut value = depths.get(&current).copied().unwrap_or(DEPTH_UNSET);
        while let Some(oid) = chain.pop() {
            if value == DEPTH_UNSET {
                depths.insert(oid, 0);
                value = 0;
            } else {
                value += 1;
                depths.insert(oid, value);
            }
        }
    }
    order.sort_by_key(|oid| std::cmp::Reverse(depths.get(oid).copied().unwrap_or(0)));
    let not_subset = |a: &[u64], b: &[u64]| -> bool {
        a.iter().zip(b.iter()).any(|(left, right)| left & !right != 0)
    };
    let mut num_maximal = 0usize;
    for oid in order {
        let Some(mask) = masks.remove(&oid) else { continue };
        if maximal.get(&oid).copied().unwrap_or(false) {
            num_maximal += 1;
        }
        let Some(Some(parent)) = parent_of.get(&oid).copied() else { continue };
        let (c_not_p, p_not_c) = match masks.get(&parent) {
            None => {
                masks.insert(parent, vec![0u64; word_count]);
                maximal.insert(parent, false);
                (true, false)
            }
            Some(parent_mask) => (not_subset(&mask, parent_mask), not_subset(parent_mask, &mask)),
        };
        if !c_not_p {
            continue;
        }
        if let Some(parent_mask) = masks.get_mut(&parent) {
            for (slot, word) in parent_mask.iter_mut().zip(mask.iter()) {
                *slot |= *word;
            }
        }
        maximal.insert(parent, p_not_c);
    }
    Ok(num_maximal)
}

fn compress(words: &Words) -> Ewah {
    words.to_ewah()
}

fn hash_bytes(hash: HashKind, data: &[u8]) -> Result<Oid> {
    let mut hasher = hash.hasher();
    hasher.update(data);
    hasher
        .finish()
        .map_err(|_| Error::fatal("SHA-1 appears to be part of a collision attack"))
}

fn write_sidecar(
    input: &BitmapInput<'_>,
    path: &Path,
    bytes: &[u8],
) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| Error::io("unable to create leading directories of", parent, &error))?;
    }
    let sharing = Sharing::from_config(&input.repository.config)?;
    let durability =
        Durability::from_config(&input.repository.config, input.environment, input.notices)?;
    let lock = Lock::acquire(path, LockOptions { sharing, ..LockOptions::default() })?;
    let mut lock = lock;
    lock.write_all(bytes).map_err(|error| Error::io("unable to write", path, &error))?;
    if durability.covers(Component::PackMetadata) {
        lock.sync().map_err(|error| Error::io("unable to write", path, &error))?;
    }
    lock.commit().map_err(|error| Error::io("unable to write", path, &error))
}

/// The serialized bitmap index for `input`, without writing it.
struct BuiltPseudoMerge {
    parents: Words,
    objects: Words,
}

struct ReuseData {
    bitmap: super::read::BitmapIndex,
    mapping: Vec<Option<u32>>,
}

fn pseudo_ref_commits(
    builder: &Builder<'_>,
    lex: &HashMap<Oid, u32>,
) -> Result<Vec<super::pseudo::RefCommit>> {
    let refs = Refs::open(builder.input.repository)?;
    let mut commits = Vec::new();
    for reference in refs.list(b"")? {
        let maybe_peeled = match refs.peel(&reference, &builder.odb) {
            Ok(Some(oid)) => oid,
            Ok(None) => reference.oid,
            Err(_) => continue,
        };
        let Some(commit) = builder.resolve_commit(&maybe_peeled)? else { continue };
        if !lex.contains_key(&commit) {
            continue;
        }
        let Some(object) = builder.commit_object(&commit)? else { continue };
        commits.push(super::pseudo::RefCommit {
            name: reference.name,
            oid: commit,
            date: object.date,
        });
    }
    Ok(commits)
}

fn open_reuse(builder: &Builder<'_>) -> Result<Option<ReuseData>> {
    let Some(bitmap) = super::read::open_bitmap(&builder.odb, builder.input.repository)? else {
        return Ok(None);
    };
    let mapping = (0..bitmap.object_count())
        .map(|position| {
            bitmap
                .object_oid(position)
                .and_then(|oid| builder.bitmap_pos(&oid))
        })
        .collect();
    Ok(Some(ReuseData { bitmap, mapping }))
}

fn remap_words(source: &Words, mapping: &[Option<u32>]) -> Option<Words> {
    let mut result = Words::new();
    for position in source.set_bits() {
        let target = (*mapping.get(position)?)?;
        result.set(target as usize);
    }
    Some(result)
}

fn reuse_pseudo_merge(
    reuse: &ReuseData,
    parents: &[Oid],
    used: &mut [bool],
) -> Option<Words> {
    let mut old_parents = Words::new();
    for parent in parents {
        let position = reuse.bitmap.object_position(parent)?;
        if position >= reuse.bitmap.object_count() {
            return None;
        }
        old_parents.set(position as usize);
    }
    let index = reuse
        .bitmap
        .pseudo_merges
        .iter()
        .enumerate()
        .position(|(index, merge)| !used[index] && merge.commits.equals(&old_parents))?;
    used[index] = true;
    remap_words(&reuse.bitmap.pseudo_merges[index].bitmap, &reuse.mapping)
}

fn build_pseudo_objects(reach: &mut Reach<'_, '_>, parents: &[Oid]) -> Result<Words> {
    let mut words = Words::new();
    let mut seen: HashSet<Oid> = HashSet::new();
    for &parent in parents {
        if !seen.insert(parent) {
            continue;
        }
        let bits = reach.commit_bits(&parent)?;
        words.or(&bits);
    }
    Ok(words)
}

fn write_pseudo_merges(
    out: &mut Vec<u8>,
    merges: &[BuiltPseudoMerge],
    membership: &HashMap<Oid, Vec<u32>>,
    builder: &Builder<'_>,
) -> Result<()> {
    let start = out.len() as u64;
    let mut offsets: Vec<u64> = Vec::with_capacity(merges.len());
    for merge in merges {
        offsets.push(out.len() as u64);
        compress_words(&compress(&merge.parents), out);
        compress_words(&compress(&merge.objects), out);
    }
    let mut commits: Vec<(u32, Oid)> = Vec::with_capacity(membership.len());
    for oid in membership.keys() {
        let position = builder
            .bitmap_pos(oid)
            .ok_or_else(|| Error::fatal(format!("Failed to write bitmap index. Packfile doesn't have full closure (object {oid} is missing)")))?;
        commits.push((position, *oid));
    }
    commits.sort_by_key(|&(position, _)| position);
    let mut next_ext = out.len() as u64 + commits.len() as u64 * 12;
    let table_start = out.len() as u64;
    for (position, oid) in &commits {
        let list = &membership[oid];
        out.extend_from_slice(&position.to_be_bytes());
        if list.len() == 1 {
            out.extend_from_slice(&offsets[list[0] as usize].to_be_bytes());
        } else if list.len() > 1 {
            if next_ext & (1u64 << 63) != 0 {
                return Err(Error::fatal("too many pseudo-merges"));
            }
            out.extend_from_slice(&(next_ext | (1u64 << 63)).to_be_bytes());
            next_ext += 4 + list.len() as u64 * 8;
        } else {
            return Err(Error::fatal(format!(
                "expected commit '{oid}' to have at least one pseudo-merge"
            )));
        }
    }
    for (_, oid) in &commits {
        let list = &membership[oid];
        if list.len() == 1 {
            continue;
        }
        out.extend_from_slice(&(list.len() as u32).to_be_bytes());
        for &merge in list {
            out.extend_from_slice(&offsets[merge as usize].to_be_bytes());
        }
    }
    for offset in &offsets {
        out.extend_from_slice(&offset.to_be_bytes());
    }
    out.extend_from_slice(&(merges.len() as u32).to_be_bytes());
    out.extend_from_slice(&(commits.len() as u32).to_be_bytes());
    out.extend_from_slice(&(table_start - start).to_be_bytes());
    let extension_size = (out.len() as u64 - start) + 8;
    out.extend_from_slice(&extension_size.to_be_bytes());
    Ok(())
}

pub fn bitmap_bytes(input: &BitmapInput<'_>) -> Result<Vec<u8>> {
    let builder = Builder::open(input)?;
    let refs = Refs::open(input.repository)?;
    let (roots, preferred) = match &input.commits {
        Some(commits) => (commits.clone(), builder.preferred_tips(&refs, &input.repository.config)?),
        None => builder.collect_roots(&refs, &input.repository.config)?,
    };
    let lex: HashMap<Oid, u32> =
        input.entries.iter().enumerate().map(|(index, (oid, _, _))| (*oid, index as u32)).collect();
    let selected = builder.select_commits(&roots, &preferred, &lex)?;

    let groups = super::pseudo::load_pseudo_merges(
        &input.repository.config,
        input.environment,
        input.notices,
    )?;
    let selection = if groups.is_empty() {
        super::pseudo::PseudoMergeSelection { merges: Vec::new(), membership: HashMap::new() }
    } else {
        let ref_commits = pseudo_ref_commits(&builder, &lex)?;
        let bitmapped: HashSet<Oid> = selected.iter().map(|info| info.oid).collect();
        super::pseudo::select_pseudo_merges(&groups, &ref_commits, &bitmapped)
    };

    let trace = crate::trace2::enabled();
    let repository_id = crate::trace2::RepositoryId::of(input.repository);
    if trace {
        let maximal = maximal_commit_count(&builder, &selected)?;
        crate::trace2::data_integer(
            "pack-bitmap-write",
            Some(repository_id),
            "num_selected_commits",
            i64::try_from(selected.len() + selection.merges.len()).unwrap_or(i64::MAX),
        );
        crate::trace2::data_integer(
            "pack-bitmap-write",
            Some(repository_id),
            "num_maximal_commits",
            i64::try_from(maximal).unwrap_or(i64::MAX),
        );
    }

    let mut commits = Ewah::new();
    let mut trees = Ewah::new();
    let mut blobs = Ewah::new();
    let mut tags = Ewah::new();
    for (rank, &entry_index) in input.pack_order.iter().enumerate() {
        let oid = input.entries[entry_index as usize].0;
        let position = input.base_objects as usize + rank;
        let kind = builder.object_kind(&oid)?;
        match kind {
            ObjectKind::Commit => commits.set(position),
            ObjectKind::Tree => trees.set(position),
            ObjectKind::Blob => blobs.set(position),
            ObjectKind::Tag => tags.set(position),
        }
    }

    let mut reach = Reach { builder: &builder, trees: HashMap::new(), commits: HashMap::new() };
    let mut rows: Vec<(CommitInfo, Words)> = Vec::with_capacity(selected.len());
    for info in &selected {
        let words = reach.commit_bits(&info.oid)?;
        rows.push((*info, words));
    }

    let mut built_pseudo: Vec<BuiltPseudoMerge> = Vec::new();
    if !selection.merges.is_empty() {
        let reuse = open_reuse(&builder)?;
        let mut used: Vec<bool> = reuse
            .as_ref()
            .map_or_else(Vec::new, |data| vec![false; data.bitmap.pseudo_merges.len()]);
        let mut reused_nr = 0i64;
        let mut parents_total = 0i64;
        for parents in &selection.merges {
            let mut parent_words = Words::new();
            for oid in parents {
                let position = builder
                    .bitmap_pos(oid)
                    .ok_or_else(|| Error::fatal(format!("Failed to write bitmap index. Packfile doesn't have full closure (object {oid} is missing)")))?;
                parent_words.set(position as usize);
            }
            let objects = match &reuse {
                Some(data) => match reuse_pseudo_merge(data, parents, &mut used) {
                    Some(words) => {
                        reused_nr += 1;
                        words
                    }
                    None => build_pseudo_objects(&mut reach, parents)?,
                },
                None => build_pseudo_objects(&mut reach, parents)?,
            };
            built_pseudo.push(BuiltPseudoMerge { parents: parent_words, objects });
            parents_total += parents.len() as i64;
        }
        if trace {
            crate::trace2::data_integer(
                "pack-bitmap-write",
                Some(repository_id),
                "building_bitmaps_pseudo_merge_reused",
                reused_nr,
            );
            crate::trace2::data_integer(
                "pack-bitmap-write",
                Some(repository_id),
                "pseudo_merge_bitmap_nr",
                i64::try_from(built_pseudo.len()).unwrap_or(i64::MAX),
            );
            crate::trace2::data_integer(
                "pack-bitmap-write",
                Some(repository_id),
                "pseudo_merge_bitmap_parents",
                parents_total,
            );
        }
    }
    rows.sort_by(|a, b| a.0.date.cmp(&b.0.date));

    let mut best: Vec<(usize, Words)> = Vec::with_capacity(rows.len());
    for index in 0..rows.len() {
        let own = &rows[index].1;
        let mut best_offset = 0usize;
        let mut best_words = own.clone();
        let mut best_len = compress(own).serialized_len();
        for offset in 1..=MAX_XOR_OFFSET.min(index) {
            let difference = own.xor(&rows[index - offset].1);
            let length = compress(&difference).serialized_len();
            if length < best_len {
                best_len = length;
                best_offset = offset;
                best_words = difference;
            }
        }
        best.push((best_offset, best_words));
    }

    let mut options: u16 = BITMAP_OPT_FULL_DAG;
    if input.hash_cache {
        options |= BITMAP_OPT_HASH_CACHE;
    }
    if input.lookup_table {
        options |= BITMAP_OPT_LOOKUP_TABLE;
    }
    if !built_pseudo.is_empty() {
        options |= BITMAP_OPT_PSEUDO_MERGES;
    }
    let mut out = Vec::new();
    out.extend_from_slice(&BITMAP_MAGIC);
    out.extend_from_slice(&BITMAP_VERSION.to_be_bytes());
    out.extend_from_slice(&options.to_be_bytes());
    out.extend_from_slice(&(rows.len() as u32).to_be_bytes());
    out.extend_from_slice(input.checksum.as_raw());
    compress_words(&commits, &mut out);
    compress_words(&trees, &mut out);
    compress_words(&blobs, &mut out);
    compress_words(&tags, &mut out);

    let mut row_offsets: Vec<u64> = Vec::with_capacity(rows.len());
    let mut commit_positions: Vec<u32> = Vec::with_capacity(rows.len());
    let mut xor_offsets: Vec<u8> = Vec::with_capacity(rows.len());
    for (index, (info, _)) in rows.iter().enumerate() {
        row_offsets.push(out.len() as u64);
        let commit_pos = input.base_objects + info.lex_pos;
        commit_positions.push(commit_pos);
        let xor_offset = u8::try_from(best[index].0)
            .map_err(|_| Error::fatal("bitmap XOR offset is out of range"))?;
        xor_offsets.push(xor_offset);
        out.extend_from_slice(&commit_pos.to_be_bytes());
        out.push(xor_offset);
        out.push(0u8);
        compress_words(&compress(&best[index].1), &mut out);
    }

    if !built_pseudo.is_empty() {
        write_pseudo_merges(&mut out, &built_pseudo, &selection.membership, &builder)?;
    }

    if input.lookup_table {
        crate::trace2::region_enter(&crate::trace2::Region::new(
            "pack-bitmap-write",
            "writing_lookup_table",
            Some(repository_id),
        ));
        let mut table: Vec<usize> = (0..rows.len()).collect();
        table.sort_by_key(|&index| commit_positions[index]);
        let mut table_inv = vec![0u32; rows.len()];
        for (position, &row) in table.iter().enumerate() {
            table_inv[row] = position as u32;
        }
        for (position, &row) in table.iter().enumerate() {
            let xor_offset = u64::from(xor_offsets[row]);
            let xor_row = if xor_offset != 0 {
                let xor_index = table[position] - xor_offset as usize;
                table_inv[xor_index]
            } else {
                XOR_ROW_NONE
            };
            out.extend_from_slice(&commit_positions[row].to_be_bytes());
            out.extend_from_slice(&row_offsets[row].to_be_bytes());
            out.extend_from_slice(&xor_row.to_be_bytes());
        }
        crate::trace2::region_leave(&crate::trace2::Region::new(
            "pack-bitmap-write",
            "writing_lookup_table",
            Some(repository_id),
        ));
    }
    if input.hash_cache {
        for _ in 0..input.entries.len() {
            out.extend_from_slice(&0u32.to_be_bytes());
        }
    }
    let checksum = hash_bytes(builder.hash, &out)?;
    out.extend_from_slice(checksum.as_raw());
    Ok(out)
}

pub fn write_midx_bitmap(input: BitmapInput<'_>) -> Result<()> {
    let out = bitmap_bytes(&input)?;
    let target = input.target.clone();
    write_sidecar(&input, &target, &out)
}

fn compress_words(ewah: &Ewah, out: &mut Vec<u8>) {
    ewah.serialize(out);
}
