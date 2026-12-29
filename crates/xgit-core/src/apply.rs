//! Applying unified patches to files and the index, ported from upstream `apply.c`.

mod hunk;
mod parse;
mod whitespace;
mod worktree;

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};

use crate::attributes::{Attributes, Sources};
use crate::config::Config;
use crate::convert::Converter;
use crate::environment::Environment;
use crate::index::{Index, WritePolicy};
use crate::lockfile::Lock;
use crate::object::ObjectKind;
use crate::odb::Odb;
use crate::oid::{HashKind, Oid};
use crate::quote::quote_c_style;
use crate::repository::Repository;
use crate::{Error, Result};

use parse::Patch;

const MAX_APPLY_SIZE: usize = 1024 * 1024 * 1023;
const SLOP: usize = 16;

/// How whitespace errors in added and modified lines are handled. Upstream `apply_ws_error_action`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WsErrorAction {
    NoWarn,
    Warn,
    Die,
    Correct,
}

/// How whitespace differences in context lines are matched. Upstream `apply_ws_ignore`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WsIgnoreAction {
    None,
    Change,
}

/// What a patch may do, as parsed from the command line.
#[derive(Clone, Debug)]
pub struct Options {
    pub cached: bool,
    pub stat: bool,
    pub numstat: bool,
    pub summary: bool,
    pub check: bool,
    pub index: bool,
    pub intent_to_add: bool,
    pub reverse: bool,
    pub allow_empty: bool,
    pub threeway: bool,
    pub reject: bool,
    pub no_add: bool,
    /// `--apply`: apply even when a mode such as `--stat` was given.
    pub force_apply: bool,
    pub unsafe_paths: bool,
    pub unidiff_zero: bool,
    pub allow_overlap: bool,
    pub inaccurate_eof: bool,
    pub recount: bool,
    pub whitespace: Option<Vec<u8>>,
    /// `Some(true)` for `--ignore-space-change`, `Some(false)` for `--no-ignore-space-change`.
    pub ignore_whitespace: Option<bool>,
    pub directory: Vec<u8>,
    pub p_value: Option<usize>,
    pub context: Option<u32>,
    pub line_termination: u8,
    /// Already resolved against the prefix, like upstream `OPT_FILENAME`.
    pub fake_ancestor: Option<Vec<u8>>,
    /// `--exclude` and `--include`, in command-line order: pattern and whether it excludes.
    pub limits: Vec<(Vec<u8>, bool)>,
    pub has_include: bool,
    /// Zero for none, else the `xmerge::Favor` value as upstream `merge_variant`.
    pub merge_variant: u8,
    pub verbosity: i8,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            cached: false,
            stat: false,
            numstat: false,
            summary: false,
            check: false,
            index: false,
            intent_to_add: false,
            reverse: false,
            allow_empty: false,
            threeway: false,
            reject: false,
            no_add: false,
            force_apply: false,
            unsafe_paths: false,
            unidiff_zero: false,
            allow_overlap: false,
            inaccurate_eof: false,
            recount: false,
            whitespace: None,
            ignore_whitespace: None,
            directory: Vec::new(),
            p_value: None,
            context: None,
            line_termination: b'\n',
            fake_ancestor: None,
            limits: Vec::new(),
            has_include: false,
            merge_variant: 0,
            verbosity: 0,
        }
    }
}

/// Everything one invocation needs besides the patch arguments.
pub struct Run<'a> {
    pub environment: &'a Environment,
    pub repository: Option<&'a Repository>,
    pub odb: Option<&'a Odb>,
    pub config: &'a Config,
    /// Current directory from the worktree root, with a trailing slash; empty outside.
    pub prefix: &'a [u8],
    /// The current directory as the index path and rerere expect it.
    pub directory: &'a Path,
    pub options: Options,
    pub arguments: Vec<Vec<u8>>,
    pub stdin: &'a mut dyn Read,
    pub stdout: &'a mut dyn Write,
    pub stderr: &'a mut dyn Write,
}

/// One entry of the filename table. Upstream stores a `struct patch *` or one of two sentinels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FnEntry {
    Patch(usize),
    ToBeDeleted,
    WasDeleted,
}

