use std::fs;
use std::os::unix::fs::MetadataExt as _;

use crate::object::ObjectKind;
use crate::odb::tests::Fixture;
use crate::oid::HashKind;
use crate::server_info::ServerInfo;

#[test]
fn writes_refs_with_peeled_tags_and_leaves_identical_files_alone() {
    let fixture = Fixture::new("server-info-refs", HashKind::Sha1);
    let tree = fixture.tree(&[]);
    let commit = fixture.commit(tree, &[], 1, "one");
    let tag = fixture.tag(commit, ObjectKind::Commit, "v1");
    fixture.file("refs/heads/main", format!("{commit}\n"));
    fixture.file("refs/tags/v1", format!("{tag}\n"));
    let server = ServerInfo::open(&fixture.repository, &fixture.environment, fixture.root()).unwrap();
    assert_eq!(server.update(false), Ok(()));
    let refs = fixture.repository.common_dir.join("info/refs");
    assert_eq!(
        fs::read(&refs).unwrap(),
        format!("{commit}\trefs/heads/main\n{tag}\trefs/tags/v1\n{commit}\trefs/tags/v1^{{}}\n").as_bytes()
    );
    let first = fs::metadata(&refs).unwrap();
    assert_eq!(server.update(false), Ok(()));
    let second = fs::metadata(&refs).unwrap();
    assert_eq!((first.ino(), first.mtime(), first.mtime_nsec()), (second.ino(), second.mtime(), second.mtime_nsec()));
    assert_eq!(server.update(true), Ok(()));
    assert_ne!(first.ino(), fs::metadata(&refs).unwrap().ino());
    let packs = fixture.repository.common_dir.join("objects/info/packs");
    assert_eq!(fs::read(&packs).unwrap(), b"\n");
    let pack_first = fs::metadata(&packs).unwrap();
    assert_eq!(server.update(false), Ok(()));
    assert_eq!(pack_first.ino(), fs::metadata(&packs).unwrap().ino());
}

#[test]
fn nested_tag_peels_to_the_first_non_tag() {
    let fixture = Fixture::new("server-info-nested-tag", HashKind::Sha1);
    let tree = fixture.tree(&[]);
    let commit = fixture.commit(tree, &[], 1, "one");
    let inner = fixture.tag(commit, ObjectKind::Commit, "inner");
    let outer = fixture.tag(inner, ObjectKind::Tag, "outer");
    fixture.file("refs/tags/outer", format!("{outer}\n"));
    let server = ServerInfo::open(&fixture.repository, &fixture.environment, fixture.root()).unwrap();
    assert_eq!(server.update(false), Ok(()));
    let refs = fs::read(fixture.repository.common_dir.join("info/refs")).unwrap();
    assert_eq!(refs, format!("{outer}\trefs/tags/outer\n{commit}\trefs/tags/outer^{{}}\n").as_bytes());
}
