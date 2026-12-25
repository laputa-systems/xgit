//! Paths as text: normalizing them, and moving them between the current directory and the root
//! of the worktree.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::repository::Repository;
use crate::{Error, Result};

/// The path that an argument names from the root of the worktree. `prefix` is the current
/// directory from there. Upstream `prefix_path`.
pub fn prefix_path(repository: &Repository, prefix: &[u8], argument: &[u8]) -> Result<Vec<u8>> {
    let work_tree = repository.work_tree.as_deref();
    match prefix_path_gently(prefix, prefix.len(), argument, work_tree) {
        Some((path, _)) => Ok(path),
        None => {
            let root = work_tree.unwrap_or(&repository.git_dir).as_os_str().as_bytes();
            Err(Error::Fatal([b"'", argument, b"' is outside repository at '", root, b"'"].concat()))
        }
    }
}

/// Upstream `prefix_path_gently`: returns the normalized path and remaining prefix length.
pub(crate) fn prefix_path_gently(
    prefix: &[u8],
    prefix_len: usize,
    path: &[u8],
    work_tree: Option<&Path>,
) -> Option<(Vec<u8>, usize)> {
    if path.first() == Some(&b'/') {
        let mut remaining = 0usize;
        let sanitized = normalize_path_copy(path, &mut remaining)?;
        let inside = abspath_part_inside_repo(&sanitized, work_tree)?;
        Some((inside, 0))
    } else {
        let mut combined = Vec::with_capacity(prefix_len + path.len());
        combined.extend_from_slice(prefix.get(..prefix_len).unwrap_or(prefix));
        combined.extend_from_slice(path);
        let mut remaining = prefix_len;
        let sanitized = normalize_path_copy(&combined, &mut remaining)?;
        Some((sanitized, remaining))
    }
}

/// Upstream `normalize_path_copy_len`: collapses `.`, `..`, and repeated slashes. The
/// `remaining_prefix` tracks how much of the initial worktree prefix is still present.
fn normalize_path_copy(src: &[u8], remaining_prefix: &mut usize) -> Option<Vec<u8>> {
    let mut dst = Vec::with_capacity(src.len());
    let first = usize::from(src.first() == Some(&b'/'));
    dst.extend_from_slice(&src[..first]);
    let dst0 = dst.len();

    let mut index = first;
    while src.get(index) == Some(&b'/') {
        index += 1;
    }
    loop {
        let mut current = src.get(index).copied().unwrap_or(0);
        if current == b'.' {
            let next = src.get(index + 1).copied().unwrap_or(0);
            if next == 0 {
                index += 1;
            } else if next == b'/' {
                index += 2;
                while src.get(index) == Some(&b'/') {
                    index += 1;
                }
                continue;
            } else if next == b'.' {
                let third = src.get(index + 2).copied().unwrap_or(0);
                if third == 0 {
                    index += 2;
                    up_one(&mut dst, dst0, remaining_prefix)?;
                    continue;
                } else if third == b'/' {
                    index += 3;
                    while src.get(index) == Some(&b'/') {
                        index += 1;
                    }
                    up_one(&mut dst, dst0, remaining_prefix)?;
                    continue;
                }
            }
        }
        loop {
            current = src.get(index).copied().unwrap_or(0);
            index += 1;
            if current == 0 || current == b'/' {
                break;
            }
            dst.push(current);
        }
        if current == b'/' {
            dst.push(b'/');
            let mut next = src.get(index).copied().unwrap_or(0);
            index += 1;
            while next == b'/' {
                next = src.get(index).copied().unwrap_or(0);
                index += 1;
            }
            index = index.saturating_sub(1);
            continue;
        }
        if current == 0 {
            break;
        }
    }
    Some(dst)
}

fn up_one(dst: &mut Vec<u8>, dst0: usize, remaining_prefix: &mut usize) -> Option<()> {
    dst.pop()?;
    if dst.len() <= dst0 {
        return None;
    }
    while dst.len() > dst0 && dst.last() != Some(&b'/') {
        dst.pop();
    }
    let left = dst.len().saturating_sub(dst0);
    if *remaining_prefix > left {
        *remaining_prefix = left;
    }
    Some(())
}