pub(crate) struct State<'a> {
    pub(crate) environment: &'a Environment,
    pub(crate) repository: Option<&'a Repository>,
    pub(crate) odb: Option<&'a Odb>,
    pub(crate) config: &'a Config,
    pub(crate) directory: &'a Path,
    pub(crate) prefix: Vec<u8>,
    pub(crate) hash: HashKind,
    pub(crate) stdin: &'a mut dyn Read,
    pub(crate) stdout: &'a mut dyn Write,
    pub(crate) stderr: &'a mut dyn Write,
    pub(crate) attributes: Option<Attributes>,
    pub(crate) converter: Option<Converter>,
    pub(crate) index: Option<Index>,
    pub(crate) lock: Option<Lock>,
    pub(crate) index_path: PathBuf,
    pub(crate) original_cwd: Option<Vec<u8>>,

    pub(crate) apply: bool,
    pub(crate) cached: bool,
    pub(crate) check: bool,
    pub(crate) check_index: bool,
    pub(crate) update_index: bool,
    pub(crate) ita_only: bool,
    pub(crate) diffstat: bool,
    pub(crate) numstat: bool,
    pub(crate) summary: bool,
    pub(crate) allow_overlap: bool,
    pub(crate) apply_in_reverse: bool,
    pub(crate) apply_with_reject: bool,
    pub(crate) no_add: bool,
    pub(crate) threeway: bool,
    pub(crate) unidiff_zero: bool,
    pub(crate) unsafe_paths: bool,
    pub(crate) allow_empty: bool,
    pub(crate) merge_variant: u8,
    pub(crate) verbosity: i8,
    pub(crate) fake_ancestor: Option<Vec<u8>>,
    pub(crate) patch_input_file: Vec<u8>,
    pub(crate) line_termination: u8,
    pub(crate) root: Vec<u8>,
    pub(crate) p_value: usize,
    pub(crate) p_value_known: bool,
    pub(crate) p_context: u32,
    pub(crate) limits: Vec<(Vec<u8>, bool)>,
    pub(crate) has_include: bool,
    pub(crate) linenr: usize,
    pub(crate) removed_symlinks: HashSet<Vec<u8>>,
    pub(crate) kept_symlinks: HashSet<Vec<u8>>,
    pub(crate) max_change: usize,
    pub(crate) max_len: usize,
    pub(crate) fn_table: HashMap<Vec<u8>, FnEntry>,
    pub(crate) ws_error_action: WsErrorAction,
    pub(crate) ws_ignore_action: WsIgnoreAction,
    pub(crate) whitespace_option: Option<Vec<u8>>,
    pub(crate) whitespace_error: usize,
    pub(crate) squelch_whitespace_errors: usize,
    pub(crate) applied_after_fixing_ws: usize,
    pub(crate) config_ws_rule: u32,
    pub(crate) config_has_default_whitespace: bool,
    pub(crate) inaccurate_eof: bool,
    pub(crate) recount: bool,
}

fn concat(parts: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for part in parts {
        out.extend_from_slice(part);
    }
    out
}

fn num(value: impl std::fmt::Display) -> Vec<u8> {
    value.to_string().into_bytes()
}

impl<'a> State<'a> {
    pub(crate) fn error(&mut self, msg: &[u8]) {
        if self.verbosity > -1 {
            let _ = self.stderr.write_all(&concat(&[b"error: ", msg, b"\n"]));
        }
    }

    pub(crate) fn warning(&mut self, msg: &[u8]) {
        if self.verbosity > -1 {
            let _ = self.stderr.write_all(&concat(&[b"warning: ", msg, b"\n"]));
        }
    }

    pub(crate) fn plain_err(&mut self, text: &[u8]) {
        let _ = self.stderr.write_all(text);
    }

    /// Upstream `say_patch_name`: the quoted old and new names joined for a rename.
    pub(crate) fn say_patch_name(&mut self, fmt_before: &[u8], fmt_after: &[u8], patch: &Patch) {
        let mut text = fmt_before.to_vec();
        if let (Some(old), Some(new)) = (patch.old_name.as_deref(), patch.new_name.as_deref())
            && old != new
        {
            quote_c_style(old, false, &mut text);
            text.extend_from_slice(b" => ");
            quote_c_style(new, false, &mut text);
        } else {
            let name = patch.new_name.as_deref().or(patch.old_name.as_deref());
            if let Some(name) = name {
                quote_c_style(name, false, &mut text);
            }
        }
        text.extend_from_slice(fmt_after);
        text.push(b'\n');
        self.plain_err(&text);
    }

