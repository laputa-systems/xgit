//! Updating branches and tags at the end of the stream or at a checkpoint, with
//! fast-forward checking.

use std::collections::HashSet;

use crate::commit_object::Headers;
use crate::error::message;
use crate::object::ObjectKind;
use crate::oid::Oid;
use crate::refs::{
    LogPolicy, NewValue, OldValue, RefUpdate, Resolution, SymbolicPolicy, UpdateContext,
};
use crate::{Error, Result};

use super::{Branch, Engine};

fn error_text(error: &Error) -> Vec<u8> {
    match error {
        Error::Fatal(text) | Error::Unsupported(text) => text.clone(),
        Error::Failed { message, .. } => message.clone(),
        Error::Usage { text, .. } => text.clone(),
        Error::Status(status) => format!("status {status}").into_bytes(),
        Error::ClosedOutput => b"closed output".to_vec(),
    }
}

impl Engine<'_> {
    fn refs_delete(&mut self, name: &[u8]) {
        let update = RefUpdate {
            name: name.to_vec(),
            new: Some(NewValue::Deleted),
            old: None,
            symbolic: SymbolicPolicy::Follow,
            log: LogPolicy::Configured,
            message: Vec::new(),
        };
        let context = UpdateContext {
            repository: self.repository,
            environment: self.environment,
            odb: self.odb,
        };
        let _ = self.refs.update(vec![update], &context);
    }

    fn peel_commit(&self, oid: &Oid) -> Result<Option<Oid>> {
        Ok(self.read_peeled_commit(oid)?.map(|(commit, _)| commit))
    }

    fn is_ancestor(&self, old: Oid, new: Oid) -> Result<bool> {
        if old == new {
            return Ok(true);
        }
        let mut seen = HashSet::new();
        let mut stack = vec![new];
        while let Some(current) = stack.pop() {
            if !seen.insert(current) {
                continue;
            }
            if current == old {
                return Ok(true);
            }
            let Some((kind, data)) = self.read_object_any(&current)? else { continue };
            if kind != ObjectKind::Commit {
                continue;
            }
            let Ok(headers) = Headers::parse(&current, &data) else { continue };
            stack.extend(headers.parents);
        }
        Ok(false)
    }

    fn update_branch(&mut self, branch: &Branch) -> Result<i32> {
        if let Some(oid) = branch.oid {
            let oid_text = oid.to_string();
            if let Some(rest) = branch.name.strip_prefix(b"refs/replace/")
                && rest == oid_text.as_bytes()
            {
                if !self.options.quiet {
                    self.warning(&message([
                        &"dropping " as _,
                        &branch.name as _,
                        &" since it would point to itself (i.e. to " as _,
                        &oid_text as _,
                        &")" as _,
                    ]))?;
                }
                self.refs_delete(&branch.name);
                return Ok(0);
            }
        }
        let Some(oid) = branch.oid else {
            if branch.delete {
                self.refs_delete(&branch.name);
            }
            return Ok(0);
        };
        let old = match self.refs.resolve(&branch.name)? {
            Resolution::Found { oid, .. } => Some(oid),
            _ => None,
        };
        if !self.options.force_update
            && let Some(old_oid) = old
        {
            let old_commit = self.peel_commit(&old_oid)?;
            let new_commit = self.peel_commit(&oid)?;
            let (Some(old_commit), Some(new_commit)) = (old_commit, new_commit) else {
                self.report_error(&message([
                    &"branch " as _,
                    &branch.name as _,
                    &" is missing commits." as _,
                ]))?;
                return Ok(-1);
            };
            if !self.is_ancestor(old_commit, new_commit)? {
                let new_text = oid.to_string();
                let old_text = old_oid.to_string();
                self.warning(&message([
                    &"not updating " as _,
                    &branch.name as _,
                    &" (new tip " as _,
                    &new_text as _,
                    &" does not contain " as _,
                    &old_text as _,
                    &")" as _,
                ]))?;
                return Ok(-1);
            }
        }
        let update = RefUpdate {
            name: branch.name.clone(),
            new: Some(NewValue::Oid(oid)),
            old: Some(match old {
                Some(value) => OldValue::Oid(value),
                None => OldValue::Missing,
            }),
            symbolic: SymbolicPolicy::Follow,
            log: LogPolicy::Configured,
            message: b"fast-import".to_vec(),
        };
        let context = UpdateContext {
            repository: self.repository,
            environment: self.environment,
            odb: self.odb,
        };
        match self.refs.update(vec![update], &context) {
            Ok(()) => Ok(0),
            Err(error) => {
                let text = error_text(&error);
                self.report_error(&text)?;
                Ok(-1)
            }
        }
    }

    pub(super) fn dump_branches(&mut self) -> Result<()> {
        let names: Vec<Vec<u8>> = self.branches.keys().cloned().collect();
        for name in names {
            let Some(branch) = self.branches.get(&name).cloned() else { continue };
            if self.update_branch(&branch)? != 0 {
                self.failure = true;
            }
        }
        Ok(())
    }

    pub(super) fn dump_tags(&mut self) -> Result<()> {
        if self.tags.is_empty() {
            return Ok(());
        }
        let updates: Vec<RefUpdate> = self
            .tags
            .iter()
            .map(|tag| RefUpdate {
                name: [b"refs/tags/" as &[u8], &tag.name].concat(),
                new: Some(NewValue::Oid(tag.oid)),
                old: None,
                symbolic: SymbolicPolicy::Follow,
                log: LogPolicy::Configured,
                message: b"fast-import".to_vec(),
            })
            .collect();
        let context = UpdateContext {
            repository: self.repository,
            environment: self.environment,
            odb: self.odb,
        };
        match self.refs.update(updates, &context) {
            Ok(()) => Ok(()),
            Err(error) => {
                let text = error_text(&error);
                self.report_error(&text)
            }
        }
    }
}
