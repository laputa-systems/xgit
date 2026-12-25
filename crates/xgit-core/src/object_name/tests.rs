use crate::index::tests::Builder;
use crate::object::ObjectKind;
use crate::odb::tests::Fixture;
use crate::oid::HashKind;
use crate::pack::tests::{Packed, write};

use super::*;

/// Two commits on `main` and a merge above them, with trees, a tag and an index.
struct History {
    fixture: Fixture,
    file: Oid,
    nested: Oid,
    trees: [Oid; 2],
    commits: [Oid; 3],
    tag: Oid,
}

impl History {
    fn new(name: &str, hash: HashKind) -> Self {
        let fixture = Fixture::new(name, hash);
        let file = fixture.put(ObjectKind::Blob, b"file");
        let link = fixture.put(ObjectKind::Blob, b"dir/nested");
        let nested = fixture.put(ObjectKind::Blob, b"nested");
        let directory = fixture.tree(&[("100755", "nested", nested)]);
        let first = fixture.tree(&[("100644", "file", file)]);
        let second = fixture.tree(&[("40000", "dir", directory), ("100644", "file", file), ("120000", "link", link)]);
        let base = fixture.commit(first, &[], 1, "first commit");
        let side = fixture.commit(first, &[base], 2, "side work");
        let top = fixture.commit(second, &[base, side], 3, "merge side");
        let tag = fixture.tag(top, ObjectKind::Commit, "v1");
        fixture.file("refs/heads/main", format!("{top}\n"));
        fixture.file("refs/heads/side", format!("{side}\n"));
        fixture.file("refs/tags/v1", format!("{tag}\n"));
        let (null, person) = (Oid::null(hash), "A <a@x>");
        fixture.file(
            "logs/HEAD",
            format!(
                "{null} {base} {person} 10 +0000\tcommit (initial): first\n\
                 {base} {side} {person} 20 +0000\tcheckout: moving from main to side\n\
                 {side} {top} {person} 30 +0000\tcheckout: moving from side to main\n"
            ),
        );
        fixture.file("logs/refs/heads/main", format!("{null} {base} {person} 10 +0000\tx\n{base} {top} {person} 30 +0000\ty\n"));
        Self { fixture, file, nested, trees: [first, second], commits: [base, side, top], tag }
    }