    pub(crate) fn say_checking(&mut self, patch: &Patch) {
        self.say_patch_name(b"Checking patch ", b"...", patch);
    }

    pub(crate) fn say_skipped(&mut self, patch: &Patch) {
        self.say_patch_name(b"Skipped patch '", b"'", patch);
    }

    pub(crate) fn sources(&self) -> Sources<'_> {
        Sources { repository: self.repository, odb: self.odb, index: self.index.as_ref() }
    }

    pub(crate) fn whitespace_rule(&self, path: &[u8]) -> Result<u32> {
        whitespace::rule_for(
            self.attributes.as_ref(),
            self.sources(),
            path,
            self.config_ws_rule,
        )
    }

    pub(crate) fn marker_size(&self, path: &[u8]) -> usize {
        whitespace::marker_size(self.attributes.as_ref(), self.sources(), path)
    }

    pub(crate) fn reload_attributes(&mut self) -> Result<()> {
        let work_tree = self.repository.and_then(|repository| repository.work_tree.as_deref());
        let common_dir = self.repository.map(|repository| repository.common_dir.as_path());
        let notices = self.odb.as_ref().map_or_else(crate::odb::Notices::default, |odb| odb.notices().clone());
        self.attributes = Some(Attributes::load(self.environment, self.config, work_tree, common_dir)?);
        self.converter = Some(Converter::load(
            self.environment,
            self.config,
            self.repository,
            &notices,
        )?);
        Ok(())
    }

    pub(crate) fn write_blob(&self, data: &[u8]) -> Result<Oid> {
        let odb = self
            .odb
            .ok_or_else(|| Error::unsupported("writing objects outside a repository"))?;
        let writer = crate::loose::Writer::open(odb, self.config, self.environment)?;
        writer.write(ObjectKind::Blob, data, || Error::fatal("unable to write blob"))
    }
}

fn parse_whitespace_option(state: &mut State<'_>, option: Option<&[u8]>) -> i32 {
    let Some(option) = option else {
        state.ws_error_action = WsErrorAction::Warn;
        return 0;
    };
    match option {
        b"warn" => state.ws_error_action = WsErrorAction::Warn,
        b"nowarn" => state.ws_error_action = WsErrorAction::NoWarn,
        b"error" => state.ws_error_action = WsErrorAction::Die,
        b"error-all" => {
            state.ws_error_action = WsErrorAction::Die;
            state.squelch_whitespace_errors = 0;
        }
        b"strip" | b"fix" => state.ws_error_action = WsErrorAction::Correct,
        _ => {
            let msg = concat(&[b"unrecognized whitespace option '", option, b"'"]);
            state.error(&msg);
            return -1;
        }
    }
    0
}

fn parse_ignorewhitespace_option(state: &mut State<'_>, option: &[u8]) -> i32 {
    match option {
        b"no" | b"false" | b"never" | b"none" => state.ws_ignore_action = WsIgnoreAction::None,
        b"change" => state.ws_ignore_action = WsIgnoreAction::Change,
        _ => {
            let msg = concat(&[b"unrecognized whitespace ignore option '", option, b"'"]);
            state.error(&msg);
            return -1;
        }
    }
    0
}

fn check_apply_state(state: &mut State<'_>, force_apply: bool) -> i32 {
    let is_not_gitdir = state.repository.is_none();
    if state.apply_with_reject && state.threeway {
        state.error(b"options '--reject' and '--3way' cannot be used together");
        return -1;
    }
    if state.threeway {
        if is_not_gitdir {
            state.error(b"'--3way' outside a repository");
            return -1;
        }
        state.check_index = true;
    }
    if state.apply_with_reject {
        state.apply = true;
        if state.verbosity == 0 {
            state.verbosity = 1;
        }
    }
    if !force_apply
        && (state.diffstat || state.numstat || state.summary || state.check || state.fake_ancestor.is_some())
    {
        state.apply = false;
    }
    if state.check_index && is_not_gitdir {
        state.error(b"'--index' outside a repository");
        return -1;
    }
    if state.cached {
        if is_not_gitdir {
            state.error(b"'--cached' outside a repository");
            return -1;
        }
        state.check_index = true;
    }
    if state.ita_only && (state.check_index || is_not_gitdir) {
        state.ita_only = false;
    }
    if state.check_index {
        state.unsafe_paths = false;
    }
    0
}

