use std::ffi::OsStr;
use std::fs;
use std::path::Path;

use super::verify::{Verdict, check_path};
use super::*;
use crate::config::Config;
use crate::error::Error;
use crate::cache_tree::{Answer, CacheTree, WriteFlags};
use crate::lockfile::Lock;
use crate::loose::Writer;
use crate::object::ObjectKind;
use crate::odb::tests::Fixture;
use crate::odb::{Notice, Notices, Odb};
use crate::Result;
use crate::untracked_cache::{DirNode, UntrackedCache};

/// Serializes entries given as path, stage, mode and extended flags, in the given order.
pub(crate) struct Builder {
    pub version: u32,
    pub hash: HashKind,
    pub entries: Vec<(Vec<u8>, u16, Mode, u16, Oid)>,
    pub extensions: Vec<u8>,
}

impl Builder {
    pub(crate) fn new(version: u32, hash: HashKind) -> Self {
        Self { version, hash, entries: Vec::new(), extensions: Vec::new() }
    }

    pub(crate) fn add(mut self, path: &str, stage: u16, mode: Mode, oid: Oid) -> Self {
        self.entries.push((path.as_bytes().to_vec(), stage, mode, 0, oid));
        self
    }

    fn body(&self) -> Vec<u8> {
        let mut out = b"DIRC".to_vec();
        out.extend_from_slice(&self.version.to_be_bytes());
        out.extend_from_slice(&u32::try_from(self.entries.len()).unwrap().to_be_bytes());
        let mut previous: &[u8] = b"";
        for (path, stage, mode, more, oid) in &self.entries {
            let start = out.len();
            for field in [1, 2, 3, 4, 5, 6, u32::from(mode.bits()), 7, 8, 9] {
                out.extend_from_slice(&u32::to_be_bytes(field));
            }
            out.extend_from_slice(oid.as_raw());
            let length = u16::try_from(path.len().min(0xfff)).unwrap();
            let extended = if *more == 0 { 0 } else { EXTENDED };
            out.extend_from_slice(&(length | stage << 12 | extended).to_be_bytes());
            if *more != 0 {
                out.extend_from_slice(&more.to_be_bytes());
            }
            if self.version == 4 {
                let shared = path.iter().zip(previous).take_while(|(a, b)| a == b).count();
                let strip = previous.len() - shared;
                assert!(strip < 128);
                out.push(u8::try_from(strip).unwrap());
                out.extend_from_slice(&path[shared..]);
                out.push(0);
            } else {
                out.extend_from_slice(path);
                out.push(0);
                while !(out.len() - start).is_multiple_of(8) {
                    out.push(0);
                }
            }
            previous = path;
        }
        out.extend_from_slice(&self.extensions);
        out
    }

    pub(crate) fn build(&self) -> Vec<u8> {
        sealed(self.body(), self.hash)
    }
}

fn sealed(mut body: Vec<u8>, hash: HashKind) -> Vec<u8> {
    let mut hasher = hash.hasher();
    hasher.update(&body);
    body.extend_from_slice(hasher.finish().unwrap().as_raw());
    body
}

fn parse(data: &[u8], hash: HashKind) -> Result<Index> {
    Index::parse(Path::new("index"), data, hash, &Notices::default())
}

fn id(hash: HashKind) -> Oid {
    Oid::from_raw(hash, &vec![3; hash.raw_len()]).unwrap()
}

fn sample(version: u32, hash: HashKind) -> Builder {
    let long = "x".repeat(5000);
    let mut builder = Builder::new(version, hash)
        .add("a", 0, Mode::FILE, id(hash))
        .add("dir/both", 1, Mode::FILE, id(hash))
        .add("dir/both", 2, Mode::EXECUTABLE, id(hash))
        .add("dir/both", 3, Mode::SYMLINK, id(hash))
        .add(&format!("dir/{long}"), 0, Mode::GITLINK, id(hash));
    if version > 2 {
        builder.entries[0].3 = SKIP_WORKTREE;
    }
    builder.extensions = b"TREE\0\0\0\x02hiEXTR\0\0\0\0".to_vec();
    builder
}

#[test]
fn every_version_and_hash_reads_back() {
    for hash in [HashKind::Sha1, HashKind::Sha256] {
        for version in [2, 3, 4] {
            let notices = Notices::default();
            let data = sample(version, hash).build();
            let index = Index::parse(Path::new("index"), &data, hash, &notices).unwrap();
            assert_eq!((index.version(), index.entries().len()), (version, 5));
            let first = &index.entries()[0];
            assert_eq!((first.stat.size, first.stat.modified, first.stat.user), (9, (3, 4), 7));
            assert_eq!(first.skip_worktree, version > 2);
            assert_eq!(index.stages(b"dir/both").unwrap().len(), 3);
            let ours = index.find(b"dir/both", Stage::Ours).unwrap().unwrap();
            assert_eq!((ours.mode, ours.oid), (Mode::EXECUTABLE, id(hash)));
            assert_eq!(index.find(b"dir/both", Stage::Merged), Ok(None));
            assert_eq!(index.find(b"dir", Stage::Merged), Ok(None));
            assert_eq!(index.entries()[4].path.len(), 5004);
            assert_eq!(index.extension(*b"TREE"), Some(&b"hi"[..]));
            assert_eq!(notices.take(), [Notice::Plain(b"ignoring EXTR extension".to_vec())]);
        }
    }
}

#[test]
fn a_wrong_checksum_is_refused_and_a_null_one_is_not_checked() {
    for hash in [HashKind::Sha1, HashKind::Sha256] {
        let mut data = sample(2, hash).build();
        let end = data.len() - hash.raw_len();
        data[end] ^= 1;
        assert_eq!(parse(&data, hash).unwrap_err(), Error::fatal("index file corrupt"));
        data[end..].fill(0);
        assert_eq!(parse(&data, hash).unwrap().entries().len(), 5);
    }
}

#[test]
fn truncated_files_are_errors_at_every_length() {
    let hash = HashKind::Sha1;
    for version in [2, 4] {
        let mut builder = sample(version, hash);
        builder.entries.pop();
        let body = builder.body();
        let between_extensions = [body.len() - builder.extensions.len(), body.len() - 8];
        for length in 0..body.len() {
            let cut = sealed(body[..length].to_vec(), hash);
            assert_eq!(parse(&cut, hash).is_ok(), between_extensions.contains(&length), "{length}");
        }
    }
    assert_eq!(parse(b"DIRC", hash).unwrap_err(), Error::fatal("index: index file smaller than expected"));
}

