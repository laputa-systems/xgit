//! `git fast-import`: read a fast-import stream from standard input and write its objects
//! and refs, ported from upstream `builtin/fast-import.c`.

mod changes;
mod command;
mod commit;
mod input;
mod options;
mod parse;
mod refs;
mod sign;
mod store;
mod tree;

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crate::environment::Environment;
use crate::odb::Odb;
use crate::oid::{HashKind, Oid};
use crate::refs::Refs;
use crate::repository::Repository;
use crate::Result;

use input::Input;
pub use options::Options;
use store::{LastObject, ObjectRecord, PackBuilder};
pub use options::SignMode;
use tree::Entry;

pub(crate) const MAX_PACK_ID: u32 = 65_535;

#[derive(Clone, Debug)]
pub(super) struct Branch {
    pub(super) name: Vec<u8>,
    pub(super) tree: Entry,
    pub(super) oid: Option<Oid>,
    pub(super) last_commit: u64,
    pub(super) num_notes: u64,
    pub(super) active: bool,
    pub(super) delete: bool,
    pub(super) pack_id: u32,
}

impl Branch {
    fn new(name: Vec<u8>) -> Self {
        Self {
            name,
            tree: Entry::root(),
            oid: None,
            last_commit: 0,
            num_notes: 0,
            active: false,
            delete: false,
            pack_id: MAX_PACK_ID,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Tag {
    pub(super) name: Vec<u8>,
    pub(super) oid: Oid,
    pub(super) pack_id: u32,
}

/// Everything the engine reads and writes besides the stream itself.
pub struct FastImportContext<'a> {
    pub environment: &'a Environment,
    pub repository: &'a Repository,
    pub refs: &'a Refs,
    pub odb: &'a Odb,
    pub directory: &'a Path,
    pub input: &'a mut dyn Read,
    pub output: &'a mut dyn Write,
    pub error_output: &'a mut dyn Write,
}

impl fmt::Debug for FastImportContext<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FastImportContext")
            .field("directory", &self.directory)
            .finish_non_exhaustive()
    }
}

pub type Arguments<'a> = dyn FnMut(&mut Options) -> Result<()> + 'a;

pub(crate) struct Engine<'a> {
    pub(super) environment: &'a Environment,
    pub(super) repository: &'a Repository,
    pub(super) refs: &'a Refs,
    pub(super) odb: &'a Odb,
    pub(super) hash: HashKind,
    pub(super) directory: PathBuf,
    pub(super) options: Options,
    pub(super) input: Input<'a>,
    pub(super) stdout: &'a mut dyn Write,
    pub(super) stderr: &'a mut dyn Write,
    pub(super) parse_arguments: Option<&'a mut Arguments<'a>>,
    pub(super) objects: HashMap<Oid, ObjectRecord>,
    pub(super) marks: BTreeMap<u64, Oid>,
    pub(super) marks_set_count: u64,
    pub(super) pack: PackBuilder,
    pub(super) pack_id: u32,
    pub(super) keep_files: Vec<PathBuf>,
    pub(super) branches: BTreeMap<Vec<u8>, Branch>,
    pub(super) tags: Vec<Tag>,
    pub(super) command_buf: Vec<u8>,
    pub(super) unread_command: bool,
    pub(super) stdin_eof: bool,
    pub(super) seen_data_command: bool,
    pub(super) next_mark: u64,
    pub(super) object_count_by_type: [u64; 4],
    pub(super) duplicate_count: [u64; 4],
    pub(super) delta_count: [u64; 4],
    pub(super) delta_attempts: [u64; 4],
    pub(super) branch_count: u64,
    pub(super) branch_load_count: u64,
    pub(super) alloc_count: u64,
    pub(super) failure: bool,
    pub(super) checkpoint_requested: bool,
    pub(super) sub_oid_map: HashMap<Oid, Oid>,
    pub(super) query_file: Option<(i32, File)>,
    pub(super) last_blob: LastObject,
}

pub fn run(
    context: FastImportContext<'_>,
    mut options: Options,
    parse_arguments: &mut Arguments<'_>,
    early_allow_unsafe: bool,
) -> Result<u8> {
    options.set_early_unsafe(early_allow_unsafe);
    let hash = context.odb.hash();
    let directory = context.directory.to_owned();
    let input = Input::new(context.input);
    let mut engine = Engine {
        environment: context.environment,
        repository: context.repository,
        refs: context.refs,
        odb: context.odb,
        hash,
        directory,
        options,
        input,
        stdout: context.output,
        stderr: context.error_output,
        parse_arguments: Some(parse_arguments),
        objects: HashMap::new(),
        marks: BTreeMap::new(),
        marks_set_count: 0,
        pack: PackBuilder::new(),
        pack_id: 0,
        keep_files: Vec::new(),
        branches: BTreeMap::new(),
        tags: Vec::new(),
        command_buf: Vec::new(),
        unread_command: false,
        stdin_eof: false,
        seen_data_command: false,
        next_mark: 0,
        object_count_by_type: [0; 4],
        duplicate_count: [0; 4],
        delta_count: [0; 4],
        delta_attempts: [0; 4],
        branch_count: 0,
        branch_load_count: 0,
        alloc_count: 0,
        failure: false,
        checkpoint_requested: false,
        sub_oid_map: HashMap::new(),
        query_file: None,
        last_blob: LastObject::default(),
    };
    let result = engine.run_stream();
    if result.is_err() {
        engine.unkeep_all_packs();
    }
    result
}