fn set_default_whitespace_mode(state: &mut State<'_>) {
    if state.whitespace_option.is_none() && !state.config_has_default_whitespace {
        state.ws_error_action = if state.apply { WsErrorAction::Warn } else { WsErrorAction::NoWarn };
    }
}

fn read_patch_file(read: &mut dyn Read, err: &mut dyn Write) -> Result<Option<Vec<u8>>> {
    let mut data = Vec::new();
    let mut chunk = [0u8; 65536];
    loop {
        match read.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => {
                data.extend_from_slice(&chunk[..count]);
                if data.len() >= MAX_APPLY_SIZE {
                    let _ = err.write_all(b"error: patch too large\n");
                    return Ok(None);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                let _ = err.write_all(
                    concat(&[b"error: failed to read patch: ", crate::error::errno_text(&error).as_bytes(), b"\n"])
                        .as_slice(),
                );
                return Ok(None);
            }
        }
    }
    if data.len() > MAX_APPLY_SIZE {
        let _ = err.write_all(b"error: patch too large\n");
        return Ok(None);
    }
    data.extend_from_slice(&[0u8; SLOP]);
    Ok(Some(data))
}

pub fn run(run: Run<'_>) -> Result<u8> {
    let hash = run.repository.map_or(HashKind::Sha1, |repository| repository.format.hash);
    let index_path = match run.repository {
        Some(repository) => Index::path(repository, run.environment, run.directory),
        None => PathBuf::new(),
    };
    let work_tree = run.repository.and_then(|repository| repository.work_tree.as_deref());
    let common_dir = run.repository.map(|repository| repository.common_dir.as_path());
    let notices = run.odb.map_or_else(crate::odb::Notices::default, |odb| odb.notices().clone());
    let attributes = if run.repository.is_some() || run.options.directory.is_empty() {
        Some(Attributes::load(run.environment, run.config, work_tree, common_dir)?)
    } else {
        None
    };
    let converter = Some(Converter::load(run.environment, run.config, run.repository, &notices)?);
    let config_ws_rule = whitespace::config_rule(run.config)?;
    let options = run.options;
    let prefix = run.prefix.to_vec();
    let arguments = run.arguments;
    let config_has_default_whitespace = run.config.string("apply.whitespace")?.is_some();
    let default_whitespace = run.config.string("apply.whitespace")?.map(<[u8]>::to_vec);
    let default_ignore_whitespace =
        run.config.string("apply.ignorewhitespace")?.map(<[u8]>::to_vec);
    let original_cwd = run.repository.and_then(|repository| repository.original_cwd(run.environment));

    let mut state = State {
        environment: run.environment,
        repository: run.repository,
        odb: run.odb,
        config: run.config,
        directory: run.directory,
        prefix,
        hash,
        stdin: run.stdin,
        stdout: run.stdout,
        stderr: run.stderr,
        attributes,
        converter,
        index: None,
        lock: None,
        index_path,
        original_cwd,
        apply: true,
        cached: options.cached,
        check: options.check,
        check_index: options.index,
        update_index: false,
        ita_only: options.intent_to_add,
        diffstat: options.stat,
        numstat: options.numstat,
        summary: options.summary,
        allow_overlap: options.allow_overlap,
        apply_in_reverse: options.reverse,
        apply_with_reject: options.reject,
        no_add: options.no_add,
        threeway: options.threeway,
        unidiff_zero: options.unidiff_zero,
        unsafe_paths: options.unsafe_paths,
        allow_empty: options.allow_empty,
        merge_variant: options.merge_variant,
        verbosity: options.verbosity,
        fake_ancestor: options.fake_ancestor.clone(),
        patch_input_file: Vec::new(),
        line_termination: options.line_termination,
        root: options.directory.clone(),
        p_value: options.p_value.unwrap_or(1),
        p_value_known: options.p_value.is_some(),
        p_context: options.context.unwrap_or(u32::MAX),
        limits: options.limits.clone(),
        has_include: options.has_include,
        linenr: 1,
        removed_symlinks: HashSet::new(),
        kept_symlinks: HashSet::new(),
        max_change: 0,
        max_len: 0,
        fn_table: HashMap::new(),
        ws_error_action: WsErrorAction::Warn,
        ws_ignore_action: WsIgnoreAction::None,
        whitespace_option: options.whitespace.clone(),
        whitespace_error: 0,
        squelch_whitespace_errors: 5,
        applied_after_fixing_ws: 0,
        config_ws_rule,
        config_has_default_whitespace,
        inaccurate_eof: options.inaccurate_eof,
        recount: options.recount,
    };

    if let Some(value) = default_whitespace.as_deref()
        && parse_whitespace_option(&mut state, Some(value)) != 0
    {
        return Ok(128);
    }
    if let Some(value) = default_ignore_whitespace.as_deref() {
        if parse_ignorewhitespace_option(&mut state, value) != 0 {
            return Ok(128);
        }
    } else if let Some(value) = options.ignore_whitespace {
        state.ws_ignore_action =
            if value { WsIgnoreAction::Change } else { WsIgnoreAction::None };
    }
    if let Some(value) = options.whitespace.as_deref()
        && parse_whitespace_option(&mut state, Some(value)) != 0
    {
        return Ok(128);
    }
    if options.ignore_whitespace == Some(true) {
        state.ws_ignore_action = WsIgnoreAction::Change;
    } else if options.ignore_whitespace == Some(false) {
        state.ws_ignore_action = WsIgnoreAction::None;
    }

    if check_apply_state(&mut state, options.force_apply) != 0 {
        return Ok(128);
    }

    let status = apply_all_patches(&mut state, &arguments)?;
    Ok(status)
}

