//! Converting between LF and CRLF.

use crate::config::Config;
use crate::error::message;
use crate::index::{Index, Stage, Storage};
use crate::object::ObjectKind;
use crate::odb::{Notices, Odb};
use crate::tree::Mode;
use crate::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Eol {
    Lf,
    Crlf,
}

/// What happens to the line endings of a path; the ending is the one its file gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Binary,
    Text(Eol),
    /// Only if the content looks like text.
    Auto(Eol),
}

/// `core.autocrlf`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AutoCrlf {
    False,
    True,
    Input,
}

/// `core.safecrlf`: what to do about line endings that a checkout would not bring back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SafeCrlf {
    False,
    Warn,
    True,
}

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    auto_crlf: AutoCrlf,
    /// `core.eol`.
    eol: Eol,
    safe_crlf: SafeCrlf,
}

impl Settings {
    pub fn from_config(config: &Config) -> Result<Self> {
        let is = |value: Option<&[u8]>, name: &str| value.is_some_and(|value| value.eq_ignore_ascii_case(name.as_bytes()));
        let auto_crlf = match config.get("core.autocrlf") {
            Some(entry) if is(entry.value.as_deref(), "input") => AutoCrlf::Input,
            Some(entry) if entry.flag()? => AutoCrlf::True,
            _ => AutoCrlf::False,
        };
        let safe_crlf = match config.get("core.safecrlf") {
            None => SafeCrlf::Warn,
            Some(entry) if is(entry.value.as_deref(), "warn") => SafeCrlf::Warn,
            Some(entry) if entry.flag()? => SafeCrlf::True,
            Some(_) => SafeCrlf::False,
        };
        let eol = config.get("core.eol").and_then(|entry| entry.value.as_deref());
        let eol = if is(eol, "crlf") { Eol::Crlf } else { Eol::Lf };
        Ok(Self { auto_crlf, eol, safe_crlf })
    }

    /// The ending of text whose attributes do not name one. Upstream `text_eol_is_crlf`.
    pub fn text_eol(&self) -> Eol {
        match self.auto_crlf {
            AutoCrlf::True => Eol::Crlf,
            AutoCrlf::Input => Eol::Lf,
            AutoCrlf::False => self.eol,
        }
    }

    /// For a path without attributes.
    pub fn default_action(&self) -> Action {
        match self.auto_crlf {
            AutoCrlf::False => Action::Binary,
            AutoCrlf::True => Action::Auto(Eol::Crlf),
            AutoCrlf::Input => Action::Auto(Eol::Lf),
        }
    }

    /// Upstream `crlf_to_git`.
    pub fn to_git(
        self,
        path: &[u8],
        mut data: Vec<u8>,
        action: Action,
        storage: Storage,
        staged: Option<Staged<'_>>,
        notices: &Notices,
    ) -> Result<Vec<u8>> {
        if action == Action::Binary || data.is_empty() {
            return Ok(data);
        }
        let old = Statistics::of(&data);
        let is_auto = matches!(action, Action::Auto(_));
        if is_auto && old.is_binary() {
            return Ok(data);
        }
        let keeps_crlf = is_auto && staged.map_or(Ok(false), |staged| staged.has_crlf(path))?;
        let converts = old.crlf > 0 && !keeps_crlf;
        if matches!(storage, Storage::Write | Storage::Temporary) && self.safe_crlf != SafeCrlf::False {
            let mut new = old;
            if converts {
                new.lone_lf += std::mem::take(&mut new.crlf);
            }
            if new.gets_crlf(action) {
                new.crlf += std::mem::take(&mut new.lone_lf);
            }
            self.check_round_trip(path, &old, &new, notices, storage == Storage::Write)?;
        }
        if converts {
            // A lone CR would have made the content binary, so guessed text loses every CR.
            let mut rest = data.as_slice();
            let mut kept = Vec::with_capacity(data.len());
            while let Some((&byte, tail)) = rest.split_first() {
                if byte != b'\r' || tail.first() != Some(&b'\n') {
                    kept.push(byte);
                }
                rest = tail;
            }
            data = kept;
        }
        Ok(data)
    }

