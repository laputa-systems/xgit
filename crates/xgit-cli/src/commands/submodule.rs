//! `git submodule`: the porcelain dispatch of upstream `git-submodule.sh`.

use std::ffi::{OsStr, OsString};
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::Result;

use crate::context::Context;

use super::submodule_helper::run_helper;

const USAGE: &[u8] = b"usage: git submodule [--quiet] [--cached]
   or: git submodule [--quiet] add [-b <branch>] [-f|--force] [--name <name>] [--reference <repository>] [--] <repository> [<path>]
   or: git submodule [--quiet] status [--cached] [--recursive] [--] [<path>...]
   or: git submodule [--quiet] init [--] [<path>...]
   or: git submodule [--quiet] deinit [-f|--force] (--all| [--] <path>...)
   or: git submodule [--quiet] update [--init [--filter=<filter-spec>]] [--remote] [-N|--no-fetch] [-f|--force] [--checkout|--merge|--rebase] [--[no-]recommend-shallow] [--reference <repository>] [--recursive] [--[no-]single-branch] [--] [<path>...]
   or: git submodule [--quiet] set-branch (--default|--branch <branch>) [--] <path>
   or: git submodule [--quiet] set-url [--] <path> <newurl>
   or: git submodule [--quiet] summary [--cached|--files] [--summary-limit <n>] [commit] [--] [<path>...]
   or: git submodule [--quiet] foreach [--recursive] <command>
   or: git submodule [--quiet] sync [--recursive] [--] [<path>...]
   or: git submodule [--quiet] absorbgitdirs [--] [<path>...]
";

fn shell_usage() -> Result<u8> {
    let _ = io::stderr().lock().write_all(USAGE);
    Ok(1)
}

fn words(arguments: &[OsString]) -> Vec<Vec<u8>> {
    arguments.iter().map(|word| word.as_bytes().to_vec()).collect()
}

fn os_words(words: &[Vec<u8>]) -> Vec<OsString> {
    words.iter().map(|word| OsString::from(OsStr::from_bytes(word))).collect()
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    if arguments.len() == 1 && (arguments[0] == "-h" || arguments[0] == "--help-all") {
        context.out.write_all(USAGE).map_err(|error| {
            xgit_core::Error::fatal(format!("write error: {error}"))
        })?;
        return Ok(0);
    }
    let repository = context.repository()?;
    let prefix = context.enter_work_tree(&repository)?;
    let prefix_bytes = prefix.as_bytes().to_vec();
    context.environment.set("GIT_PROTOCOL_FROM_USER", "0");
    let input = words(arguments);
    let mut quiet = false;
    let mut cached = false;
    let mut command: Option<Vec<u8>> = None;
    let mut index = 0usize;
    while index < input.len() && command.is_none() {
        let word = input[index].as_slice();
        match word {
            b"add" | b"foreach" | b"init" | b"deinit" | b"update" | b"set-branch" | b"set-url"
            | b"status" | b"summary" | b"sync" | b"absorbgitdirs" => {
                command = Some(word.to_vec());
            }
            b"-q" | b"--quiet" => quiet = true,
            b"--cached" => cached = true,
            b"--" => break,
            _ if word.starts_with(b"-") => return shell_usage(),
            _ => break,
        }
        index += 1;
    }
    let command = match command {
        Some(command) => command,
        None => {
            if index != input.len() {
                return shell_usage();
            }
            b"status".to_vec()
        }
    };
    if cached && command != b"status" && command != b"summary" {
        return shell_usage();
    }
    let rest = &input[index..];
    let mut quiet_arg = if quiet { vec![b"--quiet".to_vec()] } else { Vec::new() };
    let translated: std::result::Result<Vec<Vec<u8>>, ShellUsage> = match command.as_slice() {
        b"add" => translate_add(rest, &mut quiet_arg),
        b"foreach" => translate_foreach(rest, &mut quiet_arg),
        b"init" => translate_init(rest, &mut quiet_arg),
        b"deinit" => translate_deinit(rest, &mut quiet_arg),
        b"update" => translate_update(rest, &mut quiet_arg),
        b"set-branch" => translate_set_branch(rest, &mut quiet_arg),
        b"set-url" => translate_set_url(rest, &mut quiet_arg),
        b"summary" => translate_summary(rest, cached),
        b"status" => translate_status(rest, &mut quiet_arg, cached),
        b"sync" => translate_sync(rest, &mut quiet_arg),
        b"absorbgitdirs" => {
            let mut args = vec![b"absorbgitdirs".to_vec()];
            args.extend_from_slice(rest);
            Ok(args)
        }
        _ => return shell_usage(),
    };
    let helper_args = match translated {
        Ok(args) => args,
        Err(ShellUsage) => return shell_usage(),
    };
    run_helper(context, &repository, &prefix_bytes, &os_words(&helper_args))
}

