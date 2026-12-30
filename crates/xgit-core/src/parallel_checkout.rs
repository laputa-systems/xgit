//! Parallel checkout and the checkout--worker protocol.
//!
//! Ported from upstream `parallel-checkout.c`, `parallel-checkout.h` and
//! `builtin/checkout--worker.c`.

mod protocol;

use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Read, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Stdio};

use crate::attributes::Sources;
use crate::config::Config as GitConfig;
use crate::convert::{CheckoutMetadata, Converter};
use crate::entry::Checkout;
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::index::{Entry, Index, Stat, Trust};
use crate::object::ObjectKind;
use crate::odb::{Notices, Odb, ReadError};
use crate::oid::Oid;
use crate::pktline;
use crate::repository::Repository;
use crate::trace2;
use crate::tree::Mode;
use crate::{Error, Result};

#[doc(inline)]
pub use protocol::{RESULT_BASE_SIZE, RESULT_SIZE, STAT_SIZE};

/// Upstream `enum convert_crlf_action`: what the parent decided to do with line endings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrlfAction {
    Undefined,
    Binary,
    Text,
    TextInput,
    TextCrlf,
    Auto,
    AutoInput,
    AutoCrlf,
}

impl CrlfAction {
    fn wire(self) -> u32 {
        match self {
            Self::Undefined => 0,
            Self::Binary => 1,
            Self::Text => 2,
            Self::TextInput => 3,
            Self::TextCrlf => 4,
            Self::Auto => 5,
            Self::AutoInput => 6,
            Self::AutoCrlf => 7,
        }
    }

    fn from_wire(value: u32) -> Option<Self> {
        Some(match value {
            0 => Self::Undefined,
            1 => Self::Binary,
            2 => Self::Text,
            3 => Self::TextInput,
            4 => Self::TextCrlf,
            5 => Self::Auto,
            6 => Self::AutoInput,
            7 => Self::AutoCrlf,
            _ => return None,
        })
    }
}

/// Where an item of the parallel checkout queue stands, as the worker reports it. Upstream
/// `enum pc_item_status`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum PcItemStatus {
    Pending = 0,
    Written = 1,
    Collided = 2,
    Failed = 3,
}

/// One entry of the queue: what the parent sends and what the worker fills in.
#[derive(Clone, Debug)]
pub struct Item {
    /// Position in the parent's queue.
    pub id: usize,
    /// The blob to write.
    pub oid: Oid,
    /// The index mode, with its type and permission bits.
    pub ce_mode: u32,
    /// What the parent decided about line endings.
    pub crlf_action: CrlfAction,
    /// Whether `$Id$` is expanded.
    pub ident: bool,
    /// `working-tree-encoding`, absent when none is set.
    pub working_tree_encoding: Option<Vec<u8>>,
    /// Path from the worktree root.
    pub name: Vec<u8>,
    /// What the worker did with the item.
    pub status: PcItemStatus,
    /// The written file's `struct stat`, when [`PcItemStatus::Written`].
    pub stat: Option<Vec<u8>>,
}

/// The part of upstream `struct checkout` that writing a worker item reads.
#[derive(Clone, Debug, Default)]
pub struct WorkerState {
    pub base_dir: Vec<u8>,
    pub refresh_cache: bool,
}

/// Upstream `get_parallel_checkout_configs`: how many workers to use and how many entries
/// justify starting them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Configs {
    pub(crate) workers: i64,
    pub(crate) threshold: i64,
}

fn online_cpus() -> i64 {
    std::thread::available_parallelism().map_or(1, |count| i64::try_from(count.get()).unwrap_or(i64::MAX))
}

/// Upstream `get_parallel_checkout_configs`. `GIT_TEST_CHECKOUT_WORKERS` overrides the
/// settings and forces a threshold of zero.
pub(crate) fn configs(environment: &Environment, config: &GitConfig) -> Result<Configs> {
    let invalid_env = |value: &[u8]| {
        Error::fatal(message([
            &"invalid value for 'GIT_TEST_CHECKOUT_WORKERS': '" as _,
            &value as _,
            &"'" as _,
        ]))
    };
    if let Some(value) = environment.get("GIT_TEST_CHECKOUT_WORKERS").filter(|value| !value.as_bytes().is_empty()) {
        let text = value.as_bytes();
        let Some((parsed, at)) = crate::number::leading_decimal(text) else {
            return Err(invalid_env(text));
        };
        if at != text.len() {
            return Err(invalid_env(text));
        }
        let Ok(mut workers) = i32::try_from(parsed) else {
            return Err(invalid_env(text));
        };
        if workers < 1 {
            workers = i32::try_from(online_cpus()).unwrap_or(i32::MAX);
        }
        return Ok(Configs { workers: i64::from(workers), threshold: 0 });
    }
    let mut workers = config.integer("checkout.workers")?.unwrap_or(1);
    if workers < 1 {
        workers = online_cpus();
    }
    let threshold = config.integer("checkout.thresholdforparallelism")?.unwrap_or(100);
    Ok(Configs { workers, threshold })
}

