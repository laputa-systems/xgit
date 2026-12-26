//! HTTP transport on Rustls with graviola: the `git-remote-http` client.
//!
//! Ported from upstream `http.c` and `remote-curl.c`.

mod client;
mod config;
mod cookies;
mod remote;
mod tls;
mod trace;
mod url;

pub use remote::run;
