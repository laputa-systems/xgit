//! One module per command. Adding a command is one `mod` line and one table row, both in
//! alphabetical order.

use std::ffi::{OsStr, OsString};

use xgit_core::Result;

use crate::context::Context;

mod add;
mod am;
mod apply;
mod archive;
mod backfill;
mod bisect;
mod blame;
mod branch;
mod bundle;
mod check_ignore;
mod check_attr;
mod check_mailmap;
mod check_ref_format;
mod checkout;
mod clone;
mod checkout_index;
mod checkout_worker;
mod cat_file;
mod cherry;
mod cherry_pick;
mod clean;
mod column;
mod commit;
mod config;
mod credential;
mod credential_store;
mod count_objects;
mod diff;
mod diff_pairs;
mod diff_files;
mod diff_index;
mod diff_tree;
mod commit_graph;
mod commit_tree;
mod describe;
mod fast_export;
mod fast_import;
mod for_each_ref;
mod fetch;
mod fetch_pack;
mod fmt_merge_msg;
mod for_each_repo;
mod fsmonitor_daemon;
mod format_patch;
mod fsck;
mod gc;
mod get_tar_commit_id;
mod grep;
mod hash_object;
mod help;
mod hook;
mod http_backend;
mod index_pack;
mod init;
mod mktag;
mod mktree;
mod multi_pack_index;
mod mv;
mod ls_files;
mod ls_remote;
mod ls_tree;
mod last_modified;
mod log;
mod mailinfo;
mod mailsplit;
mod maintenance;
mod merge;
mod merge_base;
mod merge_file;
mod merge_tree;
mod merge_index;
mod merge_ours;
mod merge_recursive;
mod merge_recursive_ours;
mod merge_recursive_theirs;
mod merge_subtree;
mod merge_one_file;
mod merge_octopus;
mod merge_resolve;
mod name_rev;
mod notes;
mod pack_objects;
mod pack_refs;
mod patch_id;
mod prune;
mod refs;
mod repack;
mod prune_packed;
mod pull;
mod push;
mod range_diff;
mod rev_parse;
mod rev_list;
mod reflog;
mod read_tree;
mod rebase;
mod receive_pack;
mod remote;
mod remote_http;
mod remote_https;
mod replace;
mod repo;
mod restore;
mod revert;
mod rerere;
mod reset;
mod rm;
mod scalar;
mod send_pack;
mod sh_i18n_envsubst;
mod shell;
mod show;
mod show_branch;
mod show_index;
mod sparse_checkout;
mod show_ref;
mod shortlog;
mod stage;
mod stash;
mod status;
mod stripspace;
mod submodule;
mod submodule_helper;
mod switch;
mod symbolic_ref;
mod tag;
mod update_index;
mod update_ref;
mod update_server_info;
mod unpack_file;
mod unpack_objects;
mod upload_archive;
mod upload_pack;
mod upload_archive_writer;
mod var;
mod url_parse;
mod verify_commit;
mod verify_pack;
mod verify_tag;
mod version;
#[cfg(not(feature = "breaking-changes"))]
mod whatchanged;
mod write_tree;
mod worktree;