#[test]
fn hostile_content_is_refused() {
    let hash = HashKind::Sha1;
    let id = id(hash);
    let failure = |builder: Builder| parse(&builder.build(), hash).unwrap_err();
    let order = |builder: Builder| parse(&builder.build(), hash).unwrap().verify_order().unwrap_err();
    let new = |version| Builder::new(version, hash);
    let file = Mode::FILE;
    assert_eq!(failure(new(5)), Error::fatal("index file corrupt"));
    assert_eq!(
        order(new(2).add("b", 0, file, id).add("a", 0, file, id)),
        Error::fatal("unordered stage entries in index")
    );
    assert_eq!(
        order(new(2).add("a", 0, file, id).add("a", 1, file, id)),
        Error::fatal("multiple stage entries for merged file 'a'")
    );
    assert_eq!(
        order(new(2).add("a", 2, file, id).add("a", 1, file, id)),
        Error::fatal("unordered stage entries for 'a'")
    );
    parse(&new(2).add("a", 0, file, id).add("a", 1, file, id).build(), hash).unwrap();
    let with = |extensions: &[u8]| Builder { extensions: extensions.to_vec(), ..new(2) };
    assert_eq!(failure(with(b"zzzz\0\0\0\0")), Error::fatal("index file corrupt"));
    assert_eq!(failure(with(b"TREE\xff\xff\xff\xff")), Error::fatal("index file corrupt"));
    let link = [&b"link\0\0\0\x14"[..], &[1; 20]].concat();
    assert!(matches!(failure(with(&link)), Error::Fatal(_)));

    let mut unknown = new(3).add("a", 0, file, id);
    unknown.entries[0].3 = 1;
    assert_eq!(failure(unknown), Error::fatal("unknown index entry format 0x00010000"));

    let mut body = new(4).add("a", 0, file, id).body();
    let strip = body.len() - 3;
    body[strip] = 9;
    let error = parse(&sealed(body, hash), hash).unwrap_err();
    assert_eq!(error, Error::fatal("malformed name field in the index, near path ''"));

    let mut many = new(2).body();
    many[8..12].copy_from_slice(&u32::MAX.to_be_bytes());
    assert_eq!(parse(&sealed(many, hash), hash).unwrap_err(), Error::fatal("index file corrupt"));
}

#[test]
fn paths_inside_a_sparse_directory_are_refused() {
    let hash = HashKind::Sha1;
    let mut builder = Builder::new(3, hash)
        .add("a", 0, Mode::FILE, id(hash))
        .add("dir/", 0, Mode::DIRECTORY, id(hash));
    builder.extensions = b"sdir\0\0\0\0".to_vec();
    let index = parse(&builder.build(), hash).unwrap();
    assert!(index.is_sparse());
    assert!(matches!(index.find(b"dir/x", Stage::Merged), Err(Error::Unsupported(_))));
    assert_eq!(index.find(b"e", Stage::Merged), Ok(None));
}

const HASHES: [HashKind; 2] = [HashKind::Sha1, HashKind::Sha256];
const ADD: AddOptions = AddOptions { add: true, replace: false };
const REPLACE: AddOptions = AddOptions { add: true, replace: true };

fn settings() -> Settings {
    Settings::from_config(&Config::default()).unwrap()
}

fn entry(path: &str, stage: Stage, hash: HashKind) -> Entry {
    Entry::new(path.into(), stage, Mode::FILE, id(hash))
}

fn paths(index: &Index) -> Vec<String> {
    let show = |entry: &Entry| format!("{}:{}", String::from_utf8_lossy(&entry.path), entry.stage as u8);
    index.entries().iter().map(show).collect()
}

fn policy(fixture: &Fixture) -> Result<WritePolicy<'_>> {
    WritePolicy::load(&fixture.repository, &fixture.environment, OsStr::new(""), &Notices::default())
}

fn encode(index: &mut Index, fixture: &Fixture, odb: &Odb) -> Result<Vec<u8>> {
    let worktree = Worktree::open(&fixture.repository, &fixture.environment, odb).unwrap();
    index.encode(&policy(fixture).unwrap(), &worktree, odb.notices())
}

/// Adds a worktree file as `update-index --add` does.
fn add_file(index: &mut Index, worktree: &Worktree<'_>, path: &str) {
    let meta = worktree.lstat(path.as_bytes()).unwrap();
    let oid = worktree.hash_file(index, path.as_bytes(), &meta, Storage::Write).unwrap();
    let entry = worktree.entry(path.as_bytes(), worktree.mode(None, &meta), oid, &meta);
    assert_eq!(index.add(entry, ADD, worktree.settings()), Ok(true));
}

#[test]
fn what_is_written_reads_back_and_a_changed_entry_drops_the_cache_tree() {
    for hash in HASHES {
        for (version, threads) in [(2, 1), (3, 1), (4, 1), (2, 3), (4, 3)] {
            let mut fixture = Fixture::new("index-write", hash);
            fixture.configure(&format!("[index]\n\tthreads = {threads}\n"));
            let odb = fixture.odb();
            let mut index = parse(&sample(version, hash).build(), hash).unwrap();
            let data = encode(&mut index, &fixture, &odb).unwrap();
            let again = parse(&data, hash).unwrap();
            assert_eq!(again, index, "version {version}, {threads} threads");
            assert_eq!(again.extension(CACHE_TREE), Some(&b"hi"[..]));
            let has = |signature: &[u8]| data.windows(4).any(|window| window == signature);
            assert_eq!((has(b"EOIE"), has(b"IEOT")), (threads != 1, threads != 1));

            assert_eq!(index.add(entry("a", Stage::Merged, hash), ADD, &settings()), Ok(true));
            assert_eq!((index.extension(CACHE_TREE), index.is_changed()), (None, true));
            let changes: [fn(&mut Index) -> bool; 3] = [
                |index| index.set_flag(b"a", Flag::AssumeValid, true),
                |index| index.set_executable(b"a", true),
                |index| index.remove(b"a").is_ok(),
            ];
            for change in changes {
                let mut index = again.clone();
                assert!(change(&mut index) && index.is_changed());
                assert_eq!(index.extension(CACHE_TREE), None);
            }
        }
    }
}

