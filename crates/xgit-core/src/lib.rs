//! The Git repository engine behind the `xgit` command line.
//!
//! Paths, ref names, config values and messages are bytes, never lossy UTF-8. Nothing
//! here prints, exits, reads the process environment or keeps global state, except the list
//! of temporary files a signal must remove, and the trace of this process.

pub mod add;
pub mod advice;
pub mod apply;
pub mod bisect;
pub mod blame;
pub mod bloom;
pub mod archive;
pub mod branch;
pub mod bundle;
pub mod attributes;
pub mod cache_tree;
pub mod checkout;
pub mod clone;
pub mod clean;
pub mod color;
pub mod column;
pub mod commit;
pub mod combined_diff;
pub mod commit_object;
pub mod commit_graph;
pub mod compat_object;
pub mod config;
pub mod connect;
pub mod convert;
pub mod cow;
pub mod ctype;
pub mod credential;
pub mod date;
pub mod delta;
pub mod describe;
pub mod diff;
pub mod diff_lib;
pub mod diff_noindex;
pub mod diffcore;
pub mod dir;
pub mod durability;
pub mod editor;
pub mod entry;
pub mod environment;
pub mod error;
pub mod fast_import;
pub mod fetch;
pub mod fetch_pack;
pub mod fsck;
pub mod fsck_object;
pub mod gpg;
pub mod http;
pub mod grep;
pub mod graph;
pub mod help;
pub mod hooks;
pub mod ignore;
pub mod index;
pub mod index_pack;
pub mod ident;
pub mod interactive;
pub mod interrupt;
pub mod list_filter;
pub mod list_objects;
pub mod lockfile;
pub mod log_tree;
pub mod loose;
pub mod mailinfo;
pub mod merge_dir_rename;
pub mod merge_ort;
pub mod mailmap;
pub mod merge_strategies;
pub mod name_rev;
pub mod negotiator;
pub mod notes;
pub mod number;
pub mod object;
pub mod object_name;
pub mod odb;
pub mod oid;
pub mod pack;
pub mod packidx;
pub mod packwrite;
pub mod pager;
pub mod parseopts_cmd;
pub mod parallel_checkout;
pub mod patch_id;
pub mod path;
pub mod pathspec;
pub mod permissions;
pub mod pktline;
pub mod progress;
pub mod pretty;
pub mod quarantine;
pub mod quote;
pub mod reachable;
pub mod receive_pack;
pub mod reffilter;
pub mod reflog;
pub mod refs;
pub mod remote;
pub mod refs_migrate;
pub mod refname;
pub mod refspec;
pub mod reftable;
pub mod regex;
pub mod replace;
pub mod repo;
pub mod repo_info;
pub mod repository;
pub mod rerere;
pub mod reset;
pub mod revwalk;
pub mod run_command;
pub mod send_pack;
pub mod sequencer;
pub mod serve;
pub mod server_info;
pub mod shallow;
pub mod shell;
pub mod sparse;
pub mod show_branch;
pub mod stripspace;
pub mod tag;
pub mod template;
pub mod tree;
pub mod untracked_cache;
pub mod unpack_trees;
pub mod system;
pub mod tempfile;
pub mod trace;
pub mod trace2;
pub mod trailer;
pub mod transport;
pub mod upload_archive;
pub mod upload_pack;
pub mod url;
pub mod userdiff;
pub mod wildmatch;
pub mod worktree;
pub mod wt_status;
pub mod xdiff;
pub mod xmerge;
pub mod zlib;

pub use error::{Error, Result};

/// The upstream release whose behavior xgit implements. Protocol agents report it.
pub const COMPATIBLE_WITH: &str = "2.98.0";

/// What `git version` prints after its first two words. Upstream `git_version_string`, which is
/// also the default signature of patches and the version in traces.
pub const VERSION: &str = concat!("2.98.0 (xgit ", env!("CARGO_PKG_VERSION"), ")");

/// Whether this is the Git 3.0 preview. Upstream decides the same way, when it is compiled:
/// `#ifdef WITH_BREAKING_CHANGES` becomes `if BREAKING_CHANGES`.
pub const BREAKING_CHANGES: bool = cfg!(feature = "breaking-changes");