    /// Upstream `check_global_conv_flags_eol`.
    fn check_round_trip(
        &self,
        path: &[u8],
        old: &Statistics,
        new: &Statistics,
        notices: &Notices,
        die: bool,
    ) -> Result<()> {
        let (from, to) = if old.crlf > 0 && new.crlf == 0 {
            ("CRLF", "LF")
        } else if old.lone_lf > 0 && new.lone_lf == 0 {
            ("LF", "CRLF")
        } else {
            return Ok(());
        };
        if die && self.safe_crlf == SafeCrlf::True {
            return Err(Error::Fatal(message([&format!("{from} would be replaced by {to} in ") as _, &path as _])));
        }
        notices.warning(message([
            &"in the working copy of '" as _,
            &path as _,
            &format!("', {from} will be replaced by {to} the next time Git touches it") as _,
        ]));
        Ok(())
    }
}

/// Upstream `crlf_to_worktree`.
pub fn to_worktree(data: Vec<u8>, action: Action) -> Vec<u8> {
    let statistics = Statistics::of(&data);
    if !statistics.gets_crlf(action) {
        return data;
    }
    let mut converted = Vec::with_capacity(data.len() + statistics.lone_lf);
    for (at, &byte) in data.iter().enumerate() {
        if byte == b'\n' && (at == 0 || data[at - 1] != b'\r') {
            converted.push(b'\r');
        }
        converted.push(byte);
    }
    converted
}

/// What the index holds before a file is added.
#[derive(Clone, Copy, Debug)]
pub struct Staged<'a> {
    pub index: &'a Index,
    pub odb: &'a Odb,
}

impl Staged<'_> {
    /// Whether the blob of `path` is text with at least one CRLF, which is when upstream leaves the
    /// line endings of a file with `text=auto` alone. In a conflict the blob is our side. `false` if
    /// the index has no such path, the path is not a file, or the blob is missing. Upstream
    /// `has_crlf_in_index`.
    pub fn has_crlf(&self, path: &[u8]) -> Result<bool> {
        let stages = self.index.stages(path)?;
        let entry = stages.iter().find(|entry| matches!(entry.stage, Stage::Merged | Stage::Ours));
        let Some(entry) = entry.filter(|entry| entry.mode != Mode::GITLINK) else { return Ok(false) };
        let Some(object) = self.odb.read(&entry.oid)? else { return Ok(false) };
        let statistics = Statistics::of(&object.data);
        Ok(object.kind == ObjectKind::Blob && statistics.crlf > 0 && !statistics.is_binary())
    }
}

/// Upstream `struct text_stat`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Statistics {
    nul: usize,
    lone_cr: usize,
    pub(crate) lone_lf: usize,
    pub(crate) crlf: usize,
    printable: usize,
    nonprintable: usize,
}

impl Statistics {
    /// Upstream `gather_stats`.
    pub(crate) fn of(data: &[u8]) -> Self {
        let mut statistics = Self::default();
        let mut rest = data;
        while let Some((&byte, tail)) = rest.split_first() {
            rest = tail;
            match byte {
                b'\r' => match tail.strip_prefix(b"\n") {
                    Some(tail) => {
                        statistics.crlf += 1;
                        rest = tail;
                    }
                    None => statistics.lone_cr += 1,
                },
                b'\n' => statistics.lone_lf += 1,
                0 => {
                    statistics.nul += 1;
                    statistics.nonprintable += 1;
                }
                0x08 | b'\t' | 0x0c | 0x1b => statistics.printable += 1,
                0x01..0x20 | 0x7f => statistics.nonprintable += 1,
                _ => statistics.printable += 1,
            }
        }
        // The end-of-file mark of DOS.
        if data.last() == Some(&0x1a) {
            statistics.nonprintable -= 1;
        }
        statistics
    }

    /// Upstream `convert_is_binary`.
    pub(crate) fn is_binary(&self) -> bool {
        self.lone_cr > 0 || self.nul > 0 || self.printable >> 7 < self.nonprintable
    }

    /// Whether a checkout turns LF into CRLF. Upstream `will_convert_lf_to_crlf`.
    fn gets_crlf(&self, action: Action) -> bool {
        match action {
            Action::Text(Eol::Crlf) => self.lone_lf > 0,
            Action::Auto(Eol::Crlf) => self.lone_lf > 0 && self.crlf == 0 && !self.is_binary(),
            Action::Binary | Action::Text(Eol::Lf) | Action::Auto(Eol::Lf) => false,
        }
    }
}