fn apply_all_patches(state: &mut State<'_>, arguments: &[Vec<u8>]) -> Result<u8> {
    let mut errs: i32 = 0;
    let mut read_stdin = true;
    let mut res: i32;
    for argument in arguments {
        if argument == b"-" {
            res = apply_patch(state, true, b"<stdin>")?;
            if res < 0 {
                return finish_all_patches(state, res);
            }
            errs |= res;
            read_stdin = false;
            continue;
        }
        let path = prefix_filename(&state.prefix, argument);
        let display = path.clone();
        let mut file = match std::fs::File::open(path_from_bytes(&path)) {
            Ok(file) => file,
            Err(error) => {
                state.error(&concat(&[
                    b"can't open patch '",
                    &display,
                    b"': ",
                    crate::error::errno_text(&error).as_bytes(),
                ]));
                return finish_all_patches(state, -128);
            }
        };
        read_stdin = false;
        set_default_whitespace_mode(state);
        let buffer = match read_patch_file(&mut file, &mut *state.stderr)? {
            Some(buffer) => buffer,
            None => return finish_all_patches(state, -128),
        };
        res = apply_patch_buffer(state, buffer, &display)?;
        if res < 0 {
            return finish_all_patches(state, res);
        }
        errs |= res;
    }
    set_default_whitespace_mode(state);
    if read_stdin {
        res = apply_patch(state, true, b"<stdin>")?;
        if res < 0 {
            return finish_all_patches(state, res);
        }
        errs |= res;
    }
    if state.whitespace_error != 0 {
        if state.squelch_whitespace_errors != 0
            && state.squelch_whitespace_errors < state.whitespace_error
        {
            let squelched = state.whitespace_error - state.squelch_whitespace_errors;
            let plural = if squelched == 1 { "" } else { "s" };
            state.warning(&concat(&[
                b"squelched ",
                num(squelched).as_slice(),
                b" whitespace error",
                plural.as_bytes(),
            ]));
        }
        if state.ws_error_action == WsErrorAction::Die {
            let plural = if state.whitespace_error == 1 { "" } else { "s" };
            state.error(&concat(&[
                num(state.whitespace_error).as_slice(),
                b" line",
                plural.as_bytes(),
                b" add",
                if state.whitespace_error == 1 { b"s" } else { b"" },
                b" whitespace errors.",
            ]));
            return finish_all_patches(state, -128);
        }
        if state.applied_after_fixing_ws != 0 && state.apply {
            let n = state.applied_after_fixing_ws;
            let plural = if n == 1 { "" } else { "s" };
            state.warning(&concat(&[
                num(n).as_slice(),
                b" line",
                plural.as_bytes(),
                b" applied after fixing whitespace errors.",
            ]));
        } else if state.whitespace_error != 0 {
            let n = state.whitespace_error;
            let plural = if n == 1 { "" } else { "s" };
            state.warning(&concat(&[
                num(n).as_slice(),
                b" line",
                plural.as_bytes(),
                b" add",
                if n == 1 { b"s" } else { b"" },
                b" whitespace errors.",
            ]));
        }
    }
    if state.update_index {
        if let Err(error) = write_index(state) {
            state.error(b"Unable to write new index file");
            let _ = error;
            return finish_all_patches(state, -128);
        }
    }
    finish_all_patches(state, i32::from(errs != 0))
}

