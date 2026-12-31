//! Finding the commands available as `git-<name>` in the exec path and on `$PATH`, and the
//! compiled builtins. Ported from upstream `help.c` and `git.c`.

use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::environment::Environment;
use crate::error::message;
use crate::help::builtins::{BUILTINS, DEPRECATED_BUILTINS, HELPERS, NO_PARSEOPT_BUILTINS};
use crate::help::table::{CATEGORY_NAMES, COMMANDS, Entry};
use crate::{Error, Result};

/// Command names without the `git-` prefix, sorted, as upstream `struct cmdnames`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandNames {
    pub main: Vec<Vec<u8>>,
    pub other: Vec<Vec<u8>>,
}

/// Whether a word is one of the compiled builtins upstream lists in `git.c`.
pub fn is_builtin(name: &[u8]) -> bool {
    let deprecated = !crate::BREAKING_CHANGES;
    BUILTINS.iter().any(|builtin| builtin.as_bytes() == name)
        || (deprecated && DEPRECATED_BUILTINS.iter().any(|builtin| builtin.as_bytes() == name))
}

fn builtin_names() -> impl Iterator<Item = &'static str> {
    let deprecated = DEPRECATED_BUILTINS.iter().filter(move |_| !crate::BREAKING_CHANGES);
    BUILTINS.iter().copied().chain(deprecated.copied())
}

/// Every builtin upstream compiles into the profile, sorted.
pub fn builtin_commands() -> Vec<Vec<u8>> {
    let mut names: Vec<Vec<u8>> = builtin_names().map(|name| name.as_bytes().to_vec()).collect();
    names.sort();
    names
}

/// The builtins upstream marks `DEPRECATED`, which the Git 3.0 build drops.
pub fn deprecated_commands() -> Vec<Vec<u8>> {
    if crate::BREAKING_CHANGES {
        return Vec::new();
    }
    DEPRECATED_BUILTINS.iter().map(|name| name.as_bytes().to_vec()).collect()
}

/// Builtins without parse-options, which `--list-cmds=parseopt` leaves out.
pub fn parseopt_commands() -> Vec<Vec<u8>> {
    builtin_commands()
        .into_iter()
        .filter(|name| !NO_PARSEOPT_BUILTINS.iter().any(|excluded| excluded.as_bytes() == name.as_slice()))
        .collect()
}

/// Upstream `list_cmds_by_config`: `completion.commands` edits the command list.
///
/// The list is sorted and deduplicated first; each word inserts one name or removes one with
/// a leading `-`. A missing setting leaves the list untouched.
///
/// # Errors
///
/// Returns a failed result when the setting has no value.
pub fn list_cmds_by_config(list: &mut Vec<Vec<u8>>, config: &Config) -> Result<()> {
    let entry = config.entries().iter().rev().find(|entry| entry.key == b"completion.commands");
    let Some(entry) = entry else { return Ok(()) };
    let value = entry.value.as_deref().ok_or_else(|| {
        Error::failed(message([&"missing value for 'completion.commands'" as _]))
    })?;
    list.sort();
    list.dedup();
    let mut at = 0;
    while at < value.len() {
        let start = at;
        while at < value.len() && value[at] != b' ' {
            at += 1;
        }
        let word = &value[start..at];
        if let Some(name) = word.strip_prefix(b"-") {
            if let Ok(index) = list.binary_search_by(|item| item.as_slice().cmp(name)) {
                list.remove(index);
            }
        } else if let Err(index) = list.binary_search_by(|item| item.as_slice().cmp(word)) {
            list.insert(index, word.to_vec());
        }
        while at < value.len() && value[at] == b' ' {
            at += 1;
        }
    }
    Ok(())
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o100 != 0)
}

fn list_commands_in_dir(names: &mut Vec<Vec<u8>>, directory: &Path, prefix: &[u8]) {
    let Ok(entries) = fs::read_dir(directory) else { return };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let bytes = file_name.as_bytes();
        let Some(rest) = bytes.strip_prefix(prefix) else { continue };
        if !is_executable(&directory.join(&file_name)) {
            continue;
        }
        let mut name = rest.to_vec();
        if name.ends_with(b".exe") {
            name.truncate(name.len() - 4);
        }
        names.push(name);
    }
}