/// Runs a command on the words after its name and returns the exit status.
pub type Run = fn(&mut Context<'_>, &[OsString]) -> Result<u8>;

/// Only finished behavior belongs here: `--list-cmds=implemented` prints this table, and the
/// router and the debt file grade every command in it; `--list-cmds=builtins` prints upstream's
/// compiled table instead.
pub const COMMANDS: &[(&str, Run)] = &[
    ("add", add::run),
    ("am", am::run),
    ("apply", apply::run),
    ("archive", archive::run),
    ("backfill", backfill::run),
    ("bisect", bisect::run),
    ("annotate", blame::annotate),
    ("blame", blame::run),
    ("branch", branch::run),
    ("bundle", bundle::run),
    ("check-ignore", check_ignore::run),
    ("check-attr", check_attr::run),
    ("check-mailmap", check_mailmap::run),
    ("check-ref-format", check_ref_format::run),
    ("checkout", checkout::run),
    ("checkout--worker", checkout_worker::run),
    ("checkout-index", checkout_index::run),
    ("clone", clone::run),
    ("cat-file", cat_file::run),
    ("cherry", cherry::run),
    ("cherry-pick", cherry_pick::run),
    ("clean", clean::run),
    ("column", column::run),
    ("commit", commit::run),
    ("config", config::run),
    ("credential", credential::run),
    ("credential-store", credential_store::run),
    ("count-objects", count_objects::run),
    ("diff", diff::run),
    ("diff-pairs", diff_pairs::run),
    ("diff-files", diff_files::run),
    ("diff-index", diff_index::run),
    ("diff-tree", diff_tree::run),
    ("commit-graph", commit_graph::run),
    ("commit-tree", commit_tree::run),
    ("describe", describe::run),
    ("fast-export", fast_export::run),
    ("fast-import", fast_import::run),
    ("for-each-ref", for_each_ref::run),
    ("fetch", fetch::run),
    ("fetch-pack", fetch_pack::run),
    ("fmt-merge-msg", fmt_merge_msg::run),
    ("for-each-repo", for_each_repo::run),
    ("format-patch", format_patch::run),
    ("fsck", fsck::run),
    ("fsck-objects", fsck::run),
    ("fsmonitor--daemon", fsmonitor_daemon::run),
    ("gc", gc::run),
    ("get-tar-commit-id", get_tar_commit_id::run),
    ("grep", grep::run),
    ("hash-object", hash_object::run),
    ("help", help::run),
    ("hook", hook::run),
    ("http-backend", http_backend::run),
    ("index-pack", index_pack::run),
    ("init", init::run),
    ("init-db", init::run),
    ("mktag", mktag::run),
    ("mktree", mktree::run),
    ("multi-pack-index", multi_pack_index::run),
    ("mv", mv::run),
    ("ls-files", ls_files::run),
    ("ls-remote", ls_remote::run),
    ("ls-tree", ls_tree::run),
    ("last-modified", last_modified::run),
    ("log", log::run),
    ("mailinfo", mailinfo::run),
    ("mailsplit", mailsplit::run),
    ("maintenance", maintenance::run),
    ("merge", merge::run),
    ("merge-base", merge_base::run),
    ("merge-file", merge_file::run),
    ("merge-tree", merge_tree::run),
    ("merge-index", merge_index::run),
    ("merge-ours", merge_ours::run),
    ("merge-recursive", merge_recursive::run),
    ("merge-recursive-ours", merge_recursive_ours::run),
    ("merge-recursive-theirs", merge_recursive_theirs::run),
    ("merge-subtree", merge_subtree::run),
    ("merge-one-file", merge_one_file::run),
    ("merge-octopus", merge_octopus::run),
    ("merge-resolve", merge_resolve::run),
    ("name-rev", name_rev::run),
    ("notes", notes::run),
    ("pack-objects", pack_objects::run),
    ("pack-refs", pack_refs::run),
    ("patch-id", patch_id::run),
    ("prune", prune::run),
    ("prune-packed", prune_packed::run),
    ("pull", pull::run),
    ("push", push::run),
    ("range-diff", range_diff::run),
    ("rev-list", rev_list::run),
    ("rev-parse", rev_parse::run),
    ("read-tree", read_tree::run),
    ("rebase", rebase::run),
    ("receive-pack", receive_pack::run),
    ("reflog", reflog::run),
    ("refs", refs::run),
    ("repack", repack::run),
    ("remote", remote::run),
    ("remote-http", remote_http::run),
    ("remote-https", remote_https::run),
    ("replace", replace::run),
    ("repo", repo::run),
    ("rerere", rerere::run),
    ("reset", reset::run),
    ("rm", rm::run),
    ("scalar", scalar::run),
    ("send-pack", send_pack::run),
    ("restore", restore::run),
    ("revert", revert::run),
    ("sh-i18n--envsubst", sh_i18n_envsubst::run),
    ("shell", shell::run),
    ("show", show::run),
    ("show-branch", show_branch::run),
    ("show-index", show_index::run),
    ("sparse-checkout", sparse_checkout::run),
    ("show-ref", show_ref::run),
    ("shortlog", shortlog::run),
    ("stage", stage::run),
    ("stash", stash::run),
    ("status", status::run),
    ("stripspace", stripspace::run),
    ("submodule", submodule::run),
    ("submodule--helper", submodule_helper::run),
    ("switch", switch::run),
    ("symbolic-ref", symbolic_ref::run),
    ("tag", tag::run),
    ("update-index", update_index::run),
    ("update-ref", update_ref::run),
    ("update-server-info", update_server_info::run),
    ("unpack-file", unpack_file::run),
    ("unpack-objects", unpack_objects::run),
    ("upload-archive", upload_archive::run),
    ("upload-pack", upload_pack::run),
    ("upload-archive--writer", upload_archive_writer::run),
    ("var", var::run),
    ("url-parse", url_parse::run),
    ("verify-commit", verify_commit::run),
    ("verify-pack", verify_pack::run),
    ("verify-tag", verify_tag::run),
    ("version", version::run),
    #[cfg(not(feature = "breaking-changes"))]
    ("whatchanged", whatchanged::run),
    ("worktree", worktree::run),
    ("write-tree", write_tree::run),
];

/// Commands upstream has and xgit does not yet: they get a refusal instead of
/// "not a git command".
pub const UPSTREAM: &str = include_str!("upstream.txt");

/// How upstream looks for a repository before it runs a command. Traces depend on it: they
/// name the command after the repository, or not at all if that is what fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Setup {
    /// The command itself decides whether it needs one.
    Later,
    Optional,
    Required,
    WorkTree,
}

