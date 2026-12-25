use std::cmp::Ordering;

use crate::object::ObjectKind;
use crate::odb::{Odb, ReadResult};
use crate::oid::{HashKind, Oid};
use crate::Result;

use super::{entries, Entry, Mode};

/// How many symlinks one lookup follows.
const MAX_LINKS: usize = 40;

/// What a path below a tree names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Located {
    pub oid: Oid,
    /// `None` for the empty path, which is the starting tree itself.
    pub mode: Option<Mode>,
}

/// Where [`find_following_symlinks`] ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Found(Located),
    Missing,
    /// A symlink leads out of the tree, to this path.
    Outside(Vec<u8>),
    /// A symlink leads to nothing.
    Dangling,
    /// Too many symlinks.
    Loop,
    /// A file is used as a directory.
    NotDirectory,
}

/// Finds `path` below `tree`, which may also be a commit or a tag. Upstream `get_tree_entry`.
pub fn find(odb: &Odb, tree: &Oid, path: &[u8]) -> ReadResult<Option<Located>> {
    let mut current = *tree;
    let mut path = path;
    loop {
        let Some((root, object)) = odb.read_peeled(&current, ObjectKind::Tree)? else { return Ok(None) };
        if path.is_empty() {
            return Ok(Some(Located { oid: root, mode: None }));
        }
        let Some((entry, rest)) = step(&object.data, path, root.kind())? else { return Ok(None) };
        match rest {
            None | Some(b"") => return Ok(Some(Located { oid: entry.oid, mode: Some(entry.mode) })),
            Some(rest) => (current, path) = (entry.oid, rest),
        }
    }
}

/// The entry that `path` starts with, and what follows its slash. `None` also when a path goes
/// on below something that is no directory. Relies on the order of entries, and takes a name with
/// a slash as it is, like upstream `find_tree_entry`.
#[expect(clippy::type_complexity, reason = "an entry and the unread part of the path")]
fn step<'t, 'p>(
    data: &'t [u8],
    path: &'p [u8],
    hash: HashKind,
) -> Result<Option<(Entry<'t>, Option<&'p [u8]>)>> {
    for entry in entries(data, hash) {
        let entry = entry?;
        let Some((start, rest)) = path.split_at_checked(entry.name.len()) else { continue };
        match (start.cmp(entry.name), rest.split_first()) {
            (Ordering::Greater, _) => {}
            (Ordering::Less, _) => return Ok(None),
            (Ordering::Equal, None) => return Ok(Some((entry, None))),
            (Ordering::Equal, Some((b'/', rest))) => {
                return Ok(entry.mode.is_directory().then_some((entry, Some(rest))));
            }
            (Ordering::Equal, Some(_)) => {}
        }
    }
    Ok(None)
}