/// Whether a call to the queue handled the entry or left it to sequential checkout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The entry was written or skipped by sequential checkout; the value is upstream
    /// `checkout_entry_ca`'s success.
    Sequential(bool),
    /// The entry was queued and will be written when the queue runs.
    Enqueued,
}

/// What running a queue wrote and whether anything failed. Upstream `handle_results` and
/// `write_items_sequentially`.
#[derive(Clone, Debug, Default)]
pub(crate) struct Run {
    /// Paths written, for callers that report how many paths were updated.
    pub(crate) written: Vec<Vec<u8>>,
    /// Whether an entry failed or was left pending.
    pub(crate) failed: bool,
}

struct Queued {
    item: Item,
    entry: Entry,
    result_stat: Option<Stat>,
}

/// The parent side of parallel checkout: entries eligible for the workers wait here until
/// `run`, which writes them in workers or in this process. Upstream `struct parallel_checkout`.
pub(crate) struct ParallelCheckout<'a> {
    items: Vec<Queued>,
    converter: Converter,
    repository: &'a Repository,
    environment: Environment,
    odb: &'a Odb,
    notices: Notices,
}

impl<'a> ParallelCheckout<'a> {
    /// Starts accepting entries. Upstream `init_parallel_checkout`.
    pub(crate) fn new(repository: &'a Repository, environment: &'a Environment, odb: &'a Odb) -> Result<Self> {
        let converter = Converter::load(environment, &repository.config, Some(repository), odb.notices())?;
        Ok(Self {
            items: Vec::new(),
            converter,
            repository,
            environment: environment.clone(),
            odb,
            notices: odb.notices().clone(),
        })
    }

    /// Upstream `is_eligible_for_parallel_checkout`, with a driver always kept out of the
    /// queue since the worker does not apply external filters.
    fn eligible(&self, entry: &Entry, index: &Index) -> Result<bool> {
        if !matches!(entry.mode, Mode::FILE | Mode::EXECUTABLE) {
            return Ok(false);
        }
        let Some(size) = protocol::fixed_size().checked_add(entry.path.len()) else {
            return Ok(false);
        };
        if size > pktline::MAX_DATA {
            return Ok(false);
        }
        let sources = Sources { repository: Some(self.repository), odb: Some(self.odb), index: Some(index) };
        Ok(!self.converter.checkout_conversion(sources, &entry.path)?.filter)
    }

    /// Upstream `enqueue_checkout` reached from `checkout_entry_ca`: an eligible entry goes
    /// through the checks that come before writing, then waits in the queue; anything else is
    /// left to [`Checkout::checkout_entry`].
    pub(crate) fn checkout_entry(
        &mut self,
        checkout: &mut Checkout<'a>,
        index: &mut Index,
        entry: &Entry,
    ) -> Result<Outcome> {
        if !self.eligible(entry, index)? {
            return Ok(Outcome::Sequential(checkout.checkout_entry(index, entry, None)?));
        }
        let base_dir_len = checkout.base_dir.len();
        let mut path = Vec::with_capacity(base_dir_len + entry.path.len());
        path.extend_from_slice(&checkout.base_dir);
        path.extend_from_slice(&entry.path);
        match check_path(&path, base_dir_len) {
            Ok(meta) => {
                let mut probe = entry.clone();
                probe.skip_worktree = false;
                let changed = !checkout.worktree().matches(index, &probe, &meta, Trust::Files)?;
                if !changed {
                    return Ok(Outcome::Sequential(true));
                }
                if !checkout.force || checkout.clone {
                    return Ok(Outcome::Sequential(checkout.checkout_entry(index, entry, None)?));
                }
                if meta.is_dir() {
                    if entry.mode == Mode::GITLINK {
                        return Ok(Outcome::Sequential(true));
                    }
                    remove_subtree(Path::new(os_str(&path)))?;
                } else if let Err(error) = fs::remove_file(Path::new(os_str(&path)))
                    && error.kind() != std::io::ErrorKind::NotFound
                {
                    let reason = errno_text(&error);
                    self.notices.error(message([
                        &"unable to unlink old '" as _,
                        &path as _,
                        &"': " as _,
                        &reason.as_str() as _,
                    ]));
                    return Ok(Outcome::Sequential(false));
                }
            }
            Err(_) => {
                if checkout.not_new {
                    return Ok(Outcome::Sequential(true));
                }
            }
        }
        create_directories(&path, base_dir_len, checkout.force, &self.notices)?;
        let id = self.items.len();
        self.items.push(Queued {
            item: Item {
                id,
                oid: entry.oid,
                ce_mode: u32::from(entry.mode.bits()),
                crlf_action: CrlfAction::Undefined,
                ident: false,
                working_tree_encoding: None,
                name: entry.path.clone(),
                status: PcItemStatus::Pending,
                stat: None,
            },
            entry: entry.clone(),
            result_stat: None,
        });
        Ok(Outcome::Enqueued)
    }