fn take_option_with_value(
    input: &[Vec<u8>],
    index: &mut usize,
    prefix: &[u8],
) -> Option<Vec<u8>> {
    *index += 1;
    let value = input.get(*index)?.clone();
    if value.is_empty() {
        return None;
    }
    let mut option = prefix.to_vec();
    option.extend_from_slice(&value);
    Some(option)
}

type ShellResult<T> = std::result::Result<T, ShellUsage>;

fn translate_add(rest: &[Vec<u8>], quiet: &mut Vec<Vec<u8>>) -> ShellResult<Vec<Vec<u8>>> {
    let mut force = Vec::new();
    let mut progress = Vec::new();
    let mut branch = Vec::new();
    let mut reference = Vec::new();
    let mut ref_storage = Vec::new();
    let mut object_storage = Vec::new();
    let mut dissociate = Vec::new();
    let mut name = Vec::new();
    let mut depth = Vec::new();
    let mut index = 0usize;
    while index < rest.len() {
        let word = rest[index].as_slice();
        match word {
            b"-b" | b"--branch" => {
                let Some(value) = take_option_with_value(rest, &mut index, b"--branch=") else {
                    return Err(ShellUsage);
                };
                branch = vec![value];
            }
            _ if word.starts_with(b"-b") || word.starts_with(b"--branch=") => {
                branch = vec![word.to_vec()];
            }
            b"-f" | b"--force" => force = vec![word.to_vec()],
            b"-q" | b"--quiet" => *quiet = vec![b"--quiet".to_vec()],
            b"--progress" => progress = vec![b"--progress".to_vec()],
            b"--reference" => {
                let Some(value) = take_option_with_value(rest, &mut index, b"--reference=") else {
                    return Err(ShellUsage);
                };
                reference = vec![value];
            }
            _ if word.starts_with(b"--reference=") => reference = vec![word.to_vec()],
            b"--ref-format" | b"--ref-storage-format" => {
                let Some(value) = take_option_with_value(rest, &mut index, b"--ref-storage-format=") else {
                    return Err(ShellUsage);
                };
                ref_storage = vec![value];
            }
            _ if word.starts_with(b"--ref-format=") || word.starts_with(b"--ref-storage-format=") => {
                ref_storage = vec![word.to_vec()];
            }
            b"--object-storage-format" => {
                let Some(value) = take_option_with_value(rest, &mut index, b"--object-storage-format=") else {
                    return Err(ShellUsage);
                };
                object_storage = vec![value];
            }
            _ if word.starts_with(b"--object-storage-format=") => object_storage = vec![word.to_vec()],
            b"--dissociate" => dissociate = vec![b"--dissociate".to_vec()],
            b"--name" => {
                let Some(value) = take_option_with_value(rest, &mut index, b"--name=") else {
                    return Err(ShellUsage);
                };
                name = vec![value];
            }
            _ if word.starts_with(b"--name=") => name = vec![word.to_vec()],
            b"--depth" => {
                let Some(value) = take_option_with_value(rest, &mut index, b"--depth=") else {
                    return Err(ShellUsage);
                };
                depth = vec![value];
            }
            _ if word.starts_with(b"--depth=") => depth = vec![word.to_vec()],
            b"--" => {
                index += 1;
                break;
            }
            _ if word.starts_with(b"-") => return Err(ShellUsage),
            _ => break,
        }
        index += 1;
    }
    let positionals = &rest[index..];
    if positionals.is_empty() {
        return Err(ShellUsage);
    }
    let mut args = vec![b"add".to_vec()];
    args.append(quiet);
    for option in [force, progress, branch, reference, ref_storage, object_storage, dissociate, name, depth] {
        args.extend(option);
    }
    args.push(b"--".to_vec());
    args.extend(positionals.iter().cloned());
    Ok(args)
}

