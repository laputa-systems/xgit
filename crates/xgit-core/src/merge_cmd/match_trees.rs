//! Upstream `match-trees.c`: shifting a tree into the shape of the side it is merged into.
//!
//! Ported from upstream Git `match-trees.c`, used by the subtree merge strategy and `-Xsubtree`.

use std::cmp::Ordering;

use crate::loose;
use crate::object::ObjectKind;
use crate::odb::{Object, Odb};
use crate::oid::Oid;
use crate::tree::{self, Mode};
use crate::{Error, Result};

fn score_missing(mode: Mode) -> i32 {
    if mode.is_directory() {
        -1000
    } else if mode.is_symlink() {
        -500
    } else {
        -50
    }
}

fn score_differs(mode1: Mode, mode2: Mode) -> i32 {
    if mode1.is_directory() != mode2.is_directory() {
        -100
    } else if mode1.is_symlink() != mode2.is_symlink() {
        -50
    } else {
        -5
    }
}

fn score_matches(mode1: Mode, mode2: Mode) -> i32 {
    if mode1.is_directory() != mode2.is_directory() {
        -100
    } else if mode1.is_symlink() != mode2.is_symlink() {
        -50
    } else if mode1.is_directory() {
        1000
    } else if mode1.is_symlink() {
        500
    } else {
        250
    }
}

fn read_tree(odb: &Odb, oid: &Oid) -> Result<Object> {
    let Some(object) = odb.read(oid)? else {
        let mut text = b"unable to read tree (".to_vec();
        text.extend_from_slice(oid.to_string().as_bytes());
        text.push(b')');
        return Err(Error::fatal(text));
    };
    if object.kind != ObjectKind::Tree {
        let mut text = oid.to_string().into_bytes();
        text.extend_from_slice(b" is not a tree");
        return Err(Error::fatal(text));
    }
    Ok(object)
}

fn score_trees(odb: &Odb, hash1: &Oid, hash2: &Oid) -> Result<i32> {
    let one = read_tree(odb, hash1)?;
    let two = read_tree(odb, hash2)?;
    let hash = hash1.kind();
    let left: Vec<tree::Entry<'_>> = tree::entries(&one.data, hash).collect::<Result<_>>()?;
    let right: Vec<tree::Entry<'_>> = tree::entries(&two.data, hash).collect::<Result<_>>()?;
    let mut score = 0;
    let (mut i, mut j) = (0usize, 0usize);
    while i < left.len() || j < right.len() {
        let cmp = if i < left.len() && j < right.len() {
            tree::compare_names((left[i].name, left[i].mode), (right[j].name, right[j].mode))
        } else if i < left.len() {
            Ordering::Less
        } else {
            Ordering::Greater
        };
        match cmp {
            Ordering::Less => {
                score += score_missing(left[i].mode);
                i += 1;
            }
            Ordering::Greater => {
                score += score_missing(right[j].mode);
                j += 1;
            }
            Ordering::Equal => {
                if left[i].oid != right[j].oid {
                    score += score_differs(left[i].mode, right[j].mode);
                } else {
                    score += score_matches(left[i].mode, right[j].mode);
                }
                i += 1;
                j += 1;
            }
        }
    }
    Ok(score)
}

fn match_trees(
    odb: &Odb,
    hash1: &Oid,
    hash2: &Oid,
    best_score: &mut i32,
    best_match: &mut Vec<u8>,
    base: &[u8],
    recurse_limit: i32,
) -> Result<()> {
    let one = read_tree(odb, hash1)?;
    let entries: Vec<tree::Entry<'_>> =
        tree::entries(&one.data, hash1.kind()).collect::<Result<_>>()?;
    for entry in entries {
        if !entry.mode.is_directory() {
            continue;
        }
        let score = score_trees(odb, &entry.oid, hash2)?;
        if *best_score < score {
            let mut path = base.to_vec();
            path.extend_from_slice(entry.name);
            *best_match = path;
            *best_score = score;
        }
        if recurse_limit != 0 {
            let mut newbase = base.to_vec();
            newbase.extend_from_slice(entry.name);
            newbase.push(b'/');
            match_trees(odb, &entry.oid, hash2, best_score, best_match, &newbase, recurse_limit - 1)?;
        }
    }
    Ok(())
}

