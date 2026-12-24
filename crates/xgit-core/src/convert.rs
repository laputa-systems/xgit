//! Working-tree to object conversion for blobs: `.gitattributes`, EOL/CRLF normalization,
//! `ident`, `working-tree-encoding`, and clean/smudge filters including the long-running
//! filter process protocol. Ported from upstream Git `convert.c`, `sub-process.c`, and
//! `pkt-line.c`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read as _, Write as _};
use std::os::unix::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use crate::attributes::{Attributes, Value, Values};
use crate::config::Config;
use crate::environment::Environment;
use crate::error::message;
use crate::index::{Index, Stage};
use crate::object::{self, ObjectKind};
use crate::odb::Odb;
use crate::oid::{HashKind, Oid};
use crate::refs::Refs;
use crate::repository::Repository;
use crate::{Error, Result};

const LARGE_PACKET_DATA_MAX: usize = 65520 - 4;
const CAP_CLEAN: u32 = 1 << 0;
const CAP_SMUDGE: u32 = 1 << 1;
const CAP_DELAY: u32 = 1 << 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoCrlf {
    False,
    True,
    Input,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoreEol {
    Unset,
    Lf,
    Crlf,
    Native,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SafeCrlf {
    Off,
    Warn,
    Die,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeLevel {
    Warning,
    Error,
    Hint,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub level: NoticeLevel,
    pub text: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Converted {
    pub data: Vec<u8>,
    /// Diagnostics to print in order: `warning:`, `error:`, or `hint:` plus the payload.
    pub notices: Vec<Notice>,
    /// True when a process filter delayed the blob; `data` is then empty.
    pub delayed: bool,
}

/// Metadata passed to a smudge filter, matching upstream `checkout_metadata`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckoutMetadata {
    pub ref_name: Option<Vec<u8>>,
    pub treeish: Option<Oid>,
    pub blob: Option<Oid>,
}

/// Whether a smudge request may be delayed (`CE_CAN_DELAY` / `CE_RETRY`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DelayState {
    NoDelay,
    CanDelay,
    Retry,
}

/// The paths a process filter reported through `list_available_blobs`.
#[derive(Clone, Debug, Default)]
pub struct AvailableBlobs {
    pub ok: bool,
    pub paths: Vec<Vec<u8>>,
    pub notices: Vec<Notice>,
}

/// Settings and repository locations that select attributes and conversions.
pub struct Converter {
    auto_crlf: AutoCrlf,
    core_eol: CoreEol,
    safecrlf: SafeCrlf,
    attributes: Attributes,
    config: Config,
    environment: Environment,
    work_tree: Option<PathBuf>,
    hash: HashKind,
    check_roundtrip: Vec<u8>,
    index_state: Option<IndexState>,
    processes: RefCell<FilterProcesses>,
    pending: RefCell<Vec<Notice>>,
}

struct IndexState {
    index: Index,
    odb: Odb,
}

impl Converter {
    pub fn load(
        environment: &Environment,
        config: &Config,
        work_tree: Option<&Path>,
        git_dir: Option<&Path>,
    ) -> Result<Self> {
        let auto_crlf = match config.get("core.autocrlf") {
            None => AutoCrlf::False,
            Some(entry) => {
                if entry.value.as_deref().is_some_and(|value| value.eq_ignore_ascii_case(b"input")) {
                    AutoCrlf::Input
                } else if entry.flag()? {
                    AutoCrlf::True
                } else {
                    AutoCrlf::False
                }
            }
        };
        let core_eol = match config.get("core.eol").and_then(|entry| entry.value.as_deref()) {
            Some(value) if value.eq_ignore_ascii_case(b"lf") => CoreEol::Lf,
            Some(value) if value.eq_ignore_ascii_case(b"crlf") => CoreEol::Crlf,
            Some(value) if value.eq_ignore_ascii_case(b"native") => CoreEol::Native,
            _ => CoreEol::Unset,
        };
        let safecrlf = match config.get("core.safecrlf") {
            None => SafeCrlf::Warn,
            Some(entry) => {
                if entry.value.as_deref().is_some_and(|value| value.eq_ignore_ascii_case(b"warn")) {
                    SafeCrlf::Warn
                } else if entry.flag()? {
                    SafeCrlf::Die
                } else {
                    SafeCrlf::Off
                }
            }
        };
        let check_roundtrip = match config.get("core.checkroundtripencoding") {
            Some(entry) => entry.string()?.to_vec(),
            None => b"SHIFT-JIS".to_vec(),
        };
        Ok(Self {
            auto_crlf,
            core_eol,
            safecrlf,
            attributes: Attributes::load(environment, config, work_tree, git_dir)?,
            config: config.clone(),
            environment: environment.clone(),
            work_tree: work_tree.map(Path::to_owned),
            hash: HashKind::Sha1,
            check_roundtrip,
            index_state: None,
            processes: RefCell::new(FilterProcesses::default()),
            pending: RefCell::new(Vec::new()),
        })
    }

    /// The hash algorithm needed to expand `ident` in the to-worktree direction.
    pub fn with_hash(mut self, hash: HashKind) -> Self {
        self.hash = hash;
        self
    }

    /// Supplies the index and object database that `text=auto` consults through
    /// `has_crlf_in_index` (upstream `read_blob_data_from_index`).
    pub fn with_index(mut self, repository: &Repository, directory: &Path) -> Result<Self> {
        let refs = Refs::open(repository)?;
        let odb = Odb::open(repository, &self.environment, directory, &refs)?;
        let index_path = Index::path(repository, &self.environment, directory);
        let index = Index::read(&index_path, repository.format.hash, refs.notices())?;
        self.index_state = Some(IndexState { index, odb });
        Ok(self)
    }

    /// Diagnostics produced before a fatal error in the last conversion call.
    pub fn take_pending_notices(&self) -> Vec<Notice> {
        std::mem::take(&mut *self.pending.borrow_mut())
    }

    fn finish(&self, notices: Vec<Notice>, result: Result<Vec<u8>>, delayed: bool) -> Result<Converted> {
        match result {
            Ok(data) => Ok(Converted { data, notices, delayed }),
            Err(error) => {
                self.pending.borrow_mut().extend(notices);
                Err(error)
            }
        }
    }

    pub fn convert_to_git(
        &self,
        path: &[u8],
        data: &[u8],
        write_object: bool,
    ) -> Result<Converted> {
        let mut notices = Vec::new();
        let result = self.convert_to_git_inner(path, data, write_object, &mut notices);
        self.finish(notices, result, false)
    }

    fn convert_to_git_inner(
        &self,
        path: &[u8],
        data: &[u8],
        write_object: bool,
        notices: &mut Vec<Notice>,
    ) -> Result<Vec<u8>> {
        let (values, warnings) = self.attributes.get_with_warnings(path);
        for text in warnings {
            notices.push(Notice { level: NoticeLevel::Warning, text });
        }
        let attrs = self.resolve_attrs(&values)?;
        let mut data = data.to_vec();

        if let Some(driver) = &attrs.driver {
            let request = FilterInput {
                direction: FilterDirection::Clean,
                path,
                data: &data,
                meta: None,
                delay: DelayState::NoDelay,
            };
            let outcome = self.run_filter(driver, &request, notices)?;
            match outcome {
                FilterOutcome::Filtered(out) => data = out,
                FilterOutcome::NotApplied => {
                    if driver.required {
                        return Err(Error::Fatal(message([
                            &path as _,
                            &": clean filter '" as _,
                            &&driver.name[..] as _,
                            &"' failed" as _,
                        ])));
                    }
                }
                FilterOutcome::Delayed => {}
            }
        }

        if let Some(encoding) = &attrs.encoding
            && let Some(out) = encode_to_git(
                path,
                &data,
                encoding,
                write_object,
                &self.check_roundtrip,
                notices,
            )?
        {
            data = out;
        }

        let safecrlf = if write_object { self.safecrlf } else { SafeCrlf::Off };
        let index_crlf = self.has_crlf_in_index(path);
        data = crlf_to_git(
            path,
            &data,
            attrs.action,
            safecrlf,
            self.text_eol_is_crlf(),
            index_crlf,
            notices,
        )?;
        if attrs.ident {
            data = ident_to_git(&data);
        }
        Ok(data)
    }

    pub fn convert_to_worktree(
        &self,
        path: &[u8],
        data: &[u8],
        meta: Option<&CheckoutMetadata>,
    ) -> Result<Converted> {
        self.convert_to_worktree_delayed(path, data, meta, DelayState::NoDelay)
    }

    pub fn convert_to_worktree_delayed(
        &self,
        path: &[u8],
        data: &[u8],
        meta: Option<&CheckoutMetadata>,
        delay: DelayState,
    ) -> Result<Converted> {
        let mut notices = Vec::new();
        let result = self.convert_to_worktree_inner(path, data, meta, delay, &mut notices);
        match result {
            Ok((data, delayed)) => Ok(Converted { data, notices, delayed }),
            Err(error) => {
                self.pending.borrow_mut().extend(notices);
                Err(error)
            }
        }
    }

    fn convert_to_worktree_inner(
        &self,
        path: &[u8],
        data: &[u8],
        meta: Option<&CheckoutMetadata>,
        delay: DelayState,
        notices: &mut Vec<Notice>,
    ) -> Result<(Vec<u8>, bool)> {
        let (values, warnings) = self.attributes.get_with_warnings(path);
        for text in warnings {
            notices.push(Notice { level: NoticeLevel::Warning, text });
        }
        let attrs = self.resolve_attrs(&values)?;
        let mut data = data.to_vec();

        if attrs.ident {
            let hash = meta
                .and_then(|meta| meta.blob.or(meta.treeish))
                .map_or(self.hash, |oid| oid.kind());
            if let Some(expanded) = ident_to_worktree(&data, hash)? {
                data = expanded;
            }
        }
        data = crlf_to_worktree(&data, attrs.action, self.text_eol_is_crlf());
        if let Some(encoding) = &attrs.encoding
            && let Some(out) = encode_to_worktree(path, &data, encoding, notices)
        {
            data = out;
        }

        if let Some(driver) = &attrs.driver {
            let request = FilterInput {
                direction: FilterDirection::Smudge,
                path,
                data: &data,
                meta,
                delay,
            };
            let outcome = self.run_filter(driver, &request, notices)?;
            match outcome {
                FilterOutcome::Filtered(out) => data = out,
                FilterOutcome::Delayed => return Ok((Vec::new(), true)),
                FilterOutcome::NotApplied => {
                    if driver.required {
                        return Err(Error::Fatal(message([
                            &path as _,
                            &": smudge filter " as _,
                            &&driver.name[..] as _,
                            &" failed" as _,
                        ])));
                    }
                }
            }
        }
        Ok((data, false))
    }

    /// Ask a running process filter which delayed blobs are ready (`list_available_blobs`).
    pub fn list_available_blobs(&self, command: &[u8]) -> AvailableBlobs {
        let mut notices = Vec::new();
        let processes = &mut *self.processes.borrow_mut();
        let Some(process) = processes.running.get_mut(command) else {
            notices.push(Notice {
                level: NoticeLevel::Error,
                text: message([
                    &"external filter '" as _,
                    &command as _,
                    &"' is not available anymore although not all paths have been filtered" as _,
                ]),
            });
            return AvailableBlobs { ok: false, paths: Vec::new(), notices };
        };
        let mut stop = false;
        let mut paths = Vec::new();
        let ok = match process.query_available() {
            QueryOutcome::Success(available) => {
                paths = available;
                true
            }
            QueryOutcome::Status(status) => {
                if status == b"error" {
                    false
                } else {
                    notices.push(external_filter_failed(command));
                    stop = true;
                    false
                }
            }
            QueryOutcome::Broken => {
                notices.push(external_filter_failed(command));
                stop = true;
                false
            }
        };
        if stop
            && let Some(process) = processes.running.remove(command)
        {
            process.stop();
        }
        AvailableBlobs { ok, paths, notices }
    }

    pub fn encoding_label(&self, path: &[u8]) -> Result<Option<Vec<u8>>> {
        let values = self.attributes.get(path);
        encoding_attr(values.get(b"working-tree-encoding".as_slice()))
    }

    fn text_eol_is_crlf(&self) -> bool {
        match self.auto_crlf {
            AutoCrlf::True => return true,
            AutoCrlf::Input => return false,
            AutoCrlf::False => {}
        }
        match self.core_eol {
            CoreEol::Crlf => true,
            CoreEol::Unset => cfg!(windows),
            CoreEol::Lf | CoreEol::Native => false,
        }
    }

    fn has_crlf_in_index(&self, path: &[u8]) -> bool {
        let Some(state) = &self.index_state else { return false };
        let Ok(Some(entry)) = state.index.find(path, Stage::Merged) else { return false };
        let Ok(Some(object)) = state.odb.read(&entry.oid) else { return false };
        if object.kind != ObjectKind::Blob || !object.data.contains(&b'\r') {
            return false;
        }
        let stats = gather_stats(&object.data);
        !convert_is_binary(&stats) && stats.crlf > 0
    }

    fn conversion_action(&self, values: &Values) -> CrlfAction {
        let text = crlf_attr(values.get(b"text".as_slice()));
        let mut action = text;
        if action == CrlfAction::Undefined {
            action = crlf_attr(values.get(b"crlf".as_slice()));
        }
        let eol = eol_attr(values.get(b"eol".as_slice()));
        if action != CrlfAction::Binary {
            match (action, eol) {
                (CrlfAction::Auto, EolValue::Lf) => action = CrlfAction::AutoInput,
                (CrlfAction::Auto, EolValue::Crlf) => action = CrlfAction::AutoCrlf,
                (_, EolValue::Lf) => action = CrlfAction::TextInput,
                (_, EolValue::Crlf) => action = CrlfAction::TextCrlf,
                _ => {}
            }
        }
        if action == CrlfAction::Text {
            action = if self.text_eol_is_crlf() {
                CrlfAction::TextCrlf
            } else {
                CrlfAction::TextInput
            };
        }
        if action == CrlfAction::Undefined {
            action = match self.auto_crlf {
                AutoCrlf::False => CrlfAction::Binary,
                AutoCrlf::True => CrlfAction::AutoCrlf,
                AutoCrlf::Input => CrlfAction::AutoInput,
            };
        }
        action
    }

    fn resolve_attrs(&self, values: &Values) -> Result<ConvAttrs> {
        let action = self.conversion_action(values);
        let ident = matches!(values.get(b"ident".as_slice()), Some(Value::True));
        let driver = match values.get(b"filter".as_slice()) {
            Some(Value::Value(name)) => self.filter_driver(name)?,
            _ => None,
        };
        let encoding = encoding_attr(values.get(b"working-tree-encoding".as_slice()))?;
        Ok(ConvAttrs { action, ident, driver, encoding })
    }

    fn filter_driver(&self, name: &[u8]) -> Result<Option<FilterDriver>> {
        let mut prefix = b"filter.".to_vec();
        prefix.extend_from_slice(name);
        prefix.push(b'.');
        let mut driver: Option<FilterDriver> = None;
        for entry in self.config.entries() {
            let Some(variable) = entry.key.strip_prefix(prefix.as_slice()) else { continue };
            if !matches!(variable, b"clean" | b"smudge" | b"process" | b"required") {
                continue;
            }
            let driver = driver.get_or_insert_with(|| FilterDriver {
                name: name.to_vec(),
                clean: None,
                smudge: None,
                process: None,
                required: false,
            });
            match variable {
                b"clean" => driver.clean = Some(entry.string()?.to_vec()),
                b"smudge" => driver.smudge = Some(entry.string()?.to_vec()),
                b"process" => driver.process = Some(entry.string()?.to_vec()),
                _ => driver.required = entry.flag()?,
            }
        }
        Ok(driver)
    }

    fn run_filter(
        &self,
        driver: &FilterDriver,
        request: &FilterInput<'_>,
        notices: &mut Vec<Notice>,
    ) -> Result<FilterOutcome> {
        let process = driver.process.as_deref();
        let single = match (request.direction, process) {
            (FilterDirection::Clean, None) => driver.clean.as_deref(),
            (FilterDirection::Smudge, None) => driver.smudge.as_deref(),
            _ => None,
        };
        if let Some(command) = single
            && !command.is_empty()
        {
            return self.apply_single_filter(command, request.path, request.data, notices);
        }
        if let Some(command) = process
            && !command.is_empty()
        {
            return self.apply_process_filter(command, request, notices);
        }
        Ok(FilterOutcome::NotApplied)
    }

    fn apply_single_filter(
        &self,
        command: &[u8],
        path: &[u8],
        data: &[u8],
        notices: &mut Vec<Notice>,
    ) -> Result<FilterOutcome> {
        let expanded = expand_filter_command(command, path);
        let mut process = self.command(OsStr::new("/bin/sh"));
        process
            .arg("-c")
            .arg(OsString::from_vec(expanded))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = match process.spawn() {
            Ok(child) => child,
            Err(_) => {
                notices.push(Notice {
                    level: NoticeLevel::Error,
                    text: message([
                        &"cannot fork to run external filter '" as _,
                        &command as _,
                        &"'" as _,
                    ]),
                });
                return Ok(FilterOutcome::NotApplied);
            }
        };
        let Some(mut stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(FilterOutcome::NotApplied);
        };
        let Some(mut stdout) = child.stdout.take() else {
            drop(stdin);
            let _ = child.kill();
            let _ = child.wait();
            return Ok(FilterOutcome::NotApplied);
        };
        let (output, io_failure) = std::thread::scope(|scope| {
            let writer = scope.spawn(move || -> io::Result<()> {
                let mut offset = 0usize;
                while offset < data.len() {
                    match stdin.write(&data[offset..]) {
                        Ok(0) => {
                            return Err(io::Error::new(
                                io::ErrorKind::WriteZero,
                                "failed to write filter input",
                            ));
                        }
                        Ok(written) => offset += written,
                        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => return Ok(()),
                        Err(error) => return Err(error),
                    }
                }
                Ok(())
            });
            let mut output = Vec::new();
            let read_error = stdout.read_to_end(&mut output);
            let write_error = match writer.join() {
                Ok(result) => result,
                Err(_) => Err(io::Error::other("filter writer thread failed")),
            };
            let failure = match (read_error, write_error) {
                (Err(error), _) => Some(("read", error)),
                (Ok(_), Err(error)) => Some(("write", error)),
                (Ok(_), Ok(())) => None,
            };
            (output, failure)
        });
        let status = child.wait();
        let mut failed = false;
        if let Some((direction, _error)) = io_failure {
            let text = if direction == "read" {
                message([
                    &"read from external filter '" as _,
                    &command as _,
                    &"' failed" as _,
                ])
            } else {
                message([
                    &"cannot feed the input to external filter '" as _,
                    &command as _,
                    &"'" as _,
                ])
            };
            notices.push(Notice { level: NoticeLevel::Error, text });
            failed = true;
        }
        match status {
            Ok(exit) if exit.success() => {}
            Ok(exit) => {
                let code = exit.code().unwrap_or(-1);
                notices.push(Notice {
                    level: NoticeLevel::Error,
                    text: message([
                        &"external filter '" as _,
                        &command as _,
                        &format!("' failed {code}") as _,
                    ]),
                });
                failed = true;
            }
            Err(_) => {
                notices.push(external_filter_failed(command));
                failed = true;
            }
        }
        if failed {
            Ok(FilterOutcome::NotApplied)
        } else {
            Ok(FilterOutcome::Filtered(output))
        }
    }

    fn apply_process_filter(
        &self,
        command: &[u8],
        request: &FilterInput<'_>,
        notices: &mut Vec<Notice>,
    ) -> Result<FilterOutcome> {
        let wanted = match request.direction {
            FilterDirection::Clean => CAP_CLEAN,
            FilterDirection::Smudge => CAP_SMUDGE,
        };
        let mut processes = self.processes.borrow_mut();
        if !processes.running.contains_key(command) {
            match self.start_process(command, notices)? {
                Some(process) => {
                    processes.running.insert(command.to_vec(), process);
                }
                None => return Ok(FilterOutcome::NotApplied),
            }
        }
        let Some(process) = processes.running.get_mut(command) else {
            return Ok(FilterOutcome::NotApplied);
        };
        if process.caps & wanted == 0 {
            return Ok(FilterOutcome::NotApplied);
        }
        let can_delay = request.direction == FilterDirection::Smudge
            && request.delay == DelayState::CanDelay
            && process.caps & CAP_DELAY != 0;
        let outcome = process.request(
            request.direction.command(),
            request.path,
            request.data,
            request.meta,
            can_delay,
        );
        let mut stop = false;
        let result = match outcome {
            Ok(RequestOutcome::Success(output)) => FilterOutcome::Filtered(output),
            Ok(RequestOutcome::Delayed) => FilterOutcome::Delayed,
            Ok(RequestOutcome::Status(status)) => {
                if status == b"error" {
                    FilterOutcome::NotApplied
                } else if status == b"abort" {
                    process.caps &= !wanted;
                    FilterOutcome::NotApplied
                } else {
                    notices.push(external_filter_failed(command));
                    stop = true;
                    FilterOutcome::NotApplied
                }
            }
            Ok(RequestOutcome::PathTooLong) => {
                notices.push(Notice {
                    level: NoticeLevel::Error,
                    text: b"path name too long for external filter".to_vec(),
                });
                notices.push(external_filter_failed(command));
                stop = true;
                FilterOutcome::NotApplied
            }
            Err(_) => {
                notices.push(external_filter_failed(command));
                stop = true;
                FilterOutcome::NotApplied
            }
        };
        if stop
            && let Some(process) = processes.running.remove(command)
        {
            process.stop();
        }
        Ok(result)
    }

    fn start_process(&self, command: &[u8], notices: &mut Vec<Notice>) -> Result<Option<RunningFilter>> {
        let mut child = match self.spawn_process(command) {
            Ok(child) => child,
            Err(_) => {
                notices.push(Notice {
                    level: NoticeLevel::Error,
                    text: message([
                        &"cannot fork to run subprocess '" as _,
                        &command as _,
                        &"'" as _,
                    ]),
                });
                return Ok(None);
            }
        };
        let Some(stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        };
        let Some(stdout) = child.stdout.take() else {
            drop(stdin);
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        };
        let mut process = RunningFilter {
            child,
            stdin: Some(stdin),
            stdout: Some(stdout),
            caps: 0,
        };
        match process.handshake(command, notices) {
            Ok(caps) => {
                process.caps = caps;
                Ok(Some(process))
            }
            Err(HandshakeFailure::Fatal(message)) => {
                process.stop();
                Err(Error::Fatal(message))
            }
            Err(HandshakeFailure::Notice) => {
                process.stop();
                notices.push(Notice {
                    level: NoticeLevel::Error,
                    text: message([
                        &"initialization for subprocess '" as _,
                        &command as _,
                        &"' failed" as _,
                    ]),
                });
                Ok(None)
            }
        }
    }

    fn spawn_process(&self, command: &[u8]) -> io::Result<Child> {
        let mut process = self.command(OsStr::new("/bin/sh"));
        process
            .arg("-c")
            .arg(OsString::from_vec(command.to_vec()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        process.spawn()
    }

    fn command(&self, program: &OsStr) -> Command {
        let mut command = self.environment.command(program);
        if let Some(work_tree) = &self.work_tree {
            command.current_dir(work_tree);
        }
        command
    }
}

fn external_filter_failed(command: &[u8]) -> Notice {
    Notice {
        level: NoticeLevel::Error,
        text: message([&"external filter '" as _, &command as _, &"' failed" as _]),
    }
}

struct ConvAttrs {
    action: CrlfAction,
    ident: bool,
    driver: Option<FilterDriver>,
    encoding: Option<Vec<u8>>,
}

struct FilterInput<'a> {
    direction: FilterDirection,
    path: &'a [u8],
    data: &'a [u8],
    meta: Option<&'a CheckoutMetadata>,
    delay: DelayState,
}

struct FilterDriver {
    name: Vec<u8>,
    clean: Option<Vec<u8>>,
    smudge: Option<Vec<u8>>,
    process: Option<Vec<u8>>,
    required: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FilterDirection {
    Clean,
    Smudge,
}

impl FilterDirection {
    fn command(self) -> &'static [u8] {
        match self {
            Self::Clean => b"clean",
            Self::Smudge => b"smudge",
        }
    }
}

enum FilterOutcome {
    NotApplied,
    Filtered(Vec<u8>),
    Delayed,
}

#[derive(Default)]
struct FilterProcesses {
    running: HashMap<Vec<u8>, RunningFilter>,
}

impl Drop for FilterProcesses {
    fn drop(&mut self) {
        for (_, mut process) in self.running.drain() {
            drop(process.stdin.take());
            drop(process.stdout.take());
            let _ = process.child.wait();
        }
    }
}

struct RunningFilter {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    caps: u32,
}

enum HandshakeFailure {
    Notice,
    Fatal(Vec<u8>),
}

enum Packet {
    Data(Vec<u8>),
    Flush,
    Eof,
}

enum RequestOutcome {
    Success(Vec<u8>),
    Delayed,
    Status(Vec<u8>),
    PathTooLong,
}

enum QueryOutcome {
    Success(Vec<Vec<u8>>),
    Status(Vec<u8>),
    Broken,
}

impl RunningFilter {
    fn stop(mut self) {
        drop(self.stdin.take());
        drop(self.stdout.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn write_packet(&mut self, payload: &[u8]) -> io::Result<()> {
        if payload.len() > LARGE_PACKET_DATA_MAX {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "packet too large"));
        }
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| io::Error::other("filter input closed"))?;
        let total = payload.len() + 4;
        let header = format!("{total:04x}");
        stdin.write_all(header.as_bytes())?;
        stdin.write_all(payload)?;
        Ok(())
    }

    fn write_line(&mut self, line: &[u8]) -> io::Result<()> {
        self.write_packet(line)
    }

    fn write_key(&mut self, key: &[u8], value: &[u8]) -> io::Result<()> {
        let mut line = Vec::with_capacity(key.len() + value.len() + 2);
        line.extend_from_slice(key);
        line.push(b'=');
        line.extend_from_slice(value);
        line.push(b'\n');
        self.write_line(&line)
    }

    fn write_flush(&mut self) -> io::Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| io::Error::other("filter input closed"))?;
        stdin.write_all(b"0000")?;
        stdin.flush()
    }

    fn read_packet(&mut self) -> io::Result<Packet> {
        let stdout = self
            .stdout
            .as_mut()
            .ok_or_else(|| io::Error::other("filter output closed"))?;
        read_packet(stdout)
    }

    fn handshake(&mut self, command: &[u8], notices: &mut Vec<Notice>) -> std::result::Result<u32, HandshakeFailure> {
        let notice = |notices: &mut Vec<Notice>, text: Vec<u8>| {
            notices.push(Notice { level: NoticeLevel::Error, text });
            HandshakeFailure::Notice
        };
        if self.write_line(b"git-filter-client\n").is_err() {
            return Err(notice(notices, b"Could not write client identification".to_vec()));
        }
        if self.write_line(b"version=2\n").is_err() {
            return Err(notice(notices, b"Could not write requested version".to_vec()));
        }
        if self.write_flush().is_err() {
            return Err(notice(notices, b"Could not write flush packet".to_vec()));
        }
        let greeting = match self.read_packet() {
            Ok(Packet::Data(payload)) => strip_newline(&payload).to_vec(),
            Ok(Packet::Flush) => {
                return Err(notice(
                    notices,
                    b"Unexpected line '<flush packet>', expected git-filter-server".to_vec(),
                ));
            }
            Ok(Packet::Eof) | Err(_) => {
                return Err(notice(
                    notices,
                    message([
                        &"could not read greeting from subprocess '" as _,
                        &command as _,
                        &"'" as _,
                    ]),
                ));
            }
        };
        if greeting != b"git-filter-server" {
            let shown = String::from_utf8_lossy(&greeting);
            return Err(notice(
                notices,
                format!("Unexpected line '{shown}', expected git-filter-server").into_bytes(),
            ));
        }
        let version_line = match self.read_packet() {
            Ok(Packet::Data(payload)) => strip_newline(&payload).to_vec(),
            Ok(Packet::Flush) => {
                return Err(notice(
                    notices,
                    b"Unexpected line '<flush packet>', expected version".to_vec(),
                ));
            }
            Ok(Packet::Eof) | Err(_) => {
                return Err(notice(
                    notices,
                    message([
                        &"could not read version from subprocess '" as _,
                        &command as _,
                        &"'" as _,
                    ]),
                ));
            }
        };
        let Some(version_text) = version_line.strip_prefix(b"version=") else {
            let shown = String::from_utf8_lossy(&version_line);
            return Err(notice(
                notices,
                format!("Unexpected line '{shown}', expected version").into_bytes(),
            ));
        };
        let Ok(version) = std::str::from_utf8(version_text).unwrap_or("").parse::<i32>() else {
            let shown = String::from_utf8_lossy(&version_line);
            return Err(notice(
                notices,
                format!("Unexpected line '{shown}', expected version").into_bytes(),
            ));
        };
        match self.read_packet() {
            Ok(Packet::Flush) => {}
            Ok(Packet::Data(payload)) => {
                let line = strip_newline(&payload);
                let shown = String::from_utf8_lossy(line);
                return Err(notice(
                    notices,
                    format!("Unexpected line '{shown}', expected flush").into_bytes(),
                ));
            }
            Ok(Packet::Eof) | Err(_) => {
                return Err(notice(
                    notices,
                    message([
                        &"could not read version flush from subprocess '" as _,
                        &command as _,
                        &"'" as _,
                    ]),
                ));
            }
        }
        if version != 2 {
            return Err(notice(
                notices,
                format!("Version {version} not supported").into_bytes(),
            ));
        }
        for capability in [b"clean".as_slice(), b"smudge".as_slice(), b"delay".as_slice()] {
            if self.write_key(b"capability", capability).is_err() {
                return Err(notice(notices, b"Could not write requested capability".to_vec()));
            }
        }
        if self.write_flush().is_err() {
            return Err(notice(notices, b"Could not write flush packet".to_vec()));
        }
        let mut caps = 0u32;
        loop {
            match self.read_packet() {
                Ok(Packet::Flush) => break,
                Ok(Packet::Data(payload)) => {
                    let line = strip_newline(&payload);
                    let Some(name) = line.strip_prefix(b"capability=") else { continue };
                    match name {
                        b"clean" => caps |= CAP_CLEAN,
                        b"smudge" => caps |= CAP_SMUDGE,
                        b"delay" => caps |= CAP_DELAY,
                        _ => {
                            let shown = String::from_utf8_lossy(name);
                            return Err(HandshakeFailure::Fatal(
                                format!(
                                    "subprocess '{}' requested unsupported capability '{}'",
                                    String::from_utf8_lossy(command),
                                    shown
                                )
                                .into_bytes(),
                            ));
                        }
                    }
                }
                Ok(Packet::Eof) | Err(_) => {
                    return Err(notice(
                        notices,
                        message([
                            &"could not read capabilities from subprocess '" as _,
                            &command as _,
                            &"'" as _,
                        ]),
                    ));
                }
            }
        }
        Ok(caps)
    }

    fn request(
        &mut self,
        command: &[u8],
        path: &[u8],
        data: &[u8],
        meta: Option<&CheckoutMetadata>,
        can_delay: bool,
    ) -> io::Result<RequestOutcome> {
        if path.len() + b"pathname=\n".len() > LARGE_PACKET_DATA_MAX {
            return Ok(RequestOutcome::PathTooLong);
        }
        self.write_key(b"command", command)?;
        self.write_key(b"pathname", path)?;
        if let Some(meta) = meta {
            if let Some(name) = &meta.ref_name {
                self.write_key(b"ref", name)?;
            }
            if let Some(oid) = &meta.treeish
                && !oid.is_null()
            {
                self.write_key(b"treeish", oid.to_string().as_bytes())?;
            }
            if let Some(oid) = &meta.blob
                && !oid.is_null()
            {
                self.write_key(b"blob", oid.to_string().as_bytes())?;
            }
        }
        if can_delay {
            self.write_key(b"can-delay", b"1")?;
        }
        self.write_flush()?;
        for chunk in data.chunks(LARGE_PACKET_DATA_MAX) {
            self.write_packet(chunk)?;
        }
        self.write_flush()?;
        let mut status = Vec::new();
        self.read_status(&mut status)?;
        if can_delay && status == b"delayed" {
            return Ok(RequestOutcome::Delayed);
        }
        if status != b"success" {
            return Ok(RequestOutcome::Status(status));
        }
        let output = self.read_packetized()?;
        self.read_status(&mut status)?;
        if status != b"success" {
            return Ok(RequestOutcome::Status(status));
        }
        Ok(RequestOutcome::Success(output))
    }

    fn read_status(&mut self, status: &mut Vec<u8>) -> io::Result<()> {
        loop {
            match self.read_packet()? {
                Packet::Data(payload) => {
                    let line = strip_newline(&payload);
                    if let Some(value) = line.strip_prefix(b"status=") {
                        status.clear();
                        status.extend_from_slice(value);
                    }
                }
                Packet::Flush => return Ok(()),
                Packet::Eof => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "unexpected EOF reading filter status",
                    ));
                }
            }
        }
    }

    fn read_packetized(&mut self) -> io::Result<Vec<u8>> {
        let mut output = Vec::new();
        loop {
            match self.read_packet()? {
                Packet::Data(payload) => output.extend_from_slice(&payload),
                Packet::Flush => return Ok(output),
                Packet::Eof => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "unexpected EOF reading filter output",
                    ));
                }
            }
        }
    }

    fn query_available(&mut self) -> QueryOutcome {
        if self.write_key(b"command", b"list_available_blobs").is_err()
            || self.write_flush().is_err()
        {
            return QueryOutcome::Broken;
        }
        let mut paths = Vec::new();
        loop {
            match self.read_packet() {
                Ok(Packet::Data(payload)) => {
                    let line = strip_newline(&payload);
                    if let Some(path) = line.strip_prefix(b"pathname=") {
                        paths.push(path.to_vec());
                    }
                }
                Ok(Packet::Flush) => break,
                Ok(Packet::Eof) | Err(_) => return QueryOutcome::Broken,
            }
        }
        let mut status = Vec::new();
        if self.read_status(&mut status).is_err() {
            return QueryOutcome::Broken;
        }
        if status == b"success" {
            QueryOutcome::Success(paths)
        } else {
            QueryOutcome::Status(status)
        }
    }
}

