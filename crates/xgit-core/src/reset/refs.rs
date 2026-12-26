//! Updating `ORIG_HEAD` and `HEAD` for a reset.

use crate::environment::Environment;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::refs::{LogPolicy, NewValue, OldValue, RefUpdate, Refs, Resolution, SymbolicPolicy, UpdateContext};
use crate::repository::Repository;
use crate::reset::{reflog_message, report_update_failure};
use crate::{Error, Result};

/// Moves `ORIG_HEAD` to the old `HEAD` and `HEAD` to `oid`, upstream `reset_refs`.
pub fn reset_refs(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    refs: &Refs,
    rev: &[u8],
    oid: &Oid,
) -> Result<()> {
    let context = UpdateContext { repository, environment, odb };
    let old_orig = match refs.resolve(b"ORIG_HEAD")? {
        Resolution::Found { oid, .. } => Some(oid),
        _ => None,
    };
    let orig = match refs.resolve(b"HEAD")? {
        Resolution::Found { oid, .. } => Some(oid),
        _ => None,
    };
    if let Some(orig) = orig {
        let update = RefUpdate {
            name: b"ORIG_HEAD".to_vec(),
            new: Some(NewValue::Oid(orig)),
            old: old_orig.map(OldValue::Oid),
            symbolic: SymbolicPolicy::Follow,
            log: LogPolicy::Configured,
            message: reflog_message(environment, "updating ORIG_HEAD", None),
        };
        if let Err(error) = refs.update(vec![update], &context) {
            if matches!(error, Error::Unsupported(_)) {
                return Err(error);
            }
            report_update_failure(odb.notices(), b"ORIG_HEAD", &error);
        }
    } else if let Some(old) = old_orig {
        let update = RefUpdate {
            name: b"ORIG_HEAD".to_vec(),
            new: Some(NewValue::Deleted),
            old: Some(OldValue::Oid(old)),
            symbolic: SymbolicPolicy::Follow,
            log: LogPolicy::Configured,
            message: Vec::new(),
        };
        if let Err(error) = refs.update(vec![update], &context)
            && matches!(error, Error::Unsupported(_))
        {
            return Err(error);
        }
    }
    let update = RefUpdate {
        name: b"HEAD".to_vec(),
        new: Some(NewValue::Oid(*oid)),
        old: orig.map(OldValue::Oid),
        symbolic: SymbolicPolicy::Follow,
        log: LogPolicy::Configured,
        message: reflog_message(environment, "updating HEAD", Some(rev)),
    };
    match refs.update(vec![update], &context) {
        Ok(()) => Ok(()),
        Err(error @ Error::Unsupported(_)) => Err(error),
        Err(error) => Err(crate::reset::reflog_error(b"HEAD", &error)),
    }
}
