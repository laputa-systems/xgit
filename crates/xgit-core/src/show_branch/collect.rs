use crate::date;
use crate::error::message;
use crate::object_name::{Answer, Options as NameOptions};
use crate::oid::Oid;
use crate::refs::Resolution;
use crate::{Error, Result};

use super::reflog;
use super::{Command, MAX_REVS};

impl Command<'_> {
    pub(super) fn resolve_oid(&self, name: &[u8]) -> Result<Option<Oid>> {
        Ok(match self.names.resolve(name, &NameOptions::default())? {
            Answer::Found(named) => Some(named.oid),
            _ => None,
        })
    }

    pub(super) fn resolve_head(&self) -> Result<Option<(Vec<u8>, Oid)>> {
        Ok(match self.refs.resolve(b"HEAD")? {
            Resolution::Found { name, oid } => Some((name, oid)),
            _ => None,
        })
    }

    pub(super) fn collect(&mut self, all_heads: bool, all_remotes: bool) -> Result<()> {
        if self.options.reflog != 0 {
            return self.collect_reflog();
        }
        for index in 0..self.options.arguments.len() {
            let rev = self.options.arguments[index].clone();
            self.append_one_rev(&rev)?;
        }
        if all_heads || all_remotes {
            self.snarf_refs(all_heads, all_remotes)?;
        }
        Ok(())
    }

    fn collect_reflog(&mut self) -> Result<()> {
        let arguments = self.options.arguments.clone();
        let branch_arg = if arguments.is_empty() {
            match self.resolve_head()? {
                Some((name, _)) => name,
                None => return Err(Error::fatal("no branches given, and HEAD is not valid")),
            }
        } else if arguments.len() == 1 {
            arguments[0].clone()
        } else {
            return Err(Error::fatal("--reflog option needs one branch name"));
        };
        if MAX_REVS < self.options.reflog as usize {
            return Err(Error::Fatal(
                format!("only {MAX_REVS} entries can be shown at one time.").into_bytes(),
            ));
        }
        let matches = self.names.dwim_ref(&branch_arg)?;
        let Some((ref_name, mut oid)) = matches.first().cloned() else {
            return Err(Error::Fatal(message([&"no such ref " as _, &branch_arg as _])));
        };
        let entries = match self.refs.reflog(&ref_name)? {
            Some(log) => log.entries,
            None => Vec::new(),
        };
        let mut base = 0_i32;
        if let Some(base_text) = self.options.reflog_base.clone() {
            let (value, end) = reflog::parse_unsigned_prefix(&base_text);
            if end < base_text.len() {
                let at = date::approxidate(&base_text, self.now);
                let read = reflog::read_ref_at(&entries, at, -1, oid, &ref_name)?;
                oid = read.oid;
                base = read.cutoff_cnt;
            } else {
                base = value;
            }
        }
        for index in 0..self.options.reflog {
            let read = reflog::read_ref_at(&entries, 0, base + index, oid, &ref_name)?;
            if !read.found {
                break;
            }
            oid = read.oid;
            let formatted =
                reflog::format_message(read.timestamp, read.tz, &read.message, self.now)?;
            self.reflog_msgs.push(formatted);
            let mut nth = branch_arg.clone();
            nth.extend_from_slice(format!("@{{{}}}", base + index).as_bytes());
            self.append_ref(&nth, &oid, true)?;
        }
        Ok(())
    }
}
