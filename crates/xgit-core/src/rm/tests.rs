use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;

use super::*;
use crate::index::{AddOptions, Entry, Settings};
use crate::lockfile::Lock;
use crate::object::ObjectKind;
use crate::odb::tests::Fixture;
use crate::oid::{HashKind, Oid};
use crate::pathspec::{Global, Magic, ParseFlags, ParseOptions};
use crate::tree::Mode;

fn store_tree(fixture: &Fixture, entries: &[(Vec<u8>, Mode, Oid)]) -> Oid {
    let mut items = entries.to_vec();
    items.sort_by(|a, b| crate::tree::compare_names((&a.0, a.1), (&b.0, b.1)));
    let mut data = Vec::new();
    for (name, mode, oid) in &items {
        data.extend_from_slice(format!("{:o} ", mode.bits()).as_bytes());
        data.extend_from_slice(name);
        data.push(0);
        data.extend_from_slice(oid.as_raw());
    }
    fixture.put(ObjectKind::Tree, &data)
}

fn build_tree(fixture: &Fixture, entries: &[(Vec<u8>, Mode, Oid)]) -> Oid {
    let mut direct = Vec::new();
    let mut children: BTreeMap<Vec<u8>, Vec<(Vec<u8>, Mode, Oid)>> = BTreeMap::new();
    for (path, mode, oid) in entries {
        match path.iter().position(|&byte| byte == b'/') {
            None => direct.push((path.clone(), *mode, *oid)),
            Some(at) => {
                let directory = path[..at].to_vec();
                children
                    .entry(directory)
                    .or_default()
                    .push((path[at + 1..].to_vec(), *mode, *oid));
            }
        }
    }
    for (name, subtree) in children {
        let oid = build_tree(fixture, &subtree);
        direct.push((name, Mode::DIRECTORY, oid));
    }
    store_tree(fixture, &direct)
}

fn parse(args: &[&[u8]]) -> Pathspec {
    let options = ParseOptions {
        flags: ParseFlags { prefer_full: true, ..ParseFlags::default() },
        globals: Global::default(),
        prefix: None,
        work_tree: None,
        git_dir: None,
    };
    Pathspec::parse(&options, Magic::NONE, args).unwrap()
}

struct Repo {
    fixture: Fixture,
    refs: Refs,
    odb: Odb,
    index_path: PathBuf,
}

impl Repo {
    fn new(name: &str) -> Self {
        let fixture = Fixture::new(name, HashKind::Sha1);
        let refs = fixture.refs();
        let odb = fixture.open(&refs).unwrap();
        let index_path = fixture.repository.git_dir.join("index");
        Self { fixture, refs, odb, index_path }
    }

