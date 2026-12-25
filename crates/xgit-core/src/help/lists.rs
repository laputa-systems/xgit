//! Finding the commands available as `git-<name>` in the exec path and on `$PATH`, and the
//! compiled builtins. Ported from upstream `help.c` and `git.c`.

use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use crate::environment::Environment;
use crate::error::message;
use crate::help::builtins::{BUILTINS, DEPRECATED_BUILTINS};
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
    if let Some(exec_path) = exec_path {
        list_commands_in_dir(&mut main, exec_path, prefix);
        sort_unique(&mut main);
    }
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
