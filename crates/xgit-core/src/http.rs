//! HTTP transport on Smolith h12tiny: the `git-remote-http` client.
//!
//! Git request policy is ported from upstream `http.c` and `remote-curl.c`.

mod client;
mod config;
mod cookies;
mod remote;
mod trace;
mod url;

pub use remote::run;
