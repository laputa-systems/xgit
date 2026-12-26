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