    fn with<T>(&self, directory: &str, ask: impl FnOnce(&ObjectNames<'_>) -> T) -> (T, String) {
        let refs = self.fixture.refs();
        let odb = self.fixture.open(&refs).unwrap();
        let directory = self.fixture.root().join(directory);
        let names = ObjectNames::new(&self.fixture.repository, &self.fixture.environment, &directory, &refs, &odb);
        let answer = ask(&names);
        let mut out = Vec::new();
        refs.notices().write_to(&mut out).unwrap();
        (answer, String::from_utf8(out).unwrap())
    }

    fn resolve(&self, name: &str, options: Options) -> (Result<Answer>, String) {
        self.with("", |names| names.resolve(name.as_bytes(), &options))
    }

    /// The id that a name must have, without any notice.
    fn id(&self, name: &str) -> Option<Oid> {
        let (answer, notices) = self.resolve(name, Options::default());
        assert_eq!(notices, "", "{name}");
        match answer.unwrap() {
            Answer::Found(named) => Some(named.oid),
            Answer::Missing => None,
            other => panic!("{name}: {other:?}"),
        }
    }

    fn failure(&self, directory: &str, name: &str) -> String {
        let options = Options { explain: true, ..Options::default() };
        match self.with(directory, |names| names.resolve(name.as_bytes(), &options)).0 {
            Err(Error::Fatal(text)) => String::from_utf8(text).unwrap(),
            other => panic!("{name}: {other:?}"),
        }
    }
}

const MISSING: std::result::Result<Answer, Error> = Ok(Answer::Missing);

#[test]
fn revisions_reach_parents_and_peeled_objects() {
    for hash in [HashKind::Sha1, HashKind::Sha256] {
        let history = History::new("names-revisions", hash);
        let [base, side, top] = history.commits;
        let [first, second] = history.trees;
        for (name, expected) in [
            ("HEAD", top),
            ("@", top),
            ("main", top),
            ("heads/side", side),
            ("v1", history.tag),
            ("v1^{}", top),
            ("v1^0", top),
            ("v1^{commit}", top),
            ("v1^{tree}", second),
            ("v1^{object}", history.tag),
            ("v1^{tag}", history.tag),
            ("HEAD^", base),
            ("HEAD^1", base),
            ("HEAD^2", side),
            ("HEAD^2^", base),
            ("HEAD~1", base),
            ("HEAD~0", top),
            ("HEAD^2~", base),
            ("side^{tree}", first),
            ("HEAD^{/side}", top),
            ("HEAD^{/^side}", side),
            (":/first", base),
            ("HEAD@{0}", top),
            ("HEAD@{1}", side),
            ("@{1}", base),
            ("main@{1}", base),
            ("main@{1990-01-01}", top),
            ("main@{now}", top),
            ("main@{yesterday}:file", history.file),
            ("@{-1}", side),
            ("@{-2}", top),
            ("@{-1}^", base),
        ] {
            assert_eq!(history.id(name), Some(expected), "{name}");
        }
        for name in ["none", "HEAD^3", "HEAD~2", "HEAD^{none}", "HEAD^{/nothing}", "@{-3}", "HEAD^99999999999", "", "main@{nonsense}"] {
            assert_eq!(history.id(name), None, "{name}");
        }
        assert_eq!(history.id(&format!("v1-3-g{}", &top.to_string()[..12])), Some(top));
        assert_eq!(history.id(&top.to_string()), Some(top));
        assert_eq!(history.id(&top.to_string().to_uppercase()), Some(top));
        let unknown = "1".repeat(hash.hex_len());
        assert_eq!(history.id(&unknown).unwrap().to_string(), unknown, "a full id need not exist");
    }
}

#[test]
fn wrong_types_and_short_logs_are_reported() {
    let history = History::new("names-reports", HashKind::Sha1);
    let (answer, notices) = history.resolve("v1:file^{tree}", Options::default());
    assert_eq!((answer, notices), (MISSING, String::new()));
    let blob = history.file;
    let (answer, notices) = history.resolve(&format!("{blob}^{{tree}}"), Options::default());
    assert_eq!(answer, MISSING);
    let expected = format!("error: {blob}^{{tree}}: expected tree type, but the object dereferences to blob type\n");
    assert_eq!(notices, expected);
    let (answer, notices) = history.resolve(&format!("{blob}^"), Options::default());
    assert_eq!((answer, notices), (MISSING, format!("error: object {blob} is a blob, not a commit\n")));
    let expected = Error::fatal("log for 'main' only has 2 entries");
    for name in ["main@{5}", "main@{never}"] {
        assert_eq!(history.resolve(name, Options::default()).0, Err(expected.clone()), "{name}");
    }
}

#[test]
fn what_needs_a_missing_part_is_refused() {
    let history = History::new("names-refused", HashKind::Sha1);
    let [base, side, top] = history.commits;
    assert_eq!(history.id(":/a.*b"), None);
    assert_eq!(history.id("HEAD^{/[x]}"), None);
    assert_eq!(history.id(":/side work"), Some(side));
    for name in ["@{u}", "main@{upstream}", "main@{PUSH}"] {
        let answer = history.resolve(name, Options::default()).0;
        assert!(matches!(answer, Err(Error::Fatal(_))), "{name}: {answer:?}");
    }
    for step in ["^", "~", "^{}", "^{commit}"] {
        assert!(matches!(history.resolve(&format!("HEAD{}", step.repeat(MAX_STEPS + 1)), Options::default()).0, Err(Error::Unsupported(_))));
    }
    assert_eq!(history.id(&format!("HEAD{}", "^{commit}".repeat(MAX_STEPS))), Some(top));
    history.fixture.file("shallow", format!("{base}\n"));
    assert_eq!(history.id("HEAD^"), Some(base));
    history.fixture.file("shallow", format!("{top}\n"));
    assert_eq!(history.id("HEAD^"), None);
    assert_eq!(history.id("HEAD^0"), Some(top));
}

#[test]
fn paths_come_with_their_mode_and_follow_symlinks_on_request() {
    let history = History::new("names-paths", HashKind::Sha1);
    let named = |oid, mode, path: &str| Ok(Answer::Found(Named { oid, mode, path: Some(path.into()) }));
    let plain = |name| history.resolve(name, Options::default()).0;
    assert_eq!(plain("HEAD:dir/nested"), named(history.nested, Some(Mode::EXECUTABLE), "dir/nested"));
    assert_eq!(plain("main^1:file"), named(history.file, Some(Mode::FILE), "file"));
    assert_eq!(plain("v1:"), named(history.trees[1], None, ""));
    assert_eq!(plain("HEAD:link/x"), MISSING);
    let below = history.with("dir", |names| names.resolve(b"HEAD:./nested", &Options::default())).0;
    assert_eq!(below, named(history.nested, Some(Mode::EXECUTABLE), "dir/nested"));
    let above = history.with("dir", |names| names.resolve(b"HEAD:../file", &Options::default())).0;
    assert_eq!(above, named(history.file, Some(Mode::FILE), "file"));
    let outside = history.with("dir", |names| names.resolve(b"HEAD:../../file", &Options::default())).0;
    let root = history.fixture.root().display().to_string();
    assert_eq!(outside, Err(Error::fatal(format!("'../../file' is outside repository at '{root}'"))));
    let follow = |name| history.resolve(name, Options { follow_symlinks: true, ..Options::default() }).0;
    assert_eq!(follow("HEAD:link"), named(history.nested, Some(Mode::EXECUTABLE), "link"));
    assert_eq!(follow("HEAD:file/x"), Ok(Answer::NotDirectory));
    let need_path = Options { require_path: true, ..Options::default() };
    let expected = Error::fatal("<object>:<path> required, only <object> 'HEAD' given");
    assert_eq!(history.resolve("HEAD", need_path).0, Err(expected));
}

#[test]
fn failed_paths_are_explained_like_upstream() {
    let history = History::new("names-explain", HashKind::Sha1);
    std::fs::write(history.fixture.root().join("new"), "").unwrap();
    let index = Builder::new(2, HashKind::Sha1)
        .add("dir/nested", 0, Mode::FILE, history.nested)
        .add("split", 1, Mode::FILE, history.file)
        .add("split", 3, Mode::FILE, history.file);
    history.fixture.file("index", index.build());
    for (directory, name, expected) in [
        ("", "none:file", "invalid object name 'none'."),
        ("", "HEAD:new", "path 'new' exists on disk, but not in 'HEAD'"),
        ("", "HEAD:none", "path 'none' does not exist in 'HEAD'"),
        ("", ":new", "path 'new' exists on disk, but not in the index"),
        ("", ":none", "path 'none' does not exist (neither on disk nor in the index)"),
        ("", ":2:split", "path 'split' is in the index, but not at stage 2\nhint: Did you mean ':1:split'?"),
        ("", ":dir/nested/x", "path 'dir/nested/x' does not exist (neither on disk nor in the index)"),
    ] {
        assert_eq!(history.failure(directory, name), expected);
    }
    let explain = |name: &[u8]| match history.with("dir", |names| names.explain_failure(name)).0 {
        Err(Error::Fatal(text)) => String::from_utf8(text).unwrap(),
        other => panic!("{other:?}"),
    };
    std::fs::create_dir(history.fixture.root().join("dir")).unwrap();
    let hint = "path 'dir/nested' exists, but not 'nested'\n\
                hint: Did you mean 'HEAD:dir/nested' aka 'HEAD:./nested'?";
    assert_eq!(explain(b"HEAD:nested"), hint);
    let hint = "path 'dir/nested' is in the index, but not 'nested'\n\
                hint: Did you mean ':0:dir/nested' aka ':0:./nested'?";
    assert_eq!(explain(b":nested"), hint);
    assert_eq!(history.id(":dir/nested"), Some(history.nested));
    assert_eq!(history.id(":3:split"), Some(history.file));
    assert_eq!(history.id(":split"), None);
}

#[test]
fn an_earlier_branch_can_be_named_by_its_count() {
    let history = History::new("branch-ref", HashKind::Sha1);
    let refs = history.fixture.refs();
    let name = |text: &str| {
        let found = branch_ref(Some(&refs), text.as_bytes()).unwrap();
        (String::from_utf8(found.name).unwrap(), found.is_valid)
    };
    assert_eq!(name("@{-1}"), ("refs/heads/side".to_owned(), true));
    assert_eq!(name("@{-2}/x"), ("refs/heads/main/x".to_owned(), true));
    assert_eq!(name("@{-3}"), ("refs/heads/@{-3}".to_owned(), false));
    assert_eq!(name("@"), ("refs/heads/@".to_owned(), true));
}

#[test]
fn a_branch_name_that_expands_to_itself_is_refused() {
    let history = History::new("branch-loop", HashKind::Sha1);
    let id = history.commits[0];
    history.fixture.file("logs/HEAD", format!("{id} {id} A <a@x> 20 +0000\tcheckout: moving from @{{-1}} to x\n"));
    assert!(branch_ref(Some(&history.fixture.refs()), b"@{-1}x").is_err());
}

#[test]
fn short_ids_use_the_hint_and_list_the_candidates() {
    let hash = HashKind::Sha1;
    let history = History::new("names-short", hash);
    let fixture = &history.fixture;
    let top = history.commits[2];
    let commit = top.to_string();
    let blob = (0..).map(|n: u32| fixture_blob(hash, n)).find(|(oid, _)| oid.to_string()[..4] == commit[..4]);
    let (blob, text) = blob.unwrap();
    fixture.put(ObjectKind::Blob, &text);
    let short = &commit[..4];
    let ask = |name: &str, hint| history.resolve(name, Options { hint, ..Options::default() });
    let found = |oid| Ok(Answer::Found(Named { oid, mode: None, path: None }));
    assert_eq!(ask(short, Hint::Commit), (found(top), String::new()));
    assert_eq!(ask(short, Hint::Treeish), (found(top), String::new()));
    assert_eq!(ask(short, Hint::Blob), (found(blob), String::new()));
    assert_eq!(history.id(&format!("{short}^{{tree}}")), Some(history.trees[1]));
    let (answer, notices) = ask(short, Hint::Any);
    assert_eq!(answer, Ok(Answer::Ambiguous));
    assert!(notices.starts_with(&format!("error: short object ID {short} is ambiguous\nhint: The candidates are:\n")));
    assert!(notices.contains("commit 1970-01-01 - merge side\n"));
    assert!(notices.trim_end().ends_with("blob"));
    assert_eq!(history.id(&commit[..3]), None, "an id needs four digits");
    assert_eq!(history.id(&format!("{commit}00")), Some(top), "zeros pad the id of a loose object");
    assert_eq!(history.id(&format!("{commit}01")), None);
    assert_eq!(history.id(&format!("{}0", "1".repeat(hash.hex_len()))), None);
}

#[test]
fn objects_that_are_not_what_they_seem_give_no_name() {
    let history = History::new("names-damaged", HashKind::Sha1);
    let fixture = &history.fixture;
    let [_, _, top] = history.commits;
    let lying = fixture.tag(top, ObjectKind::Blob, "lying");
    let bogus = fixture.put(ObjectKind::Tag, b"object junk");
    let commit = fixture.put(ObjectKind::Commit, b"tree junk");
    let gone = fixture.tag(Oid::null(HashKind::Sha1), ObjectKind::Commit, "gone");
    let ask = |name: String| {
        let (answer, notices) = history.resolve(&name, Options::default());
        assert_eq!(answer, Ok(Answer::Missing), "{name}");
        notices
    };
    assert_eq!(ask(format!("{lying}^0")), format!("error: object {lying} is a blob, not a commit\n"));
    let mismatch = format!("error: object {top} is a blob, not a commit\n");
    assert_eq!(ask(format!("{lying}^{{commit}}")), mismatch);
    for suffix in ["^0", "~1", "^{}", "^{object}", "^{commit}", ":file"] {
        assert_eq!(ask(format!("{bogus}{suffix}")), "", "{suffix}");
    }
    assert_eq!(ask(format!("{commit}:file")), "");
    assert_eq!(ask(format!("{commit}^0")), format!("error: bogus commit object {commit}\n"));
    assert_eq!(ask(format!("{gone}~1")), format!("error: Could not read {}\n", Oid::null(HashKind::Sha1)));
}

#[test]
fn a_pack_that_appears_later_is_found_by_a_short_id() {
    let history = History::new("names-rescan", HashKind::Sha1);
    let (oid, text) = fixture_blob(HashKind::Sha1, 77);
    let short = oid.to_string()[..12].to_string();
    history.with("", |names| {
        let ask = || names.resolve(short.as_bytes(), &Options::default()).unwrap();
        assert_eq!(ask(), Answer::Missing);
        let packs = history.fixture.objects().join("pack");
        write(&packs, "late", HashKind::Sha1, &[(oid, Packed::Plain(ObjectKind::Blob, &text))]);
        assert_eq!(ask(), Answer::Found(Named { oid, mode: None, path: None }));
    });
}

fn fixture_blob(hash: HashKind, number: u32) -> (Oid, Vec<u8>) {
    let text = number.to_string().into_bytes();
    (crate::object::hash_object(hash, ObjectKind::Blob, &text).unwrap(), text)
}

#[test]
fn ambiguous_refs_warn_and_the_first_rule_wins() {
    let history = History::new("names-ambiguous", HashKind::Sha1);
    let [base, side, top] = history.commits;
    history.fixture.file("refs/tags/main", format!("{base}\n"));
    let (answer, notices) = history.resolve("main", Options::default());
    assert_eq!(answer, Ok(Answer::Found(Named { oid: base, mode: None, path: None })));
    assert_eq!(notices, "warning: refname 'main' is ambiguous.\n");
    history.fixture.file(&format!("refs/heads/{top}"), format!("{side}\n"));
    let (answer, notices) = history.resolve(&top.to_string(), Options::default());
    assert_eq!(answer, Ok(Answer::Found(Named { oid: top, mode: None, path: None })));
    assert!(notices.starts_with(&format!("warning: refname '{top}' is ambiguous.\nGit normally never creates")));
    history.fixture.file("refs/heads/dangling", "ref: refs/heads/none\n");
    let (answer, notices) = history.resolve("dangling", Options::default());
    let expected = "warning: ignoring dangling symref refs/heads/dangling\n";
    assert_eq!((answer, &notices[..]), (MISSING, expected));
}