/// Like [`find`], but a symlink on the way or at the end is followed inside the tree. Upstream
/// `get_tree_entry_follow_symlinks`.
pub fn find_following_symlinks(odb: &Odb, tree: &Oid, path: &[u8]) -> ReadResult<Outcome> {
    let Some((root, object)) = odb.read_peeled(tree, ObjectKind::Tree)? else { return Ok(Outcome::Missing) };
    let mut directories = vec![(root, object.data)];
    let mut path = path.to_vec();
    let mut links = 0;
    let failed = |links: usize| if links == 0 { Outcome::Missing } else { Outcome::Dangling };
    let mut is_new = true;
    loop {
        if std::mem::take(&mut is_new)
            && !path.is_empty()
            && let Some((oid, data)) = directories.last()
        {
            match entries(data, oid.kind()).ahead {
                None => return Ok(failed(links)),
                Some(Err(error)) => return Err(error.into()),
                Some(Ok(_)) => {}
            }
        }
        let slashes = path.iter().take_while(|&&byte| byte == b'/').count();
        path.drain(..slashes);
        let Some((current, data)) = directories.last() else { return Ok(failed(links)) };
        if path.is_empty() {
            let mode = (directories.len() > 1).then_some(Mode::DIRECTORY);
            return Ok(Outcome::Found(Located { oid: *current, mode }));
        }
        let end = path.iter().position(|&byte| byte == b'/').unwrap_or(path.len());
        if path[..end] == *b".." {
            if directories.len() == 1 {
                return Ok(Outcome::Outside(path));
            }
            directories.pop();
            path.drain(..end);
            continue;
        }
        let found = step(data, &path[..end], current.kind())?.map(|(entry, _)| (entry.oid, entry.mode));
        let is_last = end == path.len();
        match found {
            Some((oid, mode)) if mode.is_directory() => {
                if is_last {
                    return Ok(Outcome::Found(Located { oid, mode: Some(mode) }));
                }
                let Some((oid, object)) = odb.read_peeled(&oid, ObjectKind::Tree)? else {
                    return Ok(failed(links));
                };
                directories.push((oid, object.data));
                is_new = true;
                path.drain(..=end);
            }
            Some((oid, mode)) if mode.is_symlink() => {
                if links == MAX_LINKS {
                    return Ok(Outcome::Loop);
                }
                links += 1;
                let Some(link) = odb.read(&oid)? else { return Ok(Outcome::Dangling) };
                if link.data.starts_with(b"/") {
                    return Ok(Outcome::Outside(link.data));
                }
                path.splice(..end, link.data);
            }
            Some((oid, mode)) if mode.object_kind() == ObjectKind::Blob => {
                let located = Located { oid, mode: Some(mode) };
                return Ok(if is_last { Outcome::Found(located) } else { Outcome::NotDirectory });
            }
            _ => return Ok(failed(links)),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::odb::tests::Fixture;
    use crate::odb::ReadError;

    use super::*;

    #[test]
    fn plain_lookups_descend_and_symlinks_are_followed_inside_the_tree() {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let fixture = Fixture::new("tree-find", hash);
            let file = fixture.put(ObjectKind::Blob, b"file");
            let link = |target: &str| fixture.put(ObjectKind::Blob, target.as_bytes());
            let deep = fixture.tree(&[("100644", "f", file), ("120000", "up", link("../../top"))]);
            let directory = fixture.tree(&[("120000", "back", link("deep/up")), ("40000", "deep", deep)]);
            let root = fixture.tree(&[
                ("120000", "absolute", link("/etc/x")),
                ("120000", "away", link("dir/../../out/x")),
                ("120000", "dangling", link("dir/none")),
                ("40000", "dir", directory),
                ("120000", "dirlink", link("dir/deep/")),
                ("120000", "loop", link("loop")),
                ("160000", "module", Oid::null(hash)),
                ("100644", "top", file),
            ]);
            let odb = fixture.odb();
            let located = |oid, mode| Located { oid, mode: Some(mode) };
            let plain = |path: &str| find(&odb, &root, path.as_bytes()).unwrap();
            assert_eq!(plain(""), Some(Located { oid: root, mode: None }));
            assert_eq!(plain("dir/deep/f"), Some(located(file, Mode::FILE)));
            assert_eq!(plain("dir/deep/"), Some(located(deep, Mode::DIRECTORY)));
            for missing in ["none", "top/x", "dirlink/f", "dir//deep", "module/x"] {
                assert_eq!(plain(missing), None, "{missing}");
            }
            let follow = |path: &str| find_following_symlinks(&odb, &root, path.as_bytes()).unwrap();
            for path in ["top", "dirlink/f", "dir/back", "dir/deep/up", "/dir//deep/../deep/f"] {
                assert_eq!(follow(path), Outcome::Found(located(file, Mode::FILE)), "{path}");
            }
            assert_eq!(follow("dirlink"), Outcome::Found(located(deep, Mode::DIRECTORY)));
            assert_eq!(follow("absolute"), Outcome::Outside(b"/etc/x".to_vec()));
            assert_eq!(follow("away"), Outcome::Outside(b"../out/x".to_vec()));
            assert_eq!(follow("dangling"), Outcome::Dangling);
            assert_eq!(follow("loop"), Outcome::Loop);
            assert_eq!(follow("top/x"), Outcome::NotDirectory);
            assert_eq!(follow("none"), Outcome::Missing);
        }
    }

    #[test]
    fn names_are_found_by_order_and_may_hold_a_slash() {
        let hash = HashKind::Sha1;
        let raw = |names: &[(&str, &str)]| {
            let entry = |(mode, name): &(&str, &str)| [mode.as_bytes(), b" ", name.as_bytes(), b"\0", &[7; 20]].concat();
            names.iter().flat_map(entry).collect::<Vec<u8>>()
        };
        let found = |data: &[u8], path: &str| {
            step(data, path.as_bytes(), hash).map(|found| found.map(|(entry, rest)| (entry.name.to_vec(), rest.map(<[u8]>::to_vec))))
        };
        let data = raw(&[("100644", "b"), ("100644", "a"), ("40000", "c"), ("100644", "d/e")]);
        assert_eq!(found(&data, "a"), Ok(None));
        assert_eq!(found(&data, "b"), Ok(Some((b"b".to_vec(), None))));
        assert_eq!(found(&data, "b/x"), Ok(None));
        assert_eq!(found(&data, "c/x/y"), Ok(Some((b"c".to_vec(), Some(b"x/y".to_vec())))));
        assert_eq!(found(&data, "d/e"), Ok(Some((b"d/e".to_vec(), None))));
        assert_eq!(found(&data, "c2"), Ok(None));
        let bad = [data, raw(&[("1o", "z")])].concat();
        assert_eq!(found(&bad, "c"), Ok(Some((b"c".to_vec(), None))));
        assert!(found(&bad, "d/e").is_err());
    }

    #[test]
    fn a_damaged_or_missing_tree_is_not_a_missing_path() {
        let fixture = Fixture::new("tree-damaged", HashKind::Sha1);
        let bad = fixture.put(ObjectKind::Tree, b"junk");
        let root = fixture.tree(&[("40000", "bad", bad)]);
        let odb = fixture.odb();
        for path in [&b"bad/x"[..], b"bad/x/y"] {
            assert!(matches!(find(&odb, &root, path), Err(ReadError::Failed(_))));
            assert!(matches!(find_following_symlinks(&odb, &root, path), Err(ReadError::Failed(_))));
        }
    }
}