#[test]
fn a_changed_entry_invalidates_only_the_cache_tree_of_its_own_path() {
    let hash = HashKind::Sha1;
    let fixture = Fixture::new("index-cache-tree-path", hash);
    let odb = fixture.odb();
    let blob = fixture.put(ObjectKind::Blob, b"x");
    let build = |paths: &[&str]| {
        let mut builder = Builder::new(2, hash);
        for path in paths {
            builder = builder.add(path, 0, Mode::FILE, blob);
        }
        parse(&builder.build(), hash).unwrap()
    };
    let writer = Writer::open(&odb, &fixture.repository.config, &fixture.environment).unwrap();
    let mut index = build(&["dir1/a", "dir2/b", "top"]);
    let answer = crate::cache_tree::write_tree(&mut index, &odb, &writer, WriteFlags::default(), None);
    assert!(matches!(answer, Ok(Answer::Tree(_))));
    let tree = |index: &Index| {
        let data = index.extension(CACHE_TREE).unwrap();
        CacheTree::read(data, hash).unwrap().unwrap()
    };
    let valid = tree(&index);
    assert!(valid.entry_count() >= 0 && valid.find(b"dir2/").is_some_and(|dir| dir.entry_count() >= 0));

    let mut added = index.clone();
    assert_eq!(added.add(entry("dir1/new", Stage::Merged, hash), ADD, &settings()), Ok(true));
    let after = tree(&added);
    assert!(after.entry_count() < 0);
    assert!(after.find(b"dir1/").is_some_and(|dir| dir.entry_count() < 0));
    assert!(after.find(b"dir2/").is_some_and(|dir| dir.entry_count() >= 0));

    let changes: [fn(&mut Index); 3] = [
        |index| assert!(index.remove(b"dir2/b").is_ok()),
        |index| assert!(index.set_flag(b"dir2/b", Flag::AssumeValid, true)),
        |index| assert!(index.set_executable(b"dir2/b", true)),
    ];
    for change in changes {
        let mut index = build(&["dir1/a", "dir2/b", "top"]);
        let answer = crate::cache_tree::write_tree(&mut index, &odb, &writer, WriteFlags::default(), None);
        assert!(matches!(answer, Ok(Answer::Tree(_))));
        change(&mut index);
        let after = tree(&index);
        assert!(after.entry_count() < 0);
        assert!(after.find(b"dir2/").is_some_and(|dir| dir.entry_count() < 0));
        assert!(after.find(b"dir1/").is_some_and(|dir| dir.entry_count() >= 0));
    }
}

#[test]
fn a_file_and_a_directory_exclude_each_other_within_a_stage() {
    let hash = HashKind::Sha1;
    let mut index = Index::empty(hash);
    for path in ["a", "a-b", "d/e/f", "d/x"] {
        assert_eq!(index.add(entry(path, Stage::Merged, hash), ADD, &settings()), Ok(true));
    }
    assert_eq!(index.add(entry("new", Stage::Merged, hash), AddOptions::default(), &settings()), Ok(false));
    for path in ["a/b", "d/e", "d"] {
        let text = format!("'{path}' appears as both a file and as a directory");
        assert_eq!(index.add(entry(path, Stage::Merged, hash), ADD, &settings()), Err(Error::failed(text)));
    }
    assert_eq!(index.add(entry("a/b", Stage::Theirs, hash), ADD, &settings()), Ok(true));
    assert_eq!(index.add(entry("a/b/c", Stage::Merged, hash), REPLACE, &settings()), Ok(true));
    assert_eq!(index.add(entry("d", Stage::Merged, hash), REPLACE, &settings()), Ok(true));
    assert_eq!(paths(&index), ["a-b:0", "a/b:3", "a/b/c:0", "d:0"]);
}

#[test]
fn a_resolved_conflict_is_stored_and_can_be_brought_back() {
    for hash in HASHES {
        let fixture = Fixture::new("index-undo", hash);
        let odb = fixture.odb();
        let notices = Notices::default();
        let mut index = Index::empty(hash);
        for stage in [Stage::Base, Stage::Theirs] {
            assert_eq!(index.add(entry("a", stage, hash), ADD, &settings()), Ok(true));
        }
        assert_eq!(index.add(entry("a", Stage::Merged, hash), AddOptions::default(), &settings()), Ok(true));
        let mut index = parse(&encode(&mut index, &fixture, &odb).unwrap(), hash).unwrap();
        assert_eq!(paths(&index), ["a:0"]);
        let resolved = index.resolved_conflicts().unwrap().collect::<Vec<_>>();
        assert_eq!(resolved.len(), 1);
        let (path, conflict) = resolved[0];
        assert_eq!(path, b"a");
        let file = Some((0o100644, id(hash)));
        assert_eq!(Stage::UNMERGED.map(|stage| conflict.stage(stage)), [file, None, file]);
        for path in [&b"other"[..], b"a", b"a"] {
            assert_eq!(index.unmerge(path, &settings(), &notices), Ok(()));
        }
        assert_eq!(paths(&index), ["a:1", "a:3"]);
        assert_eq!(index.resolved_conflicts().unwrap().count(), 0);
        let data = encode(&mut index, &fixture, &odb).unwrap();
        assert!(data.windows(8).any(|window| window == b"REUC\0\0\0\0"), "an empty record list stays");
        index.clear_resolve_undo();
        assert!(index.is_changed());
        assert!(!encode(&mut index, &fixture, &odb).unwrap().windows(4).any(|window| window == b"REUC"));
    }
}

#[test]
fn malformed_resolve_undo_is_reported_and_dropped() {
    let hash = HashKind::Sha1;
    let raw = [3; 20];
    let good = [&b"a\x00100644\x000\x000\0"[..], &raw].concat();
    let bad: [&[u8]; 6] = [b"a", b"a\0", b"a\x000\x000\x000\0", b"a\x009\x000\x000\0xx", b"a\0\x000\x000\0xx", &good[..30]];
    assert!(resolve_undo::parse(&good, hash).is_some_and(|records| resolve_undo::encode(&records) == good));
    for content in bad {
        let size = u32::try_from(content.len()).unwrap().to_be_bytes();
        let builder = Builder { extensions: [b"REUC", &size[..], content].concat(), ..Builder::new(2, hash) };
        let notices = Notices::default();
        let index = Index::parse(Path::new("index"), &builder.build(), hash, &notices).unwrap();
        assert_eq!(index.resolve_undo, None);
        let text = b"Index records invalid resolve-undo information".to_vec();
        assert_eq!(notices.take(), [Notice::Error(text)]);
    }
}

