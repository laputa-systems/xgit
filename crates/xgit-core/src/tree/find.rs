use crate::object::ObjectKind;
use crate::odb::{Odb, ReadResult};
use crate::oid::Oid;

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
        let Some((entry, rest)) = step(&object.data, path, odb)? else { return Ok(None) };
        match rest {
            None | Some(b"") => return Ok(Some(Located { oid: entry.oid, mode: Some(entry.mode) })),
            Some(rest) => (current, path) = (entry.oid, rest),
        }
    }
}

/// The entry for the first component of `path`, and what follows its slash. `None` also when a
/// path goes on below something that is no directory.
#[expect(clippy::type_complexity, reason = "an entry and the unread part of the path")]
fn step<'t, 'p>(
    data: &'t [u8],
    path: &'p [u8],
    odb: &Odb,
) -> ReadResult<Option<(Entry<'t>, Option<&'p [u8]>)>> {
    let end = path.iter().position(|&byte| byte == b'/');
    let (name, rest) = match end {
        Some(end) => (&path[..end], Some(&path[end + 1..])),
        None => (path, None),
    };
    for entry in entries(data, odb.hash()) {
        let entry = entry?;
        if entry.name == name {
            return Ok((rest.is_none() || entry.mode.is_directory()).then_some((entry, rest)));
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
    loop {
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
        let mut found = None;
        for entry in entries(data, odb.hash()) {
            let entry = entry?;
            if entry.name == &path[..end] {
                found = Some((entry.oid, entry.mode));
                break;
            }
        }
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
    use crate::oid::HashKind;

    use super::*;

    #[test]
    fn plain_lookups_descend_and_symlinks_are_followed_inside_the_tree() {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let fixture = Fixture::new("tree-find", hash);
            let file = fixture.put(ObjectKind::Blob, b"file");
            let link = |target: &str| fixture.put(ObjectKind::Blob, target.as_bytes());
            let deep = fixture.tree(&[("100644", "f", file), ("120000", "up", link("../../top"))]);
            let directory = fixture.tree(&[("40000", "deep", deep), ("120000", "back", link("deep/up"))]);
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
