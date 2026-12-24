//! The Git repository engine behind the `xgit` command line.
//!
//! Paths, ref names, config values and messages are bytes, never lossy UTF-8. Nothing
//! here prints, exits, reads the process environment or keeps global state.

pub mod config;
pub mod environment;
pub mod error;
pub mod lockfile;
pub mod oid;
pub mod permissions;
pub mod quote;
pub mod repository;
pub mod stripspace;
pub mod zlib;

pub use error::{Error, Result};