    /// Upstream `run_parallel_checkout`. Writes the queue, either in this process or by
    /// child `checkout--worker` processes, then stores the results in the index.
    pub(crate) fn run(mut self, checkout: &mut Checkout<'a>, index: &mut Index, configs: &Configs) -> Result<Run> {
        let count = self.items.len();
        let num_workers = usize::try_from(configs.workers.max(0)).unwrap_or(usize::MAX).min(count);
        if num_workers <= 1 || (count as i64) < configs.threshold {
            self.write_items_sequentially(checkout)?;
        } else {
            self.run_workers(checkout, num_workers)?;
        }
        self.handle_results(checkout, index)
    }

    fn write_items_sequentially(&mut self, checkout: &Checkout<'a>) -> Result<()> {
        let state = WorkerState { base_dir: checkout.base_dir.clone(), refresh_cache: checkout.refresh_cache };
        for queued in &mut self.items {
            write_pc_item(&mut queued.item, &state, self.repository, self.odb, &self.converter)?;
            if queued.item.status == PcItemStatus::Written
                && let Some(bytes) = queued.item.stat.as_deref()
            {
                queued.result_stat = Some(protocol::decode_stat(bytes)?);
            }
        }
        Ok(())
    }

    fn run_workers(&mut self, checkout: &Checkout<'a>, num_workers: usize) -> Result<()> {
        let exe = crate::run_command::git_executable()
            .map_err(|error| Error::fatal(format!("cannot locate git: {error}")))?;
        let mut workers = Vec::with_capacity(num_workers);
        for _ in 0..num_workers {
            let mut arguments: Vec<OsString> = vec![OsString::from("checkout--worker")];
            if !checkout.base_dir.is_empty() {
                let mut prefix = b"--prefix=".to_vec();
                prefix.extend_from_slice(&checkout.base_dir);
                arguments.push(OsStr::from_bytes(&prefix).to_os_string());
            }
            let trace = trace2::child_start(&trace2::ChildCommand {
                class: None,
                hook: None,
                directory: None,
                git: true,
                shell: false,
                arguments: &arguments,
            });
            let mut command = self.environment.command(&exe);
            command.args(&arguments);
            command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
            let mut child = match command.spawn() {
                Ok(child) => child,
                Err(_) => {
                    trace.exit(None, -1);
                    return Err(Error::fatal("failed to spawn checkout worker"));
                }
            };
            workers.push(Worker {
                stdin: child.stdin.take(),
                stdout: child.stdout.take(),
                child,
                trace,
                next: 0,
                remaining: 0,
                finished: false,
            });
        }
        let base_size = self.items.len() / num_workers;
        let extra = self.items.len() % num_workers;
        let mut at = 0_usize;
        for (i, worker) in workers.iter_mut().enumerate() {
            let size = base_size + usize::from(i < extra);
            let mut stdin = BufWriter::new(
                worker.stdin.take().ok_or_else(|| Error::fatal("checkout worker has no input pipe"))?,
            );
            for index in at..at + size {
                let data = protocol::encode_item(&self.items[index].item);
                pktline::write(&mut stdin, &data).map_err(|error| Error::fatal(error.message()))?;
            }
            pktline::write_flush(&mut stdin).map_err(|error| {
                Error::fatal(format!("write failure on worker input: {}", errno_text(&error)))
            })?;
            stdin.flush().map_err(|error| {
                Error::fatal(format!("write failure on worker input: {}", errno_text(&error)))
            })?;
            drop(stdin);
            worker.next = at;
            worker.remaining = size;
            at += size;
        }
        for worker in &mut workers {
            let mut stdout = worker
                .stdout
                .take()
                .ok_or_else(|| Error::fatal("checkout worker has no output pipe"))?;
            loop {
                match pktline::read(&mut stdout) {
                    Ok(pktline::Packet::Data(data)) => {
                        let (id, status, stat) = protocol::decode_result(&data)?;
                        if worker.remaining == 0 {
                            return Err(Error::fatal("BUG: received result from supposedly finished checkout worker"));
                        }
                        if id != worker.next {
                            return Err(Error::fatal(format!(
                                "BUG: unexpected item id from checkout worker (got {id}, exp {})",
                                worker.next
                            )));
                        }
                        worker.next += 1;
                        worker.remaining -= 1;
                        let queued = self
                            .items
                            .get_mut(id)
                            .ok_or_else(|| Error::fatal("BUG: checkout worker named an unknown item"))?;
                        queued.item.status = status;
                        queued.result_stat = stat;
                    }
                    Ok(pktline::Packet::Flush) => break,
                    Ok(pktline::Packet::Delim | pktline::Packet::ResponseEnd) => {
                        return Err(Error::fatal("BUG: unexpected packet from checkout worker"));
                    }
                    Err(error) => {
                        return Err(Error::fatal(message([
                            &"BUG: checkout worker packet_read() failed: " as _,
                            &error.message() as _,
                        ])));
                    }
                }
            }
            if worker.remaining != 0 {
                return Err(Error::fatal("BUG: checkout worker finished with pending items"));
            }
            let status = worker.child.wait().map_err(|error| Error::fatal(format!("waitpid failed: {error}")))?;
            let code = status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or_default());
            worker.trace.exit(Some(worker.child.id()), code);
            worker.finished = true;
            if code > 128 {
                self.notices.error(format!("checkout worker died of signal {}", code - 128));
            }
        }
        Ok(())
    }

    /// Upstream `handle_results`. Written entries first get their stat data so collision
    /// detection can find them; collided entries are retried sequentially.
    fn handle_results(&mut self, checkout: &mut Checkout<'a>, index: &mut Index) -> Result<Run> {
        let settings = checkout.worktree().settings().clone();
        if checkout.refresh_cache {
            for queued in &self.items {
                if queued.item.status == PcItemStatus::Written
                    && let Some(stat) = queued.result_stat
                {
                    index.record_written_stat(&queued.entry, stat, &settings);
                }
            }
        }
        let mut run = Run::default();
        let mut have_pending = false;
        for queued in &self.items {
            match queued.item.status {
                PcItemStatus::Written => run.written.push(queued.entry.path.clone()),
                PcItemStatus::Collided => {
                    if checkout.checkout_entry(index, &queued.entry, None)? {
                        run.written.push(queued.entry.path.clone());
                    } else {
                        run.failed = true;
                    }
                }
                PcItemStatus::Pending => {
                    have_pending = true;
                    run.failed = true;
                }
                PcItemStatus::Failed => run.failed = true,
            }
        }
        if have_pending {
            self.notices.error("parallel checkout finished with pending entries");
        }
        Ok(run)
    }
}