/// Removes `work_tree` from an absolute normalized path when it lies inside it.
fn abspath_part_inside_repo(path: &[u8], work_tree: Option<&Path>) -> Option<Vec<u8>> {
    let work_tree = work_tree?;
    let root = work_tree.as_os_str().as_bytes();
    if root.len() <= path.len() && path.starts_with(root) {
        let tail = &path[root.len()..];
        if tail.first() == Some(&b'/') {
            return Some(tail[1..].to_vec());
        }
        if root.last() == Some(&b'/') || tail.is_empty() {
            return Some(tail.to_vec());
        }
    }
    let first = usize::from(path.first() == Some(&b'/'));
    let mut index = first;
    while index < path.len() {
        if path[index] == b'/' && index > first {
            let prefix = OsStr::from_bytes(&path[..index]);
            if let Ok(resolved) = std::fs::canonicalize(Path::new(prefix))
                && resolved.as_os_str().as_bytes() == root
            {
                return Some(path[index + 1..].to_vec());
            }
        }
        index += 1;
    }
    if let Ok(resolved) = std::fs::canonicalize(Path::new(OsStr::from_bytes(path)))
        && (resolved.as_os_str().as_bytes() == root
            || work_tree == resolved
            || canonical_bytes(work_tree).as_deref() == Some(resolved.as_os_str().as_bytes()))
    {
        return Some(Vec::new());
    }
    if canonical_bytes(work_tree).as_deref() == Some(root) && path == root {
        return Some(Vec::new());
    }
    None
}

fn canonical_bytes(path: &Path) -> Option<Vec<u8>> {
    std::fs::canonicalize(path)
        .ok()
        .map(|resolved| resolved.as_os_str().as_bytes().to_vec())
}

/// Upstream `relative_path`: `input` relative to `prefix`.
pub fn relative_path(input: &[u8], prefix: &[u8]) -> Vec<u8> {
    if input.is_empty() {
        return b"./".to_vec();
    }
    if prefix.is_empty() {
        return input.to_vec();
    }
    if (input.first() == Some(&b'/')) != (prefix.first() == Some(&b'/')) {
        return input.to_vec();
    }
    let in_len = input.len();
    let prefix_len = prefix.len();
    let mut in_off = 0usize;
    let mut prefix_off = 0usize;
    let mut i = 0usize;
    let mut j = 0usize;
    while i < prefix_len && j < in_len && prefix[i] == input[j] {
        if prefix[i] == b'/' {
            while i < prefix_len && prefix[i] == b'/' {
                i += 1;
            }
            while j < in_len && input[j] == b'/' {
                j += 1;
            }
            prefix_off = i;
            in_off = j;
        } else {
            i += 1;
            j += 1;
        }
    }
    if i >= prefix_len && prefix_off < prefix_len {
        if j >= in_len {
            in_off = in_len;
        } else if input[j] == b'/' {
            while j < in_len && input[j] == b'/' {
                j += 1;
            }
            in_off = j;
        } else {
            i = prefix_off;
        }
    } else if j >= in_len && in_off < in_len && prefix.get(i) == Some(&b'/') {
        while i < prefix_len && prefix[i] == b'/' {
            i += 1;
        }
        in_off = in_len;
    }
    if i >= prefix_len {
        if in_off >= in_len {
            return b"./".to_vec();
        }
        return input[in_off..].to_vec();
    }
    let mut out = Vec::new();
    while i < prefix_len {
        if prefix[i] == b'/' {
            out.extend_from_slice(b"../");
            while i < prefix_len && prefix[i] == b'/' {
                i += 1;
            }
            continue;
        }
        i += 1;
    }
    if prefix.last() != Some(&b'/') {
        out.extend_from_slice(b"../");
    }
    out.extend_from_slice(&input[in_off..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_paths_match_upstream() {
        assert_eq!(relative_path(b"a/b", b""), b"a/b");
        assert_eq!(relative_path(b"path0/a", b"path0/"), b"a");
        assert_eq!(relative_path(b"a[a]/three", b"aa/"), b"../a[a]/three");
        assert_eq!(relative_path(b"path0", b"path0/"), b"./");
        assert_eq!(relative_path(b"", b""), b"./");
    }
}