fn finish_all_patches(state: &mut State<'_>, res: i32) -> Result<u8> {
    state.lock = None;
    if res > -1 {
        return Ok(res as u8);
    }
    Ok(if res == -1 { 1 } else { 128 })
}

fn prefix_filename(prefix: &[u8], arg: &[u8]) -> Vec<u8> {
    if prefix.is_empty() || arg.first() == Some(&b'/') {
        arg.to_vec()
    } else {
        let mut path = prefix.to_vec();
        path.extend_from_slice(arg);
        path
    }
}

fn path_from_bytes(bytes: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(bytes))
}

fn apply_patch(state: &mut State<'_>, from_stdin: bool, name: &[u8]) -> Result<i32> {
    if !from_stdin {
        return Ok(0);
    }
    let buffer = match read_patch_file(&mut *state.stdin, &mut *state.stderr)? {
        Some(buffer) => buffer,
        None => return Ok(-128),
    };
    apply_patch_buffer(state, buffer, name)
}

fn apply_patch_buffer(
    state: &mut State<'_>,
    buffer: Vec<u8>,
    name: &[u8],
) -> Result<i32> {
    state.patch_input_file = name.to_vec();
    state.linenr = 1;
    let mut list: Vec<Patch> = Vec::new();
    let mut skipped_patch = 0usize;
    let mut res: i32 = 0;
    let mut flush_attributes = false;
    let mut offset = 0usize;
    while offset < buffer.len() - SLOP {
        let mut patch = Patch::empty(state.hash);
        patch.inaccurate_eof = state.inaccurate_eof;
        patch.recount = state.recount;
        let data_len = buffer.len() - SLOP;
        let nr = parse::parse_chunk(state, &buffer[offset..data_len], &mut patch)?;
        if nr < 0 {
            if nr == -128 {
                res = -128;
                return end_apply_patch(state, res);
            }
            break;
        }
        if state.apply_in_reverse {
            parse::reverse_patches(&mut patch);
        }
        if parse::use_patch(state, &patch) {
            patch_stats(state, &patch);
            if list.is_empty() || !state.apply_in_reverse {
                list.push(patch);
            } else {
                list.insert(0, patch);
            }
            let last = list.last().unwrap_or(&list[0]);
            let touches_attr = |name: &Option<Vec<u8>>| {
                name.as_deref().is_some_and(|name| ends_with_path_components(name, b".gitattributes"))
            };
            if touches_attr(&last.new_name) || touches_attr(&last.old_name) {
                flush_attributes = true;
            }
        } else {
            if state.verbosity > 0 {
                state.say_skipped(&patch);
            }
            skipped_patch += 1;
        }
        offset += nr as usize;
    }

    if list.is_empty() && skipped_patch == 0 {
        if !state.allow_empty {
            state.error(b"No valid patches in input (allow with \"--allow-empty\")");
            res = -128;
        }
        return end_apply_patch(state, res);
    }

    if state.whitespace_error != 0 && state.ws_error_action == WsErrorAction::Die {
        state.apply = false;
    }
    state.update_index = (state.check_index || state.ita_only) && state.apply;
    if state.update_index && state.lock.is_none() {
        let prefix_os = OsString::from(std::ffi::OsString::from_vec(state.prefix.clone()));
        let policy = WritePolicy::load(
            state.repository.unwrap(),
            state.environment,
            &prefix_os,
            state.odb.as_ref().map_or(&crate::odb::Notices::default(), |odb| odb.notices()),
        )?;
        let lock = Lock::acquire(&state.index_path, policy.lock_options())?;
        state.lock = Some(lock);
    }
    if state.check_index || state.update_index {
        if state.read_apply_cache()?.is_err() {
            state.error(b"unable to read index file");
            res = -128;
            return end_apply_patch(state, res);
        }
    }
    if state.check || state.apply {
        let r = state.check_patch_list(&mut list)?;
        if r == -128 {
            res = -128;
            return end_apply_patch(state, res);
        }
        if r < 0 && !state.apply_with_reject {
            res = -1;
            return end_apply_patch(state, res);
        }
    }
    if state.apply {
        let write_res = state.write_out_results(&mut list)?;
        if write_res < 0 {
            res = -128;
            return end_apply_patch(state, res);
        }
        if write_res > 0 {
            res = if state.apply_with_reject { -1 } else { 1 };
            return end_apply_patch(state, res);
        }
    }
    if state.fake_ancestor.as_ref().is_some()
        && state.build_fake_ancestor(&list)? != 0
    {
        res = -128;
        return end_apply_patch(state, res);
    }
    if state.diffstat && state.verbosity > -1 {
        state.stat_patch_list(&list)?;
    }
    if state.numstat && state.verbosity > -1 {
        state.numstat_patch_list(&list)?;
    }
    if state.summary && state.verbosity > -1 {
        state.summary_patch_list(&list)?;
    }
    if flush_attributes {
        state.reload_attributes()?;
    }
    end_apply_patch(state, res)
}