fn read_packet(stdout: &mut ChildStdout) -> io::Result<Packet> {
    let mut header = [0u8; 4];
    let mut offset = 0usize;
    while offset < 4 {
        match stdout.read(&mut header[offset..]) {
            Ok(0) => {
                if offset == 0 {
                    return Ok(Packet::Eof);
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF reading pkt-line header",
                ));
            }
            Ok(read) => offset += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    let text = std::str::from_utf8(&header)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad pkt-line header"))?;
    let total = usize::from_str_radix(text, 16)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad pkt-line header"))?;
    if total == 0 {
        return Ok(Packet::Flush);
    }
    if !(4..=65520).contains(&total) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad pkt-line length"));
    }
    let mut payload = vec![0u8; total - 4];
    let mut filled = 0usize;
    while filled < payload.len() {
        match stdout.read(&mut payload[filled..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF reading pkt-line payload",
                ));
            }
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(Packet::Data(payload))
}

fn strip_newline(payload: &[u8]) -> &[u8] {
    payload.strip_suffix(b"\n").unwrap_or(payload)
}

fn expand_filter_command(command: &[u8], path: &[u8]) -> Vec<u8> {
    let mut output = Vec::new();
    let mut at = 0usize;
    while at < command.len() {
        let Some(offset) = command[at..].iter().position(|&byte| byte == b'%') else {
            output.extend_from_slice(&command[at..]);
            break;
        };
        output.extend_from_slice(&command[at..at + offset]);
        at += offset + 1;
        if at < command.len() && command[at] == b'%' {
            output.push(b'%');
            at += 1;
        } else if at < command.len() && command[at] == b'f' {
            crate::quote::shell(path, &mut output);
            at += 1;
        } else {
            output.push(b'%');
        }
    }
    output
}

