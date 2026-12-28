//! HTTP transport on Smolith h12tiny: the `git-remote-http` client.
//!
//! Git request policy is ported from upstream `http.c` and `remote-curl.c`.

mod client;
mod config;
mod cookies;
mod remote;
mod trace;
mod url;
mod walker;

pub(crate) use client::{Client, Method, Request};
pub(crate) use remote::dumb_fetch;
pub use remote::run;
pub(crate) use url::parse as parse_url;
