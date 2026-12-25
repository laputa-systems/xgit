//! Tests for replacement refs, listing, editing and grafts.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;

use crate::object::{self, ObjectKind};
use crate::odb::tests::Fixture;
use crate::odb::{Notices, Odb};
use crate::oid::HashKind;
use crate::refs::{Refs, Resolution};
use crate::Error;

use super::Replace;

fn texts(notices: &Notices) -> String {
    let mut out = Vec::new();
    notices.write_to(&mut out).unwrap();
    String::from_utf8(out).unwrap()
}

fn open(fixture: &Fixture) -> (Refs, Odb) {
    let refs = fixture.refs();
    let odb = fixture.open(&refs).unwrap().without_replacements();
    (refs, odb)
}

fn found(refs: &Refs, name: &[u8]) -> Option<crate::oid::Oid> {
    match refs.resolve(name).unwrap() {
        Resolution::Found { oid, .. } => Some(oid),
        _ => None,
    }
}

fn edit(fixture: &Fixture, refs: &Refs, odb: &Odb, name: &[u8], force: bool) -> crate::Result<()> {
    let replace = Replace::new(&fixture.repository, &fixture.environment, refs, odb, fixture.root());
    replace.edit(name, force, false)
}

fn delete(fixture: &Fixture, refs: &Refs, odb: &Odb, names: &[Vec<u8>]) -> crate::Result<(u8, Vec<u8>)> {
    let replace = Replace::new(&fixture.repository, &fixture.environment, refs, odb, fixture.root());
    let mut out = Vec::new();
    let status = replace.delete(names, &mut out)?;
    Ok((status, out))
}

#[test]
fn replacement_refs_check_types_and_force() {
    for hash in [HashKind::Sha1, HashKind::Sha256] {
        let fixture = Fixture::new("replace-basic", hash);
        let blob = fixture.put(ObjectKind::Blob, b"one");
        let other = fixture.put(ObjectKind::Blob, b"two");
        let tree = fixture.tree(&[]);
        let commit = fixture.commit(tree, &[], 5, "m");
        let (refs, odb) = open(&fixture);
        let replace = Replace::new(&fixture.repository, &fixture.environment, &refs, &odb, fixture.root());
        let blob_hex = blob.to_string();
        let other_hex = other.to_string();
        let commit_hex = commit.to_string();
        let blob_ref = format!("refs/replace/{blob_hex}");
        let commit_ref = format!("refs/replace/{commit_hex}");

        replace.replace_object(blob_hex.as_bytes(), other_hex.as_bytes(), false).unwrap();
        assert_eq!(found(&refs, blob_ref.as_bytes()), Some(other));
        assert_eq!(found(&refs, commit_ref.as_bytes()), None);

        let duplicate = replace.replace_object(blob_hex.as_bytes(), other_hex.as_bytes(), false).unwrap_err();
        assert_eq!(
            duplicate,
            Error::Failed {
                message: format!("replace ref '{blob_ref}' already exists").into_bytes(),
                status: 255,
            }
        );

        let mismatch = replace.replace_object(commit_hex.as_bytes(), other_hex.as_bytes(), false).unwrap_err();
        assert_eq!(
            mismatch,
            Error::Failed {
                message: format!(
                    "Objects must be of the same type.\n'{commit_hex}' points to a replaced object of type 'commit'\nwhile '{other_hex}' points to a replacement object of type 'blob'."
                )
                .into_bytes(),
                status: 255,
            }
        );
        replace.replace_object(commit_hex.as_bytes(), other_hex.as_bytes(), true).unwrap();
        assert_eq!(found(&refs, commit_ref.as_bytes()), Some(other));

        let mut out = Vec::new();
        assert_eq!(replace.delete(&[blob_hex.as_bytes().to_vec()], &mut out).unwrap(), 0);
        assert_eq!(out, format!("Deleted replace ref '{blob_hex}'\n").into_bytes());
        assert_eq!(found(&refs, blob_ref.as_bytes()), None);

        out.clear();
        assert_eq!(replace.delete(&[blob_hex.as_bytes().to_vec()], &mut out).unwrap(), 1);
        assert_eq!(texts(odb.notices()), format!("error: replace ref '{blob_hex}' not found\n"));
        out.clear();
        assert_eq!(replace.delete(&[b"bogus".to_vec()], &mut out).unwrap(), 1);
        assert_eq!(texts(odb.notices()), "error: failed to resolve 'bogus' as a valid ref\n");
    }
}