fn end_apply_patch(state: &mut State<'_>, res: i32) -> Result<i32> {
    state.fn_table.clear();
    let _ = state.stdout.flush();
    Ok(res)
}

impl<'a> State<'a> {
    pub(crate) fn read_apply_cache(&mut self) -> Result<std::result::Result<(), ()>> {
        if self.index.is_some() {
            return Ok(Ok(()));
        }
        let Some(repository) = self.repository else { return Ok(Ok(())) };
        let Some(odb) = self.odb else { return Ok(Err(())) };
        let prefix_os = OsString::from_vec(self.prefix.clone());
        let notices = odb.notices().clone();
        let _ = prefix_os;
        match Index::read_with_sparsity(
            repository,
            self.environment,
            odb,
            &self.index_path,
            crate::index::FullIndex::NotRequired,
        ) {
            Ok(index) => {
                let policy = WritePolicy::load(
                    repository,
                    self.environment,
                    &OsString::from_vec(self.prefix.clone()),
                    &notices,
                )?;
                let mut index = index;
                policy.prepare(&mut index)?;
                self.index = Some(index);
                Ok(Ok(()))
            }
            Err(_) => Ok(Err(())),
        }
    }
}

fn write_index(state: &mut State<'_>) -> Result<()> {
    let Some(repository) = state.repository else { return Ok(()) };
    let Some(odb) = state.odb else { return Ok(()) };
    let Some(lock) = state.lock.take() else { return Ok(()) };
    let Some(mut index) = state.index.take() else {
        state.lock = Some(lock);
        return Ok(());
    };
    let prefix_os = OsString::from_vec(state.prefix.clone());
    let notices = odb.notices().clone();
    let policy = WritePolicy::load(repository, state.environment, &prefix_os, &notices)?;
    let worktree = crate::index::Worktree::open(repository, state.environment, odb)?;
    let result = index.write(lock, &policy, &worktree, &notices, || {
        Error::fatal("Unable to write new index file")
    });
    state.index = Some(index);
    result
}

fn ends_with_path_components(path: &[u8], tail: &[u8]) -> bool {
    path == tail
        || (path.len() > tail.len()
            && path.ends_with(tail)
            && path[path.len() - tail.len() - 1] == b'/')
}

fn patch_stats(state: &mut State<'_>, patch: &Patch) {
    let lines = patch.lines_added + patch.lines_deleted;
    if lines > state.max_change {
        state.max_change = lines;
    }
    for name in [patch.old_name.as_deref(), patch.new_name.as_deref()].into_iter().flatten() {
        let mut quoted = Vec::new();
        quote_c_style(name, false, &mut quoted);
        let len = if quoted.is_empty() { name.len() } else { quoted.len() };
        if len > state.max_len {
            state.max_len = len;
        }
    }
}
