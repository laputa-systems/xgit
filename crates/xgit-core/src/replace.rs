//! `git replace`: replacement refs, listing, editing and grafts.
//!
//! Behavior follows upstream `builtin/replace.c`. Every operation reads objects without
//! replacements, as the command disables them process-wide.

mod edit;
mod graft;
mod list;
#[cfg(test)]
mod tests;

use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::object::ObjectKind;
use crate::object_name::{Answer, ObjectNames, Options as NameOptions};
use crate::odb::{Odb, ReadError};
use crate::oid::Oid;
use crate::refname::{self, RefNameOptions};
use crate::refs::{LogPolicy, NewValue, OldValue, RefUpdate, Refs, Resolution, SymbolicPolicy, UpdateContext};
use crate::repository::Repository;
use crate::{Error, Result};

pub const DEFAULT_REF_BASE: &[u8] = b"refs/replace/";

/// The namespace replace refs live in. `GIT_REPLACE_REF_BASE` may replace it.
pub fn ref_base(environment: &Environment) -> Vec<u8> {
    environment
        .get("GIT_REPLACE_REF_BASE")
        .map_or_else(|| DEFAULT_REF_BASE.to_vec(), |base| base.as_bytes().to_vec())
}

/// Runs one `git replace` invocation. `odb` must be open without replacements.
pub struct Replace<'a> {
    pub(crate) repository: &'a Repository,
    pub(crate) environment: &'a Environment,
    pub(crate) refs: &'a Refs,
    pub(crate) odb: &'a Odb,
    pub(crate) directory: PathBuf,
}

impl<'a> Replace<'a> {
    pub fn new(
        repository: &'a Repository,
        environment: &'a Environment,
        refs: &'a Refs,
        odb: &'a Odb,
        directory: &Path,
    ) -> Self {
        Self { repository, environment, refs, odb, directory: directory.to_owned() }
    }

    pub(crate) fn resolve(&self, name: &[u8]) -> Result<Option<Oid>> {
        let names = ObjectNames::new(self.repository, self.environment, &self.directory, self.refs, self.odb);
        match names.resolve(name, &NameOptions::default())? {
            Answer::Found(named) => Ok(Some(named.oid)),
            _ => Ok(None),
        }
    }

    pub fn replace_object(&self, object_ref: &[u8], replace_ref: &[u8], force: bool) -> Result<()> {
        let Some(object) = self.resolve(object_ref)? else {
            return Err(fail(message([&"failed to resolve '" as _, &object_ref as _, &"' as a valid ref" as _])));
        };
        let Some(replacement) = self.resolve(replace_ref)? else {
            return Err(fail(message([&"failed to resolve '" as _, &replace_ref as _, &"' as a valid ref" as _])));
        };
        self.replace_object_oid(object_ref, &object, replace_ref, &replacement, force)
    }

    pub(crate) fn replace_object_oid(
        &self,
        object_ref: &[u8],
        object: &Oid,
        replace_ref: &[u8],
        replacement: &Oid,
        force: bool,
    ) -> Result<()> {
        let object_type = object_kind(self.odb, object)?;
        let replacement_type = object_kind(self.odb, replacement)?;
        if !force && object_type != replacement_type {
            let object_type = kind_name(object_type);
            let replacement_type = kind_name(replacement_type);
            return Err(fail(message([
                &"Objects must be of the same type.\n'" as _,
                &object_ref as _,
                &"' points to a replaced object of type '" as _,
                &object_type as _,
                &"'\nwhile '" as _,
                &replace_ref as _,
                &"' points to a replacement object of type '" as _,
                &replacement_type as _,
                &"'." as _,
            ])));
        }
        let (refname, previous) = self.check_ref_valid(object, force)?;
        let update = RefUpdate {
            name: refname,
            new: Some(NewValue::Oid(*replacement)),
            old: Some(match previous {
                Some(oid) => OldValue::Oid(oid),
                None => OldValue::Missing,
            }),
            symbolic: SymbolicPolicy::Follow,
            log: LogPolicy::Configured,
            message: Vec::new(),
        };
        let context = UpdateContext { repository: self.repository, environment: self.environment, odb: self.odb };
        self.refs.update(vec![update], &context).map_err(|error| fail(error_text(error)))
    }

    /// The ref for `object` and the id it held before, when it already existed.
    pub(crate) fn check_ref_valid(&self, object: &Oid, force: bool) -> Result<(Vec<u8>, Option<Oid>)> {
        let mut number = ref_base(self.environment);
        number.extend_from_slice(object.to_string().as_bytes());
        if !refname::check_refname_format(&number, RefNameOptions::default()) {
            return Err(fail(message([&"'" as _, &number as _, &"' is not a valid ref name" as _])));
        }
        match self.refs.resolve(&number)? {
            Resolution::Found { .. } if !force => {
                Err(fail(message([&"replace ref '" as _, &number as _, &"' already exists" as _])))
            }
            Resolution::Found { oid, .. } => Ok((number, Some(oid))),
            _ => Ok((number, None)),
        }
    }
}

pub(crate) fn fail(text: Vec<u8>) -> Error {
    Error::Failed { message: text, status: 255 }
}

pub(crate) fn object_kind(odb: &Odb, oid: &Oid) -> Result<Option<ObjectKind>> {
    match odb.info(oid) {
        Ok(info) => Ok(info.map(|info| info.kind)),
        Err(ReadError::Failed(error)) => Err(error),
        Err(ReadError::Corrupt(summary)) => Err(Error::Fatal(summary)),
    }
}

pub(crate) fn kind_name(kind: Option<ObjectKind>) -> String {
    kind.map_or_else(|| "(null)".to_owned(), |kind| kind.name().to_owned())
}

pub(crate) fn error_text(error: Error) -> Vec<u8> {
    match error {
        Error::Fatal(text) | Error::Unsupported(text) => text,
        Error::Failed { message, .. } => message,
        Error::Usage { text, .. } => text,
        Error::Status(status) => format!("status {status}").into_bytes(),
        Error::ClosedOutput => b"closed output".to_vec(),
    }
}

pub(crate) fn write_out(out: &mut dyn Write, bytes: &[u8]) -> Result<()> {
    out.write_all(bytes).map_err(|error| {
        if error.kind() == io::ErrorKind::BrokenPipe {
            Error::ClosedOutput
        } else {
            Error::fatal(format!("write failure on standard output: {}", errno_text(&error)))
        }
    })
}
