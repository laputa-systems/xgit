//! `git replace --graft` and `--convert-graft-file`. Upstream `create_graft`,
//! `replace_parents`, `convert_graft_file`.

mod mergetag;

use std::fs;
use std::io::{self, Read as _};
use std::path::PathBuf;

use crate::error::{errno_text, message};
use crate::loose;
use crate::number;
use crate::object::ObjectKind;
use crate::odb::ReadError;
use crate::oid::Oid;
use crate::Result;

use super::{error_text, fail, Replace};

impl Replace<'_> {
    pub fn graft(&self, arguments: &[Vec<u8>], force: bool) -> Result<()> {
        let arguments: Vec<&[u8]> = arguments.iter().map(Vec::as_slice).collect();
        self.create_graft(&arguments, force, false)
    }

    pub fn convert_graft_file(&self, force: bool) -> Result<u8> {
        let path = self.graft_file();
        let mut file = match fs::File::open(&path) {
            Ok(file) => file,
            Err(error) => {
                if !matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) {
                    self.odb.notices().warning(message([
                        &"unable to access '" as _,
                        &path.as_path() as _,
                        &"': " as _,
                        &errno_text(&error) as _,
                    ]));
                }
                return Ok(1);
            }
        };
        let mut data = Vec::new();
        if file.read_to_end(&mut data).is_err() {
            return Ok(1);
        }
        let mut failed = Vec::new();
        for line in crlf_lines(&data) {
            if line.first() == Some(&b'#') {
                continue;
            }
            let arguments = split_blanks(line);
            if arguments.is_empty() {
                continue;
            }
            match self.create_graft(&arguments, force, true) {
                Ok(()) => {}
                Err(error) => {
                    self.odb.notices().error(error_text(error));
                    failed.push(line.to_vec());
                }
            }
        }
        if !failed.is_empty() {
            let mut text = b"could not convert the following graft(s):\n".to_vec();
            for line in failed {
                text.extend_from_slice(b"\n\t");
                text.extend_from_slice(&line);
            }
            self.odb.notices().warning(text);
            return Ok(1);
        }
        match fs::remove_file(&path) {
            Ok(()) => Ok(0),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(0),
            Err(error) => {
                self.odb.notices().warning(message([
                    &"unable to unlink '" as _,
                    &path.as_path() as _,
                    &"': " as _,
                    &errno_text(&error) as _,
                ]));
                Ok(1)
            }
        }
    }

    fn graft_file(&self) -> PathBuf {
        match self.environment.get("GIT_GRAFT_FILE") {
            Some(path) => self.directory.join(path),
            None => self.repository.common_dir.join("info/grafts"),
        }
    }

    fn create_graft(&self, arguments: &[&[u8]], force: bool, gentle: bool) -> Result<()> {
        let old_ref = arguments[0];
        let Some(old_oid) = self.resolve(old_ref)? else {
            return Err(fail(message([&"not a valid object name: '" as _, &old_ref as _, &"'" as _])));
        };
        let Some((commit_oid, mut buffer)) = self.peel_commit(&old_oid)? else {
            return Err(fail(message([&"could not parse " as _, &old_ref as _, &"" as _])));
        };
        let original = buffer.clone();
        self.replace_parents(&mut buffer, &arguments[1..])?;
        if mergetag::remove_signature(&mut buffer) {
            self.odb.notices().warning(message([
                &"the original commit '" as _,
                &old_ref as _,
                &"' has a gpg signature" as _,
            ]));
            self.odb.notices().warning(b"the signature will be removed in the replacement commit!".to_vec());
        }
        self.check_mergetags(old_ref, &original, arguments)?;
        let writer = loose::Writer::open(self.odb, &self.repository.config, self.environment)?;
        let new_oid = writer.write(ObjectKind::Commit, &buffer, || {
            fail(message([
                &"could not write replacement commit for: '" as _,
                &old_ref as _,
                &"'" as _,
            ]))
        })?;
        if commit_oid == new_oid {
            let hex = commit_oid.to_string();
            if gentle {
                self.odb.notices().warning(message([
                    &"graft for '" as _,
                    &hex as _,
                    &"' unnecessary" as _,
                ]));
                return Ok(());
            }
            return Err(fail(message([
                &"new commit is the same as the old one: '" as _,
                &hex as _,
                &"'" as _,
            ])));
        }
        self.replace_object_oid(old_ref, &commit_oid, b"replacement", &new_oid, force)
    }

    fn peel_commit(&self, oid: &Oid) -> Result<Option<(Oid, Vec<u8>)>> {
        let peeled = match self.odb.peel_tags(oid) {
            Ok(peeled) => peeled,
            Err(ReadError::Failed(error)) => return Err(error),
            Err(ReadError::Corrupt(_)) => return Ok(None),
        };
        let Some((target, object)) = peeled else {
            return Ok(None);
        };
        if object.kind != ObjectKind::Commit {
            let hex = oid.to_string();
            self.odb.notices().error(message([
                &"object " as _,
                &hex as _,
                &" is a " as _,
                &object.kind.name() as _,
                &", not a commit" as _,
            ]));
            return Ok(None);
        }
        match self.odb.commit(&target) {
            Ok(Some(_)) => {}
            Ok(None) => return Ok(None),
            Err(ReadError::Failed(error)) => return Err(error),
            Err(ReadError::Corrupt(_)) => return Ok(None),
        }
        Ok(Some((target, object.data)))
    }

    fn replace_parents(&self, buffer: &mut Vec<u8>, parents: &[&[u8]]) -> Result<()> {
        let hexsz = self.repository.format.hash.hex_len();
        let parent_start = hexsz + 6;
        if buffer.len() < parent_start {
            return Err(fail(b"bogus commit object".to_vec()));
        }
        let mut parent_end = parent_start;
        while buffer.get(parent_end..).is_some_and(|rest| rest.starts_with(b"parent "))
            && parent_end + hexsz + 8 <= buffer.len()
        {
            parent_end += hexsz + 8;
        }
        let mut new_parents = Vec::new();
        for name in parents {
            let Some(oid) = self.resolve(name)? else {
                return Err(fail(message([&"not a valid object name: '" as _, name as _, &"'" as _])));
            };
            let Some((commit_oid, _)) = self.peel_commit(&oid)? else {
                return Err(fail(message([&"could not parse " as _, name as _, &" as a commit" as _])));
            };
            new_parents.extend_from_slice(b"parent ");
            new_parents.extend_from_slice(commit_oid.to_string().as_bytes());
            new_parents.push(b'\n');
        }
        let mut replaced = Vec::with_capacity(buffer.len() + new_parents.len());
        replaced.extend_from_slice(&buffer[..parent_start]);
        replaced.extend_from_slice(&new_parents);
        replaced.extend_from_slice(&buffer[parent_end..]);
        *buffer = replaced;
        Ok(())
    }
}

fn crlf_lines(data: &[u8]) -> Vec<&[u8]> {
    let mut lines = Vec::new();
    let mut start = 0usize;
    while start < data.len() {
        match data[start..].iter().position(|&byte| byte == b'\n') {
            Some(offset) => {
                let newline = start + offset;
                let mut end = newline;
                if end > start && data[end - 1] == b'\r' {
                    end -= 1;
                }
                lines.push(&data[start..end]);
                start = newline + 1;
            }
            None => {
                lines.push(&data[start..]);
                start = data.len();
            }
        }
    }
    lines
}

fn split_blanks(line: &[u8]) -> Vec<&[u8]> {
    let mut words = Vec::new();
    let mut at = 0usize;
    loop {
        while at < line.len() && number::is_blank(line[at]) {
            at += 1;
        }
        if at >= line.len() {
            break;
        }
        let start = at;
        while at < line.len() && !number::is_blank(line[at]) {
            at += 1;
        }
        words.push(&line[start..at]);
    }
    words
}
