//! `git fast-export`: write a fast-import stream for a range of history.
//! Ported from upstream `builtin/fast-export.c`.

mod anonymize;
mod arguments;
mod change;
mod commit;
mod marks;
mod options;
mod tag;

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::diff::Options as DiffOptions;
use crate::environment::Environment;
use crate::object::ObjectKind;
use crate::object_name::ObjectNames;
use crate::odb::{Odb, ReadError};
use crate::oid::{HashKind, Oid};
use crate::refs::Refs;
use crate::refspec::Refspec;
use crate::repository::Repository;
use crate::revwalk::{Revision, SHOWN, UNINTERESTING};
use crate::{Error, Result};

pub use options::{Options, ReencodeMode, SignMode, TagOfFilteredMode};
use anonymize::Anonymizer;
use tag::{ExtraRef, PendingEntry, TagRef};

const GITLINK_MASK: u16 = 0o170_000;
const GITLINK_MODE: u16 = 0o160_000;

/// Everything `fast-export` reads and writes besides the stream itself.
pub struct FastExportContext<'a> {
    pub environment: &'a Environment,
    pub repository: &'a Repository,
    pub refs: &'a Refs,
    pub odb: &'a Odb,
    pub directory: &'a Path,
    pub output: &'a mut dyn Write,
    pub error_output: &'a mut dyn Write,
}

pub(super) struct Engine<'a> {
    pub(super) odb: &'a Odb,
    pub(super) hash: HashKind,
    pub(super) options: Options,
    pub(super) anonymizer: Anonymizer,
    pub(super) out: &'a mut dyn Write,
    pub(super) err: &'a mut dyn Write,
    pub(super) names: ObjectNames<'a>,
    pub(super) quote_path: bool,
    pub(super) marks: HashMap<Oid, u32>,
    pub(super) commit_marks: BTreeMap<u32, Oid>,
    pub(super) last_idnum: u32,
    pub(super) exported_blobs: HashSet<Oid>,
    pub(super) progress_counter: i64,
    pub(super) sources: HashMap<Oid, Vec<u8>>,
    pub(super) extra_refs: Vec<ExtraRef>,
    pub(super) tag_refs: Vec<TagRef>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct QueueItem {
    date: i64,
    sequence: u64,
    oid: Oid,
}

impl Ord for QueueItem {
    fn cmp(&self, other: &Self) -> Ordering {
        self.date.cmp(&other.date).then_with(|| other.sequence.cmp(&self.sequence))
    }
}

impl PartialOrd for QueueItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Engine<'_> {
    pub(super) fn read_object(&mut self, oid: &Oid) -> Result<Vec<u8>> {
        match self.odb.read(oid) {
            Ok(Some(object)) => Ok(object.data),
            Ok(None) => Err(Error::fatal(format!("could not read object {oid}"))),
            Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => Err(error),
        }
    }

    fn init_sources(&mut self, pending: &[PendingEntry]) -> Result<Vec<Oid>> {
        let mut roots = Vec::new();
        for entry in pending {
            let mut oid = entry.oid;
            let mut kind = entry.kind;
            while kind == ObjectKind::Tag {
                let tag = self.parse_tag_at(&oid)?;
                oid = tag.target;
                kind = tag.kind;
            }
            if kind != ObjectKind::Commit {
                continue;
            }
            if !self.sources.contains_key(&oid) {
                self.sources.insert(oid, entry.name.clone());
            }
            if !roots.contains(&oid) {
                roots.push(oid);
            }
        }
        Ok(roots)
    }

    fn commit_date(&self, oid: &Oid) -> Result<i64> {
        match self.odb.commit(oid) {
            Ok(Some(headers)) => Ok(headers.date),
            Ok(None) => Ok(0),
            Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => Err(error),
        }
    }

    /// Propagates revision sources from refs to their ancestors in the walk's date order,
    /// as upstream `process_parents` does while `prepare_revision_walk` builds its queue.
    fn propagate_sources(&mut self, roots: &[Oid], revision: &Revision<'_>) -> Result<()> {
        let mut dated: Vec<(i64, usize, Oid)> = Vec::new();
        let mut seen: HashSet<Oid> = HashSet::new();
        for (index, oid) in roots.iter().enumerate() {
            if !seen.insert(*oid) {
                continue;
            }
            let flags = revision.node_flags(oid);
            if flags & UNINTERESTING != 0 {
                continue;
            }
            let date = self.commit_date(oid)?;
            dated.push((date, index, *oid));
        }
        dated.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        let mut heap = BinaryHeap::new();
        let mut sequence = dated.len() as u64;
        for (date, _, oid) in dated {
            heap.push(QueueItem { date, sequence, oid });
            sequence += 1;
        }
        while let Some(item) = heap.pop() {
            let Some(source) = self.sources.get(&item.oid).cloned() else { continue };
            for parent in revision.parents_of(&item.oid) {
                if !self.sources.contains_key(&parent) {
                    self.sources.insert(parent, source.clone());
                }
                let flags = revision.node_flags(&parent);
                if flags & UNINTERESTING != 0 {
                    continue;
                }
                if seen.insert(parent) {
                    let date = self.commit_date(&parent)?;
                    heap.push(QueueItem { date, sequence, oid: parent });
                    sequence += 1;
                }
            }
        }
        Ok(())
    }
}