fn translate_foreach(rest: &[Vec<u8>], quiet: &mut Vec<Vec<u8>>) -> ShellResult<Vec<Vec<u8>>> {
    let mut recursive = Vec::new();
    let mut index = 0usize;
    while index < rest.len() {
        let word = rest[index].as_slice();
        match word {
            b"-q" | b"--quiet" => *quiet = vec![b"--quiet".to_vec()],
            b"--recursive" => recursive = vec![b"--recursive".to_vec()],
            _ if word.starts_with(b"-") => return Err(ShellUsage),
            _ => break,
        }
        index += 1;
    }
    let mut args = vec![b"foreach".to_vec()];
    args.append(quiet);
    args.extend(recursive);
    args.push(b"--".to_vec());
    args.extend(rest[index..].iter().cloned());
    Ok(args)
}

fn translate_init(rest: &[Vec<u8>], quiet: &mut Vec<Vec<u8>>) -> ShellResult<Vec<Vec<u8>>> {
    let mut index = 0usize;
    while index < rest.len() {
        let word = rest[index].as_slice();
        match word {
            b"-q" | b"--quiet" => *quiet = vec![b"--quiet".to_vec()],
            b"--" => {
                index += 1;
                break;
            }
            _ if word.starts_with(b"-") => return Err(ShellUsage),
            _ => break,
        }
        index += 1;
    }
    let mut args = vec![b"init".to_vec()];
    args.append(quiet);
    args.push(b"--".to_vec());
    args.extend(rest[index..].iter().cloned());
    Ok(args)
}

fn translate_deinit(rest: &[Vec<u8>], quiet: &mut Vec<Vec<u8>>) -> ShellResult<Vec<Vec<u8>>> {
    let mut force = Vec::new();
    let mut all = Vec::new();
    let mut index = 0usize;
    while index < rest.len() {
        let word = rest[index].as_slice();
        match word {
            b"-f" | b"--force" => force = vec![b"--force".to_vec()],
            b"-q" | b"--quiet" => *quiet = vec![b"--quiet".to_vec()],
            b"--all" => all = vec![b"--all".to_vec()],
            b"--" => {
                index += 1;
                break;
            }
            _ if word.starts_with(b"-") => return Err(ShellUsage),
            _ => break,
        }
        index += 1;
    }
    let mut args = vec![b"deinit".to_vec()];
    args.append(quiet);
    args.extend(force);
    args.extend(all);
    args.push(b"--".to_vec());
    args.extend(rest[index..].iter().cloned());
    Ok(args)
}

