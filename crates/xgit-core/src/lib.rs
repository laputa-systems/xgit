//! The Git repository engine behind the `xgit` command line.
//!
//! Paths, ref names, config values and messages are bytes, never lossy UTF-8. Nothing
//! here prints, exits, reads the process environment or keeps global state, except the list
//! of temporary files a signal must remove.

pub mod attributes;
pub mod config;
pub mod convert;
pub mod environment;
pub mod error;
pub mod index;
pub mod interrupt;
pub mod lockfile;
pub mod loose;
pub mod mailmap;
pub mod object;
pub mod object_name;
pub mod odb;
pub mod oid;
pub mod pack;
pub mod packidx;
pub mod permissions;
pub mod quote;
pub mod reflog;
pub mod refs;
pub mod repository;
pub mod stripspace;
pub mod tree;
pub mod wildmatch;
pub mod zlib;

pub use error::{Error, Result};
