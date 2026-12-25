use crate::error::message;
use crate::refs::Reference;
use crate::wildmatch;
use crate::{Error, Result};

use super::names;
use super::{Command, MAX_REVS};

fn count_slashes(text: &[u8]) -> usize {
    text.iter().filter(|&&byte| byte == b'/').count()
}

impl Command<'_> {
    pub(super) fn append_one_rev(&mut self, av: &[u8]) -> Result<()> {
        if let Some(oid) = self.resolve_oid(av)? {
            return self.append_ref(av, &oid, false);
        }
        if av.iter().any(|&byte| matches!(byte, b'*' | b'?' | b'[')) {
            let saved = self.ref_names.len();
            let pattern_slashes = count_slashes(av);
            let references = self.refs.list(b"")?;
            for reference in &references {
                self.append_matching_ref(av, pattern_slashes, reference)?;
            }
            if saved == self.ref_names.len() && self.ref_names.len() < MAX_REVS {
                self.refs
                    .notices()
                    .error(message([&"no matching refs with " as _, &av as _]));
            }
            let top = self.ref_names.len();
            names::sort_ref_range(&mut self.ref_names, saved, top);
            return Ok(());
        }
        Err(Error::Fatal(message([&"bad sha1 reference " as _, &av as _])))
    }

    pub(super) fn append_ref(&mut self, refname: &[u8], oid: &crate::oid::Oid, allow_dups: bool) -> Result<()> {
        let Some(commit) = self.names.peel_to_commit(oid)? else { return Ok(()) };
        if !self.commits.ensure(&commit)? {
            return Ok(());
        }
        if !allow_dups
            && self.ref_names.iter().any(|existing| existing.as_slice() == refname)
        {
            return Ok(());
        }
        if MAX_REVS <= self.ref_names.len() {
            let mut text = b"ignoring ".to_vec();
            text.extend_from_slice(refname);
            text.extend_from_slice(
                format!("; cannot handle more than {MAX_REVS} refs").as_bytes(),
            );
            self.refs.notices().warning(text);
            return Ok(());
        }
        self.ref_names.push(refname.to_vec());
        Ok(())
    }

    fn append_prefixed_ref(
        &mut self,
        reference: &Reference,
        prefix: &[u8],
        strip: usize,
    ) -> Result<()> {
        if !reference.name.starts_with(prefix) {
            return Ok(());
        }
        let short = &reference.name[strip..];
        let offset = match self.resolve_oid(short)? {
            Some(oid) if oid == reference.oid => strip,
            _ => 5,
        };
        let name = reference.name[offset..].to_vec();
        self.append_ref(&name, &reference.oid, false)
    }

    fn append_tag_ref(&mut self, reference: &Reference) -> Result<()> {
        if !reference.name.starts_with(b"refs/tags/") {
            return Ok(());
        }
        let name = reference.name[5..].to_vec();
        self.append_ref(&name, &reference.oid, false)
    }

    fn append_matching_ref(
        &mut self,
        pattern: &[u8],
        pattern_slashes: usize,
        reference: &Reference,
    ) -> Result<()> {
        let full = &reference.name;
        let mut remaining = count_slashes(full);
        let mut tail_at = 0;
        while tail_at < full.len() && pattern_slashes < remaining {
            if full[tail_at] == b'/' {
                remaining -= 1;
            }
            tail_at += 1;
        }
        if tail_at >= full.len() {
            return Ok(());
        }
        let tail = &full[tail_at..];
        if !wildmatch::matches(pattern, tail, wildmatch::Flags::default()) {
            return Ok(());
        }
        if full.starts_with(b"refs/heads/") {
            self.append_prefixed_ref(reference, b"refs/heads/", 11)
        } else if full.starts_with(b"refs/tags/") {
            self.append_tag_ref(reference)
        } else {
            let name = full.to_vec();
            self.append_ref(&name, &reference.oid, false)
        }
    }

    pub(super) fn snarf_refs(&mut self, all_heads: bool, all_remotes: bool) -> Result<()> {
        if all_heads {
            let bottom = self.ref_names.len();
            let references = self.refs.list(b"")?;
            for reference in &references {
                self.append_prefixed_ref(reference, b"refs/heads/", 11)?;
            }
            let top = self.ref_names.len();
            names::sort_ref_range(&mut self.ref_names, bottom, top);
        }
        if all_remotes {
            let bottom = self.ref_names.len();
            let references = self.refs.list(b"")?;
            for reference in &references {
                self.append_prefixed_ref(reference, b"refs/remotes/", 13)?;
            }
            let top = self.ref_names.len();
            names::sort_ref_range(&mut self.ref_names, bottom, top);
        }
        Ok(())
    }
}