struct Worker {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    trace: trace2::Child,
    /// The next item id this worker must report.
    next: usize,
    remaining: usize,
    finished: bool,
}

impl Drop for Worker {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Upstream `check_path`: refuses to follow symlinks on the way to `path`.
fn check_path(path: &[u8], skiplen: usize) -> std::io::Result<std::fs::Metadata> {
    let slash = path.iter().rposition(|&byte| byte == b'/');
    let prefix_len = slash.unwrap_or(0);
    if !has_dirs_only_path(&path[..prefix_len], prefix_len, skiplen) {
        return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
    }
    fs::symlink_metadata(Path::new(os_str(path)))
}

/// Upstream `create_directories`.
fn create_directories(path: &[u8], base_dir_len: usize, force: bool, notices: &Notices) -> Result<()> {
    for (at, &byte) in path.iter().enumerate() {
        if byte != b'/' || at == 0 {
            continue;
        }
        let prefix = &path[..at];
        if has_dirs_only_path(prefix, prefix.len(), base_dir_len) {
            continue;
        }
        let directory = Path::new(os_str(prefix));
        match fs::create_dir(directory) {
            Ok(()) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && force => {
                if let Err(remove_error) = fs::remove_file(directory)
                    && remove_error.kind() != std::io::ErrorKind::NotFound
                {
                    let reason = errno_text(&remove_error);
                    notices.warning(message([
                        &"unable to unlink '" as _,
                        &prefix as _,
                        &"': " as _,
                        &reason.as_str() as _,
                    ]));
                    return Err(Error::io("cannot create directory at", directory, &remove_error));
                }
                fs::create_dir(directory)
                    .map_err(|error| Error::io("cannot create directory at", directory, &error))?;
            }
            Err(error) => return Err(Error::io("cannot create directory at", directory, &error)),
        }
    }
    Ok(())
}

/// Upstream `remove_subtree`.
fn remove_subtree(path: &Path) -> Result<()> {
    let entries = fs::read_dir(path).map_err(|error| Error::io("cannot opendir", path, &error))?;
    for entry in entries {
        let entry = entry.map_err(|error| Error::io("cannot read directory", path, &error))?;
        let child = entry.path();
        let meta = fs::symlink_metadata(&child).map_err(|error| Error::io("cannot lstat", &child, &error))?;
        if meta.is_dir() {
            remove_subtree(&child)?;
        } else {
            fs::remove_file(&child).map_err(|error| Error::io("cannot unlink", &child, &error))?;
        }
    }
    fs::remove_dir(path).map_err(|error| Error::io("cannot rmdir", path, &error))
}

/// Runs the worker dialogue on one stream pair: reads items until a flush, writes each one,
/// answers every item as it is done, and ends with a flush. Upstream `worker_loop`.
pub fn worker_loop<I: Read + ?Sized, O: Write + ?Sized>(
    mut input: &mut I,
    mut output: &mut O,
    state: &WorkerState,
    repository: &Repository,
    odb: &Odb,
    converter: &Converter,
) -> Result<()> {
    let mut items: Vec<Item> = Vec::new();
    loop {
        match pktline::read(&mut input) {
            Ok(pktline::Packet::Data(data)) => items.push(protocol::parse_item(&data)?),
            Ok(pktline::Packet::Flush | pktline::Packet::Delim | pktline::Packet::ResponseEnd) => break,
            Err(error) => {
                return Err(Error::fatal(message([
                    &"BUG: checkout worker packet_read() failed: " as _,
                    &error.message() as _,
                ])));
            }
        }
    }
    for item in &mut items {
        write_pc_item(item, state, repository, odb, converter)?;
        let payload = protocol::result_payload(item.id, item.status, item.stat.as_deref())?;
        pktline::write(&mut output, &payload).map_err(|error| Error::fatal(error.message()))?;
        write_flush_now(&mut output)?;
    }
    pktline::write_flush(&mut output).map_err(|error| Error::fatal(format!("write failure on standard output: {}", errno_text(&error))))?;
    write_flush_now(output)
}

fn write_flush_now<O: Write + ?Sized>(output: &mut O) -> Result<()> {
    output
        .flush()
        .map_err(|error| Error::fatal(format!("write failure on standard output: {}", errno_text(&error))))
}

/// Writes one checked-out entry the way a worker does. Upstream `write_pc_item`.
pub fn write_pc_item(
    item: &mut Item,
    state: &WorkerState,
    repository: &Repository,
    odb: &Odb,
    converter: &Converter,
) -> Result<()> {
    item.status = PcItemStatus::Pending;
    let mode = if item.ce_mode & 0o100 != 0 { 0o777 } else { 0o666 };
    let mut path = Vec::with_capacity(state.base_dir.len() + item.name.len());
    path.extend_from_slice(&state.base_dir);
    path.extend_from_slice(&item.name);

    if let Some(separator) = path.iter().rposition(|&byte| byte == b'/')
        && !has_dirs_only_path(&path, separator, state.base_dir.len())
    {
        item.status = PcItemStatus::Collided;
        trace2::data("pcheckout", None, "collision/dirname", &path);
        return Ok(());
    }

    let opened = OpenOptions::new().write(true).create_new(true).mode(mode).open(Path::new(os_str(&path)));
    let mut file = match opened {
        Ok(file) => file,
        Err(error) if matches!(error.raw_os_error(), Some(libc::EEXIST) | Some(libc::EISDIR)) => {
            item.status = PcItemStatus::Collided;
            trace2::data("pcheckout", None, "collision/basename", &path);
            return Ok(());
        }
        Err(error) => {
            odb.notices()
                .error(message([&"failed to open file '" as _, &path as _, &"': " as _, &errno_text(&error) as _]));
            item.status = PcItemStatus::Failed;
            return Ok(());
        }
    };

    let Some(blob) = read_blob(item, odb) else {
        drop(file);
        let _ = fs::remove_file(Path::new(os_str(&path)));
        item.status = PcItemStatus::Failed;
        return Ok(());
    };
    let sources = Sources { repository: Some(repository), odb: Some(odb), index: None };
    let data = match converter.convert_to_worktree(sources, &item.name, blob, &CheckoutMetadata::default()) {
        Ok(data) => data,
        Err(error) => {
            let reason = match error {
                Error::Fatal(text) | Error::Failed { message: text, .. } | Error::Unsupported(text) => text,
                other => format!("exit status {}", other.status()).into_bytes(),
            };
            odb.notices().error(message([
                &"unable to convert file '" as _,
                &path as _,
                &"': " as _,
                &reason as _,
            ]));
            drop(file);
            let _ = fs::remove_file(Path::new(os_str(&path)));
            item.status = PcItemStatus::Failed;
            return Ok(());
        }
    };
    if let Err(error) = file.write_all(&data) {
        let _ = error;
        odb.notices().error(message([&"unable to write file '" as _, &path as _, &"'" as _]));
        drop(file);
        let _ = fs::remove_file(Path::new(os_str(&path)));
        item.status = PcItemStatus::Failed;
        return Ok(());
    }
    let fstat = if state.refresh_cache && state.base_dir.is_empty() { file.metadata().ok() } else { None };
    drop(file);

    let meta = match fstat {
        Some(meta) => Some(meta),
        None if state.refresh_cache => match fs::symlink_metadata(Path::new(os_str(&path))) {
            Ok(meta) => Some(meta),
            Err(error) => {
                odb.notices().error(message([
                    &"unable to stat just-written file '" as _,
                    &path as _,
                    &"': " as _,
                    &errno_text(&error) as _,
                ]));
                item.status = PcItemStatus::Failed;
                return Ok(());
            }
        },
        None => None,
    };
    item.stat = Some(meta.map_or_else(|| vec![0; STAT_SIZE], |meta| protocol::encode_stat(&meta)));
    item.status = PcItemStatus::Written;
    Ok(())
}

fn read_blob(item: &Item, odb: &Odb) -> Option<Vec<u8>> {
    match odb.read(&item.oid) {
        Ok(Some(object)) if object.kind == ObjectKind::Blob => Some(object.data),
        Ok(_) | Err(ReadError::Corrupt(_)) => {
            report_cannot_read(item, odb);
            None
        }
        Err(ReadError::Failed(_)) => {
            report_cannot_read(item, odb);
            None
        }
    }
}

fn report_cannot_read(item: &Item, odb: &Odb) {
    let hex = item.oid.to_string();
    odb.notices().error(message([
        &"cannot read object " as _,
        &hex.as_str() as _,
        &" '" as _,
        &item.name as _,
        &"'" as _,
    ]));
}

fn os_str(bytes: &[u8]) -> &OsStr {
    OsStr::from_bytes(bytes)
}

/// Whether all components of `name[..len]` exist as directories. The first `prefix_len` bytes
/// are checked with `stat`, the rest with `lstat`. Upstream `has_dirs_only_path`.
fn has_dirs_only_path(name: &[u8], len: usize, prefix_len: usize) -> bool {
    if len == 0 {
        return true;
    }
    let mut match_len = 0_usize;
    while match_len < len {
        loop {
            match_len += 1;
            if !(match_len < len && name[match_len] != b'/') {
                break;
            }
        }
        let component = &name[..match_len];
        let meta = if match_len <= prefix_len {
            fs::metadata(Path::new(os_str(component)))
        } else {
            fs::symlink_metadata(Path::new(os_str(component)))
        };
        match meta {
            Ok(meta) if meta.is_dir() => {
                if match_len >= len {
                    return true;
                }
            }
            _ => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directories_check_every_component() {
        assert!(has_dirs_only_path(b"", 0, 0));
        let absent = b"/nonexistent-for-xgit-check";
        assert!(!has_dirs_only_path(absent, absent.len(), 0));
    }

    #[test]
    fn result_base_has_the_fields_before_stat() {
        assert_eq!(RESULT_BASE_SIZE % 8, 0);
        assert_eq!(RESULT_SIZE, RESULT_BASE_SIZE + STAT_SIZE);
    }
}
