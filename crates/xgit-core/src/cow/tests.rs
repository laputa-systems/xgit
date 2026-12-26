use std::fs;

use crate::object::{self, ObjectKind};
use crate::oid::HashKind;

use super::{has_symlink_leading_path, hash_reader};

#[test]
fn symlink_leading_components_are_detected_without_following() {
    let root = std::env::temp_dir().join(format!("xgit-cow-symlink-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("real")).unwrap();
    std::os::unix::fs::symlink("real", root.join("link")).unwrap();
    assert!(!has_symlink_leading_path(&root, b"real/file"));
    assert!(has_symlink_leading_path(&root, b"link/file"));
    assert!(!has_symlink_leading_path(&root, b"missing/file"));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn blob_hashes_match_the_object_id() {
    let data = b"hello\n";
    let oid = object::hash_object(HashKind::Sha1, ObjectKind::Blob, data).unwrap();
    let mut cursor = std::io::Cursor::new(data);
    assert_eq!(hash_reader(&mut cursor, data.len() as u64, HashKind::Sha1), Some(oid));
    let mut cursor = std::io::Cursor::new(&b"short"[..]);
    assert_eq!(hash_reader(&mut cursor, 10, HashKind::Sha1), None);
}
