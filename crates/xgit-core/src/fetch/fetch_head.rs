//! The `FETCH_HEAD` file: one line per ref a fetch looked at, appended only when the
//! update is not atomic until the whole transaction commits.
//!
//! Ported from upstream `builtin/fetch.c` (`open_fetch_head`, `append_fetch_head`,
//! `commit_fetch_head`, `close_fetch_head`, `truncate_fetch_head`).

use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::PathBuf;

use crate::error::errno_text;
use crate::oid::Oid;
use crate::remote::FetchHeadStatus;
use crate::repository::Repository;
use crate::{Error, Result};

pub struct FetchHead {
    file: Option<std::fs::File>,
    path: PathBuf,
    buffer: Vec<u8>,
    atomic: bool,
}

pub fn fetch_head_path(repository: &Repository) -> PathBuf {
    repository.git_dir.join("FETCH_HEAD")
}

pub fn truncate_fetch_head(repository: &Repository) -> Result<()> {
    let path = fetch_head_path(repository);
    let file = std::fs::File::create(&path)
        .map_err(|error| Error::failed(format!("cannot open '{}': {}", path.display(), errno_text(&error))))?;
    drop(file);
    Ok(())
}

impl FetchHead {
    pub fn open(repository: &Repository, write: bool, atomic: bool) -> Result<Self> {
        let path = fetch_head_path(repository);
        let file = if write {
            Some(
                OpenOptions::new()
                    .append(true)
                    .create(true)
                    .open(&path)
                    .map_err(|error| {
                        Error::failed(format!("cannot open '{}': {}", path.display(), errno_text(&error)))
                    })?,
            )
        } else {
            None
        };
        Ok(Self { file, path, buffer: Vec::new(), atomic })
    }

    pub fn is_open(&self) -> bool {
        self.file.is_some()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn append(
        &mut self,
        oid: &Oid,
        status: FetchHeadStatus,
        note: &[u8],
        url: &[u8],
        url_len: usize,
    ) {
        if self.file.is_none() {
            return;
        }
        let marker: &[u8] = match status {
            FetchHeadStatus::NotForMerge => b"not-for-merge",
            FetchHeadStatus::Merge => b"",
            FetchHeadStatus::Ignore => return,
        };
        let mut line = oid.to_string().into_bytes();
        line.push(b'\t');
        line.extend_from_slice(marker);
        line.push(b'\t');
        line.extend_from_slice(note);
        for &byte in &url[..url_len.min(url.len())] {
            if byte == b'\n' {
                line.extend_from_slice(b"\\n");
            } else {
                line.push(byte);
            }
        }
        line.push(b'\n');
        if self.atomic {
            self.buffer.extend_from_slice(&line);
        } else if let Some(file) = &mut self.file
            && let Err(error) = file.write_all(&line)
        {
            let _ = error;
        }
    }

    pub fn commit(&mut self) -> Result<()> {
        if let Some(file) = &mut self.file
            && self.atomic
            && !self.buffer.is_empty()
        {
            file.write_all(&self.buffer)
                .map_err(|error| Error::failed(format!("cannot write '{}': {}", self.path.display(), errno_text(&error))))?;
            self.buffer.clear();
        }
        Ok(())
    }

    pub fn close(&mut self) {
        self.file = None;
    }
}