fn splice_tree(
    odb: &Odb,
    writer: &loose::Writer<'_>,
    oid1: &Oid,
    prefix: &[u8],
    oid2: &Oid,
) -> Result<Oid> {
    let (top, subpath) = match prefix.iter().position(|&byte| byte == b'/') {
        Some(at) if at + 1 < prefix.len() => (&prefix[..at], Some(&prefix[at + 1..])),
        Some(at) => (&prefix[..at], None),
        None => (prefix, None),
    };
    let Some(object) = odb.read(oid1)? else {
        let mut text = b"cannot read tree ".to_vec();
        text.extend_from_slice(oid1.to_string().as_bytes());
        return Err(Error::fatal(text));
    };
    let hash = oid1.kind();
    let mut found = None;
    for entry in tree::entries(&object.data, hash) {
        let entry = entry?;
        if entry.name == top {
            let offset = entry.name.as_ptr() as usize - object.data.as_ptr() as usize;
            found = Some((
                offset + entry.name.len() + 1,
                entry.mode,
                entry.name.to_vec(),
                entry.oid,
            ));
            break;
        }
    }
    let Some((oid_start, mode, name, entry_oid)) = found else {
        let mut text = b"entry ".to_vec();
        text.extend_from_slice(top);
        text.extend_from_slice(b" not found in tree ");
        text.extend_from_slice(oid1.to_string().as_bytes());
        return Err(Error::fatal(text));
    };
    if !mode.is_directory() {
        let mut text = b"entry ".to_vec();
        text.extend_from_slice(&name);
        text.extend_from_slice(b" in tree ");
        text.extend_from_slice(oid1.to_string().as_bytes());
        text.extend_from_slice(b" is not a tree");
        return Err(Error::fatal(text));
    }
    let rewrite_with = if let Some(subpath) = subpath {
        splice_tree(odb, writer, &entry_oid, subpath, oid2)?
    } else {
        *oid2
    };
    let mut data = object.data;
    let oid_end = oid_start + hash.raw_len();
    if oid_end > data.len() {
        let mut text = b"cannot read tree ".to_vec();
        text.extend_from_slice(oid1.to_string().as_bytes());
        return Err(Error::fatal(text));
    }
    data[oid_start..oid_end].copy_from_slice(rewrite_with.as_raw());
    writer.write(ObjectKind::Tree, &data, || Error::fatal("unable to write tree"))
}

/// Upstream `shift_tree`: move `hash2` so its shape matches `hash1`, either down by the
/// prefix of a matching subtree in `hash1` or up by picking `hash2`'s matching subtree.
pub(crate) fn shift_tree(
    odb: &Odb,
    writer: &loose::Writer<'_>,
    hash1: &Oid,
    hash2: &Oid,
    depth_limit: i32,
) -> Result<Oid> {
    let depth_limit = if depth_limit == 0 { 2 } else { depth_limit };
    let mut add_score = score_trees(odb, hash1, hash2)?;
    let mut del_score = add_score;
    let mut add_prefix = Vec::new();
    let mut del_prefix = Vec::new();
    match_trees(odb, hash1, hash2, &mut add_score, &mut add_prefix, b"", depth_limit)?;
    match_trees(odb, hash2, hash1, &mut del_score, &mut del_prefix, b"", depth_limit)?;
    if add_score < del_score {
        if del_prefix.is_empty() {
            return Ok(*hash2);
        }
        let Some(located) = tree::find(odb, hash2, &del_prefix)? else {
            let mut text = b"cannot find path ".to_vec();
            text.extend_from_slice(&del_prefix);
            text.extend_from_slice(b" in tree ");
            text.extend_from_slice(hash2.to_string().as_bytes());
            return Err(Error::fatal(text));
        };
        return Ok(located.oid);
    }
    if add_prefix.is_empty() {
        return Ok(*hash2);
    }
    splice_tree(odb, writer, hash1, &add_prefix, hash2)
}