#[test]
fn listing_filters_and_formats() {
    let fixture = Fixture::new("replace-list", HashKind::Sha1);
    let blob = fixture.put(ObjectKind::Blob, b"x");
    let tree = fixture.tree(&[]);
    let commit = fixture.commit(tree, &[], 5, "m");
    let tag = fixture.tag(commit, ObjectKind::Commit, "t");
    let blob_hex = blob.to_string();
    let commit_hex = commit.to_string();
    let tag_hex = tag.to_string();
    fixture.file(&format!("refs/replace/{commit_hex}"), format!("{tag_hex}\n"));
    fixture.file(&format!("refs/replace/{blob_hex}"), format!("{tree}\n"));
    let (refs, odb) = open(&fixture);
    let replace = Replace::new(&fixture.repository, &fixture.environment, &refs, &odb, fixture.root());

    let mut out = Vec::new();
    replace.list(None, None, &mut out).unwrap();
    let mut lines: Vec<String> = String::from_utf8(out).unwrap().lines().map(str::to_owned).collect();
    lines.sort();
    let mut expected = vec![blob_hex.clone(), commit_hex.clone()];
    expected.sort();
    assert_eq!(lines, expected);

    let mut out = Vec::new();
    replace.list(Some(format!("{}*", &blob_hex[..2]).as_bytes()), None, &mut out).unwrap();
    assert_eq!(out, format!("{blob_hex}\n").into_bytes());

    let mut out = Vec::new();
    replace.list(None, Some(b"medium"), &mut out).unwrap();
    let mut lines: Vec<String> = String::from_utf8(out).unwrap().lines().map(str::to_owned).collect();
    lines.sort();
    let mut expected = vec![format!("{blob_hex} -> {tree}"), format!("{commit_hex} -> {tag_hex}")];
    expected.sort();
    assert_eq!(lines, expected);

    let mut out = Vec::new();
    replace.list(None, Some(b"long"), &mut out).unwrap();
    let mut lines: Vec<String> = String::from_utf8(out).unwrap().lines().map(str::to_owned).collect();
    lines.sort();
    let mut expected = vec![
        format!("{blob_hex} (blob) -> {tree} (tree)"),
        format!("{commit_hex} (commit) -> {tag_hex} (tag)"),
    ];
    expected.sort();
    assert_eq!(lines, expected);

    let error = replace.list(None, Some(b"bogus"), &mut Vec::new()).unwrap_err();
    assert_eq!(
        error,
        Error::Failed {
            message: b"invalid replace format 'bogus'\nvalid formats are 'short', 'medium' and 'long'".to_vec(),
            status: 255,
        }
    );
}

