//! Command-line options, `feature` and `option git` settings, and the limits they control.

use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::Read as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::config::{Config, parse_integer};
use crate::error::{errno_text, message};
use crate::number::{Radix, strtoul};
use crate::{Error, Result};

pub(crate) const MAX_DEPTH: u64 = (1 << 13) - 1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignMode {
    Abort,
    AbortIfInvalid,
    WarnVerbatim,
    Verbatim,
    WarnStrip,
    Strip,
    StripIfInvalid,
    SignIfInvalid(Option<Vec<u8>>),
}

pub(crate) fn parse_sign_mode(arg: &[u8]) -> Option<SignMode> {
    match arg {
        b"abort" => Some(SignMode::Abort),
        b"verbatim" | b"ignore" => Some(SignMode::Verbatim),
        b"warn-verbatim" | b"warn" => Some(SignMode::WarnVerbatim),
        b"warn-strip" => Some(SignMode::WarnStrip),
        b"strip" => Some(SignMode::Strip),
        b"abort-if-invalid" => Some(SignMode::AbortIfInvalid),
        b"strip-if-invalid" => Some(SignMode::StripIfInvalid),
        b"sign-if-invalid" => Some(SignMode::SignIfInvalid(None)),
        _ => arg.strip_prefix(b"sign-if-invalid=").map(|key| SignMode::SignIfInvalid(Some(key.to_vec()))),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Whenspec {
    Raw,
    RawPermissive,
    Rfc2822,
    Now,
}

#[derive(Debug)]
pub struct Options {
    pub(crate) max_depth: u64,
    pub(crate) max_packsize: u64,
    pub(crate) unpack_limit: i64,
    pub(crate) force_update: bool,
    pub(crate) show_stats: bool,
    pub(crate) quiet: bool,
    pub(crate) signed_tag_mode: SignMode,
    pub(crate) signed_commit_mode: SignMode,
    pub(crate) require_explicit_termination: bool,
    pub(crate) whenspec: Whenspec,
    pub(crate) big_file_threshold: u64,
    pub(crate) max_active_branches: u64,
    pub(crate) allow_unsafe_features: bool,
    pub(crate) relative_marks_paths: bool,
    pub(crate) git_dir: PathBuf,
    pub(crate) export_marks_file: Option<PathBuf>,
    pub(crate) command_import_marks: Vec<(PathBuf, bool)>,
    pub(crate) stream_import_marks: Option<(PathBuf, bool)>,
    pub(crate) import_marks_done: bool,
    pub(crate) import_marks_specified: bool,
    pub(crate) sub_marks_from: Vec<(Vec<u8>, PathBuf)>,
    pub(crate) sub_marks_to: Vec<(Vec<u8>, PathBuf)>,
    pub(crate) cat_blob_fd: i32,
    pub(crate) pack_edges: Option<File>,
    pub(crate) pack_index_version: u8,
}

impl Options {
    pub fn from_config(config: &Config, git_dir: &Path) -> Result<Self> {
        let mut max_depth = 50_u64;
        if let Some(entry) = config.get("pack.depth") {
            let value = entry.size()?;
            max_depth = value.min(MAX_DEPTH);
        }
        let mut pack_index_version = 2_u8;
        if let Some(entry) = config.get("pack.indexversion") {
            let value = entry.integer()?;
            if value > 2 {
                return Err(Error::fatal(format!("bad pack.indexVersion={value}")));
            }
            pack_index_version = if value == 1 { 1 } else { 2 };
        }
        let max_packsize = match config.get("pack.packsizelimit") {
            Some(entry) => entry.size()?,
            None => 0,
        };
        let unpack_limit = if let Some(entry) = config.get("fastimport.unpacklimit") {
            entry.integer()?
        } else if let Some(entry) = config.get("transfer.unpacklimit") {
            entry.integer()?
        } else {
            100
        };
        Ok(Self {
            max_depth,
            max_packsize,
            unpack_limit,
            force_update: false,
            show_stats: true,
            quiet: false,
            signed_tag_mode: SignMode::Verbatim,
            signed_commit_mode: SignMode::Verbatim,
            require_explicit_termination: false,
            whenspec: Whenspec::Raw,
            big_file_threshold: config.big_file_threshold()?,
            max_active_branches: 5,
            allow_unsafe_features: false,
            relative_marks_paths: false,
            git_dir: git_dir.to_owned(),
            export_marks_file: None,
            command_import_marks: Vec::new(),
            stream_import_marks: None,
            import_marks_done: false,
            import_marks_specified: false,
            sub_marks_from: Vec::new(),
            sub_marks_to: Vec::new(),
            cat_blob_fd: 1,
            pack_edges: None,
            pack_index_version,
        })
    }

    pub fn set_allow_unsafe(&mut self, allow: bool) {
        self.allow_unsafe_features = allow;
    }

    pub(crate) fn set_early_unsafe(&mut self, allow: bool) {
        self.allow_unsafe_features = allow;
    }

    fn marks_path(&self, path: &[u8]) -> PathBuf {
        let path_os = OsStr::from_bytes(path);
        if !self.relative_marks_paths || path.first() == Some(&b'/') {
            PathBuf::from(path_os)
        } else {
            self.git_dir.join("info/fast-import").join(path_os)
        }
    }

    pub fn option_import_marks(&mut self, marks: &[u8], from_stream: bool, ignore_missing: bool) -> Result<()> {
        self.import_marks_specified = true;
        let resolved = self.marks_path(marks);
        if from_stream {
            if self.stream_import_marks.is_some() {
                return Err(Error::fatal("only one import-marks command allowed per stream"));
            }
            self.stream_import_marks = Some((resolved, ignore_missing));
        } else {
            self.command_import_marks.push((resolved, ignore_missing));
        }
        Ok(())
    }

    pub fn option_export_marks(&mut self, marks: &[u8]) {
        self.export_marks_file = Some(self.marks_path(marks));
    }

    pub fn option_rewrite_submodules(&mut self, arg: &[u8], from: bool) -> Result<()> {
        let Some(colon) = arg.iter().position(|&byte| byte == b':') else {
            return Err(Error::fatal("expected format name:filename for submodule rewrite option"));
        };
        let name = arg[..colon].to_vec();
        let path = PathBuf::from(OsStr::from_bytes(&arg[colon + 1..]));
        if from {
            self.sub_marks_from.push((name, path));
        } else {
            self.sub_marks_to.push((name, path));
        }
        Ok(())
    }

    pub fn option_date_format(&mut self, fmt: &[u8]) -> Result<()> {
        self.whenspec = match fmt {
            b"raw" => Whenspec::Raw,
            b"raw-permissive" => Whenspec::RawPermissive,
            b"rfc2822" => Whenspec::Rfc2822,
            b"now" => Whenspec::Now,
            other => return Err(Error::fatal(message([&"unknown --date-format argument " as _, &other as _]))),
        };
        Ok(())
    }

    pub fn option_depth(&mut self, depth: &[u8]) -> Result<()> {
        let value = ulong_arg("--depth", depth)?;
        if value > MAX_DEPTH {
            return Err(Error::fatal(format!("--depth cannot exceed {MAX_DEPTH}")));
        }
        self.max_depth = value;
        Ok(())
    }

    pub fn option_active_branches(&mut self, value: &[u8]) -> Result<()> {
        self.max_active_branches = ulong_arg("--active-branches", value)?;
        Ok(())
    }

    pub fn option_cat_blob_fd(&mut self, value: &[u8]) -> Result<()> {
        let fd = ulong_arg("--cat-blob-fd", value)?;
        if fd > i64::from(i32::MAX) as u64 {
            return Err(Error::fatal(format!("--cat-blob-fd cannot exceed {}", i32::MAX)));
        }
        self.cat_blob_fd = fd as i32;
        Ok(())
    }

    pub fn option_export_pack_edges(&mut self, path: &[u8]) -> Result<()> {
        let path = PathBuf::from(OsStr::from_bytes(path));
        let file = OpenOptions::new()
            .append(true)
            .create(true)
            .open(&path)
            .map_err(|error| Error::io("could not open for writing", &path, &error))?;
        self.pack_edges = Some(file);
        Ok(())
    }

    pub fn option_max_pack_size(&mut self, value: &[u8]) -> Result<()> {
        let parsed = parse_integer(value).filter(|value| *value >= 0);
        let Some(mut size) = parsed else {
            return Err(Error::fatal("--max-pack-size: argument must be a non-negative integer"));
        };
        if size < 8192 {
            size = size.saturating_mul(1024 * 1024);
        } else if size < 1024 * 1024 {
            size = 1024 * 1024;
        }
        self.max_packsize = size as u64;
        Ok(())
    }

    pub fn option_big_file_threshold(&mut self, value: &[u8]) -> Result<()> {
        let parsed = parse_integer(value).filter(|value| *value >= 0);
        let Some(size) = parsed else {
            return Err(Error::fatal("--big-file-threshold: argument must be a non-negative integer"));
        };
        self.big_file_threshold = size as u64;
        Ok(())
    }

    pub fn option_signed_commits(&mut self, arg: &[u8]) -> Result<()> {
        let Some(mode) = parse_sign_mode(arg) else {
            return Err(Error::Usage {
                text: message([&"error: unknown --signed-commits mode '" as _, &arg as _, &"'\n" as _]),
                requested: false,
            });
        };
        self.signed_commit_mode = mode;
        Ok(())
    }

    pub fn option_signed_tags(&mut self, arg: &[u8]) -> Result<()> {
        let Some(mode) = parse_sign_mode(arg) else {
            return Err(Error::Usage {
                text: message([&"error: unknown --signed-tags mode '" as _, &arg as _, &"'\n" as _]),
                requested: false,
            });
        };
        self.signed_tag_mode = mode;
        Ok(())
    }

    pub fn option_quiet(&mut self) {
        self.show_stats = false;
        self.quiet = true;
    }

    pub fn option_stats(&mut self) {
        self.show_stats = true;
    }

    pub fn option_force(&mut self, on: bool) {
        self.force_update = on;
    }

    pub fn option_done(&mut self, on: bool) {
        self.require_explicit_termination = on;
    }

    pub fn option_relative_marks(&mut self, on: bool) {
        self.relative_marks_paths = on;
    }

    pub(crate) fn check_unsafe_feature(&self, feature: &[u8]) -> Result<()> {
        if self.allow_unsafe_features {
            Ok(())
        } else {
            Err(Error::fatal(message([
                &"feature '" as _,
                &feature as _,
                &"' forbidden in input without --allow-unsafe-features" as _,
            ])))
        }
    }

    pub(crate) fn check_unsafe_option(&self, option: &[u8]) -> Result<()> {
        if self.allow_unsafe_features {
            Ok(())
        } else {
            Err(Error::fatal(message([
                &"option '" as _,
                &option as _,
                &"' forbidden in input without --allow-unsafe-features" as _,
            ])))
        }
    }
}

pub(crate) fn ulong_arg(option: &str, arg: &[u8]) -> Result<u64> {
    if arg.contains(&b'-') {
        return Err(Error::fatal(format!("{option}: argument must be a non-negative integer")));
    }
    let (value, rest) = strtoul(arg, Radix::Detect);
    if arg.is_empty() || rest.len() == arg.len() || !rest.is_empty() {
        return Err(Error::fatal(format!("{option}: argument must be a non-negative integer")));
    }
    Ok(value)
}

/// The parts of `read_mark_file` that do not need the object database.
pub(crate) fn read_marks_file(path: &Path, ignore_missing: bool) -> Result<Option<Vec<(u64, crate::oid::Oid)>>> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if ignore_missing && error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(Error::fatal(message([
                &"cannot read '" as _,
                &path as _,
                &"': " as _,
                &errno_text(&error) as _,
            ])));
        }
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|error| Error::io("cannot read", path, &error))?;
    let mut entries = Vec::new();
    let hash_kinds = [crate::oid::HashKind::Sha1, crate::oid::HashKind::Sha256];
    for line in bytes.split_inclusive(|&byte| byte == b'\n') {
        let Some(text) = line.strip_suffix(b"\n") else {
            return Err(Error::fatal(message([&"corrupt mark line: " as _, &line as _])));
        };
        let corrupt = || Error::fatal(message([&"corrupt mark line: " as _, &text as _]));
        let rest = text.strip_prefix(b":").ok_or_else(corrupt)?;
        let digits = rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
        if digits == 0 || rest.get(digits) != Some(&b' ') {
            return Err(corrupt());
        }
        let mark: u64 = std::str::from_utf8(&rest[..digits]).ok().and_then(|t| t.parse().ok()).ok_or_else(corrupt)?;
        if mark == 0 {
            return Err(corrupt());
        }
        let oid_bytes = &rest[digits + 1..];
        let oid = hash_kinds.iter().find_map(|&kind| crate::oid::Oid::from_hex(kind, oid_bytes));
        let Some(oid) = oid else { return Err(corrupt()) };
        entries.push((mark, oid));
    }
    Ok(Some(entries))
}