/// Upstream `shift_tree_by`: move `hash2` using a path the user named.
pub(crate) fn shift_tree_by(
    odb: &Odb,
    writer: &loose::Writer<'_>,
    hash1: &Oid,
    hash2: &Oid,
    shift_prefix: &[u8],
) -> Result<Oid> {
    enum Choice {
        None,
        Prefix,
        Subtree(Oid),
    }

    let sub_at = |tree: &Oid| -> Result<Option<Oid>> {
        match tree::find(odb, tree, shift_prefix)? {
            Some(located) if located.mode.is_some_and(|mode| mode.is_directory()) => {
                Ok(Some(located.oid))
            }
            _ => Ok(None),
        }
    };
    let choice = match (sub_at(hash1)?, sub_at(hash2)?) {
        (None, None) => Choice::None,
        (Some(_), None) => Choice::Prefix,
        (None, Some(sub2)) => Choice::Subtree(sub2),
        (Some(sub1), Some(sub2)) => {
            let mut best_score = score_trees(odb, hash1, hash2)?;
            let mut choice = Choice::None;
            let score = score_trees(odb, &sub1, hash2)?;
            if score > best_score {
                choice = Choice::Prefix;
                best_score = score;
            }
            let score = score_trees(odb, &sub2, hash1)?;
            if score > best_score {
                choice = Choice::Subtree(sub2);
            }
            choice
        }
    };
    match choice {
        Choice::None => Ok(*hash2),
        Choice::Prefix => splice_tree(odb, writer, hash1, shift_prefix, hash2),
        Choice::Subtree(oid) => Ok(oid),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::odb::tests::Fixture;
    use crate::oid::HashKind;

    #[test]
    fn automatic_shift_moves_the_side_tree_under_a_matching_directory() {
        let fixture = Fixture::new("shift-tree", HashKind::Sha1);
        let foo = fixture.put(ObjectKind::Blob, b"foo\n");
        let bar = fixture.put(ObjectKind::Blob, b"bar\n");
        let hello = fixture.put(ObjectKind::Blob, b"hello\n");
        let head_dir = fixture.tree(&[("100644", "foo.t", foo)]);
        let head = fixture.tree(&[("40000", "dir", head_dir), ("100644", "hello", hello)]);
        let remote = fixture.tree(&[("100644", "bar.t", bar), ("100644", "foo.t", foo)]);
        let expected = fixture.tree(&[("40000", "dir", remote), ("100644", "hello", hello)]);
        let odb = fixture.odb();
        let writer =
            loose::Writer::open(&odb, &fixture.repository.config, &fixture.environment).unwrap();
        assert_eq!(shift_tree(&odb, &writer, &head, &remote, 0).unwrap(), expected);
    }

    #[test]
    fn explicit_shift_replaces_the_named_directory() {
        let fixture = Fixture::new("shift-tree-by", HashKind::Sha1);
        let one = fixture.put(ObjectKind::Blob, b"one\n");
        let three = fixture.put(ObjectKind::Blob, b"three\n");
        let old = fixture.tree(&[("100644", "git-gui.sh", one)]);
        let new = fixture.tree(&[("100644", "git-gui.sh", three)]);
        let git_c = fixture.put(ObjectKind::Blob, b"git\n");
        let head = fixture.tree(&[
            ("40000", "git-gui", old),
            ("40000", "git-gui2", old),
            ("100644", "git.c", git_c),
        ]);
        let expected_gui = fixture.tree(&[
            ("40000", "git-gui", new),
            ("40000", "git-gui2", old),
            ("100644", "git.c", git_c),
        ]);
        let expected_gui2 = fixture.tree(&[
            ("40000", "git-gui", old),
            ("40000", "git-gui2", new),
            ("100644", "git.c", git_c),
        ]);
        let odb = fixture.odb();
        let writer =
            loose::Writer::open(&odb, &fixture.repository.config, &fixture.environment).unwrap();
        assert_eq!(shift_tree_by(&odb, &writer, &head, &new, b"git-gui").unwrap(), expected_gui);
        assert_eq!(shift_tree_by(&odb, &writer, &head, &new, b"git-gui2").unwrap(), expected_gui2);
        assert_eq!(shift_tree_by(&odb, &writer, &head, &old, b"git-gui").unwrap(), head);
        assert_eq!(shift_tree_by(&odb, &writer, &head, &new, b"missing").unwrap(), new);
    }
}
