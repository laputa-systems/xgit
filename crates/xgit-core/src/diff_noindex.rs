//! `git diff --no-index`: compare paths without a repository.
//! Ported from upstream `diff-no-index.c`.

use std::ffi::OsStr;
use std::fs;
use std::io::Read as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use crate::diff::{self, DiffEnv, FilePair, FileSpec, Options};
use crate::diffcore;
use crate::environment::Environment;
use crate::error::errno_text;
use crate::object::{self, ObjectKind};
use crate::odb::Notices;
use crate::oid::{HashKind, Oid};
use crate::pathspec::{self, Global, Magic, ParseFlags, ParseOptions, Pathspec};
use crate::tree::Mode;
use crate::{Error, Result};

const S_IFMT: u32 = 0o170_000;
const S_IFDIR: u32 = 0o040_000;
const S_IFIFO: u32 = 0o010_000;

const STDIN: &[u8] = b"-";

/// How a side is filled instead of read from the object database. Upstream `enum special`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Special {
    None,
    Stdin,
    Pipe,
}

/// One side of the comparison as the walk sees it: absent when the path is `None`.
#[derive(Clone, Debug)]
struct Side {
    path: Option<Vec<u8>>,
    mode: u32,
    special: Special,
}

impl Side {
    fn absent() -> Self {
        Self { path: None, mode: 0, special: Special::None }
    }

    fn is_dir(&self) -> bool {
        self.mode & S_IFMT == S_IFDIR
    }

    fn is_valid(&self) -> bool {
        self.mode != 0
    }
}

/// Upstream `append_basename`.
fn append_basename(dir: &[u8], file: &[u8]) -> Vec<u8> {
    let mut out = dir.to_vec();
    while out.last() == Some(&b'/') {
        out.pop();
    }
    out.push(b'/');
    let base = match file.iter().rposition(|&byte| byte == b'/') {
        Some(at) => &file[at + 1..],
        None => file,
    };
    out.extend_from_slice(base);
    out
}

fn stat_mode(path: &[u8]) -> Option<u32> {
    fs::metadata(Path::new(OsStr::from_bytes(path))).ok().map(|metadata| metadata.mode())
}

/// Upstream `fixup_paths`: DWIMs `diff D F` into `diff D/F F`. Returns whether both paths are
/// directories.
pub fn fixup_paths(paths: &mut [Vec<u8>; 2]) -> Result<bool> {
    let mut isdir = [false; 2];
    let mut ispipe = [false; 2];
    for (index, path) in paths.iter().enumerate() {
        if path.as_slice() == STDIN {
            continue;
        }
        if let Some(mode) = stat_mode(path) {
            isdir[index] = mode & S_IFMT == S_IFDIR;
            ispipe[index] = mode & S_IFMT == S_IFIFO;
        }
    }
    let stdin = [paths[0].as_slice() == STDIN, paths[1].as_slice() == STDIN];
    if (stdin[0] && isdir[1]) || (isdir[0] && stdin[1]) {
        return Err(Error::fatal("cannot compare stdin to a directory"));
    }
    if (isdir[0] && ispipe[1]) || (ispipe[0] && isdir[1]) {
        return Err(Error::fatal("cannot compare a named pipe to a directory"));
    }
    if isdir[0] && isdir[1] {
        return Ok(true);
    }
    if isdir[0] {
        paths[0] = append_basename(&paths[0], &paths[1]);
    } else if isdir[1] {
        paths[1] = append_basename(&paths[1], &paths[0]);
    }
    Ok(false)
}

fn read_file_error(path: &[u8], error: &std::io::Error) -> Error {
    let mut text = b"error while reading from '".to_vec();
    text.extend_from_slice(path);
    text.extend_from_slice(b"': ");
    text.extend_from_slice(errno_text(error).as_bytes());
    Error::Fatal(text)
}

struct Walk<'a, 'b> {
    options: &'a mut Options,
    hash: HashKind,
    pathspec: Option<&'b Pathspec>,
    notices: &'a Notices,
    pairs: Vec<FilePair>,
    failed: bool,
}

