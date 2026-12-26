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
| Generic HTTP/1.1 client, connections, TLS, trust, pinning, client identity, protocol selection | **Replace** | Smolith `h12tiny-client-sync` (feature `tls`), `h12tiny-tls-system`, Rustls with `laputa-rustls-graviola` | Git config (`http.*`, `http.<url>.*`), credentials, pkt-line framing, smart v0/v1/v2 discovery and stateless-connect, negotiation and transport policy, redirect/cookie/retry policy, `GIT_TRACE_CURL` redaction | In progress (`hill/smolith-http` planned; gap list sent to Smolith captain 2026-12-26) |
| Generic TLS hardening (CA dir/file fail closed, public-key pinning, protocol-version selection, client identities, insecure opt-in) | **Fold into Smolith** | `h12tiny-tls-system` | Only the Git config mapping (`http.sslVerify`, `sslCAInfo`, `sslCAPath`, `sslCert`, `sslKey`, `pinnedPubKey`, `sslVersion`) | Gap list sent; xgit's `http/tls.rs` is deleted, not hardened in place |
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
| Product packaging | **Adopt Buildlib** | Buildlib | Archive contents, helper names (`git-upload-pack` etc.) | At G6/G8 packaging; replaces any bespoke packaging scripts |
| Benchmarks | **Adopt `rustybench` when G7 opens** | `rustybench` | Workloads and gates | Held until G6 |
| Merge engine, object database, index, reftable, revision traversal, pack delta algorithms, configuration semantics, sequencer, Trace2 event model | **Keep native** | — | These are Git semantics and the reason xgit exists | Retain |

## HTTP and TLS (Smolith/h12tiny)

Mandatory direction (principal, 2026-12-26): generic HTTP and TLS infrastructure comes from
Smolith `h12tiny-client-sync` with the `tls` feature plus `h12tiny-tls-system`, on Rustls
with the fleet-approved Graviola provider. No parallel HTTP/TLS backends remain in xgit.

xgit today has about 3.7k lines under `crates/xgit-core/src/http*`:

- `client.rs` — HTTP/1.1 connection management, proxy parsing, basic auth, gzip/deflate
  decoding, redirect and retry plumbing: generic, **deleted** and replaced by h12tiny calls.
- `tls.rs` — Rustls client configuration, root store, client identity, insecure verifier:
  generic, **deleted**; Smolith owns system trust, explicit CA roots (file and directory,
  fail-closed), client identities, protocol selection, public-key pinning and the explicit
  insecure opt-in.
- `cookies.rs` — cookie jar storage and matching; Git's `http.cookieFile`/`saveCookies`
  policy stays in xgit. Whether the generic jar lives in Smolith is under discussion.
- `url.rs` — URL parsing/joining: generic parts move to the `http` crate re-exported by
  h12tiny; Git URL quoting and credential-in-URL handling stay in xgit.
- `config.rs` — `http.*` and `http.<url>.*` parsing and URL-scoped matching: Git policy,
  stays.
- `remote.rs` — `git-remote-http` helper command loop, discovery, v2 stateless-connect
  bridge, pkt-line checks: Git protocol, stays.
- `trace.rs` — `GIT_TRACE_CURL`/`GIT_CURL_VERBOSE` output and redaction: Git format, stays
  and hooks into the h12tiny request/response path.

Gap list sent to the Smolith captain: proxy with HTTPS CONNECT and proxy auth; explicit CA
file/directory loaders and PEM client identities that fail closed; libcurl-compatible
`http.pinnedPubKey` (`sha256//<base64>` and public-key file); documented insecure
(`sslVerify=false`) opt-in; transparent gzip/deflate response decoding; distinct interrupted
stream error kinds with socket close on drop; optional generic cookie jar. xgit maps
`http.sslVersion` to the tls-system protocol selection and refuses other values.

Negative controls required with the replacement: certificate validation failure (expired,
wrong host, unknown CA); explicit CA file/directory trusts only its roots and fails closed
when unreadable, empty or invalid; pin mismatch and malformed pin fail, matching pin
passes with `sslVerify` true or false; redirect policy follows `http.followRedirects` and
never forwards authorization across hosts; credentials never appear in errors, trace logs
or redirect probes; an interrupted response body surfaces an error without hanging or
leaking the connection.

## Dependency pins and graph

- Pins follow fleet releases: the workspace uses `laputa-rustix` (registry `mycrates`),
  `laputa-rustls-graviola = "=0.4.0"`, `signal-hook`, `rustls`, `zlib-rs`, `lexopt` (once
  added through Smolith crates the versions are pinned to the Smolith release).
- `ring` appears in `Cargo.lock` only as an unresolved optional dependency of
  `rustls-webpki`; `cargo tree -p xgit-cli -i ring` is empty, so it is not compiled or
  linked. On 2026-12-26 the same check was empty for `openssl-sys`, `curl-sys`,
  `libz-sys`, `aws-lc-rs` and `native-tls`; the resolved graph for `xgit-cli` has 37
  packages and its only TLS/crypto crates are `rustls`, `laputa-rustls-graviola` (and
  the Graviola it wraps, `laputa-graviola`), `rustls-webpki`, `rustls-pki-types`,
  `rustls-native-certs` (with `security-framework` on macOS), `rustls-pemfile`,
  `webpki-roots`, `sha1-checked` (on RustCrypto `sha1`), `sha2` and `zlib-rs`. G6 repeats
  this check on the resolved graph and on the built binaries (no prohibited crypto
  provider symbols; Rustls with Graviola; collision-detecting SHA-1 retained).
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
