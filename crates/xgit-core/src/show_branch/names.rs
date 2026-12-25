use std::cmp::Ordering;
use std::collections::HashMap;

use crate::oid::Oid;

use super::store::Store;

#[derive(Clone)]
pub(super) struct CommitName {
    pub head_name: Vec<u8>,
    pub generation: i32,
}

pub(super) fn version_cmp(a: &[u8], b: &[u8]) -> Ordering {
    let mut ai = 0;
    let mut bi = 0;
    loop {
        let (va, next_a) = digit_prefix(a, ai);
        let (vb, next_b) = digit_prefix(b, bi);
        ai = next_a;
        bi = next_b;
        if va != vb {
            return va.cmp(&vb);
        }
        loop {
            let ca = if ai < a.len() { a[ai] } else { 0 };
            let cb = if bi < b.len() { b[bi] } else { 0 };
            let ca = if ca.is_ascii_digit() { 0 } else { i32::from(ca) };
            let cb = if cb.is_ascii_digit() { 0 } else { i32::from(cb) };
            if ca != cb {
                return ca.cmp(&cb);
            }
            if ca == 0 {
                break;
            }
            ai += 1;
            bi += 1;
        }
        if ai >= a.len() && bi >= b.len() {
            return Ordering::Equal;
        }
    }
}

fn digit_prefix(text: &[u8], mut at: usize) -> (i32, usize) {
    let mut value = 0_i32;
    while at < text.len() && text[at].is_ascii_digit() {
        value = value.wrapping_mul(10).wrapping_add(i32::from(text[at] - b'0'));
        at += 1;
    }
    (value, at)
}

pub(super) fn sort_ref_range(names: &mut [Vec<u8>], bottom: usize, top: usize) {
    if bottom < top && top <= names.len() {
        names[bottom..top].sort_by(|one, other| version_cmp(one, other));
    }
}

pub(super) fn rev_is_head(head: &[u8], name: &[u8]) -> bool {
    let head = head.strip_prefix(b"refs/heads/").unwrap_or(head);
    let name = name
        .strip_prefix(b"refs/heads/")
        .or_else(|| name.strip_prefix(b"heads/"))
        .unwrap_or(name);
    head == name
}

fn name_commit(names: &mut HashMap<Oid, CommitName>, oid: Oid, head_name: &[u8], generation: i32) {
    names.insert(oid, CommitName { head_name: head_name.to_vec(), generation });
}

fn name_parent(names: &mut HashMap<Oid, CommitName>, oid: Oid, parent: Oid) {
    let Some(name) = names.get(&oid).cloned() else { return };
    let better = match names.get(&parent) {
        None => true,
        Some(parent_name) => name.generation + 1 < parent_name.generation,
    };
    if better {
        name_commit(names, parent, &name.head_name, name.generation + 1);
    }
}

fn name_first_parent_chain(
    store: &Store<'_>,
    names: &mut HashMap<Oid, CommitName>,
    start: Oid,
) -> i32 {
    let mut added = 0;
    let mut current = start;
    loop {
        if !names.contains_key(&current) {
            break;
        }
        let Some(&parent) = store.parents(&current).first() else { break };
        if !names.contains_key(&parent) {
            name_parent(names, current, parent);
            added += 1;
        } else {
            break;
        }
        current = parent;
    }
    added
}

pub(super) fn name_commits(
    store: &Store<'_>,
    seen: &[Oid],
    rev: &[Oid],
    ref_names: &[Vec<u8>],
    names: &mut HashMap<Oid, CommitName>,
) {
    for &commit in seen {
        if names.contains_key(&commit) {
            continue;
        }
        for (index, &tip) in rev.iter().enumerate() {
            if tip == commit {
                name_commit(names, commit, &ref_names[index], 0);
                break;
            }
        }
    }
    loop {
        let mut added = 0;
        for &commit in seen {
            added += name_first_parent_chain(store, names, commit);
        }
        if added == 0 {
            break;
        }
    }
    loop {
        let mut added = 0;
        for &commit in seen {
            let Some(name) = names.get(&commit).cloned() else { continue };
            let parents = store.parents(&commit).to_vec();
            let mut nth = 0;
            for parent in parents {
                nth += 1;
                if names.contains_key(&parent) {
                    continue;
                }
                let mut new_name = Vec::new();
                match name.generation {
                    0 => new_name.extend_from_slice(&name.head_name),
                    1 => {
                        new_name.extend_from_slice(&name.head_name);
                        new_name.push(b'^');
                    }
                    generation => {
                        new_name.extend_from_slice(&name.head_name);
                        new_name.extend_from_slice(format!("~{generation}").as_bytes());
                    }
                }
                if nth == 1 {
                    new_name.push(b'^');
                } else {
                    new_name.extend_from_slice(format!("^{nth}").as_bytes());
                }
                name_commit(names, parent, &new_name, 0);
                added += 1;
                name_first_parent_chain(store, names, parent);
            }
        }
        if added == 0 {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_order_compares_number_runs() {
        assert_eq!(version_cmp(b"branch1", b"branch2"), Ordering::Less);
        assert_eq!(version_cmp(b"branch2", b"branch10"), Ordering::Less);
        assert_eq!(version_cmp(b"branch10", b"branchA"), Ordering::Less);
        assert_eq!(version_cmp(b"v0.99.9a", b"v0.99.9b"), Ordering::Less);
        assert_eq!(version_cmp(b"same", b"same"), Ordering::Equal);
    }
}
