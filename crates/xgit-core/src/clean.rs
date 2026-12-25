//! Removing untracked and ignored paths from the work tree.
//!
//! Ported from upstream Git `builtin/clean.c`, with directory traversal in `xgit_core::dir`
//! and exclude rules in `xgit_core::ignore`.

use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::color::{self, ColorBool};
use crate::config::Config;
use crate::ctype;
use crate::dir::{Dir, Flags, index_name_is_other};
use crate::environment::Environment;
use crate::error::errno_text;
use crate::ignore::Dtype;
use crate::index::Index;
use crate::odb::Odb;
use crate::path::relative_path;
use crate::pathspec::Pathspec;
use crate::quote;
use crate::repository::Repository;
use crate::{Error, Result, trace2};

mod interactive;
mod nested;

pub use interactive::{ColumnOptions, MenuChoice};

/// Options of `git clean`.
#[derive(Clone, Debug, Default)]
pub struct Options {
    pub dry_run: bool,
    pub quiet: bool,
    pub force: u32,
    pub interactive: bool,
    pub remove_directories: bool,
    pub excludes: Vec<Vec<u8>>,
    pub ignored: bool,
    pub ignored_only: bool,
}

/// Settings `git clean` reads from configuration.
#[derive(Clone, Debug)]
pub struct Settings {
    pub require_force: bool,
    pub quote_path: bool,
    pub color_interactive: ColorBool,
    pub colors: Colors,
    pub columns: ColumnOptions,
}

/// The six color slots of interactive cleaning, in the order `CLEAN_COLOR_*`.
#[derive(Clone, Debug)]
pub struct Colors {
    pub error: Vec<u8>,
    pub header: Vec<u8>,
    pub help: Vec<u8>,
    pub plain: Vec<u8>,
    pub prompt: Vec<u8>,
    pub reset: Vec<u8>,
}

impl Colors {
    fn defaults() -> Result<Self> {
        Ok(Self {
            error: color::parse(b"bold red").unwrap_or_default(),
            header: color::parse(b"bold").unwrap_or_default(),
            help: color::parse(b"bold red").unwrap_or_default(),
            plain: color::parse(b"normal").unwrap_or_default(),
            prompt: color::parse(b"bold blue").unwrap_or_default(),
            reset: color::parse(b"reset").unwrap_or_default(),
        })
    }
}

static SLOTS: [(&[u8], usize); 6] = [
    (b"error", 0),
    (b"header", 1),
    (b"help", 2),
    (b"plain", 3),
    (b"prompt", 4),
    (b"reset", 5),
];

impl Settings {
    pub fn from_config(config: &Config) -> Result<Self> {
        let mut require_force = true;
        let mut color_interactive: Option<ColorBool> = None;
        let mut color_ui: Option<ColorBool> = None;
        let mut colors = Colors::defaults()?;
        let mut column_values: Vec<Vec<u8>> = Vec::new();
        for entry in config.entries() {
            let key = entry.key.as_slice();
            if key == b"clean.requireforce" {
                require_force = entry.flag()?;
            } else if key == b"color.interactive" {
                color_interactive = Some(ColorBool::from_entry(entry)?);
            } else if key == b"color.ui" {
                color_ui = Some(ColorBool::from_entry(entry)?);
            } else if let Some(slot) = key.strip_prefix(b"color.interactive.") {
                let Some(&(_, index)) = SLOTS.iter().find(|(name, _)| *name == slot) else {
                    continue;
                };
                let value = entry.value.as_deref().ok_or_else(|| {
                    Error::fatal("missing value for 'color.interactive' configuration")
                })?;
                let parsed = color::parse(value).ok_or_else(|| {
                    Error::fatal(format!(
                        "invalid color value: {}",
                        String::from_utf8_lossy(value)
                    ))
                })?;
                match index {
                    0 => colors.error = parsed,
                    1 => colors.header = parsed,
                    2 => colors.help = parsed,
                    3 => colors.plain = parsed,
                    4 => colors.prompt = parsed,
                    _ => colors.reset = parsed,
                }
            } else if key == b"column.ui" || key == b"column.clean" {
                let value = entry
                    .value
                    .clone()
                    .ok_or_else(|| Error::fatal("missing value for column configuration"))?;
                column_values.push(value);
            }
        }
        let columns = ColumnOptions::from_values(&column_values)?;
        Ok(Self {
            require_force,
            quote_path: config.flag("core.quotepath")?.unwrap_or(true),
            color_interactive: color_interactive.unwrap_or(color_ui.unwrap_or(ColorBool::Auto)),
            colors,
            columns,
        })
    }

