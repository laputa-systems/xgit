//! Reading configuration files with Git's includes, scopes, origins and sources.
//!
//! Behavior follows upstream `config.c`: `include.path` and `includeIf.*` are expanded
//! as entries are read, `hasconfig:remote.*.url` collects remote URLs with the same
//! recursive rules, and files are attributed to the scope and origin that displayed
//! them.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Read as _;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use super::parse::{TextEntry, parse_text};
use super::{Config, Entry, Origin, Scope, canonical_key};
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::odb::Odb;
use crate::refs::{Refs, Target};
use crate::repository::Repository;
use crate::{Error, Result, system, wildmatch};

pub const MAX_INCLUDE_DEPTH: usize = 10;

/// Where `git config` reads from.
#[derive(Clone, Debug)]
pub enum Source {
    /// System, global, repository local and worktree files plus the command line.
    Default,
    /// The global file `git_global_config()` picks.
    Global,
    /// The system file.
    System,
    /// The repository's `config` file.
    Local,
    /// The per-worktree file, or the repository config when the extension is off.
    Worktree,
    /// One named file. `-` is handled as [`Source::Stdin`] by the caller.
    File(PathBuf),
    /// Standard input.
    Stdin,
    /// A blob named by a revision or object id.
    Blob(Vec<u8>),
}

#[derive(Clone, Debug)]
struct FileSpec {
    actual: PathBuf,
    display: Vec<u8>,
    scope: Scope,
    optional: bool,
}

#[derive(Clone, Debug)]
enum InputPlan {
    Files(Vec<FileSpec>),
    Cascade(Vec<FileSpec>),
    Stdin { scope: Scope },
    Blob { spec: Vec<u8>, scope: Scope },
}

#[derive(Clone, Debug)]
struct RepoContext {
    git_dir: PathBuf,
    common_dir: PathBuf,
    work_tree: Option<PathBuf>,
    worktree_config: bool,
}

/// Loads settings for `git config`'s source and include switch.
pub fn load(
    environment: &Environment,
    repository: Option<&Repository>,
    directory: &Path,
    source: Source,
    respect_includes: bool,
) -> Result<Config> {
    let context = repository.map(|repository| RepoContext {
        git_dir: repository.git_dir.clone(),
        common_dir: repository.common_dir.clone(),
        work_tree: repository.work_tree.clone(),
        worktree_config: repository.format.worktree_config,
    });
    let plan = make_plan(environment, repository, context.as_ref(), directory, &source)?;
    let mut loader = Loader {
        environment,
        repository,
        directory,
        context,
        input: plan,
        respect_includes,
        entries: Vec::new(),
        collect_remote: false,
        collected_remote: Vec::new(),
        unconditional_remote_url: false,
        remote_urls: None,
    };
    loader.run()?;
    Ok(Config::from_entries(loader.entries))
}

