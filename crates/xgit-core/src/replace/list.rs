//! Listing and deleting replace refs. Upstream `show_reference`, `list_replace_refs` and
//! `for_each_replace_name`.

use std::io::Write;

use crate::error::message;
use crate::oid::Oid;
use crate::refs::{LogPolicy, NewValue, OldValue, RefUpdate, Resolution, SymbolicPolicy, UpdateContext};
use crate::wildmatch::{self, Flags};
use crate::Result;

use super::{error_text, fail, kind_name, object_kind, ref_base, write_out, Replace};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Short,
    Medium,
    Long,
}

impl Format {
    fn parse(format: Option<&[u8]>) -> Result<Self> {
        match format {
            None | Some(b"") | Some(b"short") => Ok(Self::Short),
            Some(b"medium") => Ok(Self::Medium),
            Some(b"long") => Ok(Self::Long),
            Some(other) => Err(fail(message([
                &"invalid replace format '" as _,
                &other as _,
                &"'\nvalid formats are 'short', 'medium' and 'long'" as _,
            ]))),
        }
    }
}

impl Replace<'_> {
    pub fn list(&self, pattern: Option<&[u8]>, format: Option<&[u8]>, out: &mut dyn Write) -> Result<()> {
        let format = Format::parse(format)?;
        let pattern = pattern.unwrap_or(b"*");
        let base = ref_base(self.environment);
        for entry in self.refs.list_all(&base)? {
            let (name, replacement) = match entry {
                Ok(reference) => (reference.name, reference.oid),
                Err(unresolved) => (unresolved.name, Oid::null(self.repository.format.hash)),
            };
            let name = name.strip_prefix(&base[..]).unwrap_or(&name).to_vec();
            if !wildmatch::matches(pattern, &name, Flags::default()) {
                continue;
            }
            match format {
                Format::Short => write_out(out, &[&name[..], b"\n"].concat())?,
                Format::Medium => {
                    let replacement = replacement.to_string();
                    let line = message([
                        &name as _,
                        &" -> " as _,
                        &replacement as _,
                        &"\n" as _,
                    ]);
                    write_out(out, &line)?;
                }
                Format::Long => {
                    let Some(object) = self.resolve(&name)? else {
                        self.odb.notices().error(message([
                            &"failed to resolve '" as _,
                            &name as _,
                            &"' as a valid ref" as _,
                        ]));
                        break;
                    };
                    let original_kind = kind_name(object_kind(self.odb, &object)?);
                    let replacement_kind = kind_name(object_kind(self.odb, &replacement)?);
                    let replacement = replacement.to_string();
                    let line = message([
                        &name as _,
                        &" (" as _,
                        &original_kind as _,
                        &") -> " as _,
                        &replacement as _,
                        &" (" as _,
                        &replacement_kind as _,
                        &")\n" as _,
                    ]);
                    write_out(out, &line)?;
                }
            }
        }
        Ok(())
    }

    pub fn delete(&self, names: &[Vec<u8>], out: &mut dyn Write) -> Result<u8> {
        let base = ref_base(self.environment);
        let context = UpdateContext { repository: self.repository, environment: self.environment, odb: self.odb };
        let mut had_error = false;
        for name in names {
            let Some(oid) = self.resolve(name)? else {
                self.odb.notices().error(message([
                    &"failed to resolve '" as _,
                    name as _,
                    &"' as a valid ref" as _,
                ]));
                had_error = true;
                continue;
            };
            let mut refname = base.clone();
            refname.extend_from_slice(oid.to_string().as_bytes());
            let target = match self.refs.resolve(&refname)? {
                Resolution::Found { oid, .. } => oid,
                _ => {
                    let hex = oid.to_string();
                    self.odb.notices().error(message([
                        &"replace ref '" as _,
                        &hex as _,
                        &"' not found" as _,
                    ]));
                    had_error = true;
                    continue;
                }
            };
            let update = RefUpdate {
                name: refname,
                new: Some(NewValue::Deleted),
                old: Some(OldValue::Oid(target)),
                symbolic: SymbolicPolicy::Follow,
                log: LogPolicy::Configured,
                message: Vec::new(),
            };
            match self.refs.update(vec![update], &context) {
                Ok(()) => {
                    let hex = oid.to_string();
                    let line = message([
                        &"Deleted replace ref '" as _,
                        &hex as _,
                        &"'\n" as _,
                    ]);
                    write_out(out, &line)?;
                }
                Err(error) => {
                    self.odb.notices().error(error_text(error));
                    had_error = true;
                }
            }
        }
        Ok(u8::from(had_error))
    }
}
