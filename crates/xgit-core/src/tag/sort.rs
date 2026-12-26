//! Version ordering with `versionsort.suffix` reordering for tag listing.
//!
//! Ported from upstream `versioncmp.c`.

struct SuffixMatch {
    conf_pos: i32,
    start: i32,
    len: i32,
}

fn find_better_matching_suffix(tagname: &[u8], suffix: &[u8], conf_pos: i32, start: i32, matched: &mut SuffixMatch) {
    let suffix_len = suffix.len() as i32;
    let end = if matched.len < suffix_len { matched.start } else { matched.start - 1 };
    let mut at = start;
    while at <= end {
        if at >= 0
            && (at as usize) + suffix.len() <= tagname.len()
            && &tagname[at as usize..(at as usize) + suffix.len()] == suffix
        {
            matched.conf_pos = conf_pos;
            matched.start = at;
            matched.len = suffix_len;
            break;
        }
        at += 1;
    }
}

/// Upstream `versioncmp` with the configured suffix list.
pub struct VersionSort {
    suffixes: Vec<Vec<u8>>,
}

impl VersionSort {
    pub fn new(suffixes: Vec<Vec<u8>>) -> Self {
        Self { suffixes }
    }

    pub fn compare(&self, s1: &[u8], s2: &[u8]) -> i32 {
        const NEXT_STATE: [i32; 12] = [0, 3, 9, 0, 3, 3, 0, 6, 6, 0, 6, 9];
        const RESULT_TYPE: [i32; 36] = [
            2, 2, 2, 2, 3, 2, 2, 2, 2,
            2, -1, -1, 1, 3, 3, 1, 3, 3,
            2, 2, 2, 2, 2, 2, 2, 2, 2,
            2, 1, 1, -1, 2, 2, -1, 2, 2,
        ];
        let class = |byte: u8| -> i32 {
            if byte == b'0' {
                2
            } else if byte.is_ascii_digit() {
                1
            } else {
                0
            }
        };
        let at = |bytes: &[u8], index: usize| bytes.get(index).copied().unwrap_or(0);
        if std::ptr::eq(s1.as_ptr(), s2.as_ptr()) && s1.len() == s2.len() {
            return 0;
        }
        let mut p1 = 0usize;
        let mut p2 = 0usize;
        let mut c1 = at(s1, p1);
        p1 += 1;
        let mut c2 = at(s2, p2);
        p2 += 1;
        let mut state = class(c1);
        let mut diff;
        loop {
            diff = i32::from(c1) - i32::from(c2);
            if diff != 0 {
                break;
            }
            if c1 == 0 {
                return 0;
            }
            state = NEXT_STATE[state as usize];
            c1 = at(s1, p1);
            p1 += 1;
            c2 = at(s2, p2);
            p2 += 1;
            state += class(c1);
        }
        if let Some(diff) = self.swap_prereleases(s1, s2, p1 as i32 - 1) {
            return diff;
        }
        let state = RESULT_TYPE[(state * 3 + class(c2)) as usize];
        match state {
            2 => diff,
            3 => {
                loop {
                    let a = at(s1, p1);
                    p1 += 1;
                    if !a.is_ascii_digit() {
                        break;
                    }
                    let b = at(s2, p2);
                    p2 += 1;
                    if !b.is_ascii_digit() {
                        return 1;
                    }
                }
                if at(s2, p2).is_ascii_digit() { -1 } else { diff }
            }
            other => other,
        }
    }

    fn swap_prereleases(&self, s1: &[u8], s2: &[u8], off: i32) -> Option<i32> {
        let mut first = SuffixMatch { conf_pos: -1, start: off, len: -1 };
        let mut second = SuffixMatch { conf_pos: -1, start: off, len: -1 };
        for (index, suffix) in self.suffixes.iter().enumerate() {
            let suffix_len = suffix.len() as i32;
            let start = if suffix_len < off { off - suffix_len } else { 0 };
            find_better_matching_suffix(s1, suffix, index as i32, start, &mut first);
            find_better_matching_suffix(s2, suffix, index as i32, start, &mut second);
        }
        if first.conf_pos == -1 && second.conf_pos == -1 {
            return None;
        }
        if first.conf_pos == second.conf_pos {
            return None;
        }
        Some(if first.conf_pos >= 0 && second.conf_pos >= 0 {
            first.conf_pos - second.conf_pos
        } else if first.conf_pos >= 0 {
            -1
        } else {
            1
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_order_matches_upstream_without_and_with_suffixes() {
        let plain = VersionSort::new(Vec::new());
        assert!(plain.compare(b"foo1.3", b"foo1.6") < 0);
        assert!(plain.compare(b"foo1.6", b"foo1.10") < 0);
        let prerelease = VersionSort::new(vec![b"-rc".to_vec()]);
        assert!(prerelease.compare(b"foo1.6-rc1", b"foo1.6") < 0);
        assert!(prerelease.compare(b"foo1.6-rc1", b"foo1.6-rc2") < 0);
    }
}