impl Walk<'_, '_> {
    /// Upstream `get_mode`. `None` when the path cannot be accessed.
    fn mode_of(&self, path: Option<&[u8]>, want_special: bool) -> Option<(u32, Special)> {
        let Some(path) = path else { return Some((0, Special::None)) };
        if path == b"/dev/null" {
            return Some((0, Special::None));
        }
        if path == STDIN {
            return Some((0o100_644, Special::Stdin));
        }
        let metadata = fs::symlink_metadata(Path::new(OsStr::from_bytes(path))).ok()?;
        let mut mode = metadata.mode();
        let mut special = Special::None;
        if want_special {
            let is_fifo = mode & S_IFMT == S_IFIFO;
            let link_to_fifo = mode & S_IFMT == 0o120_000
                && fs::metadata(Path::new(OsStr::from_bytes(path)))
                    .is_ok_and(|target| target.mode() & S_IFMT == S_IFIFO);
            if is_fifo || link_to_fifo {
                mode = 0o100_644;
                special = Special::Pipe;
            }
        }
        Some((mode, special))
    }

    /// Upstream `noindex_filespec`: the filespec for one side. Content is read into the
    /// options under its blob id, because these files have no object in any database.
    fn filespec(&mut self, side: &Side) -> Result<FileSpec> {
        if !side.is_valid() {
            return Ok(FileSpec::absent(b"/dev/null".to_vec(), self.hash));
        }
        let name = side.path.clone().unwrap_or_else(|| b"/dev/null".to_vec());
        let canonical = Mode::from_bits(side.mode as u16);
        let data = match side.special {
            Special::Stdin => {
                let mut data = Vec::new();
                std::io::stdin()
                    .lock()
                    .read_to_end(&mut data)
                    .map_err(|error| Error::fatal(format!("error while reading from stdin: {}", errno_text(&error))))?;
                data
            }
            Special::Pipe => {
                let path = Path::new(OsStr::from_bytes(&name));
                fs::read(path).map_err(|error| read_file_error(&name, &error))?
            }
            Special::None => {
                let path = Path::new(OsStr::from_bytes(&name));
                if canonical == Mode::SYMLINK {
                    let target = fs::read_link(path)
                        .map_err(|error| Error::io("readlink", path, &error))?;
                    target.as_os_str().as_bytes().to_vec()
                } else {
                    fs::read(path).map_err(|error| Error::io("open", path, &error))?
                }
            }
        };
        let oid = match side.special {
            Special::None => object::hash_object(self.hash, ObjectKind::Blob, &data)?,
            Special::Stdin | Special::Pipe => Oid::null(self.hash),
        };
        self.options
            .remember_content(&name, data, (side.special == Special::None).then_some(oid));
        let _ = oid;
        let mut spec = FileSpec::present(name, canonical, Oid::null(self.hash));
        spec.oid_valid = false;
        Ok(spec)
    }

    fn could_not_access(&mut self, path: &[u8]) {
        self.failed = true;
        let mut text = b"Could not access '".to_vec();
        text.extend_from_slice(path);
        text.push(b'\'');
        self.notices.error(text);
    }

    fn push_pair(&mut self, one: FileSpec, two: FileSpec) {
        let mut pair = FilePair::new(one, two);
        if self.options.reverse {
            std::mem::swap(&mut pair.one, &mut pair.two);
        }
        self.pairs.push(pair);
    }

