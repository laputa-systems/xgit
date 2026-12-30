# Dependencies: fleet-native consolidation

xgit owns Git semantics; the fleet owns the generic infrastructure underneath them. This is
the reuse-or-retain decision record for every substantial generic subsystem in xgit, and the
source for the consolidation gate that G6 requires. Fleet catalog:
`stuff/fleet/dependency-roles.toml`; Smolith: `laputa-systems/smolith`.

A migration is done only when the old xgit code is deleted (no parallel backends), all
existing conformance assertions hold, negative controls cover the fail-closed paths, and
the resolved feature and linker graph is re-checked.

## Decision summary

| Subsystem | Decision | Fleet library | xgit keeps | Status |
| --- | --- | --- | --- | --- |
| Generic HTTP/1.1 client, connections, TLS, trust, pinning, client identity, protocol selection | **Replace** | Smolith `h12tiny-client-sync` (features `tls`, `decode`), `h12tiny-tls-system`, Rustls with `laputa-rustls-graviola` | Git config (`http.*`, `http.<url>.*`), credentials, pkt-line framing, smart v0/v1/v2 discovery and stateless-connect, negotiation and transport policy, redirect/cookie/retry policy, `GIT_TRACE_CURL` redaction | Migrated: `http/client.rs` sends through h12tiny; `http/tls.rs` deleted |
| Generic TLS hardening (CA dir/file fail closed, public-key pinning, protocol-version selection, client identities, insecure opt-in) | **Fold into Smolith** | `h12tiny-tls-system` | Only the Git config mapping (`http.sslVerify`, `sslCAInfo`, `sslCAPath`, `sslCert`, `sslKey`, `pinnedPubKey`, `sslVersion`) | Migrated: `http/tls.rs` deleted; config mapping stays |
| ZIP archive serialization (`archive/zip.rs`) | **Replace, extending rawzip where Git needs it** | `laputa-systems/rawzip` (main `2112a04`, 0.5.2) | Git archive policy: `export-ignore`/`export-subst`, path prefix, compression level mapping, byte-exact stream order | Pending rawzip extension lane; preserve t5000/t5001 assertions |
| CoW worktree clone | **Reuse the existing git-build implementation** | git-build `worktree-cow.c` + `src/worktree_cow.rs` (MIT donor, notices preserved) | `crates/xgit-core/src/cow.rs` interface, `worktree add --cow/--no-cow`, `worktree.cow` config, trace2 `worktree-cow` region | In progress (`hill/cow` worker) |
| CLI argument parsing | **Keep `lexopt`** | `lexopt` is the fleet preference | Git option grammar: abbreviation, negation, usage output, option tables | Already compliant |
| Collision-detecting SHA-1 | **Keep `sha1-checked`** | — | Git requires collision detection; not a generic digest replacement | Retain |
| SHA-256 | **Evaluate Graviola** | `graviola` (fleet crypto backend) | Object hashing and oid code stay in xgit | Evaluation after HTTP/TLS migration; one digest provider preferred |
| Trace2 JSON serialization | **Evaluate `deser`** | `deser` / `deser-json` | Trace2 event model, categories, target routing, timers | Retain hand-written event writer for now: events stream line by line; revisit when `trace2` grows structured payloads |
| Ignore matching and file traversal | **Evaluate `laputa-ignore` / `ignore`** | crate `ignore` (ripgrep) | Git's `dir.c` semantics: `.gitignore` precedence, negation, `core.ignoreCase`, exclude files | Retain native until a differential suite over t0008/t3001-style cases proves parity; then migrate traversal only |
| Regular expressions (BRE/ERE) and grep | **Keep native** | — | Git needs POSIX leftmost-longest, backreferences, byte-oriented matching, `-P` refusal; fleet regex crates are not POSIX engines | Keep; may share ancillary layers (line splitting, path filtering) if a fleet crate fits |
| Process management and signals | **Keep `rustix`/`signal-hook`** | `rustix`, `signal-hook` are fleet preferences | Hook/helper execution, environment, `GIT_PREFIX` | Already compliant |
| Randomness (temp file names, temp index) | **Evaluate `laputa-fastrand`** | `laputa-fastrand` | Temp path naming policy and collision retry | Low priority; OS randomness via `rustix` today |
| Tar serialization (`archive/tar.rs`) | **Evaluate** | — | Git PAX headers, `pax_global_header` comment, extended headers, byte-exact output | Retain native; no fleet implementation covers Git's PAX contract |
| Interactive PTY qualification | **Adopt `ptytest`** | `ptytest` | Test cases and fixtures only | Add to the qualification layer for terminal/interactive cases |
| Product packaging | **Adopt Buildlib** | Buildlib | Archive contents, helper names (`git-upload-pack` etc.) | Adopted: `scripts/package.sh` writes the per-target archive, manifest and `SHA256SUMS` with `release_assets`; `scripts/verify-archive.sh` verifies relocation and lifecycle |
| Benchmarks | **Adopt `rustybench` when G7 opens** | `rustybench` | Workloads and gates | Held until G6 |
| Merge engine, object database, index, reftable, revision traversal, pack delta algorithms, configuration semantics, sequencer, Trace2 event model | **Keep native** | — | These are Git semantics and the reason xgit exists | Retain |

