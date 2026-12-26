use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;

use crate::Error;
use crate::odb::Odb;
use crate::odb::tests::Fixture;
use crate::oid::HashKind;
use crate::refs::Refs;

use super::*;

#[test]
fn ref_names_expand_and_paths_follow_fanout() {
    let mut name = b"commits".to_vec();
    expand_notes_ref(&mut name);
    assert_eq!(name, b"refs/notes/commits");
    let mut name = b"notes/foo".to_vec();
    expand_notes_ref(&mut name);
    assert_eq!(name, b"refs/notes/foo");
    let path = construct_path_with_fanout(&[0xab, 0xcd], 1);
    assert_eq!(path, b"ab/cd");
    assert_eq!(CombineNotes::parse(b"CAT_SORT_UNIQ"), Some(CombineNotes::CatSortUniq));
    assert_eq!(CombineNotes::parse(b"nah"), None);
}

#[test]
fn abort_removes_the_merge_worktree_and_fails_when_it_is_missing() {
    let fixture = Fixture::new("notes-abort", HashKind::Sha1);
    let refs = fixture.refs();
    let odb = fixture.odb();
    let notes =
        Notes::new(&fixture.repository, &fixture.environment, &refs, &odb, fixture.root()).unwrap();
    let mut out = Vec::new();
    assert_eq!(
        merge_abort(&notes, 0, &mut out),
        Err(Error::failed(b"failed to remove 'git notes merge' worktree".to_vec()))
    );
    let worktree = fixture.repository.git_dir.join(NOTES_MERGE_WORKTREE);
    fs::create_dir_all(worktree.join("dir")).unwrap();
    fs::write(worktree.join("file"), "note").unwrap();
    fs::write(worktree.join("dir/child"), "note").unwrap();
    assert_eq!(merge_abort(&notes, 0, &mut out), Ok(()));
    assert!(out.is_empty());
    assert!(worktree.is_dir());
    assert_eq!(fs::read_dir(&worktree).unwrap().count(), 0);
    assert_eq!(merge_abort(&notes, 3, &mut out), Ok(()));
    let mut expected = b"Removing notes merge worktree at ".to_vec();
    expected.extend_from_slice(fixture.repository.setup.git_dir.as_os_str().as_bytes());
    expected.extend_from_slice(b"/NOTES_MERGE_WORKTREE/*\n");
    assert_eq!(out, expected);
}

#[test]
fn merge_worktree_display_follows_the_setup_git_dir_name() {
    let mut fixture = Fixture::new("notes-display", HashKind::Sha1);
    for (git_dir, expected) in [
        (".git", ".git/NOTES_MERGE_WORKTREE"),
        (".", "NOTES_MERGE_WORKTREE"),
        ("/repo/.git/worktrees/wt", "/repo/.git/worktrees/wt/NOTES_MERGE_WORKTREE"),
    ] {
        fixture.repository.setup.git_dir = PathBuf::from(git_dir);
        let refs: Refs = fixture.refs();
        let odb: Odb = fixture.odb();
        let notes =
            Notes::new(&fixture.repository, &fixture.environment, &refs, &odb, fixture.root()).unwrap();
        assert_eq!(merge_worktree_display(&notes), PathBuf::from(expected));
    }
}
