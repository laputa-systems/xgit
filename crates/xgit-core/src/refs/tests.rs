use std::fs;

use crate::object::ObjectKind;
use crate::odb::tests::Fixture;
use crate::odb::Notice;

use super::*;

fn id(hash: HashKind, digit: char) -> Oid {
    Oid::from_hex(hash, digit.to_string().repeat(hash.hex_len()).as_bytes()).unwrap()
}

fn found(name: &str, oid: Oid) -> Resolution {
    Resolution::Found { name: name.into(), oid }
}

fn names(refs: &Refs, prefix: &str) -> Vec<String> {
    let listed = refs.list(prefix.as_bytes()).unwrap();
    listed.into_iter().map(|reference| String::from_utf8(reference.name).unwrap()).collect()
}

#[test]
fn loose_refs_win_over_packed_ones_and_lists_are_sorted() {
    for hash in [HashKind::Sha1, HashKind::Sha256] {
        let fixture = Fixture::new("refs-order", hash);
        let [a, b, c] = ['a', 'b', 'c'].map(|digit| id(hash, digit));
        fixture.file(
            "packed-refs",
            format!(
                "# pack-refs with: peeled fully-peeled sorted \n\
                 {a} refs/heads/a-b\n{a} refs/heads/main\n{a} refs/tags/v1\n^{c}\n{a} refs/tags/v2\n"
            ),
        );
        fixture.file("refs/heads/main", format!("{b}\n"));
        fixture.file("refs/heads/a/c", format!("{b}\n"));
        fixture.file("refs/heads/z.lock", "");
        let refs = fixture.refs();
        assert_eq!(refs.resolve(b"refs/heads/main"), Ok(found("refs/heads/main", b)));
        assert_eq!(refs.resolve(b"HEAD"), Ok(found("refs/heads/main", b)));
        assert_eq!(refs.read(b"HEAD"), Ok(Some(Target::Symbolic(b"refs/heads/main".to_vec()))));
        assert_eq!(refs.resolve(b"refs/heads/a-b"), Ok(found("refs/heads/a-b", a)));
        assert_eq!(refs.resolve(b"refs/heads/none"), Ok(Resolution::Missing));
        assert_eq!(names(&refs, "refs/heads/"), ["refs/heads/a-b", "refs/heads/a/c", "refs/heads/main"]);
        assert_eq!(names(&refs, "refs/heads/a/"), ["refs/heads/a/c"]);
        let tags = refs.list(b"refs/tags/").unwrap();
        assert_eq!(tags.iter().map(|tag| tag.peeled).collect::<Vec<_>>(), [Peeled::To(c), Peeled::NotATag]);
        let odb = fixture.open(&refs).unwrap();
        assert_eq!((refs.peel(&tags[0], &odb), refs.peel(&tags[1], &odb)), (Ok(Some(c)), Ok(None)));
        fixture.file("packed-refs", format!("{c} refs/heads/a-b\n"));
        assert_eq!(refs.resolve(b"refs/heads/a-b"), Ok(found("refs/heads/a-b", c)), "a rewritten file counts");
    }
}

#[test]
fn missing_default_names_an_unborn_branch_or_reports_broken() {
    let fixture = Fixture::new("refs-missing-default", HashKind::Sha1);
    let oid = id(HashKind::Sha1, 'a');
    fixture.file("refs/heads/x", format!("{oid}\n"));
    fixture.file("refs/heads/junk", "not an id\n");
    fixture.file("refs/heads/invalid", "ref: refs/heads/bad.lock\n");
    fixture.file("refs/heads/chain", "ref: refs/heads/x\n");
    fixture.file("refs/heads/dangling", "ref: refs/heads/none\n");
    let refs = fixture.refs();
    let broken = Error::Fatal(b"your current branch appears to be broken".to_vec());
    let unborn = |branch: &str| Error::Fatal(format!("your current branch '{branch}' does not have any commits yet").into_bytes());
    assert_eq!(refs.missing_default_error(b"HEAD"), unborn("main"));
    assert_eq!(refs.missing_default_error(b"refs/heads/dangling"), unborn("none"));
    assert_eq!(refs.missing_default_error(b"refs/heads/chain"), unborn("x"));
    for name in [
        &b"refs/heads/junk"[..],
        b"refs/heads/invalid",
        b"refs/heads/x",
        b"totally-bogus",
        b"refs/heads/bad.lock",
    ] {
        assert_eq!(refs.missing_default_error(name), broken, "{}", name.escape_ascii());
    }
}