    pub fn colors_enabled(&self, environment: &Environment, stdout_is_terminal: bool) -> Result<bool> {
        self.color_interactive.wants_color(environment, stdout_is_terminal)
    }
}

pub fn quote_path(path: &[u8], prefix: &[u8], quote_path: bool) -> Vec<u8> {
    let relative = relative_path(path, prefix);
    let mut out = Vec::new();
    quote::quote_c_style(&relative, quote_path, &mut out);
    out
}

fn warning_errno(err: &mut dyn Write, template: &str, name: &[u8], error: &std::io::Error) {
    let mut line = b"warning: ".to_vec();
    let mut text = template.as_bytes().to_vec();
    if let Some(at) = find_percent_s(&text) {
        let mut replaced = Vec::new();
        replaced.extend_from_slice(&text[..at]);
        replaced.extend_from_slice(name);
        replaced.extend_from_slice(&text[at + 2..]);
        text = replaced;
    }
    line.extend_from_slice(&text);
    line.extend_from_slice(b": ");
    line.extend_from_slice(errno_text(error).as_bytes());
    line.push(b'\n');
    let _ = err.write_all(&ctype::without_controls(&line));
}

fn find_percent_s(text: &[u8]) -> Option<usize> {
    text.windows(2).position(|window| window == b"%s")
}

fn warning(err: &mut dyn Write, template: &str, name: &[u8]) {
    let mut line = b"warning: ".to_vec();
    let mut text = template.as_bytes().to_vec();
    if let Some(at) = find_percent_s(&text) {
        let mut replaced = Vec::new();
        replaced.extend_from_slice(&text[..at]);
        replaced.extend_from_slice(name);
        replaced.extend_from_slice(&text[at + 2..]);
        text = replaced;
    }
    line.extend_from_slice(&text);
    line.push(b'\n');
    let _ = err.write_all(&ctype::without_controls(&line));
}

fn configure_excludes(dir: &mut Dir<'_>, options: &Options) -> Result<()> {
    for pattern in &options.excludes {
        dir.add_command_line_pattern(pattern);
    }
    if !options.ignored {
        dir.setup_standard_excludes()?;
    }
    Ok(())
}

fn contains_entry(out: &[u8], inside: &[u8]) -> bool {
    out.len() < inside.len() && out.last() == Some(&b'/') && inside.starts_with(out)
}

fn collapse_entries(entries: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    let mut result: Vec<Vec<u8>> = Vec::new();
    let mut at = 0usize;
    while at < entries.len() {
        let entry = entries[at].clone();
        at += 1;
        while at < entries.len() && contains_entry(&entry, &entries[at]) {
            at += 1;
        }
        result.push(entry);
    }
    result
}

fn emit(out: &mut dyn Write, bytes: &[u8]) -> Result<()> {
    out.write_all(bytes).map_err(|error| {
        if error.kind() == std::io::ErrorKind::BrokenPipe {
            Error::ClosedOutput
        } else {
            Error::fatal(format!(
                "write failure on standard output: {}",
                errno_text(&error)
            ))
        }
    })
}


struct Expander<'a, 'w> {
    root: &'a Path,
    checker: &'a mut Dir<'a>,
    err: &'w mut dyn Write,
    skip_nested: bool,
}

