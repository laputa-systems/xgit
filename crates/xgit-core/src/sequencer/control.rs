//! The replay loop and the continue, skip, abort and quit entry points.

use super::commit;
use super::options::{self, Action};
use super::pick::{self, PickResult};
use super::state::{self, delete_ref, ref_exists};
use super::todo::{self, TodoList};
use super::{Failure, SResult, Session};
use crate::Error;

pub(crate) fn pick_commits(session: &mut Session<'_, '_>, list: &mut TodoList) -> SResult<u8> {
    state::read_and_refresh_cache(session)?;
    let _ = delete_ref(
        session.repository,
        session.environment,
        session.odb,
        session.refs,
        b"AUTO_MERGE",
    );
    let _ = delete_ref(
        session.repository,
        session.environment,
        session.odb,
        session.refs,
        b"REBASE_HEAD",
    );
    while list.current < list.items.len() {
        let item = list.items[list.current].clone();
        todo::save_todo(session, list)?;
        session.message.clear();
        let Some(oid) = item.oid else {
            return Err(Failure::Printed);
        };
        let command = match item.command {
            todo::TodoCommand::Pick => Action::Pick,
            todo::TodoCommand::Revert => Action::Revert,
            _ => {
                session.error_line(b"unusable instruction sheet")?;
                return Err(Failure::Printed);
            }
        };
        match pick::do_pick_commit(session, &oid, command)? {
            PickResult::Error => return Err(Failure::Printed),
            PickResult::Conflicts => return Ok(1),
            PickResult::Ok | PickResult::Dropped => {}
        }
        list.current += 1;
    }
    state::remove_state(session)?;
    Ok(0)
}

pub(crate) fn continue_replay(session: &mut Session<'_, '_>) -> SResult<u8> {
    state::read_and_refresh_cache(session)?;
    if let Err(error) = options::load(session.repository, session.environment, &mut session.options) {
        let text = match error {
            Error::Fatal(text) | Error::Failed { message: text, .. } => text,
            other => format!("{other:?}").into_bytes(),
        };
        session.error_line(&text)?;
        return Err(Failure::Printed);
    }
    if !session.repository.git_dir.join("sequencer").join("todo").exists() {
        return match commit::continue_single_pick(session, session.options.edit)? {
            0 => Ok(0),
            status => Ok(status as u8),
        };
    }
    let mut list = todo::read_populate_todo(session)?;
    if ref_exists(session.refs, b"CHERRY_PICK_HEAD") || ref_exists(session.refs, b"REVERT_HEAD") {
        let status = commit::continue_single_pick(session, session.options.edit)?;
        if status != 0 {
            return Ok(status as u8);
        }
    }
    if commit::index_differs_from_head(session)? {
        pick::error_dirty_index(session)?;
        return Err(Failure::Printed);
    }
    list.current += 1;
    pick_commits(session, &mut list)
}

impl<'a, 'w> Session<'a, 'w> {
    pub(crate) fn sequencer_remove_state(&mut self) -> SResult<()> {
        state::remove_state(self)
    }

    pub(crate) fn remove_branch_state(&mut self) -> SResult<()> {
        state::remove_branch_state(self)
    }

    pub(crate) fn sequencer_rollback(&mut self) -> SResult<()> {
        state::rollback(self)
    }

    pub(crate) fn sequencer_continue(&mut self) -> SResult<u8> {
        continue_replay(self)
    }

    pub(crate) fn sequencer_skip(&mut self) -> SResult<u8> {
        state::skip(self)
    }

    pub(crate) fn single_pick(&mut self, commit: crate::oid::Oid) -> SResult<u8> {
        state::read_and_refresh_cache(self)?;
        pick::single_pick(self, &commit)
    }

    pub(crate) fn sequencer_pick_revisions(&mut self, commits: Vec<crate::oid::Oid>) -> SResult<u8> {
        pick::sequencer_pick_revisions(self, &commits)
    }
}
