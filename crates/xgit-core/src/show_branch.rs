//! `git show-branch`: show branches and the commits that belong to them.
//!
//! Behavior follows upstream `builtin/show-branch.c`, with the commit walk, topological
//! sort and priority queue from `commit.c` and `prio-queue.c`, and pretty oneline output
//! from `pretty.c`.

mod append;
mod collect;
mod graph;
mod names;
mod reflog;
mod render;
mod store;

use std::collections::HashMap;

use crate::error::message;
use crate::object_name::ObjectNames;
use crate::odb::{Notice, Odb};
use crate::oid::Oid;
use crate::refs::Refs;
use crate::{Error, Result};

use store::Store;

pub(super) const UNINTERESTING: u32 = 1;
pub(super) const REV_SHIFT: u32 = 2;
pub(super) const MAX_REVS: usize = 29 - REV_SHIFT as usize;
const DEFAULT_REFLOG: i32 = 4;

pub(super) fn all_mask(num_rev: usize) -> u32 {
    (1u32 << (REV_SHIFT + num_rev as u32)) - 1
}

pub(super) fn all_revs(num_rev: usize) -> u32 {
    all_mask(num_rev) & !((1u32 << REV_SHIFT) - 1)
}

pub struct Options {
    pub all_heads: bool,
    pub all_remotes: bool,
    pub extra: i32,
    pub no_name: bool,
    pub with_current: bool,
    pub sha1_name: bool,
    pub merge_base: bool,
    pub independent: bool,
    pub date_order: bool,
    pub topics: bool,
    pub sparse: bool,
    pub reflog: i32,
    pub reflog_base: Option<Vec<u8>>,
    pub colored: bool,
    pub arguments: Vec<Vec<u8>>,
}

pub fn reflog_parameter(arg: Option<&[u8]>) -> Result<(i32, Option<Vec<u8>>)> {
    let arg = arg.unwrap_or(b"");
    let (mut reflog, end) = reflog::parse_unsigned_prefix(arg);
    if end < arg.len() && arg[end] == b',' {
        let base = Some(arg[end + 1..].to_vec());
        if reflog <= 0 {
            reflog = DEFAULT_REFLOG;
        }
        return Ok((reflog, base));
    }
    if end < arg.len() {
        return Err(Error::Usage {
            text: message([
                &"error: unrecognized reflog param '" as _,
                &arg as _,
                &"'\n" as _,
            ]),
            requested: false,
        });
    }
    if reflog <= 0 {
        reflog = DEFAULT_REFLOG;
    }
    Ok((reflog, None))
}

struct Command<'a> {
    options: &'a Options,
    refs: &'a Refs,
    names: &'a ObjectNames<'a>,
    now: i64,
    ref_names: Vec<Vec<u8>>,
    reflog_msgs: Vec<Vec<u8>>,
    commits: Store<'a>,
    seen: Vec<Oid>,
    flags: HashMap<Oid, u32>,
    commit_names: HashMap<Oid, names::CommitName>,
    output: Vec<u8>,
}

impl<'a> Command<'a> {
    fn new(
        options: &'a Options,
        refs: &'a Refs,
        odb: &'a Odb,
        names: &'a ObjectNames<'a>,
        now: i64,
    ) -> Self {
        Self {
            options,
            refs,
            names,
            now,
            ref_names: Vec::new(),
            reflog_msgs: Vec::new(),
            commits: Store::new(odb),
            seen: Vec::new(),
            flags: HashMap::new(),
            commit_names: HashMap::new(),
            output: Vec::new(),
        }
    }