impl Expander<'_, '_> {
    fn expand(&mut self, dir_rel: &[u8]) -> Result<(Vec<Vec<u8>>, bool)> {
        let full = self.root.join(OsStr::from_bytes(dir_rel));
        let listing = match fs::read_dir(&full) {
            Ok(listing) => listing,
            Err(error) => {
                let shown: &[u8] = if dir_rel.is_empty() { b"." } else { dir_rel };
                let mut text = b"could not open directory '".to_vec();
                text.extend_from_slice(shown);
                text.extend_from_slice(b"': ");
                text.extend_from_slice(errno_text(&error).as_bytes());
                warning(self.err, "%s", &text);
                return Ok((Vec::new(), false));
            }
        };
        let mut names: Vec<Vec<u8>> = Vec::new();
        for entry in listing {
            let Ok(entry) = entry else { continue };
            let name = entry.file_name().as_bytes().to_vec();
            if name == b"." || name == b".." {
                continue;
            }
            names.push(name);
        }
        names.sort();
        let mut result = Vec::new();
        let mut has_ignored = false;
        for name in names {
            if name == b".git" {
                continue;
            }
            let mut child = dir_rel.to_vec();
            child.extend_from_slice(&name);
            let child_path = self.root.join(OsStr::from_bytes(&child));
            let Ok(meta) = fs::symlink_metadata(&child_path) else {
                continue;
            };
            let dtype = if meta.is_dir() {
                Dtype::Dir
            } else if meta.is_symlink() {
                Dtype::Symlink
            } else {
                Dtype::File
            };
            if self.skip_nested && meta.is_dir() && nested::is_nonbare_repository_dir(self.root, &child) {
                continue;
            }
            if self.checker.is_excluded(&child, dtype)? {
                has_ignored = true;
                continue;
            }
            if meta.is_dir() {
                let mut subdir = child;
                subdir.push(b'/');
                let (children, child_ignored) = self.expand(&subdir)?;
                if child_ignored {
                    has_ignored = true;
                    result.extend(children);
                } else {
                    result.push(subdir);
                }
            } else {
                result.push(child);
            }
        }
        Ok((result, has_ignored))
    }
}

#[expect(clippy::too_many_arguments, reason = "mirrors upstream arguments")]
fn collect_entries(
    environment: &Environment,
    repository: &Repository,
    index: &Index,
    odb: &Odb,
    pathspec: &Pathspec,
    options: &Options,
    root: &Path,
    err: &mut dyn Write,
) -> Result<Vec<Vec<u8>>> {
    let mut dir = Dir::new(environment, repository, index, Some(odb), odb.notices())?;
    configure_excludes(&mut dir, options)?;
    dir.flags.insert(Flags::SHOW_OTHER_DIRECTORIES);
    if options.ignored_only {
        dir.flags.insert(Flags::SHOW_IGNORED);
    }
    let repo_id = trace2::RepositoryId::of(repository);
    let region = trace2::Region::new("dir", "read_directory", Some(repo_id));
    trace2::region_enter(&region);
    dir.fill_directory(pathspec)?;
    trace2::data_integer("read_directory", Some(repo_id), "directories-visited", 1);
    trace2::region_leave(&region);
    let mut entries: Vec<Vec<u8>> = dir.entries().iter().map(|entry| entry.name.clone()).collect();
    if options.force <= 1 {
        entries.retain(|name| {
            !(name.ends_with(b"/") && nested::is_nonbare_repository_dir(root, name))
        });
    }
    if options.remove_directories && !options.ignored_only {
        let mut checker = Dir::new(environment, repository, index, Some(odb), odb.notices())?;
        configure_excludes(&mut checker, options)?;
        let mut expander = Expander {
            root,
            checker: &mut checker,
            err,
            skip_nested: options.force <= 1,
        };
        let mut expanded = Vec::new();
        for entry in entries {
            if entry.ends_with(b"/") {
                let (children, has_ignored) = expander.expand(&entry)?;
                if has_ignored {
                    expanded.extend(children);
                } else {
                    expanded.push(entry);
                }
            } else {
                expanded.push(entry);
            }
        }
        entries = expanded;
    }
    entries.sort();
    Ok(collapse_entries(entries))
}