fn make_plan(
    environment: &Environment,
    repository: Option<&Repository>,
    context: Option<&RepoContext>,
    directory: &Path,
    source: &Source,
) -> Result<InputPlan> {
    Ok(match source {
        Source::Default => {
            let files = default_files(environment, context, directory)?;
            InputPlan::Cascade(files)
        }
        Source::Global => {
            let path = global_config_file(environment)?;
            InputPlan::Files(vec![FileSpec {
                display: path.as_os_str().as_bytes().to_vec(),
                actual: path,
                scope: Scope::Global,
                optional: false,
            }])
        }
        Source::System => {
            let path = super::system_config_path(environment);
            InputPlan::Files(vec![FileSpec {
                display: path.as_os_str().as_bytes().to_vec(),
                actual: path,
                scope: Scope::System,
                optional: false,
            }])
        }
        Source::Local => {
            let Some(context) = context else {
                return Err(Error::fatal("--local can only be used inside a git repository"));
            };
            let actual = context.common_dir.join("config");
            InputPlan::Files(vec![FileSpec {
                display: display_path(&actual, directory),
                actual,
                scope: Scope::Local,
                optional: false,
            }])
        }
        Source::Worktree => {
            let Some(context) = context else {
                return Err(Error::fatal("--worktree can only be used inside a git repository"));
            };
            let (actual, display) = if context.worktree_config {
                let actual = context.git_dir.join("config.worktree");
                let display = display_path(&actual, directory);
                (actual, display)
            } else {
                if context.git_dir != context.common_dir {
                    return Err(Error::fatal(
                        "--worktree cannot be used with multiple working trees unless the config\n\
                         extension worktreeConfig is enabled. Please read \"CONFIGURATION FILE\"\n\
                         section in \"git help worktree\" for details",
                    ));
                }
                let actual = context.common_dir.join("config");
                let display = display_path(&actual, directory);
                (actual, display)
            };
            InputPlan::Files(vec![FileSpec {
                actual,
                display,
                scope: Scope::Local,
                optional: false,
            }])
        }
        Source::File(path) => {
            let actual = if path.is_absolute() { path.clone() } else { directory.join(path) };
            InputPlan::Files(vec![FileSpec {
                display: path.as_os_str().as_bytes().to_vec(),
                actual,
                scope: Scope::Command,
                optional: false,
            }])
        }
        Source::Stdin => InputPlan::Stdin { scope: Scope::Command },
        Source::Blob(spec) => {
            if repository.is_none() {
                return Err(Error::fatal("--blob can only be used inside a git repository"));
            }
            InputPlan::Blob { spec: spec.clone(), scope: Scope::Command }
        }
    })
}

fn default_files(
    environment: &Environment,
    context: Option<&RepoContext>,
    directory: &Path,
) -> Result<Vec<FileSpec>> {
    let mut files = Vec::new();
    if !environment.flag("GIT_CONFIG_NOSYSTEM", false)? {
        let path = super::system_config_path(environment);
        files.push(FileSpec {
            display: path.as_os_str().as_bytes().to_vec(),
            actual: path,
            scope: Scope::System,
            optional: true,
        });
    }
    if let Some(configured) = environment.get("GIT_CONFIG_GLOBAL") {
        if !configured.is_empty() {
            let path = PathBuf::from(configured);
            files.push(FileSpec {
                display: path.as_os_str().as_bytes().to_vec(),
                actual: path,
                scope: Scope::Global,
                optional: true,
            });
        }
    } else {
        if let Some(xdg) = super::xdg_config_home(environment, b"config") {
            files.push(FileSpec {
                display: xdg.as_os_str().as_bytes().to_vec(),
                actual: xdg,
                scope: Scope::Global,
                optional: true,
            });
        }
        if let Some(home) = environment.get("HOME") {
            let mut path = home.as_bytes().to_vec();
            path.extend_from_slice(b"/.gitconfig");
            let path = PathBuf::from(OsString::from_vec(path));
            files.push(FileSpec {
                display: path.as_os_str().as_bytes().to_vec(),
                actual: path,
                scope: Scope::Global,
                optional: true,
            });
        }
    }
    if let Some(context) = context {
        let local = context.common_dir.join("config");
        files.push(FileSpec {
            display: display_path(&local, directory),
            actual: local,
            scope: Scope::Local,
            optional: true,
        });
        if context.worktree_config {
            let worktree = context.git_dir.join("config.worktree");
            files.push(FileSpec {
                display: display_path(&worktree, directory),
                actual: worktree,
                scope: Scope::Worktree,
                optional: true,
            });
        }
    }
    Ok(files)
}

/// One config file for writes or explicit reads, using the path Git would pick.
pub fn global_config_file(environment: &Environment) -> Result<PathBuf> {
    if let Some(configured) = environment.get("GIT_CONFIG_GLOBAL") {
        return Ok(PathBuf::from(configured));
    }
    let Some(home) = environment.get("HOME") else {
        return Err(Error::fatal("$HOME not set"));
    };
    let mut user = home.as_bytes().to_vec();
    user.extend_from_slice(b"/.gitconfig");
    let user = PathBuf::from(OsString::from_vec(user));
    let xdg = super::xdg_config_home(environment, b"config");
    let readable = |path: &Path| fs::File::open(path).is_ok();
    if !readable(&user)
        && let Some(xdg) = xdg.as_deref()
        && readable(xdg)
    {
        return Ok(xdg.to_path_buf());
    }
    Ok(user)
}