pub fn run(context: FastExportContext<'_>, options: Options, arguments: &[Vec<u8>]) -> Result<u8> {
    let FastExportContext {
        environment,
        repository,
        refs,
        odb,
        directory,
        output,
        error_output,
    } = context;
    let hash = odb.hash();
    let names = ObjectNames::new(repository, environment, directory, refs, odb);
    let mut revision = Revision::new(
        odb,
        repository,
        environment,
        directory,
        refs,
        &repository.config,
    );
    revision.options_mut().topo_order = true;
    revision.options_mut().rewrite_parents = true;
    let mut diff_options = DiffOptions::new();
    diff_options.recursive = true;
    let setup_context = arguments::Setup {
        environment,
        repository,
        refs,
        odb,
        directory,
        names: &names,
    };
    let setup = arguments::setup(&setup_context, &mut revision, &mut diff_options, arguments)?;
    if !options.anonymize && !options.anonymize_map.is_empty() {
        return Err(Error::fatal("the option '--anonymize-map' requires '--anonymize'"));
    }
    diff_options.finalize(hash, &repository.config)?;
    let mut refspecs = Refspec::new_fetch(hash);
    for spec in &options.refspecs {
        refspecs.append(spec)?;
    }
    let quote_path = repository.config.flag("core.quotepath")?.unwrap_or(true);
    let anonymizer = Anonymizer::new(hash, &options.anonymize_map);
    let mut engine = Engine {
        odb,
        hash,
        options,
        anonymizer,
        out: output,
        err: error_output,
        names,
        quote_path,
        marks: HashMap::new(),
        commit_marks: BTreeMap::new(),
        last_idnum: 0,
        exported_blobs: HashSet::new(),
        progress_counter: 0,
        sources: HashMap::new(),
        extra_refs: Vec::new(),
        tag_refs: Vec::new(),
    };
    if engine.options.use_done_feature {
        engine.write(b"feature done\n")?;
    }
    if engine.options.import_marks.is_some() && engine.options.import_marks_if_exists.is_some() {
        return Err(Error::fatal(
            "options '--import-marks' and '--import-marks-if-exists' cannot be used together",
        ));
    }
    let import = if let Some(path) = &engine.options.import_marks {
        Some((path.clone(), false))
    } else {
        engine.options.import_marks_if_exists.as_ref().map(|path| (path.clone(), true))
    };
    let mut lastimportid = 0u32;
    if let Some((path_bytes, check_exists)) = import {
        let path = PathBuf::from(OsStr::from_bytes(&path_bytes));
        let (max_mark, entries) = marks::read(&path, check_exists, hash, odb)?;
        for (mark, oid) in entries {
            if engine.marks.contains_key(&oid) {
                let text = format!("object {oid} already has a mark");
                engine.warn(text.as_bytes())?;
            }
            engine.marks.insert(oid, mark);
            engine.commit_marks.insert(mark, oid);
            revision.set_object_flags(oid, SHOWN);
        }
        engine.last_idnum = max_mark;
        lastimportid = engine.last_idnum;
    }
    if engine.options.import_marks.is_some() && !setup.pathspec.items.is_empty() {
        engine.options.full_tree = true;
    }
    engine.get_tags_and_duplicates(&setup.cmdline, &refspecs)?;
    let roots = engine.init_sources(&setup.pending)?;
    revision.prepare()?;
    revision.options_mut().reverse = true;
    engine.propagate_sources(&roots, &revision)?;
    let max_depth = revision.max_tree_depth()?;
    while let Some(commit) = revision.next_commit()? {
        let rev_options = revision.options();
        if rev_options.prune
            && rev_options.dense
            && rev_options.simplify_history
            && rev_options.rewrite_parents
            && commit.flags & crate::revwalk::TREESAME != 0
        {
            continue;
        }
        engine.handle_commit(&commit, &revision, &mut diff_options, max_depth)?;
    }
    engine.handle_extra_refs(&revision)?;
    engine.handle_deletes(&refspecs)?;
    if let Some(path) = engine.options.export_marks.clone()
        && lastimportid != engine.last_idnum
    {
        let path = PathBuf::from(OsStr::from_bytes(&path));
        let commits: Vec<(u32, Oid)> = engine
            .commit_marks
            .iter()
            .map(|(&mark, &oid)| (mark, oid))
            .collect();
        marks::write(&path, &commits)?;
    }
    if engine.options.use_done_feature {
        engine.write(b"done\n")?;
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_default_to_upstream_modes() {
        let options = Options::default();
        assert_eq!(options.signed_tag_mode, SignMode::Abort);
        assert_eq!(options.signed_commit_mode, SignMode::Strip);
        assert_eq!(options.tag_of_filtered_mode, TagOfFilteredMode::Abort);
        assert_eq!(options.reencode_mode, ReencodeMode::Abort);
    }
}
