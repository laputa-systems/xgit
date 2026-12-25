//! `git replace --edit`: export an object, let the user edit it, import the result and
//! create the replacement ref. Upstream `edit_and_replace`, `export_object`, `import_object`.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use crate::editor;
use crate::error::{errno_text, message};
use crate::fsck_object::{Checker, Options as FsckOptions, Problem};
use crate::loose;
use crate::object::ObjectKind;
use crate::odb::{Notice, Object, ReadError};
use crate::oid::Oid;
use crate::run_command::ChildProcess;
use crate::tree;
use crate::{quote, Error, Result};

use super::{error_text, fail, Replace};

impl Replace<'_> {
    pub fn edit(&self, object_ref: &[u8], force: bool, raw: bool) -> Result<()> {
        let Some(old_oid) = self.resolve(object_ref)? else {
            return Err(fail(message([&"not a valid object name: '" as _, &object_ref as _, &"'" as _])));
        };
        let Some(kind) = super::object_kind(self.odb, &old_oid)? else {
            return Err(fail(format!("unable to get object type for {old_oid}").into_bytes()));
        };
        self.check_ref_valid(&old_oid, force)?;
        let temporary = self.repository.git_dir.join("REPLACE_EDITOBJ");
        self.export_object(&old_oid, kind, raw, &temporary)?;
        self.launch_editor(&temporary)?;
        let new_oid = self.import_object(kind, raw, &temporary)?;
        if new_oid == old_oid {
            let old_hex = old_oid.to_string();
            return Err(fail(message([
                &"new object is the same as the old one: '" as _,
                &old_hex as _,
                &"'" as _,
            ])));
        }
        self.replace_object_oid(object_ref, &old_oid, b"replacement", &new_oid, force)
    }

    fn launch_editor(&self, path: &Path) -> Result<()> {
        let Some(command) = editor::command(self.environment, &self.repository.config)? else {
            self.odb.notices().error("Terminal is dumb, but EDITOR unset");
            return Err(fail(b"editing object file failed".to_vec()));
        };
        if command == b":" {
            return Ok(());
        }
        let real = fs::canonicalize(path).map_err(|error| Error::io("failed to resolve", path, &error))?;
        let arguments = vec![OsString::from_vec(command.clone()), real.into_os_string()];
        let process = ChildProcess {
            shell: true,
            class: Some("editor"),
            ..ChildProcess::new(self.environment, arguments)
        };
        let running = match process.start(self.odb.notices()) {
            Ok(running) => running,
            Err(_) => {
                self.odb.notices().error(message([
                    &"unable to start editor '" as _,
                    &command as _,
                    &"'" as _,
                ]));
                return Err(fail(b"editing object file failed".to_vec()));
            }
        };
        if running.finish() != 0 {
            self.odb.notices().error(message([
                &"there was a problem with the editor '" as _,
                &command as _,
                &"'" as _,
            ]));
            return Err(fail(b"editing object file failed".to_vec()));
        }
        Ok(())
    }

    fn export_object(&self, oid: &Oid, kind: ObjectKind, raw: bool, filename: &Path) -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o666)
            .open(filename)
            .map_err(|error| {
                fail(message([
                    &"unable to open " as _,
                    &filename as _,
                    &" for writing: " as _,
                    &errno_text(&error) as _,
                ]))
            })?;
        let data = match self.odb.read(oid) {
            Ok(Some(object)) if raw || kind != ObjectKind::Tree => object.data,
            Ok(Some(object)) => self.pretty_tree(&object.data, oid)?,
            Ok(None) => return Err(fail(b"cat-file reported failure".to_vec())),
            Err(ReadError::Failed(error)) => return Err(error),
            Err(ReadError::Corrupt(summary)) => return Err(Error::Fatal(summary)),
        };
        file.write_all(&data).map_err(|_| fail(b"cat-file reported failure".to_vec()))
    }

    fn pretty_tree(&self, data: &[u8], oid: &Oid) -> Result<Vec<u8>> {
        let quote_path = self.repository.config.flag("core.quotepath")?.unwrap_or(true);
        let mut out = Vec::new();
        for entry in tree::entries(data, oid.kind()) {
            let entry = entry?;
            let line = format!("{} {} {}\t", entry.mode, entry.mode.object_kind().name(), entry.oid);
            out.extend_from_slice(line.as_bytes());
            quote::quote_c_style(entry.name, quote_path, &mut out);
            out.push(b'\n');
        }
        Ok(out)
    }

    fn import_object(&self, kind: ObjectKind, raw: bool, filename: &Path) -> Result<Oid> {
        let mut file = File::open(filename).map_err(|error| {
            fail(message([
                &"unable to open " as _,
                &filename as _,
                &" for reading: " as _,
                &errno_text(&error) as _,
            ]))
        })?;
        let writer = loose::Writer::open(self.odb, &self.repository.config, self.environment)?;
        if !raw && kind == ObjectKind::Tree {
            let mut data = Vec::new();
            file.read_to_end(&mut data).map_err(|_| fail(b"unable to read from mktree".to_vec()))?;
            let mut entries = Vec::new();
            let mut rest = &data[..];
            while !rest.is_empty() {
                let (line, after) = match rest.iter().position(|&byte| byte == b'\n') {
                    Some(at) => (&rest[..at], &rest[at + 1..]),
                    None => (rest, &rest[rest.len()..]),
                };
                rest = after;
                if line.first().copied().unwrap_or(0) == 0 {
                    let problem = b"fatal: input format error: (blank line only valid in batch mode)".to_vec();
                    self.odb.notices().push(Notice::Plain(problem));
                    return Err(fail(b"mktree reported failure".to_vec()));
                }
                match tree::parse_ls_tree_entry(line, false, false, self.odb) {
                    Ok(entry) => entries.push(entry),
                    Err(error) => {
                        let text = [b"fatal: ".as_slice(), &error_text(error)].concat();
                        self.odb.notices().push(Notice::Plain(text));
                        return Err(fail(b"mktree reported failure".to_vec()));
                    }
                }
            }
            let content = tree::serialize_tree(&mut entries);
            return writer.write(ObjectKind::Tree, &content, || fail(b"unable to write object to database".to_vec()));
        }
        let mut data = Vec::new();
        file.read_to_end(&mut data).map_err(|_| fail(b"unable to write object to database".to_vec()))?;
        self.check_format(kind, &data)?;
        writer.write(kind, &data, || fail(b"unable to write object to database".to_vec()))
    }

    fn check_format(&self, kind: ObjectKind, data: &[u8]) -> Result<()> {
        let mut report = |problem: &Problem<'_>| {
            self.odb.notices().error(message([
                &"object fails fsck: " as _,
                &problem.message as _,
            ]));
            true
        };
        let notices = self.odb.notices().clone();
        let hash = self.repository.format.hash;
        let mut checker = Checker::new(FsckOptions::new(hash, true), notices);
        if checker.check(&Oid::null(hash), kind, Some(data), &mut report)? {
            return Err(Error::fatal("refusing to create malformed object"));
        }
        let mut read = |oid: &Oid| -> Result<Option<Object>> { Ok(self.odb.read(oid)?) };
        checker.finish(&mut read, &mut report).map(|_| ())
    }
}