#[test]
fn paths_that_could_reach_the_git_directory_are_refused() {
    const FILE: u32 = 0o100_644;
    const LINK: u32 = 0o120_000;
    let strict = Settings { protect_hfs: true, protect_ntfs: true, ..settings() };
    let lax = Settings { protect_hfs: false, protect_ntfs: false, ..settings() };
    assert_eq!((settings().protect_hfs, settings().protect_ntfs), (cfg!(target_os = "macos"), true));
    let accepts = |path: &str, mode: u32| {
        (verify_path(path.as_bytes(), mode, &strict), verify_path(path.as_bytes(), mode, &lax))
    };
    for path in ["", "/a", "a/", "a//b", ".", "..", "./a", "a/../b", ".git", ".GIT/x", "a/.gIt"] {
        assert_eq!(accepts(path, FILE), (false, false), "{path}");
    }
    for path in ["...", ".gitx", ".gitmodules", "git~2", "git", "a\\b", "a:b", ".git\u{e9}", "gi7eba~1"] {
        assert_eq!(accepts(path, FILE), (true, true), "{path}");
    }
    let disguised = [
        ".g\u{200c}it", "\u{feff}.git/x", "a/.git\u{206f}", ".GI\u{202e}T", "git~1", "GIT~1/x", ".git ", ".git. ./x",
        ".git::$INDEX_ALLOCATION/x", "a\\.git\\x", "a\\git~1", ".git\\x",
    ];
    for path in disguised {
        assert_eq!(accepts(path, FILE), (false, true), "{path}");
    }
    for path in [".gitmodules", "a/.GITmodules"] {
        assert_eq!(accepts(path, LINK), (false, false), "{path}");
    }
    for path in [".gitmodules .", ".gitmodules:x", "GITMOD~4", "gi7eba~1", "GI7EB~12", "gi7~1234", ".gitmodule\u{200d}s"] {
        assert_eq!(accepts(path, LINK), (false, true), "{path}");
        assert_eq!(accepts(path, FILE), (true, true), "{path}");
    }
    for path in ["gitmod~5", "gi7eba~0", "gi7ebax1", "gi7eb"] {
        assert_eq!(accepts(path, LINK), (true, true), "{path}");
    }
    assert!(!verify_path(b".git\xff", FILE, &strict));
    assert_eq!(check_path(b"d/", 0o040_000, &strict), Verdict::DirectoryWithSlash);
    assert!(!verify_path(b"abc", FILE, &Settings { max_path_length: 2, ..strict }));
}