#[test]
fn symbolic_refs_end_somewhere_or_say_why_not() {
    let fixture = Fixture::new("refs-symbolic", HashKind::Sha1);
    let oid = id(HashKind::Sha1, 'a');
    for (name, content) in [
        ("0", format!("{oid}\n")),
        ("1", "ref: refs/heads/0\n".into()),
        ("2", "ref:refs/heads/1".into()),
        ("3", "ref: refs/heads/2\n".into()),
        ("4", "ref: refs/heads/3\n".into()),
        ("5", "ref: refs/heads/4\n".into()),
        ("dangling", "ref: refs/heads/none\n".into()),
        ("escape", "ref: refs/../../secret\n".into()),
        ("loop", "ref: refs/heads/pool\n".into()),
        ("pool", "ref: refs/heads/loop\n".into()),
        ("junk", "not an id\n".into()),
        ("empty", String::new()),
        ("long", format!("{oid}0\n")),
        ("feed", format!("{oid}\x0c\n")),
        ("null", format!("{}\n", Oid::null(HashKind::Sha1))),
    ] {
        fixture.file(&format!("refs/heads/{name}"), content);
    }
    let refs = fixture.refs();
    let resolve = |name: &str| refs.resolve(format!("refs/heads/{name}").as_bytes()).unwrap();
    assert_eq!(resolve("4"), found("refs/heads/0", oid));
    assert_eq!(resolve("5"), Resolution::TooDeep);
    assert_eq!(resolve("dangling"), Resolution::Dangling);
    assert_eq!(resolve("escape"), Resolution::Dangling);
    assert_eq!(resolve("loop"), Resolution::TooDeep);
    for name in ["junk", "empty", "long", "feed"] {
        assert_eq!(resolve(name), Resolution::Broken, "{name}");
    }
    assert_eq!(names(&refs, "refs/heads/").len(), 5);
    let all = refs.list_all(b"refs/heads/").unwrap();
    let reason = |name: &[u8]| {
        let failures = all.iter().filter_map(|listed| listed.as_ref().err());
        failures.into_iter().find(|failed| failed.name == name).map(|failed| failed.reason.clone())
    };
    assert_eq!(all.len(), 15);
    assert_eq!(reason(b"refs/heads/null"), Some(Resolution::Broken));
    assert_eq!(reason(b"refs/heads/loop"), Some(Resolution::TooDeep));
    assert!(refs.list(b"refs/heads/1").unwrap()[0].is_symbolic);
}

#[test]
fn advertised_refs_include_broken_direct_refs_only_with_ref_paranoia() {
    let fixture = Fixture::new("refs-advertised", HashKind::Sha1);
    let a = id(HashKind::Sha1, 'a');
    fixture.file("refs/heads/main", format!("{a}\n"));
    fixture.file("refs/heads/junk", "a\n");
    fixture.file("refs/heads/null", format!("{}\n", Oid::null(HashKind::Sha1)));
    fixture.file("refs/heads/dangling", "ref: refs/heads/none\n");
    fixture.file("refs/heads/chain", "ref: refs/heads/main\n");
    let refs = fixture.refs();
    let names = |paranoia| {
        refs.list_advertised(b"refs/heads/", paranoia)
            .unwrap()
            .into_iter()
            .map(|reference| (String::from_utf8(reference.name).unwrap(), reference.oid, reference.is_symbolic))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(true),
        [
            ("refs/heads/chain".to_owned(), a, true),
            ("refs/heads/junk".to_owned(), Oid::null(HashKind::Sha1), false),
            ("refs/heads/main".to_owned(), a, false),
            ("refs/heads/null".to_owned(), Oid::null(HashKind::Sha1), false),
        ]
    );
    assert_eq!(
        names(false),
        [
            ("refs/heads/chain".to_owned(), a, true),
            ("refs/heads/main".to_owned(), a, false),
        ]
    );
}

#[test]
fn names_that_leave_the_ref_store_are_never_opened() {
    let fixture = Fixture::new("refs-names", HashKind::Sha1);
    fs::write(fixture.root().join("outside"), format!("{}\n", id(HashKind::Sha1, 'a'))).unwrap();
    let refs = fixture.refs();
    for name in [&b"../outside"[..], b"refs/../../outside", b"/etc/passwd", b"", b"refs/heads/a b"] {
        assert_eq!((refs.read(name), refs.resolve(name)), (Ok(None), Ok(Resolution::Missing)));
        assert_eq!(refs.reflog(name), Ok(None));
    }
}

#[test]
fn badly_named_safe_refs_are_read_only_when_allowed() {
    let fixture = Fixture::new("refs-bad-names", HashKind::Sha1);
    let a = id(HashKind::Sha1, 'a');
    fixture.file("refs/heads/broken...ref", format!("{a}\n"));
    fixture.file("refs/heads/broken...symref", "ref: refs/heads/main\n");
    let refs = fixture.refs();
    assert_eq!(refs.read(b"refs/heads/broken...ref"), Ok(None));
    assert_eq!(refs.read(b"refs/heads/broken...symref"), Ok(None));
    assert_eq!(refs.read_allow_bad_name(b"refs/heads/broken...ref"), Ok(Some(Target::Broken)));
    assert_eq!(
        refs.read_allow_bad_name(b"refs/heads/broken...symref"),
        Ok(Some(Target::Symbolic(b"refs/heads/main".to_vec())))
    );
    assert_eq!(refs.read_allow_bad_name(b"refs/../outside"), Ok(None));
    assert_eq!(refs.read_allow_bad_name(b"../outside"), Ok(None));
    assert_eq!(refs.read_allow_bad_name(b"refs/heads/missing"), Ok(None));
}

