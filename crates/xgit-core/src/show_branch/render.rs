use std::collections::HashMap;

use crate::ctype;
use crate::object_name::ObjectNames;
use crate::oid::Oid;
use crate::Result;

use super::graph::omit_in_dense;
use super::names::{CommitName, rev_is_head};
use super::store::{Store, get_one_line};
use super::{Command, REV_SHIFT, all_mask, all_revs};

const RESET: &[u8] = b"\x1b[m";
const COLUMN_COLORS: [&[u8]; 12] = [
    b"\x1b[31m",
    b"\x1b[32m",
    b"\x1b[33m",
    b"\x1b[34m",
    b"\x1b[35m",
    b"\x1b[36m",
    b"\x1b[1;31m",
    b"\x1b[1;32m",
    b"\x1b[1;33m",
    b"\x1b[1;34m",
    b"\x1b[1;35m",
    b"\x1b[1;36m",
];

fn color_code(colored: bool, index: usize) -> &'static [u8] {
    if colored { COLUMN_COLORS[index % COLUMN_COLORS.len()] } else { b"" }
}

fn trim_end_space(line: &[u8]) -> &[u8] {
    let len = line.iter().rev().take_while(|&&byte| ctype::is_space(byte)).count();
    &line[..line.len() - len]
}

pub(super) fn oneline(message: &[u8]) -> Vec<u8> {
    let mut at = 0;
    loop {
        let len = get_one_line(&message[at..]);
        if len == 0 || !trim_end_space(&message[at..at + len]).is_empty() {
            break;
        }
        at += len;
    }
    let mut out = Vec::new();
    let mut first = true;
    loop {
        let len = get_one_line(&message[at..]);
        if len == 0 {
            break;
        }
        let line = trim_end_space(&message[at..at + len]);
        if line.is_empty() {
            break;
        }
        if !first {
            out.push(b' ');
        }
        out.extend_from_slice(line);
        first = false;
        at += len;
    }
    out
}

pub(super) fn show_one_commit(
    store: &Store<'_>,
    names: &ObjectNames<'_>,
    commit_names: &HashMap<Oid, CommitName>,
    oid: &Oid,
    no_name: bool,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let pretty = if store.parsed(oid) {
        oneline(store.message(oid).unwrap_or(&[]))
    } else {
        b"(unavailable)".to_vec()
    };
    let pretty = pretty.strip_prefix(b"[PATCH] ").unwrap_or(&pretty);
    if !no_name {
        if let Some(name) = commit_names.get(oid).filter(|name| !name.head_name.is_empty()) {
            out.push(b'[');
            out.extend_from_slice(&name.head_name);
            if name.generation != 0 {
                if name.generation == 1 {
                    out.push(b'^');
                } else {
                    out.extend_from_slice(format!("~{}", name.generation).as_bytes());
                }
            }
            out.extend_from_slice(b"] ");
        } else {
            out.push(b'[');
            out.extend_from_slice(&names.abbreviate(oid, None)?);
            out.extend_from_slice(b"] ");
        }
    }
    out.extend_from_slice(pretty);
    out.push(b'\n');
    Ok(out)
}

impl Command<'_> {
    pub(super) fn show_list(
        &mut self,
        rev: &[Oid],
        head: &Option<(Vec<u8>, Oid)>,
        reflog: bool,
        extra: i32,
        colored: bool,
    ) -> Result<Option<usize>> {
        let mut head_at = None;
        for index in 0..rev.len() {
            let is_head = match head {
                Some((name, oid)) => {
                    *oid == rev[index] && rev_is_head(name, &self.ref_names[index])
                }
                None => false,
            };
            if extra < 0 {
                self.output.push(if is_head { b'*' } else { b' ' });
                self.output.push(b' ');
            } else {
                for _ in 0..index {
                    self.output.push(b' ');
                }
                self.output.extend_from_slice(color_code(colored, index));
                self.output.push(if is_head { b'*' } else { b'!' });
                if colored {
                    self.output.extend_from_slice(RESET);
                }
                self.output.push(b' ');
            }
            self.output.push(b'[');
            self.output.extend_from_slice(&self.ref_names[index]);
            self.output.extend_from_slice(b"] ");
            if reflog {
                if let Some(message) = self.reflog_msgs.get(index) {
                    self.output.extend_from_slice(message);
                }
                self.output.push(b'\n');
            } else {
                let message = show_one_commit(
                    &self.commits,
                    self.names,
                    &self.commit_names,
                    &rev[index],
                    true,
                )?;
                self.output.extend_from_slice(&message);
            }
            if is_head {
                head_at = Some(index);
            }
        }
        if extra >= 0 {
            for _ in 0..rev.len() {
                self.output.push(b'-');
            }
            self.output.push(b'\n');
        }
        Ok(head_at)
    }

    pub(super) fn show_graph(
        &mut self,
        rev: &[Oid],
        head_at: Option<usize>,
        extra: &mut i32,
        colored: bool,
    ) -> Result<()> {
        let num_rev = rev.len();
        let mask = all_mask(num_rev);
        let revs = all_revs(num_rev);
        let mut shown_merge_point = false;
        for index in 0..self.seen.len() {
            let commit = self.seen[index];
            let this_flag = self.flags.get(&commit).copied().unwrap_or(0) & mask;
            let is_merge_point = (this_flag & revs) == revs;
            shown_merge_point |= is_merge_point;
            if 1 < num_rev {
                let is_merge = self.commits.parents(&commit).len() >= 2;
                if self.options.topics
                    && !is_merge_point
                    && this_flag & (1u32 << REV_SHIFT) != 0
                {
                    continue;
                }
                if !self.options.sparse && is_merge && omit_in_dense(this_flag, commit, rev) {
                    continue;
                }
                for column in 0..num_rev {
                    let mark = if this_flag & (1u32 << (column as u32 + REV_SHIFT)) == 0 {
                        b' '
                    } else if is_merge {
                        b'-'
                    } else if Some(column) == head_at {
                        b'*'
                    } else {
                        b'+'
                    };
                    if mark == b' ' {
                        self.output.push(b' ');
                    } else {
                        self.output.extend_from_slice(color_code(colored, column));
                        self.output.push(mark);
                        if colored {
                            self.output.extend_from_slice(RESET);
                        }
                    }
                }
                self.output.push(b' ');
            }
            let message = show_one_commit(
                &self.commits,
                self.names,
                &self.commit_names,
                &commit,
                self.options.no_name,
            )?;
            self.output.extend_from_slice(&message);
            if shown_merge_point {
                *extra -= 1;
                if *extra < 0 {
                    break;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oneline_joins_subject_lines_and_trims() {
        assert_eq!(oneline(b"\n\nfirst line  \nsecond\t\n\nbody\n"), b"first line second");
        assert_eq!(oneline(b"[PATCH] hi\n"), b"[PATCH] hi");
        assert_eq!(oneline(b""), b"");
    }
}