fn display_path(actual: &Path, directory: &Path) -> Vec<u8> {
    if let Ok(relative) = actual.strip_prefix(directory) {
        relative.as_os_str().as_bytes().to_vec()
    } else {
        actual.as_os_str().as_bytes().to_vec()
    }
}

/// `~` expansion as upstream `interpolate_path`: `None` means expansion failed.
pub fn interpolate_path(
    environment: &Environment,
    value: &[u8],
    real_home: bool,
) -> Option<Vec<u8>> {
    if let Some(rest) = value.strip_prefix(b"%(prefix)/") {
        let _ = rest;
        return None;
    }
    let Some(rest) = value.strip_prefix(b"~") else {
        return Some(value.to_vec());
    };
    let slash = rest.iter().position(|&byte| byte == b'/');
    let username = &rest[..slash.unwrap_or(rest.len())];
    let suffix = slash.map_or(&rest[0..0], |at| &rest[at..]);
    let home = if username.is_empty() {
        let home = environment.get("HOME")?;
        let bytes = home.as_bytes();
        if real_home {
            match fs::canonicalize(home) {
                Ok(path) => path.into_os_string().into_vec(),
                Err(_) => bytes.to_vec(),
            }
        } else {
            bytes.to_vec()
        }
    } else {
        let account = system::account()?;
        if account.name != username {
            return None;
        }
        environment.get("HOME")?.as_bytes().to_vec()
    };
    let mut out = home;
    out.extend_from_slice(suffix);
    Some(out)
}

/// The path part of `path` when `:(optional)` was requested, or the whole value.
pub fn expand_config_path(
    environment: &Environment,
    value: &[u8],
    optional: bool,
) -> Result<Option<Vec<u8>>> {
    let expanded = interpolate_path(environment, value, false).ok_or_else(|| {
        Error::Fatal(message([&"failed to expand user dir in: '" as _, &value as _, &"'" as _]))
    })?;
    if optional {
        let path = PathBuf::from(OsStr::from_bytes(&expanded));
        if is_missing_file(&path) {
            return Ok(None);
        }
    }
    Ok(Some(expanded))
}

pub fn is_missing_file(path: &Path) -> bool {
    match fs::metadata(path) {
        Ok(_) => false,
        Err(error) => matches!(
            error.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
        ),
    }
}

struct FileInfo {
    actual: PathBuf,
    display: Vec<u8>,
}

struct Loader<'a> {
    environment: &'a Environment,
    repository: Option<&'a Repository>,
    directory: &'a Path,
    context: Option<RepoContext>,
    input: InputPlan,
    respect_includes: bool,
    entries: Vec<Entry>,
    collect_remote: bool,
    collected_remote: Vec<Vec<u8>>,
    unconditional_remote_url: bool,
    remote_urls: Option<Vec<Vec<u8>>>,
}