#[test]
fn a_linked_worktree_has_its_own_head_and_shares_branches() {
    let mut fixture = Fixture::new("refs-worktree", HashKind::Sha1);
    let [a, b, c] = ['a', 'b', 'c'].map(|digit| id(HashKind::Sha1, digit));
    fixture.file("refs/heads/main", format!("{a}\n"));
    fixture.file("refs/bisect/bad", format!("{a}\n"));
    fixture.file("worktrees/w/HEAD", format!("{b}\n"));
    fixture.file("worktrees/w/commondir", "../..\n");
    fixture.file("worktrees/w/refs/bisect/bad", format!("{c}\n"));
    fixture.file("worktrees/w/logs/HEAD", format!("{a} {b} A <a> 1 +0000\tmoved\n"));
    let main = fixture.refs();
    assert_eq!(main.resolve(b"worktrees/w/HEAD"), Ok(found("worktrees/w/HEAD", b)));
    fixture.repository.git_dir = fixture.repository.common_dir.join("worktrees/w");
    let linked = fixture.refs();
    assert_eq!(linked.resolve(b"HEAD"), Ok(found("HEAD", b)));
    assert_eq!(linked.resolve(b"main-worktree/HEAD"), Ok(found("refs/heads/main", a)));
    assert_eq!(linked.resolve(b"refs/heads/main"), Ok(found("refs/heads/main", a)));
    assert_eq!(names(&linked, "refs/"), ["refs/bisect/bad", "refs/heads/main"]);
    assert_eq!(linked.resolve(b"refs/bisect/bad"), Ok(found("refs/bisect/bad", c)));
    assert_eq!(main.resolve(b"refs/bisect/bad"), Ok(found("refs/bisect/bad", a)));
    assert_eq!(linked.reflog(b"HEAD").unwrap().unwrap().entries[0].message, b"moved");
    assert_eq!(main.reflog(b"HEAD"), Ok(None));
}

#[test]
fn short_names_stay_unambiguous() {
    let fixture = Fixture::new("refs-shorten", HashKind::Sha1);
    let oid = id(HashKind::Sha1, 'a');
    for name in ["heads/one", "heads/two", "tags/two", "remotes/o/HEAD"] {
        fixture.file(&format!("refs/{name}"), format!("{oid}\n"));
    }
    let refs = fixture.refs();
    let short = |full: &[u8], strict| String::from_utf8(refs.shorten(full, strict).unwrap()).unwrap();
    assert_eq!(short(b"refs/heads/one", true), "one");
    assert_eq!(short(b"refs/heads/two", false), "heads/two");
    assert_eq!(short(b"refs/tags/two", false), "two");
    assert_eq!(short(b"refs/tags/two", true), "tags/two");
    assert_eq!(short(b"refs/remotes/o/HEAD", false), "o");
}

#[test]
fn peeling_reads_the_tag_when_nothing_is_stored() {
    let fixture = Fixture::new("refs-peel", HashKind::Sha1);
    let blob = fixture.put(ObjectKind::Blob, b"x");
    let tag = fixture.tag(blob, ObjectKind::Blob, "t");
    let broken = fixture.tag(id(HashKind::Sha1, 'a'), ObjectKind::Blob, "t");
    for (name, oid) in [("a", tag), ("b", blob), ("c", broken)] {
        fixture.file(&format!("refs/tags/{name}"), format!("{oid}\n"));
    }
    let refs = fixture.refs();
    let odb = fixture.open(&refs).unwrap();
    let listed = refs.list(b"refs/tags/").unwrap();
    assert_eq!(refs.peel(&listed[0], &odb), Ok(Some(blob)));
    assert_eq!(refs.peel(&listed[1], &odb), Ok(None));
    assert_eq!(refs.peel(&listed[2], &odb), Ok(None));
}

#[test]
fn unreadable_files_are_errors() {
    let fixture = Fixture::new("refs-refused", HashKind::Sha1);
    fixture.file("packed-refs", "junk\n");
    let refs = fixture.refs();
    assert!(refs.resolve(b"refs/heads/none").is_err());
    assert!(refs.list(b"refs/").is_err());
    refs.notices().warning("kept");
    assert_eq!(refs.notices().take(), [Notice::Warning(b"kept".to_vec())]);
}