/// The first executable file named `name` on `PATH`; an empty entry means the current
/// directory, as upstream `locate_in_PATH`. Dispatch uses it for the `git-<name>` programs.
pub fn find_in_path(environment: &Environment, name: &[u8]) -> Option<PathBuf> {
    let path = environment.get("PATH")?;
    path.as_bytes().split(|&byte| byte == b':').find_map(|directory| {
        let directory = if directory.is_empty() {
            Path::new(".")
        } else {
            Path::new(std::ffi::OsStr::from_bytes(directory))
        };
        let file = directory.join(std::ffi::OsStr::from_bytes(name));
        is_executable(&file).then_some(file)
    })
}

fn sort_unique(names: &mut Vec<Vec<u8>>) {
    names.sort();
    names.dedup();
}

fn exclude_cmds(cmds: &mut Vec<Vec<u8>>, excludes: &[Vec<u8>]) {
    cmds.retain(|name| excludes.binary_search(name).is_err());
}

/// Upstream `load_command_list`. `prefix` is the prefix commands are recognised by, `git-`.
pub fn load_command_list(
    environment: &Environment,
    exec_path: Option<&Path>,
    prefix: &[u8],
) -> CommandNames {
    let builtin_prefix = prefix.strip_prefix(b"git-").unwrap_or(prefix);
    let mut main: Vec<Vec<u8>> = builtin_names()
        .filter_map(|name| name.as_bytes().strip_prefix(builtin_prefix).map(|rest| rest.to_vec()))
        .collect();
    if prefix == b"git-" {
        main.extend(HELPERS.iter().map(|name| name.as_bytes().to_vec()));
    }
    if let Some(exec_path) = exec_path {
        list_commands_in_dir(&mut main, exec_path, prefix);
    }
    sort_unique(&mut main);
    let mut other = Vec::new();
    if let Some(path) = environment.get("PATH") {
        for directory in path.as_bytes().split(|&byte| byte == b':') {
            if let Some(exec_path) = exec_path
                && exec_path.as_os_str().as_bytes() == directory
            {
                continue;
            }
            let path = PathBuf::from(std::ffi::OsStr::from_bytes(directory));
            list_commands_in_dir(&mut other, &path, prefix);
        }
        sort_unique(&mut other);
    }
    exclude_cmds(&mut other, &main);
    CommandNames { main, other }
}

pub fn list_all_main_cmds(environment: &Environment, exec_path: Option<&Path>) -> Vec<Vec<u8>> {
    load_command_list(environment, exec_path, b"git-").main
}

pub fn list_all_other_cmds(environment: &Environment, exec_path: Option<&Path>) -> Vec<Vec<u8>> {
    load_command_list(environment, exec_path, b"git-").other
}

pub fn is_git_command(name: &[u8], environment: &Environment, exec_path: Option<&Path>) -> bool {
    if is_builtin(name) {
        return true;
    }
    let commands = load_command_list(environment, exec_path, b"git-");
    commands.main.iter().any(|command| command == name) || commands.other.iter().any(|command| command == name)
}

pub fn list_cmds_by_category(category: &[u8]) -> Result<Vec<Vec<u8>>> {
    let Some(index) = CATEGORY_NAMES.iter().position(|name| name.as_bytes() == category) else {
        return Err(Error::fatal(message([
            &"unsupported command listing type '" as _,
            &category as _,
            &"'" as _,
        ])));
    };
    let wanted = 1_u32 << index;
    Ok(COMMANDS
        .iter()
        .filter(|command| command.category & wanted != 0)
        .map(|command| drop_prefix(command).as_bytes().to_vec())
        .collect())
}

fn is_interface(category: u32) -> bool {
    category == crate::help::table::CAT_GUIDE
        || category == crate::help::table::CAT_USERINTERFACES
        || category == crate::help::table::CAT_DEVELOPERINTERFACES
}

/// Upstream `drop_prefix`: guides and interface documents keep the `git` prefix, commands lose
/// `git-`.
pub(super) fn drop_prefix(command: &Entry) -> &'static str {
    let prefix = if is_interface(command.category) { "git" } else { "git-" };
    command.name.strip_prefix(prefix).unwrap_or(command.name)
}