#[test]
fn max_path_length_is_an_unsigned_long_up_to_int_max() {
    let mut fixture = Fixture::new("index-max-path-length", HashKind::Sha1);
    let path = fixture.repository.common_dir.join("config");
    fixture.configure("[index]\nmaxPathLen=10");
    assert_eq!(Settings::from_config(&fixture.repository.config).unwrap().max_path_length, 10);
    fixture.configure("[index]\nmaxPathLen=2147483647");
    assert_eq!(Settings::from_config(&fixture.repository.config).unwrap().max_path_length, 2147483647);
    fixture.configure("[index]\nmaxPathLen=-1");
    let expected = format!(
        "bad numeric config value '-1' for 'index.maxpathlen' in file {}: invalid unit",
        path.display()
    );
    match Settings::from_config(&fixture.repository.config).unwrap_err() {
        Error::Fatal(message) => assert_eq!(String::from_utf8(message).unwrap(), expected),
        other => panic!("unexpected {other:?}"),
    }
    fixture.configure("[index]\nmaxPathLen=2147483648");
    let expected = format!(
        "value for 'index.maxpathlen' exceeds maximum of 2147483647\nfatal: bad config variable 'index.maxpathlen' in file '{}' at line 2",
        path.display()
    );
    match Settings::from_config(&fixture.repository.config).unwrap_err() {
        Error::Failed { message, status } => {
            assert_eq!((String::from_utf8(message).unwrap(), status), (expected, 128));
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn settings_for_parts_that_are_missing_are_refused_and_the_others_are_honored() {
    let accepted = [
        "[core]\nsplitIndex=true",
        "[core]\nuntrackedCache=true",
        "[core]\nfsmonitor=true",
        "[core]\nfsmonitor=/a/hook",
        "[feature]\nmanyFiles=true",
        "[feature]\nmanyFiles=true\n[core]\nuntrackedCache=keep",
    ];
    for text in accepted {
        let mut fixture = Fixture::new("index-accepted", HashKind::Sha1);
        fixture.configure(text);
        assert!(policy(&fixture).is_ok(), "{text}");
    }
    let default_version = |text: &str| {
        let mut fixture = Fixture::new("index-honored", HashKind::Sha1);
        fixture.configure(text);
        let notices = Notices::default();
        let policy = policy(&fixture).unwrap();
        (policy.default_version(&notices), policy.skip_hash, notices.take().len())
    };
    assert_eq!(default_version("[index]\nsparse=true\n[core]\nfsmonitor=\nsplitIndex=false"), (3, false, 0));
    assert_eq!(default_version("[feature]\nmanyFiles=true\n[core]\nuntrackedCache=false"), (4, true, 0));
    assert_eq!(default_version("[index]\nversion=4\nskipHash=true"), (4, true, 0));
    assert_eq!(default_version("[index]\nversion=7"), (3, false, 1));
}

#[test]
fn extensions_are_dropped_kept_or_refused_before_a_change() {
    let hash = HashKind::Sha1;
    let mut fixture = Fixture::new("index-extensions", hash);
    let with = |extension: &[u8]| {
        let builder = Builder { extensions: extension.to_vec(), ..Builder::new(2, hash) };
        parse(&builder.build(), hash).unwrap()
    };
    let keeping = policy(&fixture).unwrap();
    let mut monitored = with(b"FSMN\0\0\0\x01x");
    assert_eq!(keeping.prepare(&mut monitored), Ok(()));
    assert_eq!((monitored.extension(FSMONITOR), monitored.is_changed()), (None, true));
    let mut untracked = with(b"UNTR\0\0\0\x01x");
    assert_eq!(keeping.prepare(&mut untracked), Ok(()));
    assert!(!untracked.is_changed());
    let mut fixture_monitored = Fixture::new("index-fsmonitor", hash);
    fixture_monitored.configure("[core]\nfsmonitor=/a/hook");
    let monitoring = policy(&fixture_monitored).unwrap();
    let mut monitored = with(b"FSMN\0\0\0\x01x");
    assert_eq!(monitoring.prepare(&mut monitored), Ok(()));
    assert_eq!(
        (monitored.extension(FSMONITOR), monitored.is_changed()),
        (Some(&b"x"[..]), false)
    );
    let added = untracked.add(entry("a", Stage::Merged, hash), ADD, &settings());
    assert_eq!(added, Ok(true));
    assert_eq!(untracked.remove(b"a"), Ok(()));
    let link = [&b"link\0\0\0\x14"[..], &[0; 20]].concat();
    let mut linked = with(&link);
    assert_eq!(keeping.prepare(&mut linked), Ok(()));
    assert!(linked.is_split());
    assert_eq!(keeping.prepare(&mut with(b"sdir\0\0\0\0")), Ok(()));

    fixture.configure("[core]\nsplitIndex=false\nuntrackedCache=false");
    let dropping = policy(&fixture).unwrap();
    let mut split_linked = with(&link);
    assert_eq!(dropping.prepare(&mut split_linked), Ok(()));
    assert!(!split_linked.is_split());
    assert_eq!((split_linked.extension(SPLIT_INDEX), split_linked.is_changed()), (None, true));
    let mut untracked = untracked;
    assert_eq!(dropping.prepare(&mut untracked), Ok(()));
    assert_eq!((untracked.extension(UNTRACKED_CACHE), untracked.is_changed()), (None, true));
}

#[test]
fn split_index_writes_a_shared_base_and_round_trips() {
    for hash in HASHES {
        let mut fixture = Fixture::new("index-split", hash);
        fixture.configure("[core]\nsplitIndex=true\n[splitIndex]\nmaxPercentChange=100\n");
        let path = fixture.repository.git_dir.join("index");
        let base = {
            let odb = fixture.odb();
            let worktree = Worktree::open(&fixture.repository, &fixture.environment, &odb).unwrap();
            let split_policy = policy(&fixture).unwrap();
            let mut index = Index::empty(hash);
            for name in ["a", "b"] {
                fs::write(fixture.root().join(name), name).unwrap();
                add_file(&mut index, &worktree, name);
            }
            split_policy.prepare(&mut index).unwrap();
            assert!(index.is_split());
            let write = |index: &mut Index, policy: &WritePolicy<'_>| {
                let lock = Lock::acquire(&path, policy.lock_options()).unwrap();
                index.write(lock, policy, &worktree, odb.notices(), || panic!("not written")).unwrap();
            };
            write(&mut index, &split_policy);
            let base = index.split_base_oid().unwrap().to_string();
            assert!(fixture.repository.git_dir.join(format!("sharedindex.{base}")).exists());
            let read = Index::read(&path, hash, odb.notices()).unwrap();
            assert!(read.is_split());
            assert_eq!(read.split_base_oid().map(ToString::to_string), Some(base.clone()));
            assert_eq!(paths(&read), ["a:0", "b:0"]);

            let mut modified = read;
            fs::write(fixture.root().join("a"), "changed").unwrap();
            let meta = worktree.lstat(b"a").unwrap();
            let oid = worktree.hash_file(&modified, b"a", &meta, Storage::Write).unwrap();
            let old = modified.find(b"a", Stage::Merged).unwrap().unwrap();
            let updated = worktree.entry(b"a", worktree.mode(Some(old), &meta), oid, &meta);
            assert_eq!(modified.add(updated, REPLACE, worktree.settings()), Ok(true));
            fs::write(fixture.root().join("c"), "c").unwrap();
            add_file(&mut modified, &worktree, "c");
            write(&mut modified, &split_policy);
            let read = Index::read(&path, hash, odb.notices()).unwrap();
            assert_eq!(paths(&read), ["a:0", "b:0", "c:0"]);
            assert_eq!(read.find(b"a", Stage::Merged).unwrap().unwrap().oid, oid);
            base
        };

        fixture.configure("[core]\nsplitIndex=false\n");
        {
            let odb = fixture.odb();
            let worktree = Worktree::open(&fixture.repository, &fixture.environment, &odb).unwrap();
            let folded_policy = policy(&fixture).unwrap();
            let mut folded = Index::read(&path, hash, odb.notices()).unwrap();
            assert_eq!(folded.split_base_oid().map(ToString::to_string), Some(base));
            folded_policy.prepare(&mut folded).unwrap();
            assert!(!folded.is_split());
            let lock = Lock::acquire(&path, folded_policy.lock_options()).unwrap();
            folded.write(lock, &folded_policy, &worktree, odb.notices(), || panic!("not written")).unwrap();
            let folded = Index::read(&path, hash, odb.notices()).unwrap();
            assert!(!folded.is_split());
            assert_eq!(paths(&folded), ["a:0", "b:0", "c:0"]);
        }
    }
}

#[test]
fn split_index_keeps_replacements_equal_to_the_shared_base() {
    for hash in HASHES {
        let mut fixture = Fixture::new("index-split-keep-replacement", hash);
        fixture.configure("[core]\nsplitIndex=true\n[splitIndex]\nmaxPercentChange=100\n");
        let path = fixture.repository.git_dir.join("index");
        let odb = fixture.odb();
        let worktree = Worktree::open(&fixture.repository, &fixture.environment, &odb).unwrap();
        let split_policy = policy(&fixture).unwrap();
        let mut index = Index::empty(hash);
        for name in ["a", "b"] {
            fs::write(fixture.root().join(name), name).unwrap();
            add_file(&mut index, &worktree, name);
        }
        split_policy.prepare(&mut index).unwrap();
        let write = |index: &mut Index| {
            let lock = Lock::acquire(&path, split_policy.lock_options()).unwrap();
            index.write(lock, &split_policy, &worktree, odb.notices(), || panic!("not written")).unwrap();
        };
        write(&mut index);
        let mut read = Index::read(&path, hash, odb.notices()).unwrap();
        let same = read.entries()[0].clone();
        assert_eq!(read.add(same, REPLACE, worktree.settings()), Ok(true));
        write(&mut read);
        let with_replacement = fs::read(&path).unwrap();
        let mut reread = Index::read(&path, hash, odb.notices()).unwrap();
        let _ = reread.refresh(&worktree, RefreshOptions::default()).unwrap();
        write(&mut reread);
        assert_eq!(fs::read(&path).unwrap(), with_replacement);
    }
}

#[test]
fn split_index_finds_its_shared_file_in_the_git_dir_or_beside_the_index() {
    for hash in HASHES {
        let mut fixture = Fixture::new("index-split-locate", hash);
        fixture.configure("[core]\nsplitIndex=true\n[splitIndex]\nmaxPercentChange=100\n");
        let git_index = fixture.repository.git_dir.join("index");
        let odb = fixture.odb();
        let worktree = Worktree::open(&fixture.repository, &fixture.environment, &odb).unwrap();
        let split_policy = policy(&fixture).unwrap();
        let mut index = Index::empty(hash);
        fs::write(fixture.root().join("a"), "a").unwrap();
        add_file(&mut index, &worktree, "a");
        split_policy.prepare(&mut index).unwrap();
        let lock = Lock::acquire(&git_index, split_policy.lock_options()).unwrap();
        index.write(lock, &split_policy, &worktree, odb.notices(), || panic!("not written")).unwrap();
        let base = index.split_base_oid().unwrap().to_string();
        let shared = fixture.repository.git_dir.join(format!("sharedindex.{base}"));
        let elsewhere = fixture.root().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        let moved_index = elsewhere.join("index");
        fs::copy(&git_index, &moved_index).unwrap();
        let read = Index::read_located(&moved_index, Some(&fixture.repository.git_dir), hash, odb.notices()).unwrap();
        assert_eq!(paths(&read), ["a:0"]);
        fs::rename(&shared, elsewhere.join(format!("sharedindex.{base}"))).unwrap();
        let read = Index::read_located(&moved_index, Some(&fixture.repository.git_dir), hash, odb.notices()).unwrap();
        assert_eq!(paths(&read), ["a:0"]);
    }
}

#[test]
fn split_index_cleanup_removes_expired_shared_files() {
    for hash in HASHES {
        let mut fixture = Fixture::new("index-split-clean", hash);
        fixture.configure("[core]\nsplitIndex=true\n[splitIndex]\nmaxPercentChange=0\n");
        let path = fixture.repository.git_dir.join("index");
        let odb = fixture.odb();
        let worktree = Worktree::open(&fixture.repository, &fixture.environment, &odb).unwrap();
        let mut index = Index::empty(hash);
        fs::write(fixture.root().join("a"), "a").unwrap();
        add_file(&mut index, &worktree, "a");
        let write = |index: &mut Index| {
            let split_policy = policy(&fixture).unwrap();
            split_policy.prepare(index).unwrap();
            let lock = Lock::acquire(&path, split_policy.lock_options()).unwrap();
            index.write(lock, &split_policy, &worktree, odb.notices(), || panic!("not written")).unwrap();
        };
        write(&mut index);
        let base = index.split_base_oid().unwrap().to_string();
        let shared = fixture.repository.git_dir.join(format!("sharedindex.{base}"));
        assert!(shared.exists());
        let stale = fixture.repository.git_dir.join(format!("sharedindex.{}", "0".repeat(hash.hex_len())));
        fs::write(&stale, "stale").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 24 * 60 * 60);
        fs::File::open(&stale).unwrap().set_modified(old).unwrap();
        fs::write(fixture.root().join("b"), "b").unwrap();
        add_file(&mut index, &worktree, "b");
        write(&mut index);
        assert!(!stale.exists());
        assert!(shared.exists());
        assert_eq!(paths(&index), ["a:0", "b:0"]);
    }
}

#[test]
fn a_null_object_id_in_the_split_base_drops_the_cache_tree() {
    let hash = HashKind::Sha1;
    let mut fixture = Fixture::new("index-split-null-base", hash);
    fixture.configure("[core]\nsplitIndex=true\n[splitIndex]\nmaxPercentChange=0\n");
    fixture.environment.set("GIT_ALLOW_NULL_SHA1", "1");
    let odb = fixture.odb();
    let worktree = Worktree::open(&fixture.repository, &fixture.environment, &odb).unwrap();
    let builder = Builder { extensions: b"TREE\0\0\0\x02hi".to_vec(), ..Builder::new(2, hash) };
    let mut index = parse(&builder.add("a", 0, Mode::FILE, Oid::null(hash)).build(), hash).unwrap();
    let split_policy = policy(&fixture).unwrap();
    split_policy.prepare(&mut index).unwrap();
    let path = fixture.repository.git_dir.join("index");
    let lock = Lock::acquire(&path, split_policy.lock_options()).unwrap();
    index.write(lock, &split_policy, &worktree, odb.notices(), || panic!("not written")).unwrap();
    let read = Index::read(&path, hash, odb.notices()).unwrap();
    assert!(read.is_split());
    assert_eq!(read.extension(CACHE_TREE), None);
}

#[test]
fn adding_or_removing_a_path_invalidates_its_untracked_cache_directory() {
    let hash = HashKind::Sha1;
    let hash_len = hash.raw_len();
    let mut cache = UntrackedCache::new_shell(b"id".to_vec(), 0, b".gitignore".to_vec(), hash_len);
    cache.root = Some(DirNode {
        valid: true,
        recurse: true,
        dirs: vec![DirNode {
            name: b"done".to_vec(),
            valid: true,
            recurse: true,
            untracked: vec![b"five".to_vec()],
            ..DirNode::default()
        }],
        ..DirNode::default()
    });
    let encoded = cache.encode(hash_len);
    let mut extension = b"UNTR".to_vec();
    extension.extend_from_slice(&(encoded.len() as u32).to_be_bytes());
    extension.extend_from_slice(&encoded);
    let builder = Builder { extensions: extension, ..Builder::new(2, hash) };
    let mut index = parse(&builder.build(), hash).unwrap();
    assert_eq!(index.add(entry("done/new", Stage::Merged, hash), ADD, &settings()), Ok(true));
    index.flush_untracked_invalidations();
    let stored = index.extension(UNTRACKED_CACHE).unwrap().to_vec();
    let after = UntrackedCache::read(&stored, hash_len).unwrap();
    let root = after.root.unwrap();
    assert!(root.valid);
    assert!(!root.dirs[0].valid);
    assert!(root.dirs[0].untracked.is_empty());
    assert_eq!(index.remove(b"done/new"), Ok(()));
    index.flush_untracked_invalidations();
    assert_eq!(index.extension(UNTRACKED_CACHE), Some(stored.as_slice()));
}

#[test]
fn an_fsmonitor_extension_marks_entries_valid_and_is_rewritten_on_change() {
    let hash = HashKind::Sha1;
    let mut fixture = Fixture::new("index-fsmn-entries", hash);
    fixture.configure("[core]\nfsmonitor=/a/hook");
    let builder = Builder {
        entries: vec![
            (b"clean".to_vec(), 0, Mode::FILE, 0, id(hash)),
            (b"dirty".to_vec(), 0, Mode::FILE, 0, id(hash)),
        ],
        extensions: {
            let payload = encode_fsmonitor_extension(b"tok", &[1]);
            let mut extension = b"FSMN".to_vec();
            extension.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            extension.extend_from_slice(&payload);
            extension
        },
        ..Builder::new(2, hash)
    };
    let mut index = parse(&builder.build(), hash).unwrap();
    let flags: Vec<bool> = index.entries().iter().map(|entry| entry.fsmonitor_valid).collect();
    assert_eq!(flags, vec![true, false]);
    let mut fresh = entry("new", Stage::Merged, hash);
    fresh.fsmonitor_valid = true;
    assert_eq!(index.add(fresh, ADD, &settings()), Ok(true));
    let stored = index.extension(FSMONITOR).unwrap();
    let (token, dirty) = parse_fsmonitor_extension(stored).unwrap();
    assert_eq!(token, b"tok");
    assert_eq!(dirty, vec![1]);
    let dirty_positions = |index: &Index| {
        parse_fsmonitor_extension(index.extension(FSMONITOR).unwrap()).unwrap().1
    };
    assert!(index.set_flag(b"dirty", Flag::FsmonitorValid, true));
    assert!(dirty_positions(&index).is_empty());
    assert!(index.set_flag(b"dirty", Flag::AssumeValid, true));
    assert_eq!(dirty_positions(&index), vec![1]);
    assert!(index.set_flag(b"dirty", Flag::FsmonitorValid, true));
    assert!(dirty_positions(&index).is_empty());
    assert!(index.set_flag(b"dirty", Flag::FsmonitorValid, false));
    assert_eq!(dirty_positions(&index), vec![1]);
}

#[test]
fn refresh_tells_new_times_from_new_content() {
    for hash in HASHES {
        let fixture = Fixture::new("index-refresh", hash);
        let odb = fixture.odb();
        let worktree = Worktree::open(&fixture.repository, &fixture.environment, &odb).unwrap();
        let mut index = Index::empty(hash);
        for name in ["changed", "gone", "linked", "same", "valid"] {
            fs::write(fixture.root().join(name), name).unwrap();
            add_file(&mut index, &worktree, name);
        }
        for entry in &mut index.entries {
            (entry.stat.modified, entry.uptodate) = ((1, 0), false);
        }
        assert!(index.set_flag(b"valid", Flag::AssumeValid, true));
        fs::write(fixture.root().join("changed"), "CHANGED").unwrap();
        fs::write(fixture.root().join("valid"), "VALID").unwrap();
        fs::remove_file(fixture.root().join("gone")).unwrap();
        fs::remove_file(fixture.root().join("linked")).unwrap();
        std::os::unix::fs::symlink("same", fixture.root().join("linked")).unwrap();

        let refresh = |index: &mut Index, options: RefreshOptions| -> Vec<(String, Reason)> {
            let stale = index.refresh(&worktree, options).unwrap();
            stale.into_iter().map(|stale| (String::from_utf8(stale.path).unwrap(), stale.reason)).collect()
        };
        let expected = [
            ("changed".to_owned(), Reason::Modified),
            ("gone".to_owned(), Reason::Deleted),
            ("linked".to_owned(), Reason::TypeChanged),
            ("valid".to_owned(), Reason::Modified),
        ];
        assert_eq!(refresh(&mut index, RefreshOptions::default()), expected[..3]);
        assert_ne!(index.find(b"same", Stage::Merged).unwrap().unwrap().stat.modified, (1, 0));
        for entry in &mut index.entries {
            entry.uptodate = false;
        }
        assert_eq!(refresh(&mut index, RefreshOptions { really: true, ..RefreshOptions::default() }), expected);
        assert!(!index.find(b"valid", Stage::Merged).unwrap().unwrap().assume_valid);
        let accepting = RefreshOptions { ignore_missing: true, ..RefreshOptions::default() };
        assert!(!refresh(&mut index, accepting).contains(&expected[1]));
    }
}

#[test]
fn a_file_changed_right_after_it_was_added_is_noticed() {
    let hash = HashKind::Sha1;
    let fixture = Fixture::new("index-racy", hash);
    let odb = fixture.odb();
    let worktree = Worktree::open(&fixture.repository, &fixture.environment, &odb).unwrap();
    let path = fixture.repository.git_dir.join("index");
    let mut index = Index::empty(hash);
    fs::write(fixture.root().join("f"), "one").unwrap();
    add_file(&mut index, &worktree, "f");
    let policy = policy(&fixture).unwrap();
    let write = |index: &mut Index| {
        let lock = Lock::acquire(&path, policy.lock_options()).unwrap();
        index.write(lock, &policy, &worktree, odb.notices(), || panic!("not written")).unwrap();
    };
    write(&mut index);
    fs::write(fixture.root().join("f"), "two").unwrap();
    let mut index = Index::read(&path, hash, odb.notices()).unwrap();
    // A file system with coarse times shows the same status for both contents.
    index.entries[0].stat = Stat::from_metadata(&worktree.lstat(b"f").unwrap());
    index.timestamp = index.entries[0].stat.modified;
    let meta = worktree.lstat(b"f").unwrap();
    assert_eq!(worktree.matches(&index, &index.entries[0], &meta, Trust::Marks), Ok(false));
    write(&mut index);
    assert_eq!(index.entries()[0].stat.size, 0);
}

#[test]
fn ie_modified_tells_a_new_time_from_new_content() {
    let hash = HashKind::Sha1;
    let fixture = Fixture::new("index-ie-modified", hash);
    let odb = fixture.odb();
    let worktree = Worktree::open(&fixture.repository, &fixture.environment, &odb).unwrap();
    let mut index = Index::empty(hash);
    fs::write(fixture.root().join("file"), "one").unwrap();
    add_file(&mut index, &worktree, "file");
    let meta = worktree.lstat(b"file").unwrap();
    // Only the recorded time differs; the content is the same.
    index.entries[0].stat.modified = (1, 0);
    index.entries[0].uptodate = false;
    assert_eq!(worktree.ie_modified(&index, &index.entries[0], &meta), Ok(false));
    // Same size and time, other content; the index is racy, so it is read.
    index.entries[0].stat.modified = crate::index::Stat::from_metadata(&meta).modified;
    index.timestamp = index.entries[0].stat.modified;
    fs::write(fixture.root().join("file"), "two").unwrap();
    assert_eq!(worktree.ie_modified(&index, &index.entries[0], &meta), Ok(true));
    // A different size with the recorded time.
    index.entries[0].stat = crate::index::Stat::from_metadata(&meta);
    fs::write(fixture.root().join("file"), "longer").unwrap();
    assert_eq!(worktree.ie_modified(&index, &index.entries[0], &worktree.lstat(b"file").unwrap()), Ok(true));
}

#[test]
fn a_null_id_is_not_written_unless_allowed() {
    let hash = HashKind::Sha1;
    let mut fixture = Fixture::new("index-null", hash);
    let odb = fixture.odb();
    let builder = Builder { extensions: b"TREE\0\0\0\x01x".to_vec(), ..Builder::new(2, hash) };
    let mut index = parse(&builder.add("a", 0, Mode::FILE, Oid::null(hash)).build(), hash).unwrap();
    let refusal = Error::failed("cache entry has null sha1: a");
    assert_eq!(encode(&mut index, &fixture, &odb), Err(refusal));
    fixture.environment.set("GIT_ALLOW_NULL_SHA1", "1");
    let data = encode(&mut index, &fixture, &odb).unwrap();
    assert_eq!(parse(&data, hash).unwrap().extension(CACHE_TREE), None);
}

#[test]
fn an_index_that_expands_without_end_is_refused() {
    let hash = HashKind::Sha1;
    let long = "x".repeat(100_000);
    let mut builder = Builder::new(4, hash);
    for last in 1..=2000_u32 {
        let path = format!("{long}{last:04}");
        builder = builder.add(&path, 0, Mode::FILE, id(hash));
    }
    assert!(matches!(parse(&builder.build(), hash), Err(Error::Unsupported(_))));
}

#[test]
fn line_endings_and_attributes_follow_the_index() {
    let hash = HashKind::Sha1;
    let mut fixture = Fixture::new("index-crlf", hash);
    fixture.configure("[core]\nautocrlf=true\nsafecrlf=false");
    let odb = fixture.odb();
    let worktree = Worktree::open(&fixture.repository, &fixture.environment, &odb).unwrap();
    let mut index = Index::empty(hash);
    fs::write(fixture.root().join("f"), "a\r\n").unwrap();
    let meta = worktree.lstat(b"f").unwrap();
    let hash_file = |index: &Index| worktree.hash_file(index, b"f", &meta, Storage::HashOnly);
    assert_eq!(hash_file(&index), Ok(fixture.put(ObjectKind::Blob, b"a\n")));
    let stored = fixture.put(ObjectKind::Blob, b"a\r\n");
    let old = Entry::new(b"f".to_vec(), Stage::Merged, Mode::FILE, stored);
    assert_eq!(index.add(old, ADD, &settings()), Ok(true));
    assert_eq!(hash_file(&index), Ok(stored));

    let rules = fixture.put(ObjectKind::Blob, b"f text\n");
    let rules = Entry::new(b".gitattributes".to_vec(), Stage::Merged, Mode::FILE, rules);
    assert_eq!(index.add(rules, ADD, &settings()), Ok(true));
    assert_eq!(hash_file(&index), Ok(fixture.put(ObjectKind::Blob, b"a\n")));
    fs::write(fixture.root().join(".gitattributes"), "f -text\n").unwrap();
    let worktree = Worktree::open(&fixture.repository, &fixture.environment, &odb).unwrap();
    assert_eq!(worktree.hash_file(&index, b"f", &meta, Storage::HashOnly), Ok(stored));
}

#[test]
fn a_relative_index_file_starts_at_the_worktree_root() {
    let mut fixture = Fixture::new("index-path", HashKind::Sha1);
    let root = fixture.root().to_owned();
    let path = |fixture: &Fixture, directory: &Path| Index::path(&fixture.repository, &fixture.environment, directory);
    assert_eq!(path(&fixture, &root), root.join(".git/index"));
    fixture.environment.set("GIT_INDEX_FILE", "other");
    assert_eq!(path(&fixture, &root.join("sub")), root.join("other"));
    assert_eq!(path(&fixture, Path::new("/elsewhere")), Path::new("/elsewhere/other"));
}

#[test]
fn the_hook_learns_whether_marks_may_have_changed() {
    let hash = HashKind::Sha1;
    let mut fixture = Fixture::new("index-hook", hash);
    let log = fixture.root().join("log");
    let command = format!("echo >>{} \\\"$1 $2 $GIT_PREFIX\\\"", log.display());
    fixture.configure(&format!("[hook \"x\"]\n event = post-index-change\n command = \"echo_args() {{ {command}; }}; echo_args\"\n"));
    let odb = fixture.odb();
    let worktree = Worktree::open(&fixture.repository, &fixture.environment, &odb).unwrap();
    let policy =
        WritePolicy::load(&fixture.repository, &fixture.environment, OsStr::new("sub/"), &Notices::default()).unwrap();
    let mut index = Index::empty(hash);
    index.mark_skip_worktree_updated();
    for _ in 0..2 {
        let lock = Lock::acquire(&fixture.repository.git_dir.join("index"), policy.lock_options()).unwrap();
        index.write(lock, &policy, &worktree, odb.notices(), || panic!("not written")).unwrap();
    }
    assert_eq!(fs::read_to_string(log).unwrap(), "0 1 sub/\n0 0 sub/\n");
}