#[expect(clippy::too_many_arguments, reason = "mirrors upstream arguments")]
fn remove_dirs(
    root: &Path,
    path: &[u8],
    prefix: &[u8],
    keep_nested: bool,
    dry_run: bool,
    quiet: bool,
    original_directory: &Path,
    quote_path_enabled: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
    dir_gone: &mut bool,
) -> Result<bool> {
    *dir_gone = true;
    if keep_nested && nested::is_nonbare_repository_dir(root, path) {
        if !quiet {
            let quoted = quote_path(path, prefix, quote_path_enabled);
            let mut line = if dry_run { b"Would skip repository ".to_vec() } else { b"Skipping repository ".to_vec() };
            line.extend_from_slice(&quoted);
            line.push(b'\n');
            emit(out, &line)?;
        }
        *dir_gone = false;
        return Ok(false);
    }
    let full = root.join(OsStr::from_bytes(path));
    let mut ret = false;
    let mut dels: Vec<Vec<u8>> = Vec::new();
    let listing = match fs::read_dir(&full) {
        Ok(listing) => listing,
        Err(_) => {
            let removed = if dry_run { Ok(()) } else { fs::remove_dir(&full) };
            match removed {
                Ok(()) => return Ok(false),
                Err(remove_error) => {
                    let quoted = quote_path(path, prefix, quote_path_enabled);
                    warning_errno(err, "failed to remove %s", &quoted, &remove_error);
                    *dir_gone = false;
                    return Ok(true);
                }
            }
        }
    };
    let mut base = path.to_vec();
    if base.last() != Some(&b'/') {
        base.push(b'/');
    }
    for entry in listing {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let mut child = base.clone();
        child.extend_from_slice(name.as_bytes());
        let child_full = root.join(OsStr::from_bytes(&child));
        let meta = match fs::symlink_metadata(&child_full) {
            Ok(meta) => meta,
            Err(error) => {
                let quoted = quote_path(&child, prefix, quote_path_enabled);
                warning_errno(err, "could not lstat %s", &quoted, &error);
                *dir_gone = false;
                ret = true;
                break;
            }
        };
        if meta.is_dir() {
            let mut child_gone = true;
            let child_ret = remove_dirs(
                root,
                &child,
                prefix,
                keep_nested,
                dry_run,
                quiet,
                original_directory,
                quote_path_enabled,
                out,
                err,
                &mut child_gone,
            )?;
            if child_ret {
                ret = true;
            }
            if child_gone {
                dels.push(quote_path(&child, prefix, quote_path_enabled));
            } else {
                *dir_gone = false;
            }
            continue;
        }
        let removed = if dry_run { Ok(()) } else { fs::remove_file(&child_full) };
        match removed {
            Ok(()) => dels.push(quote_path(&child, prefix, quote_path_enabled)),
            Err(error) => {
                let quoted = quote_path(&child, prefix, quote_path_enabled);
                warning_errno(err, "failed to remove %s", &quoted, &error);
                *dir_gone = false;
                ret = true;
            }
        }
    }
    if *dir_gone {
        let real = fs::canonicalize(&full).unwrap_or_else(|_| full.clone());
        if real == original_directory {
            if dry_run {
                emit(out, b"Would refuse to remove current working directory\n")?;
            } else {
                emit(out, b"Refusing to remove current working directory\n")?;
            }
            *dir_gone = false;
        } else {
            let removed = if dry_run { Ok(()) } else { fs::remove_dir(&full) };
            if let Err(error) = removed {
                let quoted = quote_path(path, prefix, quote_path_enabled);
                warning_errno(err, "failed to remove %s", &quoted, &error);
                *dir_gone = false;
                ret = true;
            }
        }
    }
    if !*dir_gone && !quiet {
        for quoted in &dels {
            let mut line = if dry_run { b"Would remove ".to_vec() } else { b"Removing ".to_vec() };
            line.extend_from_slice(quoted);
            line.push(b'\n');
            emit(out, &line)?;
        }
    }
    Ok(ret)
}