fn translate_update(rest: &[Vec<u8>], quiet: &mut Vec<Vec<u8>>) -> ShellResult<Vec<Vec<u8>>> {
    let mut force = Vec::new();
    let mut progress = Vec::new();
    let mut remote = Vec::new();
    let mut recursive = Vec::new();
    let mut init = Vec::new();
    let mut nofetch = Vec::new();
    let mut rebase = Vec::new();
    let mut merge = Vec::new();
    let mut checkout = Vec::new();
    let mut ref_storage = Vec::new();
    let mut object_storage = Vec::new();
    let mut reference = Vec::new();
    let mut dissociate = Vec::new();
    let mut depth = Vec::new();
    let mut require_init = Vec::new();
    let mut single_branch = Vec::new();
    let mut recommend_shallow = Vec::new();
    let mut jobs = Vec::new();
    let mut filter = Vec::new();
    let mut index = 0usize;
    while index < rest.len() {
        let word = rest[index].as_slice();
        match word {
            b"-q" | b"--quiet" => *quiet = vec![b"--quiet".to_vec()],
            b"-v" | b"--verbose" => quiet.clear(),
            b"--progress" => progress = vec![b"--progress".to_vec()],
            b"-i" | b"--init" => init = vec![b"--init".to_vec()],
            b"--require-init" => require_init = vec![b"--require-init".to_vec()],
            b"--remote" => remote = vec![b"--remote".to_vec()],
            b"-N" | b"--no-fetch" => nofetch = vec![b"--no-fetch".to_vec()],
            b"-f" | b"--force" => force = vec![b"--force".to_vec()],
            b"-r" | b"--rebase" => rebase = vec![b"--rebase".to_vec()],
            b"-m" | b"--merge" => merge = vec![b"--merge".to_vec()],
            b"--recursive" => recursive = vec![b"--recursive".to_vec()],
            b"--checkout" => checkout = vec![b"--checkout".to_vec()],
            b"--recommend-shallow" | b"--no-recommend-shallow" => recommend_shallow = vec![word.to_vec()],
            b"--single-branch" | b"--no-single-branch" => single_branch = vec![word.to_vec()],
            b"--dissociate" => dissociate = vec![b"--dissociate".to_vec()],
            b"--ref-format" | b"--ref-storage-format" => {
                let Some(value) = take_option_with_value(rest, &mut index, b"--ref-storage-format=") else {
                    return Err(ShellUsage);
                };
                ref_storage = vec![value];
            }
            _ if word.starts_with(b"--ref-format=") || word.starts_with(b"--ref-storage-format=") => {
                ref_storage = vec![word.to_vec()];
            }
            b"--object-storage-format" => {
                let Some(value) = take_option_with_value(rest, &mut index, b"--object-storage-format=") else {
                    return Err(ShellUsage);
                };
                object_storage = vec![value];
            }
            _ if word.starts_with(b"--object-storage-format=") => object_storage = vec![word.to_vec()],
            b"--reference" => {
                let Some(value) = take_option_with_value(rest, &mut index, b"--reference=") else {
                    return Err(ShellUsage);
                };
                reference = vec![value];
            }
            _ if word.starts_with(b"--reference=") => reference = vec![word.to_vec()],
            b"--depth" => {
                let Some(value) = take_option_with_value(rest, &mut index, b"--depth=") else {
                    return Err(ShellUsage);
                };
                depth = vec![value];
            }
            _ if word.starts_with(b"--depth=") => depth = vec![word.to_vec()],
            b"-j" | b"--jobs" => {
                let Some(value) = take_option_with_value(rest, &mut index, b"--jobs=") else {
                    return Err(ShellUsage);
                };
                jobs = vec![value];
            }
            _ if word.starts_with(b"-j") || word.starts_with(b"--jobs=") => jobs = vec![word.to_vec()],
            b"--filter" => {
                let Some(value) = take_option_with_value(rest, &mut index, b"--filter=") else {
                    return Err(ShellUsage);
                };
                filter = vec![value];
            }
            _ if word.starts_with(b"--filter=") => filter = vec![word.to_vec()],
            b"--" => {
                index += 1;
                break;
            }
            _ if word.starts_with(b"-") => return Err(ShellUsage),
            _ => break,
        }
        index += 1;
    }
    let mut args = vec![b"update".to_vec()];
    args.append(quiet);
    for option in [
        force, progress, remote, recursive, init, nofetch, rebase, merge, checkout, ref_storage,
        object_storage, reference, dissociate, depth, require_init, single_branch,
        recommend_shallow, jobs, filter,
    ] {
        args.extend(option);
    }
    args.push(b"--".to_vec());
    args.extend(rest[index..].iter().cloned());
    Ok(args)
}

fn translate_set_branch(rest: &[Vec<u8>], quiet: &mut Vec<Vec<u8>>) -> ShellResult<Vec<Vec<u8>>> {
    let mut default = Vec::new();
    let mut branch = Vec::new();
    let mut index = 0usize;
    while index < rest.len() {
        let word = rest[index].as_slice();
        match word {
            b"-q" | b"--quiet" => *quiet = vec![b"--quiet".to_vec()],
            b"-d" | b"--default" => default = vec![b"--default".to_vec()],
            b"-b" | b"--branch" => {
                let Some(value) = take_option_with_value(rest, &mut index, b"--branch=") else {
                    return Err(ShellUsage);
                };
                branch = vec![value];
            }
            _ if word.starts_with(b"-b") || word.starts_with(b"--branch=") => {
                branch = vec![word.to_vec()];
            }
            b"--" => {
                index += 1;
                break;
            }
            _ if word.starts_with(b"-") => return Err(ShellUsage),
            _ => break,
        }
        index += 1;
    }
    let mut args = vec![b"set-branch".to_vec()];
    args.append(quiet);
    for option in [branch, default] {
        args.extend(option);
    }
    args.push(b"--".to_vec());
    args.extend(rest[index..].iter().cloned());
    Ok(args)
}