    /// Upstream `queue_diff`: compare two sides, recursing into directories. `match1` and
    /// `match2` are the paths from each compared root for pathspec matching.
    fn queue(
        &mut self,
        side1: Side,
        side2: Side,
        recursing: bool,
        match1: &[u8],
        match2: &[u8],
    ) -> Result<()> {
        let mut side1 = side1;
        let mut side2 = side2;
        if side1.is_valid() && side2.is_valid() && side1.is_dir() != side2.is_dir() {
            if side1.is_dir() {
                let absent = self.filespec(&Side::absent())?;
                let present = self.filespec(&side2)?;
                side2 = Side::absent();
                self.push_pair(absent, present);
            } else {
                let present = self.filespec(&side1)?;
                let absent = self.filespec(&Side::absent())?;
                side1 = Side::absent();
                self.push_pair(present, absent);
            }
        }
        if !side1.is_dir() && !side2.is_dir() {
            if self.options.reverse {
                std::mem::swap(&mut side1, &mut side2);
            }
            let one = self.filespec(&side1)?;
            let two = self.filespec(&side2)?;
            self.pairs.push(FilePair::new(one, two));
            return Ok(());
        }
        let entries1 = match side1.path.as_deref() {
            Some(path) if side1.is_dir() => self.directory_contents(path, match1),
            _ => Vec::new(),
        };
        let entries2 = match side2.path.as_deref() {
            Some(path) if side2.is_dir() => self.directory_contents(path, match2),
            _ => Vec::new(),
        };
        let mut buffer1 = side1.path.clone().unwrap_or_default();
        if !buffer1.is_empty() && buffer1.last() != Some(&b'/') {
            buffer1.push(b'/');
        }
        let mut buffer2 = side2.path.clone().unwrap_or_default();
        if !buffer2.is_empty() && buffer2.last() != Some(&b'/') {
            buffer2.push(b'/');
        }
        let mut i1 = 0usize;
        let mut i2 = 0usize;
        while i1 < entries1.len() || i2 < entries2.len() {
            let comp: i32 = match (entries1.get(i1), entries2.get(i2)) {
                (None, Some(_)) => 1,
                (Some(_), None) => -1,
                (Some(a), Some(b)) => match a.cmp(b) {
                    std::cmp::Ordering::Less => -1,
                    std::cmp::Ordering::Equal => 0,
                    std::cmp::Ordering::Greater => 1,
                },
                (None, None) => break,
            };
            let mut n1 = None;
            if comp <= 0 {
                let mut full = buffer1.clone();
                full.extend_from_slice(&entries1[i1]);
                i1 += 1;
                n1 = Some(full);
            }
            let mut n2 = None;
            if comp >= 0 {
                let mut full = buffer2.clone();
                full.extend_from_slice(&entries2[i2]);
                i2 += 1;
                n2 = Some(full);
            }
            let _ = recursing;
            let s1 = self.side_for(n1.as_deref(), false);
            let s2 = self.side_for(n2.as_deref(), false);
            let mut child1 = match1.to_vec();
            if n1.is_some() {
                child1.extend_from_slice(entries1.get(i1 - 1).map(Vec::as_slice).unwrap_or_default());
                child1.push(b'/');
            }
            let mut child2 = match2.to_vec();
            if n2.is_some() {
                child2.extend_from_slice(entries2.get(i2 - 1).map(Vec::as_slice).unwrap_or_default());
                child2.push(b'/');
            }
            self.queue(s1, s2, true, &child1, &child2)?;
            if self.failed {
                return Ok(());
            }
        }
        Ok(())
    }

    fn side_for(&self, path: Option<&[u8]>, want_special: bool) -> Side {
        match path {
            None => Side::absent(),
            Some(path) => match self.mode_of(Some(path), want_special) {
                Some((mode, special)) => Side { path: Some(path.to_vec()), mode, special },
                None => Side::absent(),
            },
        }
    }

    /// Upstream `read_directory_contents`: the sorted names of a directory, filtered by the
    /// pathspec when there is one. `match_prefix` is the path of `path` from its compared root.
    fn directory_contents(&mut self, path: &[u8], match_prefix: &[u8]) -> Vec<Vec<u8>> {
        let mut names = Vec::new();
        let directory = Path::new(OsStr::from_bytes(path));
        let read = match fs::read_dir(directory) {
            Ok(read) => read,
            Err(_) => {
                let mut text = b"Could not open directory ".to_vec();
                text.extend_from_slice(path);
                self.notices.error(text);
                self.failed = true;
                return names;
            }
        };
        for entry in read {
            let Ok(entry) = entry else { continue };
            let name = entry.file_name().as_bytes().to_vec();
            if name == b"." || name == b".." {
                continue;
            }
            if let Some(pathspec) = self.pathspec {
                let mut full = match_prefix.to_vec();
                full.extend_from_slice(&name);
                let is_dir = fs::metadata(entry.path()).is_ok_and(|metadata| metadata.is_dir());
                let matched = if is_dir {
                    pathspec.match_leading_pathspec(&full, 0, None, true)
                } else {
                    pathspec.match_pathspec(&full, 0, None, false)
                };
                if !matched.is_matched() {
                    continue;
                }
            }
            names.push(name);
        }
        names.sort();
        names.dedup();
        names
    }
}

