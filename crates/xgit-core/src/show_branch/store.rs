use std::collections::HashMap;

use crate::commit_object::Headers;
use crate::object::ObjectKind;
use crate::odb::{Odb, ReadError};
use crate::oid::Oid;
use crate::{Error, Result};

pub(super) struct CommitData {
    pub parents: Vec<Oid>,
    pub date: i64,
    pub message: Vec<u8>,
}

pub(super) struct Store<'a> {
    odb: &'a Odb,
    commits: HashMap<Oid, Option<CommitData>>,
}

impl<'a> Store<'a> {
    pub fn new(odb: &'a Odb) -> Self {
        Self { odb, commits: HashMap::new() }
    }

    pub fn ensure(&mut self, oid: &Oid) -> Result<bool> {
        if !self.commits.contains_key(oid) {
            let data = self.read(oid)?;
            self.commits.insert(*oid, data);
        }
        Ok(self.commits.get(oid).is_some_and(Option::is_some))
    }

    fn read(&self, oid: &Oid) -> Result<Option<CommitData>> {
        let object = match self.odb.read(oid) {
            Ok(Some(object)) => object,
            Ok(None) => return Ok(None),
            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => return Err(error),
        };
        if object.kind != ObjectKind::Commit {
            return Ok(None);
        }
        let headers = match Headers::parse(oid, &object.data) {
            Ok(headers) => headers,
            Err(Error::Fatal(text)) => {
                self.odb.notices().error(text);
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        Ok(Some(CommitData {
            parents: headers.parents,
            date: headers.date,
            message: commit_message(&object.data),
        }))
    }

    pub fn date(&self, oid: &Oid) -> i64 {
        self.commits
            .get(oid)
            .and_then(|entry| entry.as_ref())
            .map_or(0, |commit| commit.date)
    }

    pub fn parents(&self, oid: &Oid) -> &[Oid] {
        self.commits
            .get(oid)
            .and_then(|entry| entry.as_ref())
            .map_or(&[], |commit| &commit.parents)
    }

    pub fn message(&self, oid: &Oid) -> Option<&[u8]> {
        self.commits
            .get(oid)
            .and_then(|entry| entry.as_ref())
            .map(|commit| &commit.message[..])
    }

    pub fn parsed(&self, oid: &Oid) -> bool {
        self.commits.get(oid).is_some_and(Option::is_some)
    }
}

pub(super) fn get_one_line(bytes: &[u8]) -> usize {
    match bytes.iter().position(|&byte| byte == b'\n') {
        Some(at) => at + 1,
        None => bytes.len(),
    }
}

fn commit_message(data: &[u8]) -> Vec<u8> {
    let mut at = 0;
    while at < data.len() {
        let len = get_one_line(&data[at..]);
        at += len;
        if len == 1 {
            return data[at..].to_vec();
        }
    }
    Vec::new()
}