    fn file(&self, path: &str, data: &[u8]) {
        let full = self.fixture.root().join(path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(full, data).unwrap();
    }

    fn save_index(&self, entries: &[(&str, Mode, Oid)]) {
        let mut index = Index::empty(self.fixture.hash());
        let settings = Settings::from_config(&self.fixture.repository.config).unwrap();
        for (path, mode, oid) in entries {
            let entry = Entry::new(path.as_bytes().to_vec(), Stage::Merged, *mode, *oid);
            index.add(entry, AddOptions { add: true, replace: true }, &settings).unwrap();
        }
        let policy = WritePolicy::load(
            &self.fixture.repository,
            &self.fixture.environment,
            OsStr::new(""),
            self.odb.notices(),
        )
        .unwrap();
        let lock = Lock::acquire(&self.index_path, policy.lock_options()).unwrap();
        let worktree =
            Worktree::open(&self.fixture.repository, &self.fixture.environment, &self.odb).unwrap();
        index
            .write(lock, &policy, &worktree, self.odb.notices(), || Error::fatal("write index"))
            .unwrap();
    }

    fn set_head(&self, entries: &[(&str, Mode, Oid)]) {
        let owned: Vec<(Vec<u8>, Mode, Oid)> = entries
            .iter()
            .map(|(name, mode, oid)| (name.as_bytes().to_vec(), *mode, *oid))
            .collect();
        let tree = build_tree(&self.fixture, &owned);
        let commit = self.fixture.commit(tree, &[], 1, "initial");
        self.fixture.file("refs/heads/main", format!("{commit}\n"));
    }

    fn index(&self) -> Index {
        Index::read_with_sparsity(
            &self.fixture.repository,
            &self.fixture.environment,
            &self.odb,
            &self.index_path,
            FullIndex::NotRequired,
        )
        .unwrap()
    }

    fn run(&self, args: &[&[u8]], options: &Options) -> (Result<u8>, Vec<u8>, String) {
        let _ = self.odb.notices().take();
        let pathspec = parse(args);
        let mut out = Vec::new();
        let result = run(
            &self.fixture.repository,
            &self.fixture.environment,
            &self.odb,
            &self.refs,
            &self.index_path,
            OsStr::new(""),
            &pathspec,
            options,
            &mut out,
        );
        let mut notices = Vec::new();
        let _ = self.odb.notices().write_to(&mut notices);
        (result, out, String::from_utf8(notices).unwrap())
    }
}

#[test]
fn removing_a_tracked_file_prunes_its_empty_directories() {
    let repo = Repo::new("rm-clean");
    let blob = repo.fixture.put(ObjectKind::Blob, b"content");
    repo.set_head(&[("dir/file", Mode::FILE, blob)]);
    repo.file("dir/file", b"content");
    repo.save_index(&[("dir/file", Mode::FILE, blob)]);

    let (result, out, stderr) = repo.run(&[b"dir/file"], &Options::default());
    assert_eq!(result, Ok(0));
    assert_eq!(out, b"rm 'dir/file'\n");
    assert_eq!(stderr, "");
    assert!(repo.index().entries().is_empty());
    assert!(!repo.fixture.root().join("dir").exists());
}

#[test]
fn dry_run_prints_without_changing_anything() {
    let repo = Repo::new("rm-dry-run");
    let blob = repo.fixture.put(ObjectKind::Blob, b"content");
    repo.set_head(&[("file", Mode::FILE, blob)]);
    repo.file("file", b"content");
    repo.save_index(&[("file", Mode::FILE, blob)]);

    let options = Options { dry_run: true, ..Options::default() };
    let (result, out, stderr) = repo.run(&[b"file"], &options);
    assert_eq!(result, Ok(0));
    assert_eq!(out, b"rm 'file'\n");
    assert_eq!(stderr, "");
    assert!(repo.fixture.root().join("file").exists());
    assert_eq!(repo.index().entries().len(), 1);
}

#[test]
fn local_modifications_refuse_unless_forced() {
    let repo = Repo::new("rm-local");
    let blob = repo.fixture.put(ObjectKind::Blob, b"original");
    repo.set_head(&[("file", Mode::FILE, blob)]);
    repo.file("file", b"modified");
    repo.save_index(&[("file", Mode::FILE, blob)]);

    let (result, out, stderr) = repo.run(&[b"file"], &Options::default());
    assert_eq!(result, Ok(1));
    assert_eq!(out, b"");
    assert_eq!(
        stderr,
        "error: the following file has local modifications:\n    file\n\
         (use --cached to keep the file, or -f to force removal)\n"
    );
    assert!(repo.fixture.root().join("file").exists());
    assert_eq!(repo.index().entries().len(), 1);

    let forced = Options { force: true, ..Options::default() };
    let (result, out, stderr) = repo.run(&[b"file"], &forced);
    assert_eq!(result, Ok(0));
    assert_eq!(out, b"rm 'file'\n");
    assert_eq!(stderr, "");
    assert!(!repo.fixture.root().join("file").exists());
    assert!(repo.index().entries().is_empty());
}

#[test]
fn cached_removal_keeps_the_worktree_file() {
    let repo = Repo::new("rm-cached");
    let blob = repo.fixture.put(ObjectKind::Blob, b"original");
    repo.set_head(&[("file", Mode::FILE, blob)]);
    repo.file("file", b"modified");
    repo.save_index(&[("file", Mode::FILE, blob)]);

    let cached = Options { cached: true, ..Options::default() };
    let (result, out, stderr) = repo.run(&[b"file"], &cached);
    assert_eq!(result, Ok(0));
    assert_eq!(out, b"rm 'file'\n");
    assert_eq!(stderr, "");
    assert!(repo.fixture.root().join("file").exists());
    assert!(repo.index().entries().is_empty());
}

#[test]
fn staged_content_reports_and_force_overrides() {
    let repo = Repo::new("rm-staged");
    let head_blob = repo.fixture.put(ObjectKind::Blob, b"head");
    let index_blob = repo.fixture.put(ObjectKind::Blob, b"staged");
    repo.set_head(&[("file", Mode::FILE, head_blob)]);
    repo.file("file", b"worktree");
    repo.save_index(&[("file", Mode::FILE, index_blob)]);

    let (result, out, stderr) = repo.run(&[b"file"], &Options::default());
    assert_eq!(result, Ok(1));
    assert_eq!(out, b"");
    assert_eq!(
        stderr,
        "error: the following file has staged content different from both the\n\
         file and the HEAD:\n    file\n(use -f to force removal)\n"
    );
    assert_eq!(repo.index().entries().len(), 1);

    let forced = Options { force: true, ..Options::default() };
    let (result, _, _) = repo.run(&[b"file"], &forced);
    assert_eq!(result, Ok(0));
    assert!(repo.index().entries().is_empty());
}

#[test]
fn recursive_and_unmatched_pathspecs_are_refused() {
    let repo = Repo::new("rm-pathspec");
    let blob = repo.fixture.put(ObjectKind::Blob, b"content");
    repo.set_head(&[("dir/file", Mode::FILE, blob)]);
    repo.file("dir/file", b"content");
    repo.save_index(&[("dir/file", Mode::FILE, blob)]);

    let (result, _, stderr) = repo.run(&[b"dir"], &Options::default());
    assert_eq!(
        result,
        Err(Error::fatal("not removing 'dir' recursively without -r"))
    );
    assert_eq!(stderr, "");

    let (result, _, _) = repo.run(&[b"missing"], &Options::default());
    assert_eq!(result, Err(Error::fatal("pathspec 'missing' did not match any files")));

    let ignore = Options { ignore_unmatch: true, ..Options::default() };
    let (result, out, _) = repo.run(&[b"missing"], &ignore);
    assert_eq!(result, Ok(0));
    assert_eq!(out, b"");
    assert_eq!(repo.index().entries().len(), 1);

    let recursive = Options { recursive: true, ..Options::default() };
    let (result, out, _) = repo.run(&[b"dir"], &recursive);
    assert_eq!(result, Ok(0));
    assert_eq!(out, b"rm 'dir/file'\n");
    assert!(!repo.fixture.root().join("dir").exists());
}