#[test]
fn grafting_rewrites_parents_and_peels_tags() {
    for hash in [HashKind::Sha1, HashKind::Sha256] {
        let fixture = Fixture::new("replace-graft", hash);
        let tree = fixture.tree(&[]);
        let first = fixture.commit(tree, &[], 5, "one");
        let second = fixture.commit(tree, &[first], 5, "two");
        let third = fixture.commit(tree, &[second], 5, "three");
        let (refs, odb) = open(&fixture);
        let replace = Replace::new(&fixture.repository, &fixture.environment, &refs, &odb, fixture.root());
        let first_hex = first.to_string();
        let second_hex = second.to_string();
        let third_hex = third.to_string();

        replace.graft(&[third_hex.as_bytes().to_vec(), first_hex.as_bytes().to_vec()], false).unwrap();
        let replacement = found(&refs, format!("refs/replace/{third_hex}").as_bytes()).unwrap();
        assert_ne!(replacement, third);
        let object = odb.read(&replacement).unwrap().unwrap();
        let expected = format!(
            "tree {tree}\nparent {first_hex}\nauthor A <a@x> 5 +0000\ncommitter C <c@x> 5 +0000\n\nthree\n"
        );
        assert_eq!(String::from_utf8(object.data).unwrap(), expected);

        let duplicate = replace.graft(&[third_hex.as_bytes().to_vec(), first_hex.as_bytes().to_vec()], false).unwrap_err();
        assert_eq!(
            duplicate,
            Error::Failed {
                message: format!("replace ref 'refs/replace/{third_hex}' already exists").into_bytes(),
                status: 255,
            }
        );
        replace.graft(&[third_hex.as_bytes().to_vec(), first_hex.as_bytes().to_vec()], true).unwrap();

        let same = replace.graft(&[second_hex.as_bytes().to_vec(), first_hex.as_bytes().to_vec()], false).unwrap_err();
        assert_eq!(
            same,
            Error::Failed {
                message: format!("new commit is the same as the old one: '{second_hex}'").into_bytes(),
                status: 255,
            }
        );

        let parent_tag = fixture.tag(first, ObjectKind::Commit, "parent_tag");
        fixture.file("refs/tags/parent_tag", format!("{parent_tag}\n"));
        replace.graft(&[third_hex.as_bytes().to_vec(), b"parent_tag".to_vec()], true).unwrap();
        let replacement = found(&refs, format!("refs/replace/{third_hex}").as_bytes()).unwrap();
        let object = odb.read(&replacement).unwrap().unwrap();
        let text = String::from_utf8(object.data).unwrap();
        assert!(text.contains(&format!("parent {first_hex}\n")), "{text}");
        assert!(!text.contains("parent parent_tag"), "{text}");

        let object_tag = fixture.tag(third, ObjectKind::Commit, "object_tag");
        fixture.file("refs/tags/object_tag", format!("{object_tag}\n"));
        replace.graft(&[b"object_tag".to_vec(), first_hex.as_bytes().to_vec()], true).unwrap();
        let replacement = found(&refs, format!("refs/replace/{third_hex}").as_bytes()).unwrap();
        assert_ne!(replacement, third);
        let object = odb.read(&replacement).unwrap().unwrap();
        let text = String::from_utf8(object.data).unwrap();
        assert!(text.contains(&format!("parent {first_hex}\n")), "{text}");
    }
}


#[test]
fn grafting_removes_signatures_and_checks_mergetags() {
    let fixture = Fixture::new("replace-graft-headers", HashKind::Sha1);
    let tree = fixture.tree(&[]);
    let first = fixture.commit(tree, &[], 5, "one");
    let second = fixture.commit(tree, &[first], 5, "two");
    let (refs, odb) = open(&fixture);
    let replace = Replace::new(&fixture.repository, &fixture.environment, &refs, &odb, fixture.root());
    let first_hex = first.to_string();
    let second_hex = second.to_string();

    let signed_text = format!(
        "tree {tree}\nparent {second}\nauthor A <a@x> 5 +0000\ncommitter C <c@x> 5 +0000\ngpgsig -----BEGIN PGP SIGNATURE-----\n \n abc\n -----END PGP SIGNATURE-----\n\nsigned\n"
    );
    let signed = fixture.put(ObjectKind::Commit, signed_text.as_bytes());
    let signed_hex = signed.to_string();
    replace.graft(&[signed_hex.as_bytes().to_vec()], false).unwrap();
    let replacement = found(&refs, format!("refs/replace/{signed_hex}").as_bytes()).unwrap();
    let object = odb.read(&replacement).unwrap().unwrap();
    let expected = format!("tree {tree}\nauthor A <a@x> 5 +0000\ncommitter C <c@x> 5 +0000\n\nsigned\n");
    assert_eq!(String::from_utf8(object.data).unwrap(), expected);
    assert_eq!(
        texts(odb.notices()),
        format!(
            "warning: the original commit '{signed_hex}' has a gpg signature\nwarning: the signature will be removed in the replacement commit!\n"
        )
    );

    let tag_value = format!("object {second}\ntype commit\ntag mt\ntagger T <t@x> 5 +0000\n\nm\n");
    let tag_oid = object::hash_object(HashKind::Sha1, ObjectKind::Tag, tag_value.as_bytes()).unwrap();
    let merged_text = format!(
        "tree {tree}\nparent {first}\nauthor A <a@x> 5 +0000\ncommitter C <c@x> 5 +0000\nmergetag object {second}\n type commit\n tag mt\n tagger T <t@x> 5 +0000\n \n m\n\nmerge\n"
    );
    let merged = fixture.put(ObjectKind::Commit, merged_text.as_bytes());
    let merged_hex = merged.to_string();
    let error = replace.graft(&[merged_hex.as_bytes().to_vec(), first_hex.as_bytes().to_vec()], false).unwrap_err();
    assert_eq!(
        error,
        Error::Failed {
            message: format!(
                "original commit '{merged_hex}' contains mergetag '{tag_oid}' that is discarded; use --edit instead of --graft"
            )
            .into_bytes(),
            status: 255,
        }
    );
    replace
        .graft(
            &[merged_hex.as_bytes().to_vec(), first_hex.as_bytes().to_vec(), second_hex.as_bytes().to_vec()],
            false,
        )
        .unwrap();
    let replacement = found(&refs, format!("refs/replace/{merged_hex}").as_bytes()).unwrap();
    let object = odb.read(&replacement).unwrap().unwrap();
    let text = String::from_utf8(object.data).unwrap();
    assert!(text.contains(&format!("parent {first_hex}\nparent {second_hex}\n")), "{text}");
    assert!(text.contains("mergetag object"), "{text}");

    let malformed_text = format!(
        "tree {tree}\nparent {first}\nauthor A <a@x> 5 +0000\ncommitter C <c@x> 5 +0000\nmergetag object {second}\n type commit\n\nbad\n"
    );
    let malformed = fixture.put(ObjectKind::Commit, malformed_text.as_bytes());
    let malformed_hex = malformed.to_string();
    let error = replace.graft(&[malformed_hex.as_bytes().to_vec(), first_hex.as_bytes().to_vec()], false).unwrap_err();
    assert_eq!(
        error,
        Error::Failed {
            message: format!("malformed mergetag in commit '{malformed_hex}'").into_bytes(),
            status: 255,
        }
    );
}