## HTTP and TLS (Smolith/h12tiny)

Mandatory direction (principal, 2026-12-26): generic HTTP and TLS infrastructure comes from
Smolith `h12tiny-client-sync` with the `tls` feature plus `h12tiny-tls-system`, on Rustls
with the fleet-approved Graviola provider. No parallel HTTP/TLS backends remain in xgit.

`http/tls.rs` (about 1.1k lines) is deleted; the remaining `crates/xgit-core/src/http*`
files hold only Git policy and glue to `h12tiny-client-sync`:

- `client.rs` — parses proxy/cookie/auth policy, builds one h12tiny request per HTTP hop,
  runs Git's redirect, credential, retry and trace rules, and maps h12tiny errors to Git
  messages. Connections, TLS, proxy CONNECT, timeouts, content decoding and interrupted
  stream errors come from h12tiny.
- `config.rs` — `http.*` and `http.<url>.*` parsing and URL-scoped matching, including
  `pinnedPubKey` parsing into `h12tiny-tls-system::SpkiPin` values: Git policy, stays.
- `cookies.rs` — cookie jar storage and matching; Git's `http.cookieFile`/`saveCookies`
  policy stays in xgit.
- `url.rs` — URL parsing/joining and Git URL quoting: stays in xgit; requests use the
  `http` crate re-exported by h12tiny.
- `remote.rs` — `git-remote-http` helper command loop, discovery, v2 stateless-connect
  bridge, pkt-line checks: Git protocol, stays.
- `trace.rs` — `GIT_TRACE_CURL`/`GIT_CURL_VERBOSE` output and redaction: Git format, stays
  and consumes the request/response headers of the h12tiny path.

Smolith owns system trust, explicit CA roots (file and directory, fail closed), PEM client
identities, protocol selection, public-key pinning, the explicit insecure opt-in, proxy
CONNECT with authentication, transparent gzip/deflate decoding and interrupted-stream
kinds. Remaining xgit refusals: SOCKS and HTTPS proxies, `http.sslCipherList`, and
password-protected client certificates. Note that `root_store_from_pem_directory` accepts
strict PEM files only (no DER files in a CA directory).

Negative controls required with the replacement: certificate validation failure (expired,
wrong host, unknown CA); explicit CA file/directory trusts only its roots and fails closed
when unreadable, empty or invalid; pin mismatch and malformed pin fail, matching pin
passes with `sslVerify` true or false; redirect policy follows `http.followRedirects` and
never forwards authorization across hosts; credentials never appear in errors, trace logs
or redirect probes; an interrupted response body surfaces an error without hanging or
leaking the connection.

## Dependency pins and graph

- Pins follow fleet releases: the workspace uses `laputa-rustix` (registry `mycrates`),
  `h12tiny-client-sync = "=0.11.1"` (features `tls`, `decode`),
  `h12tiny-tls-system = "=0.11.1"`, `laputa-rustls-graviola = "=0.4.0"`, `rustls`,
  `signal-hook`, `zlib-rs`, `lexopt` (once added through Smolith crates the versions are
  pinned to the Smolith release).
- `ring` appears in `Cargo.lock` only as an unresolved optional dependency of
  `rustls-webpki`; `cargo tree -p xgit-cli -i ring` is empty, so it is not compiled or
  linked. After the Smolith migration the same check is empty for `openssl-sys`,
  `curl-sys`, `libz-sys`, `aws-lc-rs` and `native-tls`; the resolved graph for `xgit-cli`
  has 60 packages and its HTTP/TLS path is `h12tiny-client-sync` and
  `h12tiny-tls-system` over `rustls`, `laputa-rustls-graviola` (and the Graviola it wraps,
  `laputa-graviola`), `rustls-webpki`, `rustls-pki-types`, `rustls-native-certs` (with
  `security-framework` on macOS), `rustls-platform-verifier` and `http`, plus
  `sha1-checked` (on RustCrypto `sha1`), `sha2` and `zlib-rs`. `rustls-pemfile` and
  `webpki-roots` are no longer in the graph. G6 repeats this check on the resolved graph
  and on the built binaries (no prohibited crypto provider symbols; Rustls with
  Graviola; collision-detecting SHA-1 retained).
- No new dependency is added for dogfooding alone: a migration lands when it replaces code
  or removes a maintenance burden and passes the compatibility evidence above.

## Consolidation gate (before G6)

G6 cannot close until this record is current and every row is either migrated, with the old
code deleted and conformance plus negative controls passing, or retained with its reason.
The gate checks: Smolith HTTP/TLS in use with no parallel implementation; rawzip behind
ZIP; CoW from git-build reused; pins reconciled with fleet releases; resolved feature and
linker graph free of prohibited crypto providers and native dependencies; the evaluated
items re-decided with evidence; Buildlib packaging and `ptytest` interactive qualification
in place.
