//! Sorting of ref array items: `--sort`, `version:` and ties.

use std::cmp::Ordering;

use crate::Result;

use super::atom::{AtomType, CmpType, Format, UsedAtom};
use super::values;
use super::{RefItem, Workspace};

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SortFlags {
    pub reverse: bool,
    pub icase: bool,
    pub version: bool,
    pub detached_head_first: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct SortKey {
    pub(crate) atom: usize,
    pub(crate) flags: SortFlags,
}

/// A priority-ordered list of sort keys.
#[derive(Clone, Debug, Default)]
pub struct Sorting {
    pub(crate) keys: Vec<SortKey>,
}

fn is_date_atom(kind: AtomType) -> bool {
    matches!(
        kind,
        AtomType::AuthorDate | AtomType::CommitterDate | AtomType::TaggerDate | AtomType::CreatorDate
    )
}

pub fn effective_cmp_type(atom: &UsedAtom) -> CmpType {
    if atom.type_ != CmpType::Str && is_date_atom(atom.kind) && atom.name.contains(&b':') {
        CmpType::Str
    } else {
        atom.type_
    }
}

/// Parses `--sort` values into keys, the last option first. Upstream `ref_sorting_options`.
///
/// # Errors
///
/// Returns the fatal error for an unknown sort atom or bad argument.
pub fn sorting_options(
    format: &mut Format,
    workspace: &Workspace,
    options: &[Vec<u8>],
) -> Result<Sorting> {
    let mut keys = Vec::new();
    for option in options {
        let mut flags = SortFlags::default();
        let mut arg: &[u8] = option;
        if arg.first() == Some(&b'-') {
            flags.reverse = true;
            arg = &arg[1..];
        }
        if let Some(rest) = arg.strip_prefix(b"version:").or_else(|| arg.strip_prefix(b"v:")) {
            flags.version = true;
            arg = rest;
        }
        let atom = format.parse_atom(workspace, arg)?;
        keys.insert(0, SortKey { atom, flags });
    }
    Ok(Sorting { keys })
}

/// Sets or clears case-insensitive sorting on every key.
pub fn set_sort_icase(sorting: &mut Sorting, on: bool) {
    for key in &mut sorting.keys {
        key.flags.icase = on;
    }
}

fn bytes_up_to_nul(bytes: &[u8]) -> &[u8] {
    match bytes.iter().position(|&byte| byte == 0) {
        Some(at) => &bytes[..at],
        None => bytes,
    }
}

fn lower(byte: u8) -> u8 {
    byte.to_ascii_lowercase()
}

fn cmp_c_strings(a: &[u8], b: &[u8], icase: bool) -> Ordering {
    let a = bytes_up_to_nul(a);
    let b = bytes_up_to_nul(b);
    let (fold, length) = if icase { (true, a.len().max(b.len())) } else { (false, a.len().min(b.len())) };
    let _ = length;
    for index in 0..a.len().min(b.len()) {
        let (x, y) = if fold { (lower(a[index]), lower(b[index])) } else { (a[index], b[index]) };
        if x != y {
            return x.cmp(&y);
        }
    }
    a.len().cmp(&b.len())
}

fn cmp_sized(a: &super::AtomValue, b: &super::AtomValue, icase: bool) -> Ordering {
    let a_slice: &[u8] = match a.size {
        Some(size) => &a.bytes[..size.min(a.bytes.len())],
        None => bytes_up_to_nul(&a.bytes),
    };
    let b_slice: &[u8] = match b.size {
        Some(size) => &b.bytes[..size.min(b.bytes.len())],
        None => bytes_up_to_nul(&b.bytes),
    };
    let min = a_slice.len().min(b_slice.len());
    for index in 0..min {
        let (x, y) = if icase {
            (lower(a_slice[index]), lower(b_slice[index]))
        } else {
            (a_slice[index], b_slice[index])
        };
        if x != y {
            return x.cmp(&y);
        }
    }
    a_slice.len().cmp(&b_slice.len())
}

fn versioncmp(a: &[u8], b: &[u8]) -> i32 {
    let a = bytes_up_to_nul(a);
    let b = bytes_up_to_nul(b);
    const S_N: usize = 0x0;
    const S_I: usize = 0x3;
    const S_F: usize = 0x6;
    const S_Z: usize = 0x9;
    const CMP: i32 = 2;
    const LEN: i32 = 3;
    let next_state: [[usize; 3]; 4] = [
        [S_N, S_I, S_Z],
        [S_N, S_I, S_I],
        [S_N, S_F, S_F],
        [S_N, S_F, S_Z],
    ];
    let result_type: [[i32; 9]; 4] = [
        [CMP, CMP, CMP, CMP, LEN, CMP, CMP, CMP, CMP],
        [CMP, -1, -1, 1, LEN, LEN, 1, LEN, LEN],
        [CMP, CMP, CMP, CMP, CMP, CMP, CMP, CMP, CMP],
        [CMP, 1, 1, -1, CMP, CMP, -1, CMP, CMP],
    ];
    let class = |byte: u8| -> usize { usize::from(byte == b'0') + usize::from(byte.is_ascii_digit()) };
    let at = |bytes: &[u8], index: usize| bytes.get(index).copied().unwrap_or(0);
    let mut p1 = 1usize;
    let mut p2 = 1usize;
    let mut c1 = at(a, 0);
    let mut c2 = at(b, 0);
    let mut state = S_N + class(c1);
    let diff;
    loop {
        let delta = c1 as i32 - c2 as i32;
        if delta != 0 {
            diff = delta;
            break;
        }
        if c1 == 0 {
            return 0;
        }
        state = next_state[state / 3][state % 3];
        c1 = at(a, p1);
        c2 = at(b, p2);
        p1 += 1;
        p2 += 1;
        state += class(c1);
    }
    let kind = result_type[state / 3][state % 3 * 3 + class(c2)];
    match kind {
        CMP => diff,
        LEN => {
            let mut x = p1;
            let mut y = p2;
            while at(a, x).is_ascii_digit() {
                if !at(b, y).is_ascii_digit() {
                    return 1;
                }
                x += 1;
                y += 1;
            }
            if at(b, y).is_ascii_digit() { -1 } else { diff }
        }
        other => other,
    }
}

fn compare_items(
    format: &Format,
    workspace: &Workspace,
    sorting: &Sorting,
    a: &RefItem,
    b: &RefItem,
) -> Result<Ordering> {
    let _ = (format, workspace);
    for key in &sorting.keys {
        let atom = &format.atoms[key.atom];
        let (Some(values_a), Some(values_b)) = (a.values.as_ref(), b.values.as_ref()) else {
            continue;
        };
        let (va, vb) = (&values_a[key.atom], &values_b[key.atom]);
        let mut cmp = if key.flags.detached_head_first
            && ((a.kind | b.kind) & super::FILTER_REFS_DETACHED_HEAD) != 0
        {
            let cmp = compare_detached_head(a, b);
            if key.flags.reverse {
                continue;
            }
            return Ok(cmp);
        } else if key.flags.version {
            let cmp = versioncmp(&va.bytes, &vb.bytes);
            cmp.cmp(&0)
        } else if effective_cmp_type(atom) == CmpType::Str {
            if va.size.is_none() && vb.size.is_none() {
                cmp_c_strings(&va.bytes, &vb.bytes, key.flags.icase)
            } else {
                cmp_sized(va, vb, key.flags.icase)
            }
        } else if va.value < vb.value {
            Ordering::Less
        } else if va.value == vb.value {
            Ordering::Equal
        } else {
            Ordering::Greater
        };
        if key.flags.reverse {
            cmp = cmp.reverse();
        }
        if cmp != Ordering::Equal {
            return Ok(cmp);
        }
    }
    let icase = sorting.keys.first().is_some_and(|key| key.flags.icase);
    Ok(if icase {
        cmp_c_strings(&a.refname, &b.refname, true)
    } else {
        a.refname.cmp(&b.refname)
    })
}

fn compare_detached_head(a: &RefItem, _b: &RefItem) -> Ordering {
    if a.kind & super::FILTER_REFS_DETACHED_HEAD != 0 {
        Ordering::Less
    } else {
        Ordering::Greater
    }
}

pub fn sort_items(
    format: &Format,
    workspace: &Workspace,
    sorting: &Sorting,
    items: &mut [RefItem],
) -> Result<()> {
    for item in items.iter_mut() {
        values::ensure_values(workspace, format, item)?;
    }
    let mut error: Option<crate::Error> = None;
    items.sort_by(|a, b| match compare_items(format, workspace, sorting, a, b) {
        Ok(order) => order,
        Err(failure) => {
            if error.is_none() {
                error = Some(failure);
            }
            Ordering::Equal
        }
    });
    if let Some(error) = error {
        return Err(error);
    }
    Ok(())
}
