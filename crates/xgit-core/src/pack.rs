//! Object storage for lane A: pack indexes, packs with delta resolution, loose objects,
//! alternates, revision/tree resolution and compatibility object ids.
//!
//! Adapted from upstream Git `packfile.c`, `object-file.c`, `odb/*.c`, `tree-walk.c`,
//! `object-name.c`, `refs.c`, `replace-object.c` and `object-file-convert.c`.

pub mod index;
pub mod revision;
pub mod store;
pub mod tree;

pub use revision::{LoadedObject, RepoInfo, ResolveOutcome, Resolved, Resolver};
pub use store::{ObjectLocation, ObjectSource, ObjectStore, ReadFailure, FailureKind};
