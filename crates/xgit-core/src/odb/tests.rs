use std::fs;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;

use crate::config::{Config, Scope};
use crate::pack::tests::{append, write, Packed};
use crate::zlib;
use crate::repository::{Format, RefFormat, SetupPaths};

use super::*;

/// A directory that goes away with the test.
pub(crate) struct Scratch(PathBuf);

impl Scratch {
    pub(crate) fn new(name: &str) -> Self {
        let thread = format!("{:?}", std::thread::current().id());
        let digits: String = thread.chars().filter(char::is_ascii_digit).collect();
        let path = std::env::temp_dir().join(format!("xgit-{}-{digits}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(fs::canonicalize(path).unwrap())
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A repository in a scratch directory: a worktree with `.git` below it.
pub(crate) struct Fixture {
    scratch: Scratch,
    pub(crate) repository: Repository,
    pub(crate) environment: Environment,
}

impl Fixture {
    pub(crate) fn new(name: &str, hash: HashKind) -> Self {
        let scratch = Scratch::new(name);
        let git_dir = scratch.path().join(".git");
        fs::create_dir_all(git_dir.join("objects/pack")).unwrap();
        fs::create_dir_all(git_dir.join("refs")).unwrap();
        fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let repository = Repository {
            common_dir: git_dir.clone(),
            work_tree: Some(scratch.path().to_owned()),
            worktree_config_is_bogus: false,
            format: Format {
                version: 1,
                hash,
                refs: RefFormat::Files,
                ref_location: None,
                object_location: None,
                worktree_config: false,
                precious_objects: false,
                partial_clone: None,
                relative_worktrees: false,
                submodule_path_config: false,
                compat: None,
            },
            config: Config::default(),
            setup: SetupPaths {
                directory: scratch.path().to_owned(),
                git_dir: git_dir.clone(),
                common_dir: git_dir.clone(),
            },
            git_dir,
        };
        Self { scratch, repository, environment: Environment::new([]) }
    }

    pub(crate) fn hash(&self) -> HashKind {
        self.repository.format.hash
    }

    pub(crate) fn root(&self) -> &Path {
        self.scratch.path()
    }

    pub(crate) fn objects(&self) -> PathBuf {
        self.repository.common_dir.join("objects")
    }

    pub(crate) fn configure(&mut self, text: &str) {
        let path = self.repository.common_dir.join("config");
        fs::write(&path, text).unwrap();
        self.repository.config = Config::from_file(&self.environment, &path, Scope::Local).unwrap();
    }

    /// Writes a file below `.git`.
    pub(crate) fn file(&self, name: &str, content: impl AsRef<[u8]>) {
        let path = self.repository.git_dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    pub(crate) fn put(&self, kind: ObjectKind, data: &[u8]) -> Oid {
        put(&self.objects(), self.hash(), kind, data)
    }

    pub(crate) fn tree(&self, entries: &[(&str, &str, Oid)]) -> Oid {
        let mut data = Vec::new();
        for (mode, name, oid) in entries {
            data.extend_from_slice(format!("{mode} {name}\0").as_bytes());
            data.extend_from_slice(oid.as_raw());
        }
        self.put(ObjectKind::Tree, &data)
    }

    pub(crate) fn commit(&self, tree: Oid, parents: &[Oid], date: u32, message: &str) -> Oid {
        let parents: String = parents.iter().map(|parent| format!("parent {parent}\n")).collect();
        let text = format!(
            "tree {tree}\n{parents}author A <a@x> {date} +0000\ncommitter C <c@x> {date} +0000\n\n{message}\n"
        );
        self.put(ObjectKind::Commit, text.as_bytes())
    }

    pub(crate) fn tag(&self, target: Oid, kind: ObjectKind, name: &str) -> Oid {
        let text = format!("object {target}\ntype {}\ntag {name}\ntagger T <t@x> 5 +0000\n\nm\n", kind.name());
        self.put(ObjectKind::Tag, text.as_bytes())
    }

    pub(crate) fn refs(&self) -> Refs {
        Refs::open(&self.repository).unwrap()
    }

    pub(crate) fn odb(&self) -> Odb {
        self.open(&self.refs()).unwrap()
    }

    pub(crate) fn open(&self, refs: &Refs) -> crate::Result<Odb> {
        Odb::open(&self.repository, &self.environment, self.root(), refs)
    }
}

fn put(objects: &Path, hash: HashKind, kind: ObjectKind, data: &[u8]) -> Oid {
    let oid = object::hash_object(hash, kind, data).unwrap();
    let path = loose_path(objects, &oid);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut writer = zlib::Writer::new(Vec::new(), -1);
    write!(writer, "{} {}\0", kind.name(), data.len()).unwrap();
    writer.write_all(data).unwrap();
    fs::write(path, writer.finish().unwrap()).unwrap();
    oid
}

fn loose_path(objects: &Path, oid: &Oid) -> PathBuf {
    let hex = oid.to_string();
    objects.join(&hex[..2]).join(&hex[2..])
}

fn overwrite(objects: &Path, oid: &Oid, data: &[u8]) {
    let path = loose_path(objects, oid);
    let _ = fs::remove_file(&path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, data).unwrap();
}

fn blob(data: &[u8]) -> Object {
    Object { kind: ObjectKind::Blob, data: data.to_vec() }
}

fn texts(notices: &Notices) -> String {
    let mut out = Vec::new();
    notices.write_to(&mut out).unwrap();
    String::from_utf8(out).unwrap()
}

#[test]
fn loose_and_packed_objects_of_both_hashes_are_found() {
    for hash in [HashKind::Sha1, HashKind::Sha256] {
        let fixture = Fixture::new("odb-find", hash);
        let loose = fixture.put(ObjectKind::Blob, b"loose");
        let packed = object::hash_object(hash, ObjectKind::Blob, b"packed").unwrap();
        let delta = object::hash_object(hash, ObjectKind::Blob, b"packed too").unwrap();
        write(&fixture.objects().join("pack"), "with.dots", hash, &[
            (packed, Packed::Plain(ObjectKind::Blob, b"packed")),
            (delta, Packed::Ref(packed, append(b"packed", b" too"))),
        ]);
        let odb = fixture.odb();
        for (oid, text) in [(loose, &b"loose"[..]), (packed, b"packed"), (delta, b"packed too")] {
            assert_eq!(odb.exists(&oid), Ok(true));
            assert_eq!(odb.read_verified(&oid), Ok(Some(blob(text))));
            assert_eq!(odb.info(&oid), Ok(Some(Info { kind: ObjectKind::Blob, size: text.len() as u64 })));
        }
        let size = fs::metadata(loose_path(&fixture.objects(), &loose)).unwrap().len();
        assert_eq!(odb.storage(&loose), Ok(Some(Storage { size, delta_base: None })));
        assert_eq!(odb.storage(&delta).unwrap().unwrap().delta_base, Some(packed));
        let missing = object::hash_object(hash, ObjectKind::Blob, b"missing").unwrap();
        assert_eq!((odb.exists(&missing), odb.read(&missing)), (Ok(false), Ok(None)));
        assert_eq!((odb.info(&missing), odb.storage(&missing)), (Ok(None), Ok(None)));
        assert_eq!(odb.read(&Oid::null(hash)), Ok(None));
        let empty = object::hash_object(hash, ObjectKind::Tree, b"").unwrap();
        assert_eq!(odb.read(&empty), Ok(Some(Object { kind: ObjectKind::Tree, data: Vec::new() })));
        assert_eq!(texts(odb.notices()), "");
    }
}

#[test]
fn an_id_of_the_other_hash_is_refused() {
    let odb = Fixture::new("odb-hash", HashKind::Sha1).odb();
    let other = object::hash_object(HashKind::Sha256, ObjectKind::Blob, b"x").unwrap();
    assert!(matches!(odb.read(&other), Err(ReadError::Failed(Error::Fatal(_)))));
}

#[test]
fn a_loose_stream_that_ends_early_is_zero_padded() {
    let fixture = Fixture::new("odb-short-stream", HashKind::Sha1);
    let content = b"abc\0\0\0\0\0\0\0";
    let oid = object::hash_object(HashKind::Sha1, ObjectKind::Blob, content).unwrap();
    let path = loose_path(&fixture.objects(), &oid);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut writer = zlib::Writer::new(Vec::new(), -1);
    writer.write_all(b"blob 10\0abc").unwrap();
    fs::write(&path, writer.finish().unwrap()).unwrap();
    let odb = fixture.odb();
    assert_eq!(odb.read_verified(&oid), Ok(Some(blob(content))));
    let mut stream = odb.stream(&oid).unwrap().unwrap();
    let mut seen = Vec::new();
    std::io::Read::read_to_end(&mut stream, &mut seen).unwrap();
    assert_eq!(seen, b"abc");
}

#[test]
fn objects_stream_from_loose_files_and_from_whole_reads() {
    let fixture = Fixture::new("odb-stream", HashKind::Sha1);
    let loose = fixture.put(ObjectKind::Blob, b"loose");
    let packed = object::hash_object(HashKind::Sha1, ObjectKind::Blob, b"packed").unwrap();
    write(
        &fixture.objects().join("pack"),
        "a",
        HashKind::Sha1,
        &[(packed, Packed::Plain(ObjectKind::Blob, b"packed"))],
    );
    let odb = fixture.odb();
    for (oid, content) in [(loose, &b"loose"[..]), (packed, b"packed")] {
        let mut stream = odb.stream(&oid).unwrap().unwrap();
        let mut seen = Vec::new();
        std::io::Read::read_to_end(&mut stream, &mut seen).unwrap();
        assert_eq!(seen, content);
        let missing = object::hash_object(HashKind::Sha1, ObjectKind::Blob, b"missing").unwrap();
        assert!(odb.stream(&missing).unwrap().is_none());
    }
}

#[test]
fn a_damaged_loose_object_is_not_missing() {
    let fixture = Fixture::new("odb-damaged", HashKind::Sha1);
    let objects = fixture.objects();
    let oid = fixture.put(ObjectKind::Blob, b"some content");
    let good = fs::read(loose_path(&objects, &oid)).unwrap();
    let other = fixture.put(ObjectKind::Blob, b"other");
    let foreign = fs::read(loose_path(&objects, &other)).unwrap();
    for length in 0..good.len() {
        overwrite(&objects, &oid, &good[..length]);
        let odb = fixture.odb();
        assert!(matches!(odb.read(&oid), Err(ReadError::Corrupt(_))), "{length}");
        assert!(texts(odb.notices()).starts_with("error: "), "{length}");
    }
    overwrite(&objects, &oid, &[&good[..], b"tail"].concat());
    assert!(matches!(fixture.odb().read(&oid), Err(ReadError::Corrupt(_))));
    overwrite(&objects, &oid, &foreign);
    let odb = fixture.odb();
    assert_eq!(odb.read(&oid), Ok(Some(blob(b"other"))));
    assert_eq!(odb.read_verified(&oid), Err(ReadError::Corrupt(format!("hash mismatch {oid}").into_bytes())));
}

#[test]
fn a_good_copy_in_an_alternate_beats_a_damaged_one() {
    let fixture = Fixture::new("odb-second-copy", HashKind::Sha1);
    let oid = fixture.put(ObjectKind::Blob, b"text");
    overwrite(&fixture.objects(), &oid, b"junk");
    let other = fixture.root().join("other");
    fs::create_dir(&other).unwrap();
    put(&other, HashKind::Sha1, ObjectKind::Blob, b"text");
    fixture.file("objects/info/alternates", other.as_os_str().as_encoded_bytes());
    assert_eq!(fixture.odb().read(&oid), Ok(Some(blob(b"text"))));
}

#[test]
fn a_damaged_pack_index_makes_a_failed_lookup_an_error() {
    let fixture = Fixture::new("odb-bad-index", HashKind::Sha1);
    let present = fixture.put(ObjectKind::Blob, b"present");
    let packed = object::hash_object(HashKind::Sha1, ObjectKind::Blob, b"packed").unwrap();
    let entries = [(packed, Packed::Plain(ObjectKind::Blob, &b"packed"[..]))];
    let pack = write(&fixture.objects().join("pack"), "a", HashKind::Sha1, &entries);
    fs::write(pack.with_extension("idx"), b"junk").unwrap();
    let odb = fixture.odb();
    assert_eq!(odb.read(&present), Ok(Some(blob(b"present"))));
    assert!(matches!(odb.read(&packed), Err(ReadError::Corrupt(_))));
    assert!(texts(odb.notices()).contains("is too small"));
    assert_eq!(odb.objects(Order::ById), Ok(vec![present]), "a listing leaves the pack out");
}

#[test]
fn packs_that_appear_or_lack_an_index_are_handled() {
    let fixture = Fixture::new("odb-appear", HashKind::Sha1);
    let directory = fixture.objects().join("pack");
    let odb = fixture.odb();
    let oid = object::hash_object(HashKind::Sha1, ObjectKind::Blob, b"late").unwrap();
    assert_eq!(odb.read(&oid), Ok(None));
    let pack = write(&directory, "late", HashKind::Sha1, &[(oid, Packed::Plain(ObjectKind::Blob, b"late"))]);
    assert_eq!(odb.read(&oid), Ok(Some(blob(b"late"))));
    fs::remove_file(pack.with_extension("idx")).unwrap();
    assert_eq!(fixture.odb().read(&oid), Ok(None), "a pack without any index is not in use yet");
    fs::write(directory.join("multi-pack-index"), b"").unwrap();
    let odb = fixture.odb();
    assert_eq!(odb.read(&oid), Ok(None), "a pack neither indexed nor covered is not in use");
    assert!(texts(odb.notices()).contains("multi-pack-index file"));
}

#[test]
fn alternates_are_relative_nested_and_searched_once() {
    let mut fixture = Fixture::new("odb-alternates", HashKind::Sha1);
    let mut stores = vec![fixture.objects()];
    for name in ["one", "two", "three"] {
        let path = fixture.root().join(name);
        fs::create_dir_all(path.join("info")).unwrap();
        put(&path, HashKind::Sha1, ObjectKind::Blob, name.as_bytes());
        stores.push(path);
    }
    fixture.file("objects/info/alternates", "# comment\n\n../../one\n\"../../th\\162ee\"\n");
    fs::write(stores[1].join("info/alternates"), "../two\n").unwrap();
    fs::write(stores[2].join("info/alternates"), "../one\n../.git/objects\n").unwrap();
    let odb = fixture.odb();
    let borrowed = odb.stores.borrow();
    let paths: Vec<&Path> = borrowed.iter().map(|store| store.path.as_path()).collect();
    assert_eq!(paths, [&stores[0], &stores[1], &stores[2], &stores[3]]);
    drop(borrowed);
    assert_eq!(odb.objects(Order::ById).unwrap().len(), 3);
    assert_eq!(texts(odb.notices()), "");

    fs::remove_file(fixture.objects().join("info/alternates")).unwrap();
    let list = format!("three:{}:/nonexistent/objects", stores[2].display());
    fixture.environment.set("GIT_ALTERNATE_OBJECT_DIRECTORIES", list);
    let odb = fixture.odb();
    let borrowed = odb.stores.borrow();
    let paths: Vec<&Path> = borrowed.iter().map(|store| store.path.as_path()).collect();
    assert_eq!(paths, [&stores[0], &stores[3], &stores[2], &stores[1]]);
    drop(borrowed);
    assert_eq!(texts(odb.notices()), "error: unable to normalize alternate object path: /nonexistent/objects\n");

    fixture.environment.set("GIT_ALTERNATE_OBJECT_DIRECTORIES", "one:gone");
    let refs = Refs::open(&fixture.repository).unwrap();
    let below = fixture.root().join("three");
    let odb = Odb::open(&fixture.repository, &fixture.environment, &below, &refs).unwrap();
    assert_eq!(odb.stores.borrow()[1].path, stores[1], "relative to the root of the worktree");
    let gone = fixture.root().join("gone");
    let expected = "does not exist; check .git/objects/info/alternates";
    assert_eq!(texts(odb.notices()), format!("error: object directory {} {expected}\n", gone.display()));
}

#[test]
fn alternates_nest_only_so_deep() {
    let fixture = Fixture::new("odb-deep", HashKind::Sha1);
    fixture.file("objects/info/alternates", "../../a0\n");
    for step in 0..10 {
        let path = fixture.root().join(format!("a{step}"));
        fs::create_dir_all(path.join("info")).unwrap();
        fs::write(path.join("info/alternates"), format!("../a{}\n", step + 1)).unwrap();
    }
    let odb = fixture.odb();
    assert_eq!(odb.stores.borrow().len(), 7);
    assert!(texts(odb.notices()).ends_with("a5: ignoring alternate object stores, nesting too deep\n"));
}

#[test]
fn a_lookup_that_misses_rereads_alternates() {
    let fixture = Fixture::new("odb-reprepare", HashKind::Sha1);
    let alternate = fixture.root().join("alt");
    let oid = put(&alternate, HashKind::Sha1, ObjectKind::Blob, b"late");
    let odb = fixture.odb();
    assert_eq!(odb.read(&oid).unwrap(), None);
    assert_eq!(odb.stores.borrow().len(), 1);

    fixture.file("objects/info/alternates", format!("{}\n", alternate.display()));
    let object = odb.read(&oid).unwrap().unwrap();
    assert_eq!((object.kind, object.data), (ObjectKind::Blob, b"late".to_vec()));
    assert_eq!(odb.stores.borrow().len(), 2);
    let other = object::hash_object(HashKind::Sha1, ObjectKind::Blob, b"never").unwrap();
    assert_eq!(odb.read(&other).unwrap(), None);
    assert_eq!(odb.stores.borrow().len(), 2, "an unchanged alternates file adds nothing");
    assert_eq!(texts(odb.notices()), "");
}

#[test]
fn replacements_apply_to_reads_and_their_loops_are_errors() {
    let mut fixture = Fixture::new("odb-replace", HashKind::Sha1);
    let [old, new, dead, loops] = [&b"old"[..], b"new", b"dead", b"loops"].map(|text| fixture.put(ObjectKind::Blob, text));
    let missing = object::hash_object(HashKind::Sha1, ObjectKind::Blob, b"missing").unwrap();
    for (from, to) in [(old, new), (dead, missing), (loops, loops)] {
        fixture.file(&format!("refs/replace/{from}"), format!("{to}\n"));
    }
    fixture.file("refs/replace/other", format!("{new}\n"));
    let odb = fixture.odb();
    assert_eq!(texts(odb.notices()), "warning: bad replace ref name: other\n");
    assert_eq!(odb.read(&old), Ok(Some(blob(b"new"))));
    assert_eq!(odb.replacement(&old), Ok(new));
    let expected = Error::fatal(format!("replacement {missing} not found for {dead}"));
    assert_eq!(odb.read(&dead), Err(expected.into()));
    let expected = Error::fatal(format!("replace depth too high for object {loops}"));
    assert_eq!(odb.read(&loops), Err(expected.into()));
    assert_eq!(odb.without_replacements().read(&old), Ok(Some(blob(b"old"))));
    fixture.environment.set("GIT_NO_REPLACE_OBJECTS", "1");
    assert_eq!(fixture.odb().read(&old), Ok(Some(blob(b"old"))));
    fixture.environment.remove("GIT_NO_REPLACE_OBJECTS");
    fixture.configure("[core]\n\tuseReplaceRefs = false\n");
    assert_eq!(fixture.odb().read(&old), Ok(Some(blob(b"old"))));
}

#[test]
fn tags_and_commits_peel_and_wrong_ones_are_corrupt() {
    for hash in [HashKind::Sha1, HashKind::Sha256] {
        let fixture = Fixture::new("odb-peel", hash);
        let tree = fixture.tree(&[]);
        let commit = fixture.commit(tree, &[], 9, "m");
        let inner = fixture.tag(commit, ObjectKind::Commit, "inner");
        let outer = fixture.tag(inner, ObjectKind::Tag, "outer");
        let lying = fixture.tag(commit, ObjectKind::Blob, "lying");
        let bogus = fixture.put(ObjectKind::Tag, b"object nothing\n");
        let odb = fixture.odb();
        assert_eq!(odb.peel_tags(&outer).unwrap().unwrap().0, commit);
        assert_eq!(odb.read_peeled(&outer, ObjectKind::Tree).unwrap().unwrap().0, tree);
        assert_eq!(odb.read_peeled(&outer, ObjectKind::Blob), Ok(None));
        assert_eq!(odb.commit(&commit).unwrap().unwrap().date, 9);
        assert_eq!((odb.commit(&outer), odb.commit(&Oid::null(hash))), (Ok(None), Ok(None)));
        assert_eq!(odb.read_peeled(&bogus, ObjectKind::Tree), Ok(None));
        let problems = [odb.peel_tags(&lying), odb.peel_tags(&bogus)];
        assert!(problems.iter().all(|problem| matches!(problem, Err(ReadError::Corrupt(_)))));
        let expected = format!(
            "error: Object {outer} not a commit\nerror: Could not read {}\n\
             error: object {commit} is a commit, not what its tag says\nerror: bogus tag object {bogus}\n",
            Oid::null(hash)
        );
        assert_eq!(texts(odb.notices()), expected);
    }
}

#[test]
fn a_tag_that_replacements_lead_back_to_itself_is_an_error() {
    let fixture = Fixture::new("odb-tag-loop", HashKind::Sha1);
    let commit = fixture.commit(fixture.tree(&[]), &[], 9, "m");
    let inner = fixture.tag(commit, ObjectKind::Tag, "inner");
    let outer = fixture.tag(inner, ObjectKind::Tag, "outer");
    fixture.file(&format!("refs/replace/{inner}"), format!("{outer}\n"));
    let odb = fixture.odb();
    assert!(matches!(odb.read_peeled(&outer, ObjectKind::Commit), Err(ReadError::Corrupt(_))));
    assert!(texts(odb.notices()).ends_with("leads back to itself\n"));
}

#[test]
fn enumeration_is_unique_and_ordered() {
    let fixture = Fixture::new("odb-order", HashKind::Sha1);
    let texts = [&b"0"[..], b"1", b"2", b"3", b"4"];
    let ids = texts.map(|text| object::hash_object(HashKind::Sha1, ObjectKind::Blob, text).unwrap());
    fixture.put(ObjectKind::Blob, b"0");
    let packed: Vec<_> = (0..5).map(|at| (ids[at], Packed::Plain(ObjectKind::Blob, texts[at]))).collect();
    write(&fixture.objects().join("pack"), "a", HashKind::Sha1, &packed);
    fixture.file("objects/ab/not-an-object", "");
    let odb = fixture.odb();
    assert_eq!(odb.objects(Order::ByStorage), Ok(ids.to_vec()));
    let mut sorted = ids.to_vec();
    sorted.sort_unstable();
    assert_eq!(odb.objects(Order::ById), Ok(sorted.clone()));
    for digits in [1, 2, 7] {
        let prefix = OidPrefix::of(&ids[0], digits);
        let expected: Vec<Oid> = sorted.iter().copied().filter(|oid| prefix.matches(oid)).collect();
        assert_eq!(odb.with_prefix(&prefix), Ok(expected), "{digits}");
        let unique = odb.unique_digits(&ids[0], digits).unwrap();
        assert!(unique >= digits);
        assert_eq!(odb.with_prefix(&OidPrefix::of(&ids[0], unique)), Ok(vec![ids[0]]));
    }
    assert_eq!(odb.default_digits(), Ok(7));
}

#[test]
fn a_missing_object_is_fetched_from_a_promisor_remote_when_it_has_one() {
    let mut fixture = Fixture::new("odb-promised", HashKind::Sha1);
    fixture.configure("[remote \"o\"]\n\tpromisor = true\n");
    let odb = fixture.odb();
    let missing = object::hash_object(HashKind::Sha1, ObjectKind::Blob, b"missing").unwrap();
    assert!(odb.has_promisor_remote());
    assert_eq!(odb.read(&missing), Ok(None));
    assert_eq!(odb.read_without_lazy_fetch(&missing), Ok(None));
    assert_eq!(odb.exists(&missing), Ok(false));
}

#[test]
fn loose_scan_pack_stats_and_garbage_follow_upstream_names() {
    let fixture = Fixture::new("odb-count", HashKind::Sha1);
    let loose = fixture.put(ObjectKind::Blob, b"loose");
    fixture.file("objects/ab/not-an-object", b"");
    let packed = object::hash_object(HashKind::Sha1, ObjectKind::Blob, b"packed").unwrap();
    let pack_dir = fixture.objects().join("pack");
    let pack = write(
        &pack_dir,
        "a",
        HashKind::Sha1,
        &[(packed, Packed::Plain(ObjectKind::Blob, b"packed"))],
    );
    fs::write(pack_dir.join("foo"), b"").unwrap();
    fs::write(pack_dir.join("foo.keep"), b"").unwrap();
    fs::write(pack_dir.join("foo.pack"), b"").unwrap();
    let odb = fixture.odb();

    let mut files = Vec::new();
    odb.loose_files(&mut |file| files.push(file.clone()));
    let hex = loose.to_string();
    let loose_display = format!(".git/objects/{}/{}", &hex[..2], &hex[2..]);
    assert!(files.iter().any(|file| {
        file.oid == Some(loose) && file.display.as_os_str().as_bytes() == loose_display.as_bytes()
    }));
    assert!(files.iter().any(|file| {
        file.oid.is_none()
            && file.display.as_os_str().as_bytes() == b".git/objects/ab/not-an-object"
    }));

    let (packs, garbage) = odb.packs(true).unwrap();
    assert_eq!(packs.len(), 1);
    assert_eq!(packs[0].objects, 1);
    assert!(packs[0].pack_size > 0 && packs[0].index_size > 0);
    let name = pack.file_name().unwrap().as_bytes();
    assert!(packs[0].display.as_os_str().as_bytes().starts_with(b".git/objects/pack/"));
    assert!(packs[0].display.as_os_str().as_bytes().ends_with(name));
    assert_eq!(
        garbage.iter().filter(|item| item.kind == GarbageKind::NoIndex).count(),
        2,
        "{garbage:?}"
    );
    assert!(garbage.iter().any(|item| {
        item.kind == GarbageKind::Garbage
            && item.display.as_os_str().as_bytes() == b".git/objects/pack/foo"
    }));
    assert_eq!(odb.packed(&packed), Ok(true));
    assert_eq!(odb.packed(&loose), Ok(false));
}

#[test]
fn freshening_renews_the_file_that_holds_an_object() {
    let fixture = Fixture::new("odb-freshen", HashKind::Sha1);
    let packed = object::hash_object(HashKind::Sha1, ObjectKind::Blob, b"packed").unwrap();
    let pack_dir = fixture.objects().join("pack");
    let content = [(packed, Packed::Plain(ObjectKind::Blob, &b"packed"[..]))];
    let pack = write(&pack_dir, "a", HashKind::Sha1, &content);
    let missing = object::hash_object(HashKind::Sha1, ObjectKind::Blob, b"missing").unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(100_000);
    let set_old = || fs::File::open(&pack).unwrap().set_modified(old).unwrap();
    let modified = || fs::metadata(&pack).unwrap().modified().unwrap();

    set_old();
    assert!(!fixture.odb().freshen(&missing));
    assert_eq!(modified(), old);
    assert!(fixture.odb().freshen(&packed));
    assert!(modified() > old);

    set_old();
    fs::write(pack.with_extension("mtimes"), b"").unwrap();
    assert!(!fixture.odb().freshen(&packed));
    assert_eq!(modified(), old);
}

#[test]
fn a_pack_that_cannot_be_read_holds_nothing() {
    type Damage = fn(&Path);
    let damages: [(&str, Damage); 3] = [
        ("missing", |pack| fs::remove_file(pack).unwrap()),
        ("empty", |pack| fs::write(pack, b"").unwrap()),
        ("trailer", |pack| {
            let mut data = fs::read(pack).unwrap();
            *data.last_mut().unwrap() ^= 1;
            fs::write(pack, data).unwrap();
        }),
    ];
    for (name, damage) in damages {
        let fixture = Fixture::new(&format!("odb-unusable-{name}"), HashKind::Sha1);
        let content = &b"packed"[..];
        let oid = object::hash_object(HashKind::Sha1, ObjectKind::Blob, content).unwrap();
        let entries = [(oid, Packed::Plain(ObjectKind::Blob, content))];
        let pack = write(&fixture.objects().join("pack"), "a", HashKind::Sha1, &entries);
        assert_eq!(fixture.odb().packed(&oid), Ok(true), "{name}");
        damage(&pack);

        let odb = fixture.odb();
        assert_eq!(odb.packed(&oid), Ok(false), "{name}");
        assert!(!odb.freshen(&oid), "{name}");
        let writer = crate::loose::Writer::open(&odb, &fixture.repository.config, &fixture.environment).unwrap();
        let written = writer.write(ObjectKind::Blob, content, || Error::failed("not written"));
        assert_eq!(written, Ok(oid), "{name}");
        assert!(loose_path(&fixture.objects(), &oid).exists(), "{name}");
    }
}