impl Loader<'_> {
    fn run(&mut self) -> Result<()> {
        let plan = self.input.clone();
        self.read_plan(&plan, 0, false)
    }

    fn read_plan(&mut self, plan: &InputPlan, depth: usize, forbid: bool) -> Result<()> {
        match plan {
            InputPlan::Files(specs) => {
                for spec in specs {
                    self.read_spec(spec, depth, forbid)?;
                }
            }
            InputPlan::Cascade(specs) => {
                for spec in specs {
                    self.read_spec(spec, depth, forbid)?;
                }
                self.read_command_line(depth, forbid)?;
            }
            InputPlan::Stdin { scope } => {
                let mut data = Vec::new();
                std::io::stdin()
                    .read_to_end(&mut data)
                    .map_err(|e| Error::fatal(format!("unable to read standard input: {}", errno_text(&e))))?;
                self.read_data(&data, OriginKind::Stdin, None, None, *scope, depth, forbid)?;
            }
            InputPlan::Blob { spec, scope } => {
                let repository = self
                    .repository
                    .ok_or_else(|| Error::fatal("this operation must be run in a work tree"))?;
                let data = read_blob(repository, self.environment, self.directory, spec)?;
                self.read_data(
                    &data,
                    OriginKind::Blob,
                    None,
                    Some(spec.clone()),
                    *scope,
                    depth,
                    forbid,
                )?;
            }
        }
        Ok(())
    }

    fn read_spec(&mut self, spec: &FileSpec, depth: usize, forbid: bool) -> Result<()> {
        let data = match fs::read(&spec.actual) {
            Ok(data) => data,
            Err(error)
                if spec.optional
                    && matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
            {
                return Ok(());
            }
            Err(error)
                if spec.optional && error.kind() == std::io::ErrorKind::PermissionDenied =>
            {
                return Ok(());
            }
            Err(error) => {
                return Err(Error::fatal(message([
                    &"unable to read config file '" as _,
                    &spec.display as _,
                    &"': " as _,
                    &errno_text(&error) as _,
                ])));
            }
        };
        let info = FileInfo { actual: spec.actual.clone(), display: spec.display.clone() };
        self.read_data(
            &data,
            OriginKind::File,
            Some(info),
            None,
            spec.scope,
            depth,
            forbid,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn read_data(
        &mut self,
        data: &[u8],
        kind: OriginKind,
        info: Option<FileInfo>,
        blob_name: Option<Vec<u8>>,
        scope: Scope,
        depth: usize,
        forbid: bool,
    ) -> Result<()> {
        let (entries, error) = parse_text(data);
        let syntax = match error {
            None => Ok(()),
            Some(line) => {
                let text = match kind {
                    OriginKind::File => {
                        let display = info.as_ref().map_or(Vec::new(), |info| info.display.clone());
                        message([
                            &format!("bad config line {line} in file ") as _,
                            &display as _,
                        ])
                    }
                    OriginKind::Stdin => {
                        format!("bad config line {line} in standard input").into_bytes()
                    }
                    OriginKind::Blob => {
                        let name = blob_name.clone().unwrap_or_default();
                        message([
                            &format!("bad config line {line} in blob ") as _,
                            &name as _,
                        ])
                    }
                    OriginKind::CommandLine => {
                        format!("bad config line {line} in command line").into_bytes()
                    }
                };
                Err(match kind {
                    OriginKind::Blob => Error::Failed { message: text, status: 1 },
                    _ => Error::Fatal(text),
                })
            }
        };
        for entry in entries {
            self.handle_entry(entry, kind, info.as_ref(), blob_name.as_deref(), scope, depth, forbid)?;
        }
        syntax
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_entry(
        &mut self,
        entry: TextEntry,
        kind: OriginKind,
        info: Option<&FileInfo>,
        blob_name: Option<&[u8]>,
        scope: Scope,
        depth: usize,
        forbid: bool,
    ) -> Result<()> {
        let is_remote = remote_url_subsection(&entry.key).is_some() && entry.key.ends_with(b".url");
        if forbid && is_remote {
            return Err(Error::fatal(
                "remote URLs cannot be configured in file directly or indirectly included by includeIf.hasconfig:remote.*.url",
            ));
        }
        if self.collect_remote && !forbid && is_remote
            && let Some(value) = &entry.value
        {
            self.collected_remote.push(value.clone());
        }
        let origin = match kind {
            OriginKind::File => {
                let display = info.map_or(&[][..], |info| info.display.as_slice());
                Origin::File {
                    path: Rc::from(Path::new(OsStr::from_bytes(display))),
                    line: entry.line,
                }
            }
            OriginKind::Stdin => Origin::Stdin { line: entry.line },
            OriginKind::Blob => {
                let name: Rc<[u8]> = Rc::from(blob_name.unwrap_or_default());
                Origin::Blob { name, line: entry.line }
            }
            OriginKind::CommandLine => Origin::CommandLine,
        };
        if !self.collect_remote {
            self.entries.push(Entry {
                key: entry.key.clone(),
                value: entry.value.clone(),
                scope,
                origin: origin.clone(),
            });
        }
        if !self.respect_includes {
            return Ok(());
        }
        if entry.key == b"include.path" {
            self.handle_include_value(
                entry.value.as_deref(),
                kind,
                info,
                scope,
                depth,
                forbid,
                None,
            )?;
        } else if let Some(condition) = include_if_condition(&entry.key) {
            let condition = condition.to_vec();
            let truth = self.condition_true(&condition, kind, info)?;
            if truth {
                let child_forbid = forbid
                    || (self.unconditional_remote_url
                        && condition.starts_with(b"hasconfig:remote.*.url:"));
                self.handle_include_value(
                    entry.value.as_deref(),
                    kind,
                    info,
                    scope,
                    depth,
                    child_forbid,
                    Some(&condition),
                )?;
            }
        }
        let _ = origin;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_include_value(
        &mut self,
        value: Option<&[u8]>,
        kind: OriginKind,
        info: Option<&FileInfo>,
        scope: Scope,
        depth: usize,
        forbid: bool,
        _condition: Option<&[u8]>,
    ) -> Result<()> {
        let Some(value) = value else {
            return Err(Error::failed(message([&"missing value for 'include.path'" as _])));
        };
        let Some(expanded) = interpolate_path(self.environment, value, false) else {
            return Err(Error::failed(message([
                &"could not expand include path '" as _,
                &value as _,
                &"'" as _,
            ])));
        };
        let is_absolute = expanded.starts_with(b"/");
        let (actual, display) = if is_absolute {
            (PathBuf::from(OsStr::from_bytes(&expanded)), expanded.clone())
        } else {
            if kind != OriginKind::File {
                return Err(Error::failed("relative config includes must come from files"));
            }
            let Some(info) = info else {
                return Err(Error::failed("relative config includes must come from files"));
            };
            let slash = info.display.iter().rposition(|&byte| byte == b'/');
            let mut display = match slash {
                Some(at) => info.display[..=at].to_vec(),
                None => Vec::new(),
            };
            display.extend_from_slice(&expanded);
            let parent = info.actual.parent().unwrap_or(Path::new(""));
            (parent.join(OsStr::from_bytes(&expanded)), display)
        };
        match fs::metadata(&actual) {
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(());
            }
            Err(error) => {
                return Err(Error::fatal(message([
                    &"unable to access '" as _,
                    &display as _,
                    &"': " as _,
                    &errno_text(&error) as _,
                ])));
            }
        }
        let next_depth = depth + 1;
        if next_depth > MAX_INCLUDE_DEPTH {
            let from: Vec<u8> = match kind {
                OriginKind::File => info.map_or(b"<unknown>".to_vec(), |info| info.display.clone()),
                _ => b"the command line".to_vec(),
            };
            return Err(Error::Fatal(message([
                &format!("exceeded maximum include depth ({MAX_INCLUDE_DEPTH}) while including\n\t") as _,
                &display as _,
                &"\nfrom\n\t" as _,
                &from as _,
                &"\nThis might be due to circular includes." as _,
            ])));
        }
        let data = fs::read(&actual).map_err(|error| {
            Error::fatal(message([
                &"unable to access '" as _,
                &display as _,
                &"': " as _,
                &errno_text(&error) as _,
            ]))
        })?;
        let info = FileInfo { actual, display };
        self.read_data(&data, OriginKind::File, Some(info), None, scope, next_depth, forbid)
    }

    fn condition_true(
        &mut self,
        condition: &[u8],
        kind: OriginKind,
        info: Option<&FileInfo>,
    ) -> Result<bool> {
        if let Some(pattern) = condition.strip_prefix(b"gitdir:") {
            let target = self.context.as_ref().map(|context| context.git_dir.clone());
            return self.include_by_path(pattern, target.as_deref(), false, kind, info);
        }
        if let Some(pattern) = condition.strip_prefix(b"gitdir/i:") {
            let target = self.context.as_ref().map(|context| context.git_dir.clone());
            return self.include_by_path(pattern, target.as_deref(), true, kind, info);
        }
        if let Some(pattern) = condition.strip_prefix(b"worktree:") {
            let target = self.context.as_ref().and_then(|context| context.work_tree.clone());
            return self.include_by_path(pattern, target.as_deref(), false, kind, info);
        }
        if let Some(pattern) = condition.strip_prefix(b"worktree/i:") {
            let target = self.context.as_ref().and_then(|context| context.work_tree.clone());
            return self.include_by_path(pattern, target.as_deref(), true, kind, info);
        }
        if let Some(pattern) = condition.strip_prefix(b"onbranch:") {
            return self.include_by_branch(pattern);
        }
        if let Some(pattern) = condition.strip_prefix(b"hasconfig:remote.*.url:") {
            if self.unconditional_remote_url {
                return Ok(true);
            }
            let urls = match &self.remote_urls {
                Some(urls) => urls.clone(),
                None => {
                    let urls = self.collect_remote_urls()?;
                    self.remote_urls = Some(urls.clone());
                    urls
                }
            };
            return Ok(urls.iter().any(|url| {
                wildmatch::matches(pattern, url, wildmatch::Flags { pathname: true, ignore_case: false })
            }));
        }
        if let Some(pattern) = condition.strip_prefix(b"hostname:") {
            let hostname = system::hostname();
            return Ok(wildmatch::matches(pattern, &hostname, wildmatch::Flags::default()));
        }
        Ok(false)
    }

    fn collect_remote_urls(&self) -> Result<Vec<Vec<u8>>> {
        let mut loader = Loader {
            environment: self.environment,
            repository: self.repository,
            directory: self.directory,
            context: self.context.clone(),
            input: self.input.clone(),
            respect_includes: self.respect_includes,
            entries: Vec::new(),
            collect_remote: true,
            collected_remote: Vec::new(),
            unconditional_remote_url: true,
            remote_urls: None,
        };
        loader.run()?;
        Ok(loader.collected_remote)
    }

    fn include_by_branch(&self, pattern: &[u8]) -> Result<bool> {
        let Some(repository) = self.repository else { return Ok(false) };
        let mut pattern = pattern.to_vec();
        if pattern.last() == Some(&b'/') {
            pattern.extend_from_slice(b"**");
        }
        let refs = Refs::open(repository)?;
        let Some(Target::Symbolic(full)) = refs.read(b"HEAD")? else { return Ok(false) };
        let Some(short) = full.strip_prefix(b"refs/heads/") else { return Ok(false) };
        Ok(wildmatch::matches(
            &pattern,
            short,
            wildmatch::Flags { pathname: true, ignore_case: false },
        ))
    }

    fn include_by_path(
        &self,
        pattern: &[u8],
        target: Option<&Path>,
        ignore_case: bool,
        kind: OriginKind,
        info: Option<&FileInfo>,
    ) -> Result<bool> {
        let Some(target) = target else { return Ok(false) };
        let raw_target = target.as_os_str().as_bytes().to_vec();
        let canonical = fs::canonicalize(target)
            .map(|path| path.into_os_string().into_vec())
            .unwrap_or_else(|_| raw_target.clone());
        let mut pattern = interpolate_path(self.environment, pattern, true)
            .unwrap_or_else(|| pattern.to_vec());
        let mut prefix = 0usize;
        if pattern.starts_with(b"./") {
            if kind != OriginKind::File || info.is_none() {
                return Err(Error::failed(
                    "relative config include conditionals must come from files",
                ));
            }
            let info = info.ok_or_else(|| {
                Error::failed("relative config include conditionals must come from files")
            })?;
            let canonical_file = fs::canonicalize(&info.actual).unwrap_or_else(|_| info.actual.clone());
            let bytes = canonical_file.into_os_string().into_vec();
            let slash = bytes.iter().rposition(|&byte| byte == b'/').unwrap_or(0);
            let base = &bytes[..slash];
            let mut combined = base.to_vec();
            combined.push(b'/');
            combined.extend_from_slice(&pattern[2..]);
            pattern = combined;
            prefix = base.len() + 1;
        } else if !pattern.starts_with(b"/") {
            let mut combined = b"**/".to_vec();
            combined.extend_from_slice(&pattern);
            pattern = combined;
        }
        if pattern.last() == Some(&b'/') {
            pattern.extend_from_slice(b"**");
        }
        if self.path_matches(&pattern, prefix, &canonical, ignore_case) {
            return Ok(true);
        }
        let mut alternate = raw_target;
        if let Some(pwd) = self.environment.get("PWD") {
            let candidate = Path::new(pwd).join(".git");
            if let Ok(resolved) = fs::canonicalize(&candidate)
                && resolved == Path::new(OsStr::from_bytes(&canonical))
            {
                alternate = candidate.as_os_str().as_bytes().to_vec();
            }
        }
        Ok(alternate != canonical
            && self.path_matches(&pattern, prefix, &alternate, ignore_case))
    }

    fn path_matches(&self, pattern: &[u8], prefix: usize, text: &[u8], ignore_case: bool) -> bool {
        if prefix > 0 {
            if text.len() < prefix {
                return false;
            }
            let same = if ignore_case {
                pattern[..prefix].eq_ignore_ascii_case(&text[..prefix])
            } else {
                pattern[..prefix] == text[..prefix]
            };
            if !same {
                return false;
            }
        }
        wildmatch::matches(
            &pattern[prefix..],
            &text[prefix..],
            wildmatch::Flags { pathname: true, ignore_case },
        )
    }

    fn read_command_line(&mut self, depth: usize, forbid: bool) -> Result<()> {
        let mut pairs: Vec<(Vec<u8>, Option<Vec<u8>>)> = Vec::new();
        if let Some(count) = self.environment.get("GIT_CONFIG_COUNT") {
            let count = parse_unsigned_long(count.as_bytes())
                .ok_or_else(|| command_line_error("bogus count in GIT_CONFIG_COUNT"))?;
            if count > i64::from(i32::MAX) as u64 {
                return Err(command_line_error("too many entries in GIT_CONFIG_COUNT"));
            }
            for index in 0..count {
                let key_name = format!("GIT_CONFIG_KEY_{index}");
                let value_name = format!("GIT_CONFIG_VALUE_{index}");
                let key = self
                    .environment
                    .get(&key_name)
                    .ok_or_else(|| command_line_error(&format!("missing config key {key_name}")))?;
                let value = self
                    .environment
                    .get(&value_name)
                    .ok_or_else(|| command_line_error(&format!("missing config value {value_name}")))?;
                pairs.push((key.as_bytes().to_vec(), Some(value.as_bytes().to_vec())));
            }
        }
        if let Some(parameters) = self.environment.get("GIT_CONFIG_PARAMETERS") {
            let parsed = parse_parameters(parameters.as_bytes())
                .ok_or_else(|| command_line_error("bogus format in GIT_CONFIG_PARAMETERS"))?;
            pairs.extend(parsed);
        }
        for (key, value) in pairs {
            let key = canonical_key(&key).map_err(|_| {
                Error::failed(message([&"invalid key: " as _, &key as _]))
            })?;
            let entry = TextEntry { line: 0, key, value };
            self.handle_entry(
                entry,
                OriginKind::CommandLine,
                None,
                None,
                Scope::Command,
                depth,
                forbid,
            )?;
        }
        Ok(())
    }
}

fn command_line_error(what: &str) -> Error {
    Error::Fatal(message([
        &what as _,
        &"\nfatal: unable to parse command-line config" as _,
    ]))
}

fn parse_unsigned_long(text: &[u8]) -> Option<u64> {
    let mut at = 0;
    while at < text.len() && text[at].is_ascii_whitespace() {
        at += 1;
    }
    let mut negative = false;
    if at < text.len() && matches!(text[at], b'+' | b'-') {
        negative = text[at] == b'-';
        at += 1;
    }
    let start = at;
    let mut value: u128 = 0;
    while at < text.len() && text[at].is_ascii_digit() {
        value = value.saturating_mul(10).saturating_add(u128::from(text[at] - b'0'));
        at += 1;
    }
    if at != text.len() {
        return None;
    }
    if at == start {
        return text.is_empty().then_some(0);
    }
    if negative && value != 0 {
        return Some(0);
    }
    Some(u64::try_from(value.min(u128::from(u64::MAX))).unwrap_or(u64::MAX))
}

type Parameter = (Vec<u8>, Option<Vec<u8>>);

fn parse_parameters(mut text: &[u8]) -> Option<Vec<Parameter>> {
    let mut pairs: Vec<Parameter> = Vec::new();
    loop {
        while text.first().is_some_and(u8::is_ascii_whitespace) {
            text = &text[1..];
        }
        if text.is_empty() {
            return Some(pairs);
        }
        let (key, rest) = crate::quote::shell_unquote(text)?;
        let (pair, rest) = match rest {
            [b'=', b'\'', ..] => {
                let (value, rest) = crate::quote::shell_unquote(&rest[1..])?;
                ((key, Some(value)), rest)
            }
            [b'=', rest @ ..] => ((key, None), rest),
            _ => match key.iter().position(|&byte| byte == b'=') {
                Some(at) => ((key[..at].to_vec(), Some(key[at + 1..].to_vec())), rest),
                None => ((key, None), rest),
            },
        };
        if !rest.first().is_none_or(u8::is_ascii_whitespace) {
            return None;
        }
        if pair.0.is_empty() {
            return None;
        }
        pairs.push(pair);
        text = rest;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OriginKind {
    File,
    Stdin,
    Blob,
    CommandLine,
}

fn include_if_condition(key: &[u8]) -> Option<&[u8]> {
    let rest = key.strip_prefix(b"includeif.")?;
    let condition = rest.strip_suffix(b".path")?;
    (!condition.is_empty()).then_some(condition)
}

fn remote_url_subsection(key: &[u8]) -> Option<&[u8]> {
    let rest = key.strip_prefix(b"remote.")?;
    rest.strip_suffix(b".url")
}



fn read_blob(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    spec: &[u8],
) -> Result<Vec<u8>> {
    let refs = Refs::open(repository)?;
    let odb = Odb::open(repository, environment, directory, &refs)?;
    let names = crate::object_name::ObjectNames::new(repository, environment, directory, &refs, &odb);
    let answer = names.resolve(
        spec,
        &crate::object_name::Options {
            hint: crate::object_name::Hint::Any,
            follow_symlinks: false,
            require_path: false,
            explain: false,
        },
    )?;
    let crate::object_name::Answer::Found(named) = answer else {
        return Err(Error::failed(message([
            &"unable to resolve config blob '" as _,
            &spec as _,
            &"'" as _,
        ])));
    };
    let object = odb
        .read(&named.oid)
        .map_err(Error::from)?
        .ok_or_else(|| {
            Error::failed(message([
                &"unable to load config blob object '" as _,
                &spec as _,
                &"'" as _,
            ]))
        })?;
    if object.kind != crate::object::ObjectKind::Blob {
        return Err(Error::failed(message([
            &"reference '" as _,
            &spec as _,
            &"' does not point to a blob" as _,
        ])));
    }
    Ok(object.data)
}