const OPTIONAL: &str = "\
    apply archive bugreport bundle column config credential diagnose difftool for-each-repo grep \
    hook index-pack interpret-trailers ls-remote mailinfo merge-file patch-id shortlog show-index \
    var";

const REQUIRED: &str = "\
    annotate backfill bisect blame branch cat-file check-attr check-mailmap cherry commit-graph \
    commit-tree count-objects describe diff-index diff-pairs diff-tree fast-export fast-import \
    fetch fetch-pack fmt-merge-msg for-each-ref format-patch format-rev fsck fsck-objects \
    fsmonitor--daemon gc history last-modified log ls-files ls-tree maintenance merge-base \
    merge-index merge-ours merge-tree mktag mktree multi-pack-index name-rev notes pack-objects \
    pack-redundant pack-refs pickaxe prune prune-packed push range-diff read-tree reflog refs \
    remote repack replace replay repo rerere reset rev-list rm send-pack show show-branch show-ref \
    sparse-checkout submodule submodule--helper symbolic-ref tag unpack-file unpack-objects update-index \
    update-ref update-server-info verify-commit verify-tag whatchanged worktree write-tree";

const WORK_TREE: &str = "\
    add am check-ignore checkout checkout--worker checkout-index cherry-pick clean commit \
    diff-files merge merge-recursive merge-recursive-ours merge-recursive-theirs merge-subtree mv \
    pull rebase restore revert stage stash status switch";

/// The flags in upstream's command table, `git.c`.
pub fn setup(name: &OsStr) -> Setup {
    let lists = [(OPTIONAL, Setup::Optional), (REQUIRED, Setup::Required), (WORK_TREE, Setup::WorkTree)];
    let found = lists.into_iter().find(|(list, _)| list.split(' ').any(|command| name == command));
    found.map_or(Setup::Later, |(_, setup)| setup)
}