#[test]
fn editing_runs_the_editor_and_refuses_unchanged_objects() {
    let mut fixture = Fixture::new("replace-edit", HashKind::Sha1);
    let tree = fixture.tree(&[]);
    let commit = fixture.commit(tree, &[], 5, "m");
    let script = fixture.root().join("editor.sh");
    fs::write(&script, "#!/bin/sh\nsed -e 's/committer C/committer D/' \"$1\" > \"$1.new\"\nmv \"$1.new\" \"$1\"\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    fixture.environment.set("GIT_EDITOR", script.clone().into_os_string());
    let (refs, odb) = open(&fixture);
    let hex = commit.to_string();
    let reference = format!("refs/replace/{hex}");

    edit(&fixture, &refs, &odb, hex.as_bytes(), false).unwrap();
    let replacement = found(&refs, reference.as_bytes()).unwrap();
    assert_ne!(replacement, commit);
    let object = odb.read(&replacement).unwrap().unwrap();
    let text = String::from_utf8(object.data).unwrap();
    assert!(text.contains("committer D <c@x> 5 +0000"), "{text}");
    assert!(!text.contains("committer C"), "{text}");
    let original = odb.read(&commit).unwrap().unwrap();
    assert!(String::from_utf8(original.data).unwrap().contains("committer C"));

    let duplicate = edit(&fixture, &refs, &odb, hex.as_bytes(), false).unwrap_err();
    assert_eq!(
        duplicate,
        Error::Failed {
            message: format!("replace ref '{reference}' already exists").into_bytes(),
            status: 255,
        }
    );
    edit(&fixture, &refs, &odb, hex.as_bytes(), true).unwrap();

    assert_eq!(delete(&fixture, &refs, &odb, &[hex.as_bytes().to_vec()]).unwrap().0, 0);
    fixture.environment.set("GIT_EDITOR", ":");
    let unchanged = edit(&fixture, &refs, &odb, hex.as_bytes(), false).unwrap_err();
    assert_eq!(
        unchanged,
        Error::Failed {
            message: format!("new object is the same as the old one: '{hex}'").into_bytes(),
            status: 255,
        }
    );
    assert_eq!(found(&refs, reference.as_bytes()), None);

    let failing = fixture.root().join("failing.sh");
    fs::write(&failing, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&failing, fs::Permissions::from_mode(0o755)).unwrap();
    fixture.environment.set("GIT_EDITOR", failing.clone().into_os_string());
    let failed = edit(&fixture, &refs, &odb, hex.as_bytes(), false).unwrap_err();
    assert_eq!(failed, Error::Failed { message: b"editing object file failed".to_vec(), status: 255 });
    assert_eq!(found(&refs, reference.as_bytes()), None);
    let notices = texts(odb.notices());
    assert!(notices.contains("error: there was a problem with the editor"), "{notices}");
}

#[test]
fn converting_a_graft_file_writes_refs_or_reports_failures() {
    let fixture = Fixture::new("replace-convert", HashKind::Sha1);
    let tree = fixture.tree(&[]);
    let first = fixture.commit(tree, &[], 5, "one");
    let second = fixture.commit(tree, &[first], 5, "two");
    let third = fixture.commit(tree, &[second], 5, "three");
    let blob = fixture.put(ObjectKind::Blob, b"blob");
    let (refs, odb) = open(&fixture);
    let replace = Replace::new(&fixture.repository, &fixture.environment, &refs, &odb, fixture.root());
    let first_hex = first.to_string();
    let second_hex = second.to_string();
    let third_hex = third.to_string();
    let blob_hex = blob.to_string();
    let graft_dir = fixture.repository.common_dir.join("info");
    fs::create_dir_all(&graft_dir).unwrap();
    let graft_path = graft_dir.join("grafts");

    fs::write(&graft_path, format!("# comment\n{third_hex} {first_hex}\n{second_hex} {first_hex}\n\n")).unwrap();
    assert_eq!(replace.convert_graft_file(false).unwrap(), 0);
    assert!(!graft_path.exists());
    assert!(found(&refs, format!("refs/replace/{third_hex}").as_bytes()).is_some());
    assert!(found(&refs, format!("refs/replace/{second_hex}").as_bytes()).is_none());
    assert_eq!(texts(odb.notices()), format!("warning: graft for '{second_hex}' unnecessary\n"));

    let bad_line = format!("{blob_hex} {tree}");
    fs::write(&graft_path, format!("{bad_line}\n")).unwrap();
    assert_eq!(replace.convert_graft_file(false).unwrap(), 1);
    assert_eq!(fs::read_to_string(&graft_path).unwrap(), format!("{bad_line}\n"));
    let notices = texts(odb.notices());
    assert_eq!(
        notices,
        format!(
            "error: object {blob_hex} is a blob, not a commit\nerror: could not parse {blob_hex}\nwarning: could not convert the following graft(s):\n\n\t{bad_line}\n"
        )
    );

    fs::remove_file(&graft_path).unwrap();
    assert_eq!(replace.convert_graft_file(false).unwrap(), 1);
    assert_eq!(texts(odb.notices()), "");
}

#[test]
fn replace_ref_base_changes_the_namespace() {
    let mut fixture = Fixture::new("replace-base", HashKind::Sha1);
    let blob = fixture.put(ObjectKind::Blob, b"one");
    let other = fixture.put(ObjectKind::Blob, b"two");
    fixture.environment.set("GIT_REPLACE_REF_BASE", "refs/replace2/");
    let (refs, odb) = open(&fixture);
    let replace = Replace::new(&fixture.repository, &fixture.environment, &refs, &odb, fixture.root());
    let blob_hex = blob.to_string();
    let other_hex = other.to_string();
    replace.replace_object(blob_hex.as_bytes(), other_hex.as_bytes(), false).unwrap();
    assert_eq!(found(&refs, format!("refs/replace2/{blob_hex}").as_bytes()), Some(other));
    assert_eq!(found(&refs, format!("refs/replace/{blob_hex}").as_bytes()), None);
    let mut out = Vec::new();
    replace.list(None, None, &mut out).unwrap();
    assert_eq!(out, format!("{blob_hex}\n").into_bytes());
    replace.delete(&[blob_hex.as_bytes().to_vec()], &mut out).unwrap();
    assert_eq!(found(&refs, format!("refs/replace2/{blob_hex}").as_bytes()), None);
}