/// What a `--no-index` run needs beyond the parsed options.
pub struct Request<'a> {
    pub options: &'a mut Options,
    pub environment: &'a Environment,
    pub paths: &'a [Vec<u8>],
    pub implicit: bool,
}

/// Parses the pathspecs that limit a directory comparison against another directory.
pub fn parse_pathspecs(environment: &Environment, selectors: &[Vec<u8>]) -> Result<Pathspec> {
    let arguments: Vec<&[u8]> = selectors.iter().map(Vec::as_slice).collect();
    let parse_options = ParseOptions {
        flags: ParseFlags { prefer_full: true, ..Default::default() },
        globals: Global::from_environment(environment)?,
        prefix: None,
        work_tree: None,
        git_dir: None,
    };
    pathspec::Pathspec::parse(&parse_options, Magic::FROM_TOP | Magic::ATTR, &arguments)
}

/// The usage text of `git diff --no-index`.
pub const USAGE: &[u8] = b"git diff --no-index [<options>] <path> <path> [<pathspec>...]";

/// Upstream `diff_no_index`: queues the differences between `paths[0]` and `paths[1]`, runs
/// diffcore and flushes the result. Returns the exit status.
pub fn run(
    request: Request<'_>,
    env: &DiffEnv<'_>,
    out: &mut Vec<u8>,
) -> Result<u8> {
    let Request { options, environment, paths, implicit } = request;
    if paths.len() < 2 {
        if implicit {
            env.odb
                .notices()
                .warning("Not a git repository. Use --no-index to compare two paths outside a working tree");
        }
        return Err(no_index_usage());
    }
    let mut pair = [paths[0].clone(), paths[1].clone()];
    let both_dirs = fixup_paths(&mut pair)?;
    let selectors = &paths[2..];
    let pathspec = if both_dirs {
        if selectors.is_empty() {
            None
        } else {
            Some(parse_pathspecs(environment, selectors)?)
        }
    } else {
        if !selectors.is_empty() {
            env.odb.notices().warning(
                "Limiting comparison with pathspecs is only supported if both paths are directories.",
            );
            return Err(no_index_usage());
        }
        None
    };
    options.skip_stat_unmatch = true;
    if options.output_format == 0 {
        options.output_format = diff::DIFF_FORMAT_PATCH;
    }
    options.relative_name = true;
    options.finalize(env.odb.hash(), env.config)?;
    options.exit_with_status = true;
    let hash = env.odb.hash();
    let mut walk = Walk {
        options,
        hash,
        pathspec: pathspec.as_ref(),
        notices: env.odb.notices(),
        pairs: Vec::new(),
        failed: false,
    };
    let s1 = walk.side_for(Some(&pair[0]), true);
    if !s1.is_valid() && pair[0] != b"/dev/null" && pair[0] != STDIN {
        walk.could_not_access(&pair[0]);
    } else {
        let s2 = walk.side_for(Some(&pair[1]), true);
            if !s2.is_valid() && pair[1] != b"/dev/null" && pair[1] != STDIN {
                walk.could_not_access(&pair[1]);
            } else {
                walk.queue(s1, s2, false, &[], &[])?;
            }
    }
    if walk.failed {
        return Ok(1);
    }
    let mut pairs = std::mem::take(&mut walk.pairs);
    options.set_mnemonic_prefix(b"1/", b"2/");
    diffcore::standard(options, &mut pairs, env.odb)?;
    diff::flush(options, &pairs, env, out)?;
    let mut status = 0u8;
    if options.exit_with_status && options.has_changes {
        status |= 1;
    }
    if options.output_format & diff::DIFF_FORMAT_CHECKDIFF != 0 && options.check_failed {
        status |= 2;
    }
    Ok(status)
}

fn no_index_usage() -> Error {
    let mut text = b"usage: ".to_vec();
    text.extend_from_slice(USAGE);
    text.push(b'\n');
    Error::Usage { text, requested: false }
}