fn translate_set_url(rest: &[Vec<u8>], quiet: &mut Vec<Vec<u8>>) -> ShellResult<Vec<Vec<u8>>> {
    let mut index = 0usize;
    while index < rest.len() {
        let word = rest[index].as_slice();
        match word {
            b"-q" | b"--quiet" => *quiet = vec![b"--quiet".to_vec()],
            b"--" => {
                index += 1;
                break;
            }
            _ if word.starts_with(b"-") => return Err(ShellUsage),
            _ => break,
        }
        index += 1;
    }
    let mut args = vec![b"set-url".to_vec()];
    args.append(quiet);
    args.push(b"--".to_vec());
    args.extend(rest[index..].iter().cloned());
    Ok(args)
}

fn translate_summary(rest: &[Vec<u8>], cached: bool) -> ShellResult<Vec<Vec<u8>>> {
    let mut files = Vec::new();
    let mut cached_opt = if cached { vec![b"--cached".to_vec()] } else { Vec::new() };
    let mut for_status = Vec::new();
    let mut summary_limit = Vec::new();
    let mut index = 0usize;
    while index < rest.len() {
        let word = rest[index].as_slice();
        match word {
            b"--cached" => cached_opt = vec![b"--cached".to_vec()],
            b"--files" => files = vec![b"--files".to_vec()],
            b"--for-status" => for_status = vec![b"--for-status".to_vec()],
            b"-n" | b"--summary-limit" => {
                let Some(value) = take_option_with_value(rest, &mut index, b"--summary-limit=") else {
                    return Err(ShellUsage);
                };
                summary_limit = vec![value];
            }
            _ if word.starts_with(b"-n") || word.starts_with(b"--summary-limit=") => {
                summary_limit = vec![word.to_vec()];
            }
            b"--" => {
                index += 1;
                break;
            }
            _ if word.starts_with(b"-") => return Err(ShellUsage),
            _ => break,
        }
        index += 1;
    }
    let mut args = vec![b"summary".to_vec()];
    for option in [files, cached_opt, for_status, summary_limit] {
        args.extend(option);
    }
    args.push(b"--".to_vec());
    args.extend(rest[index..].iter().cloned());
    Ok(args)
}

fn translate_status(rest: &[Vec<u8>], quiet: &mut Vec<Vec<u8>>, cached: bool) -> ShellResult<Vec<Vec<u8>>> {
    let mut cached_opt = if cached { vec![b"--cached".to_vec()] } else { Vec::new() };
    let mut recursive = Vec::new();
    let mut index = 0usize;
    while index < rest.len() {
        let word = rest[index].as_slice();
        match word {
            b"-q" | b"--quiet" => *quiet = vec![b"--quiet".to_vec()],
            b"--cached" => cached_opt = vec![b"--cached".to_vec()],
            b"--recursive" => recursive = vec![b"--recursive".to_vec()],
            b"--" => {
                index += 1;
                break;
            }
            _ if word.starts_with(b"-") => return Err(ShellUsage),
            _ => break,
        }
        index += 1;
    }
    let mut args = vec![b"status".to_vec()];
    args.append(quiet);
    args.extend(cached_opt);
    args.extend(recursive);
    args.push(b"--".to_vec());
    args.extend(rest[index..].iter().cloned());
    Ok(args)
}

fn translate_sync(rest: &[Vec<u8>], quiet: &mut Vec<Vec<u8>>) -> ShellResult<Vec<Vec<u8>>> {
    let mut recursive = Vec::new();
    let mut index = 0usize;
    while index < rest.len() {
        let word = rest[index].as_slice();
        match word {
            b"-q" | b"--quiet" => {
                *quiet = vec![b"--quiet".to_vec()];
                index += 1;
            }
            b"--recursive" => {
                recursive = vec![b"--recursive".to_vec()];
                index += 1;
            }
            b"--" => {
                index += 1;
                break;
            }
            _ if word.starts_with(b"-") => return Err(ShellUsage),
            _ => break,
        }
    }
    let mut args = vec![b"sync".to_vec()];
    args.append(quiet);
    args.extend(recursive);
    args.push(b"--".to_vec());
    args.extend(rest[index..].iter().cloned());
    Ok(args)
}

struct ShellUsage;
