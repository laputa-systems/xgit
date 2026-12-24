//! One module per command. Adding a command is one `mod` line and one table row, both in
//! alphabetical order.

use std::ffi::OsString;

use xgit_core::Result;

use crate::context::Context;

mod check_mailmap;
mod check_ref_format;
mod cat_file;
mod count_objects;
mod commit_tree;
mod get_tar_commit_id;
mod hash_object;
mod mktag;
mod mktree;
mod ls_tree;
mod prune_packed;
mod sh_i18n_envsubst;
mod show_index;
mod stripspace;
mod unpack_file;
mod var;
mod url_parse;
mod version;

/// Runs a command on the words after its name and returns the exit status.
pub type Run = fn(&mut Context<'_>, &[OsString]) -> Result<u8>;

/// Only finished behavior belongs here: `--list-cmds=builtins` prints this table, and the
/// test harness grades every command in it.
pub const COMMANDS: &[(&str, Run)] = &[
    ("check-mailmap", check_mailmap::run),
    ("check-ref-format", check_ref_format::run),
    ("cat-file", cat_file::run),
    ("count-objects", count_objects::run),
    ("commit-tree", commit_tree::run),
    ("get-tar-commit-id", get_tar_commit_id::run),
    ("hash-object", hash_object::run),
    ("mktag", mktag::run),
    ("mktree", mktree::run),
    ("ls-tree", ls_tree::run),
    ("prune-packed", prune_packed::run),
    ("sh-i18n--envsubst", sh_i18n_envsubst::run),
    ("show-index", show_index::run),
    ("stripspace", stripspace::run),
    ("unpack-file", unpack_file::run),
    ("var", var::run),
    ("url-parse", url_parse::run),
    ("version", version::run),
];

/// Commands upstream has and xgit does not yet: they get a refusal instead of
/// "not a git command".
pub const UPSTREAM: &str = include_str!("upstream.txt");