#[expect(clippy::too_many_arguments, reason = "mirrors upstream arguments")]
pub fn run(
    environment: &Environment,
    repository: &Repository,
    index: &Index,
    odb: &Odb,
    pathspec: &Pathspec,
    prefix: &[u8],
    original_directory: &Path,
    options: &Options,
    settings: &Settings,
    colors_on: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
    input: &mut dyn BufRead,
) -> Result<u8> {
    if settings.require_force && options.force == 0 && !options.interactive && !options.dry_run {
        return Err(Error::fatal("clean.requireForce is true and -f not given: refusing to clean"));
    }
    if options.ignored && options.ignored_only {
        return Err(Error::fatal("options '-x' and '-X' cannot be used together"));
    }
    let root = repository
        .work_tree
        .as_deref()
        .ok_or_else(|| Error::fatal("this operation must be run in a work tree"))?;
    let entries = collect_entries(environment, repository, index, odb, pathspec, options, root, err)?;
    let mut del_list: Vec<Vec<u8>> = Vec::new();
    for name in entries {
        if !index_name_is_other(index, &name)? {
            continue;
        }
        let full = root.join(OsStr::from_bytes(&name));
        let meta = match fs::symlink_metadata(&full) {
            Ok(meta) => meta,
            Err(error) => {
                let mut message = b"Cannot lstat '".to_vec();
                message.extend_from_slice(&name);
                message.extend_from_slice(b"': ");
                message.extend_from_slice(errno_text(&error).as_bytes());
                return Err(Error::fatal(message));
            }
        };
        if meta.is_dir() && !options.remove_directories {
            continue;
        }
        del_list.push(relative_path(&name, prefix));
    }
    if options.interactive && !del_list.is_empty() {
        del_list = interactive::main_loop(
            del_list,
            settings,
            colors_on,
            environment,
            repository,
            index,
            odb,
            out,
            input,
        )?;
    }
    let mut errors = 0u32;
    for item in &del_list {
        let mut relative_to_root = prefix.to_vec();
        relative_to_root.extend_from_slice(item);
        let full = root.join(OsStr::from_bytes(&relative_to_root));
        let Ok(meta) = fs::symlink_metadata(&full) else { continue };
        let qname = quote_path(item, b"", settings.quote_path);
        if meta.is_dir() {
            let mut gone = true;
            let failed = remove_dirs(
                root,
                &relative_to_root,
                prefix,
                options.force <= 1,
                options.dry_run,
                options.quiet,
                original_directory,
                settings.quote_path,
                out,
                err,
                &mut gone,
            )?;
            if failed {
                errors += 1;
            }
            if gone && !options.quiet {
                let mut line = if options.dry_run { b"Would remove ".to_vec() } else { b"Removing ".to_vec() };
                line.extend_from_slice(&qname);
                line.push(b'\n');
                emit(out, &line)?;
            }
        } else {
            let removed = if options.dry_run { Ok(()) } else { fs::remove_file(&full) };
            match removed {
                Ok(()) => {
                    if !options.quiet {
                        let mut line =
                            if options.dry_run { b"Would remove ".to_vec() } else { b"Removing ".to_vec() };
                        line.extend_from_slice(&qname);
                        line.push(b'\n');
                        emit(out, &line)?;
                    }
                }
                Err(error) => {
                    warning_errno(err, "failed to remove %s", &qname, &error);
                    errors += 1;
                }
            }
        }
    }
    Ok(u8::from(errors != 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn nested_entries_are_dropped_inside_a_kept_directory() {
        let entries = vec![
            b"build/".to_vec(),
            b"build/lib.so".to_vec(),
            b"docs/".to_vec(),
            b"docs/a".to_vec(),
            b"docs/b".to_vec(),
            b"top".to_vec(),
        ];
        let kept = collapse_entries(entries);
        assert_eq!(kept, [b"build/".to_vec(), b"docs/".to_vec(), b"top".to_vec()]);
    }

    #[test]
    fn settings_default_to_requiring_force_and_quoting_paths() {
        let settings = Settings::from_config(&Config::default()).unwrap();
        assert!(settings.require_force);
        assert!(settings.quote_path);
        assert_eq!(settings.color_interactive, ColorBool::Auto);
    }

    #[test]
    fn settings_read_require_force_colors_and_column_mode() {
        let mut environment = Environment::default();
        environment.set("GIT_CONFIG_NOSYSTEM", "1");
        environment.push_config(b"clean.requireForce", Some(b"false"));
        environment.push_config(b"color.interactive", Some(b"always"));
        environment.push_config(b"color.interactive.header", Some(b"blue"));
        environment.push_config(b"column.ui", Some(b"row"));
        let config = Config::load(&environment, None).unwrap();
        let settings = Settings::from_config(&config).unwrap();
        assert!(!settings.require_force);
        assert_eq!(settings.color_interactive, ColorBool::Always);
        assert_eq!(settings.colors.header, b"\x1b[34m");
        let mut out = Vec::new();
        let columns = ColumnOptions::from_values(&[b"plain".to_vec()]).unwrap();
        columns.print_dels(&mut out, &[b"a".to_vec(), b"b".to_vec()], true).unwrap();
        assert_eq!(out, b"  a\n  b\n");
    }

    #[test]
    fn quote_path_is_relative_to_the_command_prefix() {
        assert_eq!(quote_path(b"src/part3.c", b"src/", true), b"part3.c");
        assert_eq!(quote_path(b"src/part3.c", b"docs/", true), b"../src/part3.c");
        assert_eq!(quote_path(b"a b", b"", true), b"a b");
        assert_eq!(quote_path(b"a\tb", b"", true), b"\"a\\tb\"");
    }
}