    fn execute(&mut self) -> Result<u8> {
        let mut all_heads = self.options.all_heads;
        let all_remotes = self.options.all_remotes;
        if self.options.arguments.len() <= usize::from(self.options.topics)
            && !all_heads
            && !all_remotes
        {
            all_heads = true;
        }
        self.collect(all_heads, all_remotes)?;
        let head = self.resolve_head()?;
        if self.options.with_current && let Some((head_name, _)) = &head {
            let mut has_head = false;
            for existing in &self.ref_names {
                if names::rev_is_head(head_name, existing) {
                    has_head = true;
                    break;
                }
            }
            if !has_head {
                let name =
                    head_name.strip_prefix(b"refs/heads/").unwrap_or(head_name).to_vec();
                self.append_one_rev(&name)?;
            }
        }
        if self.ref_names.is_empty() {
            self.refs.notices().push(Notice::Plain(b"No revs to be shown.".to_vec()));
            return Ok(0);
        }
        let mut rev: Vec<Oid> = Vec::new();
        let mut queue = graph::Queue::new();
        for index in 0..self.ref_names.len() {
            if MAX_REVS <= index {
                return Err(Error::Fatal(
                    format!("cannot handle more than {MAX_REVS} revs.").into_bytes(),
                ));
            }
            let name = self.ref_names[index].clone();
            let Some(oid) = self.resolve_oid(&name)? else {
                return Err(Error::Fatal(message([
                    &"'" as _,
                    &name as _,
                    &"' is not a valid ref." as _,
                ])));
            };
            let Some(commit) = self.names.peel_to_commit(&oid)? else {
                return Err(missing_commit(&name, &oid));
            };
            if !self.commits.ensure(&commit)? {
                return Err(missing_commit(&name, &oid));
            }
            let flag = 1u32 << (index as u32 + REV_SHIFT);
            graph::mark_seen(&mut self.flags, &mut self.seen, commit);
            let entry = self.flags.entry(commit).or_insert(0);
            *entry |= flag;
            if *entry == flag {
                queue.push(commit, self.commits.date(&commit));
            }
            rev.push(commit);
        }
        let rev_mask: Vec<u32> =
            rev.iter().map(|oid| self.flags.get(oid).copied().unwrap_or(0)).collect();
        if self.options.extra >= 0 {
            graph::join_revs(
                &mut self.commits,
                &mut self.flags,
                &mut self.seen,
                &mut queue,
                rev.len(),
                self.options.extra,
            )?;
        }
        graph::sort_seen_by_date(&self.commits, &mut self.seen);
        if self.options.merge_base {
            return Ok(show_merge_base(&mut self.flags, &self.seen, rev.len(), &mut self.output));
        }
        if self.options.independent {
            return Ok(show_independent(&mut self.flags, &rev, &rev_mask, &mut self.output));
        }
        let mut extra = self.options.extra;
        let mut head_at = None;
        if 1 < rev.len() || extra < 0 {
            head_at = self.show_list(
                &rev,
                &head,
                self.options.reflog != 0,
                extra,
                self.options.colored,
            )?;
        }
        if extra < 0 {
            return Ok(0);
        }
        graph::sort_topologically(&self.commits, &mut self.seen, self.options.date_order);
        if !self.options.sha1_name && !self.options.no_name {
            names::name_commits(
                &self.commits,
                &self.seen,
                &rev,
                &self.ref_names,
                &mut self.commit_names,
            );
        }
        self.show_graph(&rev, head_at, &mut extra, self.options.colored)?;
        Ok(0)
    }
}

fn missing_commit(name: &[u8], oid: &Oid) -> Error {
    Error::Fatal(message([
        &"cannot find commit " as _,
        &name as _,
        &" (" as _,
        &oid.to_string() as _,
        &")" as _,
    ]))
}

fn show_merge_base(
    flags: &mut HashMap<Oid, u32>,
    seen: &[Oid],
    num_rev: usize,
    out: &mut Vec<u8>,
) -> u8 {
    let mask = all_mask(num_rev);
    let revs = all_revs(num_rev);
    let mut status = 1;
    for &oid in seen {
        let commit_flags = flags.get(&oid).copied().unwrap_or(0) & mask;
        if (commit_flags & UNINTERESTING) == 0 && (commit_flags & revs) == revs {
            out.extend_from_slice(oid.to_string().as_bytes());
            out.push(b'\n');
            status = 0;
            *flags.entry(oid).or_insert(0) |= UNINTERESTING;
        }
    }
    status
}

fn show_independent(
    flags: &mut HashMap<Oid, u32>,
    rev: &[Oid],
    rev_mask: &[u32],
    out: &mut Vec<u8>,
) -> u8 {
    for index in 0..rev.len() {
        let oid = rev[index];
        let flag = rev_mask[index];
        let current = flags.get(&oid).copied().unwrap_or(0);
        if current == flag {
            out.extend_from_slice(oid.to_string().as_bytes());
            out.push(b'\n');
        }
        *flags.entry(oid).or_insert(0) |= UNINTERESTING;
    }
    0
}

pub fn run<'a>(
    options: &'a Options,
    refs: &'a Refs,
    odb: &'a Odb,
    names: &'a ObjectNames<'a>,
    now: i64,
) -> Result<(u8, Vec<u8>)> {
    let mut command = Command::new(options, refs, odb, names, now);
    let status = command.execute()?;
    Ok((status, command.output))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reflog_parameter_defaults_and_base() {
        assert!(matches!(reflog_parameter(None), Ok((4, None))));
        assert!(matches!(reflog_parameter(Some(b"2,x")), Ok((2, Some(base))) if base == b"x"));
        assert!(matches!(reflog_parameter(Some(b"")), Ok((4, None))));
        assert!(matches!(
            reflog_parameter(Some(b"bad")),
            Err(Error::Usage { requested: false, .. })
        ));
    }
}