fn crlf_attr(value: Option<&Value>) -> CrlfAction {
    match value {
        Some(Value::True) => CrlfAction::Text,
        Some(Value::False) => CrlfAction::Binary,
        Some(Value::Value(value)) if value == b"input" => CrlfAction::TextInput,
        Some(Value::Value(value)) if value == b"auto" => CrlfAction::Auto,
        _ => CrlfAction::Undefined,
    }
}

fn eol_attr(value: Option<&Value>) -> EolValue {
    match value {
        Some(Value::Value(value)) if value == b"lf" => EolValue::Lf,
        Some(Value::Value(value)) if value == b"crlf" => EolValue::Crlf,
        _ => EolValue::Unset,
    }
}

fn encoding_attr(value: Option<&Value>) -> Result<Option<Vec<u8>>> {
    match value {
        None | Some(Value::Unset) => Ok(None),
        Some(Value::True | Value::False) => {
            Err(Error::fatal("true/false are no valid working-tree-encodings"))
        }
        Some(Value::Value(value)) if value.is_empty() => Ok(None),
        Some(Value::Value(value)) if same_encoding(value, b"UTF-8") => Ok(None),
        Some(Value::Value(value)) => Ok(Some(value.clone())),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CrlfAction {
    Binary,
    Text,
    TextInput,
    TextCrlf,
    Auto,
    AutoInput,
    AutoCrlf,
    Undefined,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EolValue {
    Unset,
    Lf,
    Crlf,
}

#[derive(Clone, Copy, Default)]
struct TextStats {
    nul: u64,
    lonecr: u64,
    lonelf: u64,
    crlf: u64,
    printable: u64,
    nonprintable: u64,
}

fn gather_stats(data: &[u8]) -> TextStats {
    let mut stats = TextStats::default();
    let mut at = 0;
    while at < data.len() {
        let byte = data[at];
        if byte == b'\r' {
            if data.get(at + 1) == Some(&b'\n') {
                stats.crlf += 1;
                at += 1;
            } else {
                stats.lonecr += 1;
            }
        } else if byte == b'\n' {
            stats.lonelf += 1;
        } else if byte == 127 {
            stats.nonprintable += 1;
        } else if byte < 32 {
            match byte {
                b'\x08' | b'\t' | 0x1b | 0x0c => stats.printable += 1,
                0 => {
                    stats.nul += 1;
                    stats.nonprintable += 1;
                }
                _ => stats.nonprintable += 1,
            }
        } else {
            stats.printable += 1;
        }
        at += 1;
    }
    if data.last() == Some(&0x1a) {
        stats.nonprintable = stats.nonprintable.saturating_sub(1);
    }
    stats
}

fn convert_is_binary(stats: &TextStats) -> bool {
    stats.lonecr > 0 || stats.nul > 0 || (stats.printable >> 7) < stats.nonprintable
}

fn output_eol(action: CrlfAction, text_crlf: bool) -> EolValue {
    match action {
        CrlfAction::Binary => EolValue::Unset,
        CrlfAction::TextCrlf => EolValue::Crlf,
        CrlfAction::TextInput => EolValue::Lf,
        CrlfAction::Undefined | CrlfAction::AutoCrlf => EolValue::Crlf,
        CrlfAction::AutoInput => EolValue::Lf,
        CrlfAction::Text | CrlfAction::Auto => {
            if text_crlf { EolValue::Crlf } else { EolValue::Lf }
        }
    }
}

fn will_convert_lf_to_crlf(stats: &TextStats, action: CrlfAction, text_crlf: bool) -> bool {
    if output_eol(action, text_crlf) != EolValue::Crlf {
        return false;
    }
    if stats.lonelf == 0 {
        return false;
    }
    if matches!(action, CrlfAction::Auto | CrlfAction::AutoInput | CrlfAction::AutoCrlf) {
        if stats.lonecr > 0 || stats.crlf > 0 {
            return false;
        }
        if convert_is_binary(stats) {
            return false;
        }
    }
    true
}

fn crlf_to_git(
    path: &[u8],
    data: &[u8],
    action: CrlfAction,
    safecrlf: SafeCrlf,
    text_crlf: bool,
    index_crlf: bool,
    notices: &mut Vec<Notice>,
) -> Result<Vec<u8>> {
    if action == CrlfAction::Binary || data.is_empty() {
        return Ok(data.to_vec());
    }
    let stats = gather_stats(data);
    let auto = matches!(action, CrlfAction::Auto | CrlfAction::AutoInput | CrlfAction::AutoCrlf);
    let mut convert = stats.crlf > 0;
    if auto {
        if convert_is_binary(&stats) {
            return Ok(data.to_vec());
        }
        if index_crlf {
            convert = false;
        }
    }
    let warn_enabled = matches!(safecrlf, SafeCrlf::Warn);
    let die_enabled = matches!(safecrlf, SafeCrlf::Die);
    if warn_enabled || die_enabled {
        let mut new_stats = stats;
        if convert {
            new_stats.lonelf += new_stats.crlf;
            new_stats.crlf = 0;
        }
        if will_convert_lf_to_crlf(&new_stats, action, text_crlf) {
            new_stats.crlf += new_stats.lonelf;
            new_stats.lonelf = 0;
        }
        if stats.crlf > 0 && new_stats.crlf == 0 {
            if die_enabled {
                let mut text = b"CRLF would be replaced by LF in ".to_vec();
                text.extend_from_slice(path);
                return Err(Error::Fatal(text));
            }
            let text = message([
                &"in the working copy of '" as _,
                &path as _,
                &"', CRLF will be replaced by LF the next time Git touches it" as _,
            ]);
            notices.push(Notice { level: NoticeLevel::Warning, text });
        } else if stats.lonelf > 0 && new_stats.lonelf == 0 {
            if die_enabled {
                let mut text = b"LF would be replaced by CRLF in ".to_vec();
                text.extend_from_slice(path);
                return Err(Error::Fatal(text));
            }
            let text = message([
                &"in the working copy of '" as _,
                &path as _,
                &"', LF will be replaced by CRLF the next time Git touches it" as _,
            ]);
            notices.push(Notice { level: NoticeLevel::Warning, text });
        }
    }
    if !convert {
        return Ok(data.to_vec());
    }
    let mut out = Vec::with_capacity(data.len());
    if auto {
        out.extend(data.iter().copied().filter(|&byte| byte != b'\r'));
    } else {
        for (index, &byte) in data.iter().enumerate() {
            if byte == b'\r' && data.get(index + 1) == Some(&b'\n') {
                continue;
            }
            out.push(byte);
        }
    }
    Ok(out)
}

fn crlf_to_worktree(data: &[u8], action: CrlfAction, text_crlf: bool) -> Vec<u8> {
    if data.is_empty() || output_eol(action, text_crlf) != EolValue::Crlf {
        return data.to_vec();
    }
    let stats = gather_stats(data);
    if !will_convert_lf_to_crlf(&stats, action, text_crlf) {
        return data.to_vec();
    }
    let mut out = Vec::with_capacity(data.len() + stats.lonelf as usize);
    let mut start = 0usize;
    while let Some(offset) = data[start..].iter().position(|&byte| byte == b'\n') {
        let newline = start + offset;
        out.extend_from_slice(&data[start..=newline]);
        if newline == start || data[newline - 1] != b'\r' {
            let insert = out.len() - 1;
            out.insert(insert, b'\r');
        }
        start = newline + 1;
    }
    out.extend_from_slice(&data[start..]);
    out
}

fn count_ident(data: &[u8]) -> usize {
    let mut count = 0usize;
    let mut at = 0usize;
    while at < data.len() {
        let byte = data[at];
        at += 1;
        if byte != b'$' {
            continue;
        }
        if data.len() - at < 3 {
            break;
        }
        if &data[at..at + 2] != b"Id" {
            continue;
        }
        let marker = data[at + 2];
        at += 3;
        if marker == b'$' {
            count += 1;
        }
        if marker != b':' {
            continue;
        }
        while at < data.len() {
            let byte = data[at];
            at += 1;
            if byte == b'$' {
                count += 1;
                break;
            }
            if byte == b'\n' {
                break;
            }
        }
    }
    count
}

fn ident_to_git(data: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(data.len());
    let mut start = 0usize;
    while let Some(offset) = data[start..].iter().position(|&byte| byte == b'$') {
        let dollar = start + offset;
        output.extend_from_slice(&data[start..=dollar]);
        start = dollar + 1;
        if data.len() - start > 3 && &data[start..start + 3] == b"Id:" {
            let Some(close_offset) = data[start + 3..].iter().position(|&byte| byte == b'$') else {
                break;
            };
            let close = start + 3 + close_offset;
            if data[start + 3..close].contains(&b'\n') {
                continue;
            }
            output.extend_from_slice(b"Id$");
            start = close + 1;
        }
    }
    output.extend_from_slice(&data[start..]);
    output
}

fn ident_to_worktree(data: &[u8], hash: HashKind) -> Result<Option<Vec<u8>>> {
    let occurrences = count_ident(data);
    if occurrences == 0 {
        return Ok(None);
    }
    let oid = object::hash_object(hash, ObjectKind::Blob, data)?;
    let oid_hex = oid.to_string().into_bytes();
    let mut output = Vec::with_capacity(data.len() + occurrences * (oid_hex.len() + 3));
    let mut start = 0usize;
    while let Some(offset) = data[start..].iter().position(|&byte| byte == b'$') {
        let dollar = start + offset;
        output.extend_from_slice(&data[start..=dollar]);
        start = dollar + 1;
        let remaining = data.len() - start;
        if remaining < 3 || &data[start..start + 2] != b"Id" {
            continue;
        }
        match data[start + 2] {
            b'$' => start += 3,
            b':' => {
                let Some(close_offset) = data[start + 3..].iter().position(|&byte| byte == b'$') else {
                    break;
                };
                let close = start + 3 + close_offset;
                if data[start + 3..close].contains(&b'\n') {
                    continue;
                }
                if close > start + 4
                    && data[start + 4..close - 1].contains(&b' ')
                {
                    continue;
                }
                start = close + 1;
            }
            _ => continue,
        }
        output.extend_from_slice(b"Id: ");
        output.extend_from_slice(&oid_hex);
        output.extend_from_slice(b" $");
    }
    output.extend_from_slice(&data[start..]);
    Ok(Some(output))
}

// ---------------------------------------------------------------------------
// working-tree-encoding
// ---------------------------------------------------------------------------

const UTF16_BE_BOM: &[u8] = &[0xFE, 0xFF];
const UTF16_LE_BOM: &[u8] = &[0xFF, 0xFE];
const UTF32_BE_BOM: &[u8] = &[0x00, 0x00, 0xFE, 0xFF];
const UTF32_LE_BOM: &[u8] = &[0xFF, 0xFE, 0x00, 0x00];

fn same_utf_encoding(left: &[u8], right: &[u8]) -> bool {
    let Some(left) = strip_utf_prefix(left) else { return false };
    let Some(right) = strip_utf_prefix(right) else { return false };
    left.eq_ignore_ascii_case(right)
}

fn strip_utf_prefix(label: &[u8]) -> Option<&[u8]> {
    if label.len() < 3 || !label[..3].eq_ignore_ascii_case(b"utf") {
        return None;
    }
    let rest = &label[3..];
    Some(rest.strip_prefix(b"-").unwrap_or(rest))
}

fn same_encoding(left: &[u8], right: &[u8]) -> bool {
    same_utf_encoding(left, right) || left.eq_ignore_ascii_case(right)
}

fn canonical_utf(label: &[u8]) -> Option<Vec<u8>> {
    let rest = strip_utf_prefix(label)?;
    let lower = rest.to_ascii_lowercase();
    Some(lower)
}

fn has_bom_prefix(data: &[u8], bom: &[u8]) -> bool {
    data.len() >= bom.len() && &data[..bom.len()] == bom
}

fn has_prohibited_utf_bom(encoding: &[u8], data: &[u8]) -> bool {
    if same_utf_encoding(encoding, b"UTF-16BE") || same_utf_encoding(encoding, b"UTF-16LE") {
        return has_bom_prefix(data, UTF16_BE_BOM) || has_bom_prefix(data, UTF16_LE_BOM);
    }
    if same_utf_encoding(encoding, b"UTF-32BE") || same_utf_encoding(encoding, b"UTF-32LE") {
        return has_bom_prefix(data, UTF32_BE_BOM) || has_bom_prefix(data, UTF32_LE_BOM);
    }
    false
}

fn is_missing_required_utf_bom(encoding: &[u8], data: &[u8]) -> bool {
    if same_utf_encoding(encoding, b"UTF-16") {
        return !(has_bom_prefix(data, UTF16_BE_BOM) || has_bom_prefix(data, UTF16_LE_BOM));
    }
    if same_utf_encoding(encoding, b"UTF-32") {
        return !(has_bom_prefix(data, UTF32_BE_BOM) || has_bom_prefix(data, UTF32_LE_BOM));
    }
    false
}

fn validate_encoding(
    path: &[u8],
    encoding: &[u8],
    data: &[u8],
    die_on_error: bool,
    notices: &mut Vec<Notice>,
) -> Result<bool> {
    let Some(stripped) = strip_utf_prefix(encoding) else {
        return Ok(true);
    };
    let prohibited = has_prohibited_utf_bom(encoding, data);
    let missing = !prohibited && is_missing_required_utf_bom(encoding, data);
    if !prohibited && !missing {
        return Ok(true);
    }
    let hint = if prohibited {
        let suffix = if stripped.len() >= 2 { &stripped[..stripped.len() - 2] } else { stripped };
        message([
            &"The file '" as _,
            &path as _,
            &"' contains a byte order mark (BOM). Please use UTF-" as _,
            &suffix as _,
            &" as working-tree-encoding." as _,
        ])
    } else {
        message([
            &"The file '" as _,
            &path as _,
            &"' is missing a byte order mark (BOM). Please use UTF-" as _,
            &stripped as _,
            &"BE or UTF-" as _,
            &stripped as _,
            &"LE (depending on the byte order) as working-tree-encoding." as _,
        ])
    };
    notices.push(Notice { level: NoticeLevel::Hint, text: hint });
    let text = if prohibited {
        message([
            &"BOM is prohibited in '" as _,
            &path as _,
            &"' if encoded as " as _,
            &encoding as _,
        ])
    } else {
        message([
            &"BOM is required in '" as _,
            &path as _,
            &"' if encoded as " as _,
            &encoding as _,
        ])
    };
    if die_on_error {
        Err(Error::Fatal(text))
    } else {
        notices.push(Notice { level: NoticeLevel::Error, text });
        Ok(false)
    }
}

fn is_latin1(label: &[u8]) -> bool {
    matches!(
        label.to_ascii_lowercase().as_slice(),
        b"iso-8859-1" | b"iso8859-1" | b"latin1" | b"latin-1"
    )
}

fn is_ascii(label: &[u8]) -> bool {
    matches!(label.to_ascii_lowercase().as_slice(), b"ascii" | b"us-ascii")
}

/// Encodes code points as UTF-16/32 in the requested endianness.
fn encode_utf(data: &[u8], big_endian: bool, width32: bool, bom: Option<&[u8]>) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(data).ok()?;
    let mut out = Vec::new();
    if let Some(bom) = bom {
        out.extend_from_slice(bom);
    }
    if width32 {
        for ch in text.chars() {
            let code = ch as u32;
            if big_endian {
                out.extend_from_slice(&code.to_be_bytes());
            } else {
                out.extend_from_slice(&code.to_le_bytes());
            }
        }
    } else {
        for unit in text.encode_utf16() {
            if big_endian {
                out.extend_from_slice(&unit.to_be_bytes());
            } else {
                out.extend_from_slice(&unit.to_le_bytes());
            }
        }
    }
    Some(out)
}

fn decode_utf(data: &[u8], big_endian: bool, width32: bool) -> Option<Vec<u8>> {
    let width = if width32 { 4 } else { 2 };
    if !data.len().is_multiple_of(width) {
        return None;
    }
    let mut text = String::new();
    for chunk in data.chunks_exact(width) {
        let code = if width32 {
            let bytes = [chunk[0], chunk[1], chunk[2], chunk[3]];
            if big_endian { u32::from_be_bytes(bytes) } else { u32::from_le_bytes(bytes) }
        } else {
            let bytes = [chunk[0], chunk[1]];
            if big_endian { u16::from_be_bytes(bytes) as u32 } else { u16::from_le_bytes(bytes) as u32 }
        };
        let ch = char::from_u32(code)?;
        text.push(ch);
    }
    Some(text.into_bytes())
}

fn decode_utf16_units(data: &[u8], big_endian: bool) -> Option<Vec<u8>> {
    if data.len() % 2 != 0 {
        return None;
    }
    let mut units = Vec::with_capacity(data.len() / 2);
    for chunk in data.as_chunks::<2>().0 {
        let bytes = [chunk[0], chunk[1]];
        units.push(if big_endian { u16::from_be_bytes(bytes) } else { u16::from_le_bytes(bytes) });
    }
    String::from_utf16(&units).ok().map(String::into_bytes)
}

/// UTF-16/32 decode matching the BOM rules and the host libiconv conventions Git relies on.
fn decode_encoding(label: &[u8], data: &[u8]) -> Option<Vec<u8>> {
    if label.eq_ignore_ascii_case(b"UTF-8") || same_utf_encoding(label, b"UTF-8") {
        return Some(data.to_vec());
    }
    if is_latin1(label) {
        return Some(data.iter().map(|&byte| byte as char).collect::<String>().into_bytes());
    }
    if is_ascii(label) {
        if data.iter().any(|&byte| byte >= 0x80) {
            return None;
        }
        return Some(data.to_vec());
    }
    let canonical = canonical_utf(label)?;
    match canonical.as_slice() {
        b"16" => {
            if has_bom_prefix(data, UTF16_BE_BOM) {
                decode_utf16_units(&data[2..], true)
            } else if has_bom_prefix(data, UTF16_LE_BOM) {
                decode_utf16_units(&data[2..], false)
            } else {
                None
            }
        }
        b"16le" => decode_utf16_units(data, false),
        b"16be" => decode_utf16_units(data, true),
        b"16le-bom" => {
            if has_bom_prefix(data, UTF16_BE_BOM) {
                decode_utf16_units(&data[2..], true)
            } else if has_bom_prefix(data, UTF16_LE_BOM) {
                decode_utf16_units(&data[2..], false)
            } else {
                decode_utf16_units(data, false)
            }
        }
        b"16be-bom" => {
            if has_bom_prefix(data, UTF16_BE_BOM) {
                decode_utf16_units(&data[2..], true)
            } else if has_bom_prefix(data, UTF16_LE_BOM) {
                decode_utf16_units(&data[2..], false)
            } else {
                decode_utf16_units(data, true)
            }
        }
        b"32" => {
            if has_bom_prefix(data, UTF32_BE_BOM) {
                decode_utf(&data[4..], true, true)
            } else if has_bom_prefix(data, UTF32_LE_BOM) {
                decode_utf(&data[4..], false, true)
            } else {
                None
            }
        }
        b"32le" => decode_utf(data, false, true),
        b"32be" => decode_utf(data, true, true),
        _ => None,
    }
}

fn encode_encoding(label: &[u8], data: &[u8]) -> Option<Vec<u8>> {
    if label.eq_ignore_ascii_case(b"UTF-8") || same_utf_encoding(label, b"UTF-8") {
        return Some(data.to_vec());
    }
    if is_latin1(label) {
        let text = std::str::from_utf8(data).ok()?;
        let mut out = Vec::with_capacity(text.len());
        for ch in text.chars() {
            let code = ch as u32;
            if code > 0xFF {
                return None;
            }
            out.push(code as u8);
        }
        return Some(out);
    }
    if is_ascii(label) {
        if data.iter().any(|&byte| byte >= 0x80) {
            return None;
        }
        return Some(data.to_vec());
    }
    let canonical = canonical_utf(label)?;
    // libiconv on macOS encodes bare UTF-16/UTF-32 big-endian; glibc writes native order.
    let bare_big_endian = cfg!(target_vendor = "apple");
    match canonical.as_slice() {
        b"16" => {
            let (bom, big) = if bare_big_endian { (UTF16_BE_BOM, true) } else { (UTF16_LE_BOM, false) };
            encode_utf(data, big, false, Some(bom))
        }
        b"16le" => encode_utf(data, false, false, None),
        b"16be" => encode_utf(data, true, false, None),
        b"16le-bom" => encode_utf(data, false, false, Some(UTF16_LE_BOM)),
        b"16be-bom" => encode_utf(data, true, false, Some(UTF16_BE_BOM)),
        b"32" => {
            let (bom, big) = if bare_big_endian { (UTF32_BE_BOM, true) } else { (UTF32_LE_BOM, false) };
            encode_utf(data, big, true, Some(bom))
        }
        b"32le" => encode_utf(data, false, true, None),
        b"32be" => encode_utf(data, true, true, None),
        _ => None,
    }
}

fn check_roundtrip(encoding: &[u8], configured: &[u8]) -> bool {
    let list = if configured.is_empty() { b"SHIFT-JIS".as_slice() } else { configured };
    if encoding.is_empty() {
        return false;
    }
    let haystack = list.to_ascii_lowercase();
    let needle = encoding.to_ascii_lowercase();
    let mut start = 0usize;
    while let Some(offset) = haystack[start..].iter().position(|&byte| byte == needle[0]) {
        let at = start + offset;
        if at + needle.len() <= haystack.len() && haystack[at..at + needle.len()] == needle[..] {
            let before_ok = at == 0 || haystack[at - 1].is_ascii_whitespace() || haystack[at - 1] == b',';
            let end = at + needle.len();
            let after_ok = end == haystack.len()
                || haystack[end].is_ascii_whitespace()
                || haystack[end] == b',';
            if before_ok && after_ok {
                return true;
            }
        }
        start = at + 1;
    }
    false
}

fn encode_to_git(
    path: &[u8],
    data: &[u8],
    encoding: &[u8],
    write_object: bool,
    roundtrip: &[u8],
    notices: &mut Vec<Notice>,
) -> Result<Option<Vec<u8>>> {
    if data.is_empty() {
        return Ok(None);
    }
    if !validate_encoding(path, encoding, data, write_object, notices)? {
        return Ok(None);
    }
    let Some(decoded) = decode_encoding(encoding, data) else {
        let text = message([
            &"failed to encode '" as _,
            &path as _,
            &"' from " as _,
            &encoding as _,
            &" to UTF-8" as _,
        ]);
        if write_object {
            return Err(Error::Fatal(text));
        }
        notices.push(Notice { level: NoticeLevel::Error, text });
        return Ok(None);
    };
    if write_object && check_roundtrip(encoding, roundtrip) {
        let round = encode_encoding(encoding, &decoded);
        if round.as_deref() != Some(data) {
            return Err(Error::Fatal(message([
                &"encoding '" as _,
                &path as _,
                &"' from " as _,
                &encoding as _,
                &" to UTF-8 and back is not the same" as _,
            ])));
        }
    }
    Ok(Some(decoded))
}

fn encode_to_worktree(
    path: &[u8],
    data: &[u8],
    encoding: &[u8],
    notices: &mut Vec<Notice>,
) -> Option<Vec<u8>> {
    if data.is_empty() {
        return None;
    }
    match encode_encoding(encoding, data) {
        Some(out) => Some(out),
        None => {
            let text = message([
                &"failed to encode '" as _,
                &path as _,
                &"' from UTF-8 to " as _,
                &encoding as _,
            ]);
            notices.push(Notice { level: NoticeLevel::Error, text });
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RepositoryFiles;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use std::process;

    struct Fixture {
        root: PathBuf,
        git_dir: PathBuf,
        environment: Environment,
        config: Config,
        converter: Converter,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn make_fixture(name: &str, config: &str, attributes: &str) -> Fixture {
        let root = std::env::temp_dir().join(format!("xgit-convert-{name}-{}", process::id()));
        let _ = fs::remove_dir_all(&root);
        let git_dir = root.join(".git");
        fs::create_dir_all(git_dir.join("info")).unwrap();
        fs::write(root.join(".gitattributes"), attributes).unwrap();
        fs::write(
            git_dir.join("config"),
            format!("[core]\n\tautocrlf = false\n{config}"),
        )
        .unwrap();
        let mut environment = Environment::new(std::env::vars_os());
        for variable in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_PARAMETERS",
            "GIT_CONFIG_GLOBAL",
            "GIT_CONFIG_SYSTEM",
        ] {
            environment.remove(variable);
        }
        environment.set("HOME", root.as_os_str());
        environment.set("XDG_CONFIG_HOME", root.join(".config"));
        environment.set("GIT_CONFIG_NOSYSTEM", "1");
        environment.set("GIT_ATTR_NOSYSTEM", "1");
        let config = Config::load(
            &environment,
            Some(RepositoryFiles { git_dir: &git_dir, common_dir: &git_dir, worktree_config: false }),
        )
        .unwrap();
        let converter = Converter::load(&environment, &config, Some(&root), Some(&git_dir))
            .unwrap()
            .with_hash(HashKind::Sha1);
        Fixture { root, git_dir, environment, config, converter }
    }

    fn write_script(root: &Path, name: &str, body: &str) {
        let path = root.join(name);
        fs::write(&path, body).unwrap();
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&path, permissions).unwrap();
    }

    #[test]
    fn crlf_attributes_and_path_override_convert_both_directions() {
        let fixture = make_fixture(
            "crlf",
            "[core]\n\tautocrlf = true\n",
            "file0 -crlf\nfile1 crlf\n*.lf text eol=lf\n*.cr text eol=crlf\n",
        );
        let converter = &fixture.converter;
        let raw = b"foo\r\n";
        assert_eq!(converter.convert_to_git(b"file0", raw, false).unwrap().data, raw);
        assert_eq!(converter.convert_to_git(b"file1", raw, false).unwrap().data, b"foo\n");
        assert_eq!(
            converter.convert_to_git(b"subdir/../file1", raw, false).unwrap().data,
            b"foo\n"
        );
        assert_eq!(converter.convert_to_git(b"x.lf", raw, false).unwrap().data, b"foo\n");
        assert_eq!(converter.convert_to_git(b"x.cr", raw, false).unwrap().data, b"foo\n");

        assert_eq!(converter.convert_to_worktree(b"file0", b"foo\n", None).unwrap().data, b"foo\n");
        assert_eq!(
            converter.convert_to_worktree(b"file1", b"foo\n", None).unwrap().data,
            b"foo\r\n"
        );
        assert_eq!(
            converter.convert_to_worktree(b"x.lf", b"foo\n", None).unwrap().data,
            b"foo\n"
        );
        assert_eq!(
            converter.convert_to_worktree(b"x.cr", b"foo\n", None).unwrap().data,
            b"foo\r\n"
        );
    }

    #[test]
    fn safecrlf_warns_only_when_writing_objects_and_dies_when_configured() {
        let fixture = make_fixture("safecrlf", "[core]\n\tautocrlf = input\n", "");
        let converter = &fixture.converter;
        let raw = b"line\r\n";
        let quiet = converter.convert_to_git(b"plain", raw, false).unwrap();
        assert!(quiet.notices.is_empty());
        let writing = converter.convert_to_git(b"plain", raw, true).unwrap();
        assert_eq!(writing.data, b"line\n");
        assert_eq!(writing.notices.len(), 1);
        assert_eq!(writing.notices[0].level, NoticeLevel::Warning);
        assert!(
            String::from_utf8_lossy(&writing.notices[0].text)
                .contains("CRLF will be replaced by LF the next time Git touches it")
        );

        let strict = make_fixture(
            "safecrlf-die",
            "[core]\n\tautocrlf = input\n\tsafecrlf = true\n",
            "",
        );
        let error = strict.converter.convert_to_git(b"plain", raw, true).unwrap_err();
        assert_eq!(error, Error::Fatal(b"CRLF would be replaced by LF in plain".to_vec()));
    }

    #[test]
    fn ident_collapses_and_expands_both_directions() {
        let fixture = make_fixture("ident", "", "*.i ident\n");
        let converter = &fixture.converter;
        let expanded = b"head\n$Id: 0123456789abcdef0123456789abcdef01234567 $\ntail\n";
        assert_eq!(
            converter.convert_to_git(b"a.i", expanded, false).unwrap().data,
            b"head\n$Id$\ntail\n"
        );
        assert_eq!(
            converter.convert_to_git(b"a.i", b"$Id: a\nb $", false).unwrap().data,
            b"$Id: a\nb $"
        );
        let blob = b"head\n$Id$\ntail\n";
        let oid = object::hash_object(HashKind::Sha1, ObjectKind::Blob, blob).unwrap();
        let expected = format!("head\n$Id: {oid} $\ntail\n");
        assert_eq!(
            converter.convert_to_worktree(b"a.i", blob, None).unwrap().data,
            expected.into_bytes()
        );
        let expanded_in_blob = "$Id: 0000000000000000000000000000000000000000 $\n";
        let expanded_oid = object::hash_object(
            HashKind::Sha1,
            ObjectKind::Blob,
            expanded_in_blob.as_bytes(),
        )
        .unwrap();
        let expected = format!("$Id: {expanded_oid} $\n");
        assert_eq!(
            converter
                .convert_to_worktree(b"a.i", expanded_in_blob.as_bytes(), None)
                .unwrap()
                .data,
            expected.into_bytes()
        );
        assert_eq!(
            converter.convert_to_worktree(b"plain", b"$Id$\n", None).unwrap().data,
            b"$Id$\n"
        );
    }

    #[test]
    fn working_tree_encoding_both_ways_and_bom_rules() {
        let fixture = make_fixture(
            "encoding",
            "",
            "*.u16lebom text working-tree-encoding=UTF-16LE-BOM\n\
             *.u16be text working-tree-encoding=UTF-16BE\n\
             *.u16bebom text working-tree-encoding=UTF-16BE-BOM\n\
             *.u16bare text working-tree-encoding=UTF-16\n\
             *.u32 text working-tree-encoding=UTF-32\n\
             *.u32be text working-tree-encoding=UTF-32BE\n\
             *.latin text working-tree-encoding=ISO-8859-1\n\
             *.garbage text working-tree-encoding=garbage\n\
             *.set text working-tree-encoding\n",
        );
        let converter = &fixture.converter;

        let lebom = [0xFF, 0xFE, b'h', 0, b'i', 0];
        assert_eq!(converter.convert_to_git(b"f.u16lebom", &lebom, true).unwrap().data, b"hi");
        assert_eq!(converter.convert_to_worktree(b"f.u16lebom", b"hi", None).unwrap().data, lebom);

        let be = [0, b'h', 0, b'i'];
        assert_eq!(converter.convert_to_git(b"f.u16be", &be, true).unwrap().data, b"hi");
        assert_eq!(converter.convert_to_worktree(b"f.u16be", b"hi", None).unwrap().data, be);

        let bebom = [0xFE, 0xFF, 0, b'h', 0, b'i'];
        assert_eq!(converter.convert_to_git(b"f.u16bebom", &bebom, true).unwrap().data, b"hi");
        assert_eq!(converter.convert_to_worktree(b"f.u16bebom", b"hi", None).unwrap().data, bebom);

        let le32 = [0xFF, 0xFE, 0, 0, b'h', 0, 0, 0, b'i', 0, 0, 0];
        assert_eq!(converter.convert_to_git(b"f.u32", &le32, true).unwrap().data, b"hi");
        let expected32: &[u8] = if cfg!(target_vendor = "apple") {
            b"\x00\x00\xFE\xFF\x00\x00\x00h\x00\x00\x00i"
        } else {
            b"\xFF\xFE\x00\x00h\x00\x00\x00i\x00\x00\x00"
        };
        assert_eq!(converter.convert_to_worktree(b"f.u32", b"hi", None).unwrap().data, expected32);

        let be32 = [0, 0, 0, b'h', 0, 0, 0, b'i'];
        assert_eq!(converter.convert_to_git(b"f.u32be", &be32, true).unwrap().data, b"hi");
        assert_eq!(converter.convert_to_worktree(b"f.u32be", b"hi", None).unwrap().data, be32);

        let prohibited = [0xFE, 0xFF, 0, b'h', 0, b'i'];
        let error = converter.convert_to_git(b"f.u16be", &prohibited, true).unwrap_err();
        assert_eq!(
            error,
            Error::Fatal(b"BOM is prohibited in 'f.u16be' if encoded as UTF-16BE".to_vec())
        );
        let hints = converter.take_pending_notices();
        assert!(
            hints.iter().any(|notice| notice.level == NoticeLevel::Hint
                && String::from_utf8_lossy(&notice.text)
                    .contains("Please use UTF-16 as working-tree-encoding"))
        );
        let soft = converter.convert_to_git(b"f.u16be", &prohibited, false).unwrap();
        assert_eq!(soft.data, prohibited);
        assert!(soft.notices.iter().any(|notice| notice.level == NoticeLevel::Error
            && String::from_utf8_lossy(&notice.text)
                .contains("BOM is prohibited in 'f.u16be' if encoded as UTF-16BE")));

        let missing = [0, b'h', 0, b'i'];
        let error = converter.convert_to_git(b"f.u16bare", &missing, true).unwrap_err();
        assert_eq!(
            error,
            Error::Fatal(b"BOM is required in 'f.u16bare' if encoded as UTF-16".to_vec())
        );
        let hints = converter.take_pending_notices();
        assert!(hints.iter().any(|notice| notice.level == NoticeLevel::Hint
            && String::from_utf8_lossy(&notice.text).contains("Please use UTF-16BE or UTF-16LE")));
        let bare = [0xFF, 0xFE, b'h', 0, b'i', 0];
        assert_eq!(converter.convert_to_git(b"f.u16bare", &bare, true).unwrap().data, b"hi");
        let expected: &[u8] = if cfg!(target_vendor = "apple") {
            b"\xFE\xFF\x00h\x00i"
        } else {
            b"\xFF\xFEh\x00i\x00"
        };
        assert_eq!(converter.convert_to_worktree(b"f.u16bare", b"hi", None).unwrap().data, expected);

        assert_eq!(
            converter.convert_to_git(b"f.latin", b"\xE9", true).unwrap().data,
            "\u{e9}".as_bytes()
        );
        assert_eq!(
            converter.convert_to_worktree(b"f.latin", "\u{e9}".as_bytes(), None).unwrap().data,
            b"\xE9"
        );
        let unrepresentable = converter
            .convert_to_worktree(b"f.latin", "\u{20AC}".as_bytes(), None)
            .unwrap();
        assert_eq!(unrepresentable.data, "\u{20AC}".as_bytes());
        assert!(unrepresentable.notices.iter().any(|notice| notice.level == NoticeLevel::Error
            && String::from_utf8_lossy(&notice.text)
                .contains("failed to encode 'f.latin' from UTF-8 to ISO-8859-1")));

        let error = converter.convert_to_git(b"f.garbage", b"x", true).unwrap_err();
        assert_eq!(
            error,
            Error::Fatal(b"failed to encode 'f.garbage' from garbage to UTF-8".to_vec())
        );
        let soft = converter.convert_to_git(b"f.garbage", b"x", false).unwrap();
        assert_eq!(soft.data, b"x");
        assert!(soft.notices.iter().any(|notice| notice.level == NoticeLevel::Error));

        let error = converter.convert_to_git(b"f.set", b"x", true).unwrap_err();
        assert_eq!(
            error,
            Error::Fatal(b"true/false are no valid working-tree-encodings".to_vec())
        );
    }

    #[test]
    fn single_file_filters_clean_smudge_and_percent_f() {
        let fixture = make_fixture(
            "single-filter",
            "[filter \"rot13\"]\n\tclean = tr a-z n-za-m\n\tsmudge = tr a-z n-za-m\n\
             [filter \"argc\"]\n\tsmudge = sh ./argc.sh %f\n\
             [filter \"argc2\"]\n\tsmudge = sh ./argc.sh %f --my-extra-arg\n",
            "*.t filter=rot13\n*.argc filter=argc\n*.argc2 filter=argc2\n",
        );
        let converter = &fixture.converter;
        assert_eq!(converter.convert_to_git(b"a.t", b"hello", false).unwrap().data, b"uryyb");
        assert_eq!(converter.convert_to_worktree(b"a.t", b"uryyb", None).unwrap().data, b"hello");

        write_script(
            &fixture.root,
            "argc.sh",
            "#!/bin/sh\nprintf 'argc: %s' \"$#\"\nfor a in \"$@\"; do printf ' [%s]' \"$a\"; done\nprintf '\\n'\n",
        );
        let path = b"name  with 'sq' and $x.argc";
        let expected = format!("argc: 1 [{}]\n", String::from_utf8_lossy(path));
        assert_eq!(
            converter.convert_to_worktree(path, b"", None).unwrap().data,
            expected.into_bytes()
        );
        let path2 = b"other.argc2";
        let expected = "argc: 2 [other.argc2] [--my-extra-arg]\n";
        assert_eq!(
            converter.convert_to_worktree(path2, b"", None).unwrap().data,
            expected.as_bytes()
        );
    }

    #[test]
    fn required_filter_failures_and_absent_fields() {
        let absent = make_fixture(
            "required-absent",
            "[filter \"absentclean\"]\n\tsmudge = cat\n\trequired = true\n\
             [filter \"absent\"]\n\tclean = cat\n\trequired = true\n",
            "*.ac filter=absentclean\n*.as filter=absent\n",
        );
        let error = absent.converter.convert_to_git(b"file.ac", b"test", true).unwrap_err();
        assert_eq!(
            error,
            Error::Fatal(b"file.ac: clean filter 'absentclean' failed".to_vec())
        );
        let error = absent.converter.convert_to_worktree(b"file.as", b"test", None).unwrap_err();
        assert_eq!(error, Error::Fatal(b"file.as: smudge filter absent failed".to_vec()));

        let failure = make_fixture(
            "required-fail",
            "[filter \"failclean\"]\n\tclean = false\n\trequired = true\n\
             [filter \"failsmudge\"]\n\tsmudge = false\n\trequired = true\n",
            "*.fc filter=failclean\n*.fs filter=failsmudge\n",
        );
        let error = failure.converter.convert_to_git(b"test.fc", b"test", true).unwrap_err();
        assert_eq!(error, Error::Fatal(b"test.fc: clean filter 'failclean' failed".to_vec()));
        let error = failure.converter.convert_to_worktree(b"test.fs", b"test", None).unwrap_err();
        assert_eq!(error, Error::Fatal(b"test.fs: smudge filter failsmudge failed".to_vec()));
    }

    #[test]
    fn filters_that_do_not_read_and_empty_overrides() {
        let fixture = make_fixture(
            "filter-edge",
            "[filter \"epipe\"]\n\tclean = echo xyzzy\n\
             [filter \"disable\"]\n\tclean = false\n\tsmudge = false\n\tclean =\n\tsmudge =\n",
            "big filter=epipe\n*.disable filter=disable\n",
        );
        let big = vec![b'a'; 128 * 1024 + 1];
        let converted = fixture.converter.convert_to_git(b"big", &big, false).unwrap();
        assert_eq!(converted.data, b"xyzzy\n");
        assert!(converted.notices.is_empty());

        assert_eq!(
            fixture.converter.convert_to_git(b"x.disable", b"test", true).unwrap().data,
            b"test"
        );
        assert_eq!(
            fixture.converter.convert_to_worktree(b"x.disable", b"test", None).unwrap().data,
            b"test"
        );
    }

    const PROCESS_FILTER: &str = r#"#!/bin/sh
pkt_header() {
  h=$(dd bs=1 count=4 2>/dev/null)
  if [ ${#h} -lt 4 ]; then return 1; fi
  if [ "$h" = "0000" ]; then return 2; fi
  LEN=$(printf '%d' "0x$h")
  LEN=$((LEN - 4))
  return 0
}
pkt_line() {
  s=$1
  n=$((${#s} + 5))
  printf '%04x%s\n' "$n" "$s"
}
pkt_flush() { printf '0000'; }
read_line() {
  pkt_header
  rc=$?
  if [ $rc -ne 0 ]; then return $rc; fi
  LINE=$(dd bs=1 count=$LEN 2>/dev/null | tr -d '\n')
  return 0
}
printf 'START\n' >> starts.log
pkt_line 'git-filter-server'
pkt_line 'version=2'
pkt_flush
while :; do
  read_line
  rc=$?
  if [ $rc -eq 2 ]; then break; fi
  if [ $rc -eq 1 ]; then exit 0; fi
done
pkt_line 'capability=clean'
pkt_line 'capability=smudge'
pkt_line 'capability=delay'
pkt_flush
while :; do
  read_line
  rc=$?
  if [ $rc -eq 1 ]; then exit 0; fi
  if [ $rc -eq 2 ]; then continue; fi
  case "$LINE" in
    command=*) cmd=${LINE#command=} ;;
    *) continue ;;
  esac
  if [ "$cmd" = "list_available_blobs" ]; then
    pkt_header
    if [ -f .delay.out ] && [ -f .delay.path ]; then
      p=$(cat .delay.path)
      pkt_line "pathname=$p"
    fi
    pkt_flush
    pkt_line 'status=success'
    pkt_flush
    continue
  fi
  pathname=""; ref=""; treeish=""; blob=""; can=""
  while :; do
    read_line
    rc=$?
    if [ $rc -eq 2 ]; then break; fi
    if [ $rc -eq 1 ]; then exit 0; fi
    case "$LINE" in
      pathname=*) pathname=${LINE#pathname=} ;;
      ref=*) ref=${LINE#ref=} ;;
      treeish=*) treeish=${LINE#treeish=} ;;
      blob=*) blob=${LINE#blob=} ;;
      can-delay=*) can=${LINE#can-delay=} ;;
    esac
  done
  printf '%s %s ref=%s treeish=%s blob=%s can=%s\n' "$cmd" "$pathname" "$ref" "$treeish" "$blob" "$can" >> headers.log
  : > .filter.in
  while pkt_header; do
    dd bs=1 count=$LEN >> .filter.in 2>/dev/null
  done
  case "$pathname" in
    *-crash.txt) exit 1 ;;
    *-err.txt)
      pkt_line 'status=error'
      pkt_flush
      continue
      ;;
    *-abort.txt)
      pkt_line 'status=abort'
      pkt_flush
      continue
      ;;
  esac
  if [ "$cmd" = "smudge" ] && [ "$can" = "1" ] && [ ! -f .delay.out ]; then
    tr 'abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ' 'nopqrstuvwxyzabcdefghijklmNOPQRSTUVWXYZABCDEFGHIJKLM' < .filter.in > .delay.out
    printf '%s' "$pathname" > .delay.path
    pkt_line 'status=delayed'
    pkt_flush
    continue
  fi
  if [ "$cmd" = "smudge" ] && [ -f .delay.out ] && [ -f .delay.path ] && [ "$pathname" = "$(cat .delay.path)" ]; then
    cp .delay.out .filter.out
    rm -f .delay.out .delay.path
  else
    tr 'abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ' 'nopqrstuvwxyzabcdefghijklmNOPQRSTUVWXYZABCDEFGHIJKLM' < .filter.in > .filter.out
  fi
  pkt_line 'status=success'
  pkt_flush
  size=$(wc -c < .filter.out | tr -d ' ')
  offset=0
  while [ "$offset" -lt "$size" ]; do
    rem=$((size - offset))
    chunk=$rem
    if [ "$chunk" -gt 60000 ]; then chunk=60000; fi
    printf '%04x' $((chunk + 4))
    dd if=.filter.out bs=1 skip=$offset count=$chunk 2>/dev/null
    offset=$((offset + chunk))
  done
  pkt_flush
  pkt_flush
done
"#;

    fn process_fixture(name: &str, required: bool) -> Fixture {
        let config = if required {
            "[filter \"protocol\"]\n\tprocess = sh ./filter.sh\n\trequired = true\n"
        } else {
            "[filter \"protocol\"]\n\tprocess = sh ./filter.sh\n"
        };
        let fixture = make_fixture(name, config, "*.txt filter=protocol\n");
        write_script(&fixture.root, "filter.sh", PROCESS_FILTER);
        fixture
    }

    fn header_lines(root: &Path) -> Vec<String> {
        fs::read_to_string(root.join("headers.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn process_filter_clean_smudge_metadata_and_multiple_packets() {
        let fixture = process_fixture("process-basic", true);
        let converter = &fixture.converter;
        let cleaned = converter.convert_to_git(b"hello.txt", b"hello", false).unwrap();
        assert_eq!(cleaned.data, b"uryyb");
        assert!(cleaned.notices.is_empty());
        let headers = header_lines(&fixture.root);
        assert_eq!(headers.last().unwrap(), "clean hello.txt ref= treeish= blob= can=");

        let blob = object::hash_object(HashKind::Sha1, ObjectKind::Blob, b"uryyb").unwrap();
        let treeish = object::hash_object(HashKind::Sha1, ObjectKind::Blob, b"tree").unwrap();
        let meta = CheckoutMetadata {
            ref_name: Some(b"refs/heads/main".to_vec()),
            treeish: Some(treeish),
            blob: Some(blob),
        };
        let smudged = converter.convert_to_worktree(b"hello.txt", b"uryyb", Some(&meta)).unwrap();
        assert_eq!(smudged.data, b"hello");
        let headers = header_lines(&fixture.root);
        assert_eq!(
            headers.last().unwrap(),
            &format!("smudge hello.txt ref=refs/heads/main treeish={treeish} blob={blob} can=")
        );

        let big = vec![b'a'; 70000];
        let converted = converter.convert_to_git(b"big.txt", &big, false).unwrap();
        assert_eq!(converted.data, vec![b'n'; 70000]);
        let starts = fs::read_to_string(fixture.root.join("starts.log")).unwrap();
        assert_eq!(starts.matches("START").count(), 1);
    }

    #[test]
    fn process_filter_error_abort_crash_and_restart() {
        let fixture = process_fixture("process-errors", false);
        let converter = &fixture.converter;
        let errored = converter.convert_to_worktree(b"bad-err.txt", b"abc", None).unwrap();
        assert_eq!(errored.data, b"abc");
        assert!(errored.notices.is_empty());

        let crashed = converter.convert_to_worktree(b"bad-crash.txt", b"abc", None).unwrap();
        assert_eq!(crashed.data, b"abc");
        assert!(crashed.notices.iter().any(|notice| notice.level == NoticeLevel::Error
            && String::from_utf8_lossy(&notice.text)
                .contains("external filter 'sh ./filter.sh' failed")));
        let restarted = converter.convert_to_worktree(b"after.txt", b"abc", None).unwrap();
        assert_eq!(restarted.data, b"nop");

        let aborted = converter.convert_to_worktree(b"bad-abort.txt", b"abc", None).unwrap();
        assert_eq!(aborted.data, b"abc");
        let after_abort = converter.convert_to_worktree(b"after.txt", b"abc", None).unwrap();
        assert_eq!(after_abort.data, b"abc");
        let starts = fs::read_to_string(fixture.root.join("starts.log")).unwrap();
        assert_eq!(starts.matches("START").count(), 2);

        let required = process_fixture("process-required", true);
        let error = required.converter.convert_to_git(b"bad-err.txt", b"abc", true).unwrap_err();
        assert_eq!(
            error,
            Error::Fatal(b"bad-err.txt: clean filter 'protocol' failed".to_vec())
        );
    }

    #[test]
    fn process_filter_delay_and_list_available_blobs() {
        let fixture = process_fixture("process-delay", true);
        let converter = &fixture.converter;
        let command = b"sh ./filter.sh";
        let meta = CheckoutMetadata::default();
        let first = converter
            .convert_to_worktree_delayed(b"slow-delay.txt", b"hello", Some(&meta), DelayState::CanDelay)
            .unwrap();
        assert!(first.delayed);
        assert!(first.data.is_empty());
        let available = converter.list_available_blobs(command);
        assert!(available.ok);
        assert_eq!(available.paths, vec![b"slow-delay.txt".to_vec()]);
        let retry = converter
            .convert_to_worktree_delayed(b"slow-delay.txt", b"", Some(&meta), DelayState::Retry)
            .unwrap();
        assert!(!retry.delayed);
        assert_eq!(retry.data, b"uryyb");
        let done = converter.list_available_blobs(command);
        assert!(done.ok);
        assert!(done.paths.is_empty());
        let headers = header_lines(&fixture.root);
        assert!(headers.iter().any(|line| line == "smudge slow-delay.txt ref= treeish= blob= can=1"));
        assert!(headers.iter().any(|line| line == "smudge slow-delay.txt ref= treeish= blob= can="));
    }

    #[test]
    fn invalid_process_filter_reports_handshake_failure() {
        let fixture = make_fixture(
            "process-invalid",
            "[filter \"protocol\"]\n\tprocess = cat\n\trequired = true\n",
            "*.txt filter=protocol\n",
        );
        let error = fixture.converter.convert_to_git(b"a.txt", b"x", true).unwrap_err();
        assert_eq!(error, Error::Fatal(b"a.txt: clean filter 'protocol' failed".to_vec()));
        let pending = fixture.converter.take_pending_notices();
        assert!(pending.iter().any(|notice| notice.level == NoticeLevel::Error
            && String::from_utf8_lossy(&notice.text).contains("expected git-filter-server")));

        let missing = make_fixture(
            "process-missing",
            "[filter \"protocol\"]\n\tprocess = /non existent/tool\n\trequired = true\n",
            "*.txt filter=protocol\n",
        );
        let error = missing.converter.convert_to_git(b"a.txt", b"x", true).unwrap_err();
        assert_eq!(error, Error::Fatal(b"a.txt: clean filter 'protocol' failed".to_vec()));
    }

    #[test]
    fn auto_crlf_does_not_convert_when_index_blob_has_crlf() {
        use crate::permissions::Sharing;
        use crate::repository::{Format, RefFormat, Repository};
        let fixture = make_fixture("index-crlf", "", "*.txt text=auto\n");
        let repository = Repository {
            git_dir: fixture.git_dir.clone(),
            common_dir: fixture.git_dir.clone(),
            work_tree: Some(fixture.root.clone()),
            format: Format {
                version: 0,
                hash: HashKind::Sha1,
                refs: RefFormat::Files,
                worktree_config: false,
                precious_objects: false,
                partial_clone: None,
                relative_worktrees: false,
            },
            config: fixture.config.clone(),
        };
        let basic = Converter::load(
            &fixture.environment,
            &fixture.config,
            Some(&fixture.root),
            Some(&fixture.git_dir),
        )
        .unwrap()
        .with_hash(HashKind::Sha1);
        let raw = b"line\r\n";
        assert_eq!(basic.convert_to_git(b"a.txt", raw, false).unwrap().data, b"line\n");

        let blob = b"line\r\n";
        let oid = object::hash_object(HashKind::Sha1, ObjectKind::Blob, blob).unwrap();
        fs::create_dir_all(fixture.git_dir.join("objects")).unwrap();
        crate::loose::write(
            &fixture.git_dir.join("objects"),
            Sharing::Umask,
            -1,
            ObjectKind::Blob,
            blob,
            oid,
        )
        .unwrap();
        let name = b"a.txt";
        let mut entry = Vec::new();
        for _ in 0..10 {
            entry.extend_from_slice(&0u32.to_be_bytes());
        }
        entry[24..28].copy_from_slice(&0o100644u32.to_be_bytes());
        entry[36..40].copy_from_slice(&(blob.len() as u32).to_be_bytes());
        entry.extend_from_slice(oid.as_raw());
        entry.extend_from_slice(&(name.len() as u16).to_be_bytes());
        entry.extend_from_slice(name);
        entry.push(0);
        while !entry.len().is_multiple_of(8) {
            entry.push(0);
        }
        let mut index = b"DIRC".to_vec();
        index.extend_from_slice(&2u32.to_be_bytes());
        index.extend_from_slice(&1u32.to_be_bytes());
        index.extend_from_slice(&entry);
        let mut hasher = HashKind::Sha1.hasher();
        hasher.update(&index);
        let checksum = hasher.finish().unwrap();
        index.extend_from_slice(checksum.as_raw());
        fs::write(fixture.git_dir.join("index"), index).unwrap();

        let converter = Converter::load(
            &fixture.environment,
            &fixture.config,
            Some(&fixture.root),
            Some(&fixture.git_dir),
        )
        .unwrap()
        .with_hash(HashKind::Sha1)
        .with_index(&repository, &fixture.root)
        .unwrap();
        assert_eq!(converter.convert_to_git(b"a.txt", raw, false).unwrap().data, b"line\r\n");
    }

    #[test]
    fn symlink_attributes_are_ignored_in_converter() {
        let fixture = make_fixture("symlink-attr", "", "");
        fs::remove_file(fixture.root.join(".gitattributes")).unwrap();
        fs::write(fixture.root.join("rules"), "*.txt text\n").unwrap();
        symlink(fixture.root.join("rules"), fixture.root.join(".gitattributes")).unwrap();
        let converted = fixture.converter.convert_to_git(b"a.txt", b"x\r\n", false).unwrap();
        assert_eq!(converted.data, b"x\r\n");
        assert_eq!(converted.notices.len(), 1);
        assert_eq!(converted.notices[0].level, NoticeLevel::Warning);
        assert!(
            String::from_utf8_lossy(&converted.notices[0].text)
                .starts_with("unable to access '.gitattributes': ")
        );
    }
}
