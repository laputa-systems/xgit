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
| Generic HTTP/1.1 client, connections, TLS, trust, pinning, client identity, protocol selection | **Replace** | Smolith `h12tiny-client-sync` (features `tls`, `decode`), `h12tiny-tls-system`, Rustls with `laputa-rustls-graviola` | Git config (`http.*`, `http.<url>.*`), credentials, pkt-line framing, smart v0/v1/v2 discovery and stateless-connect, negotiation and transport policy, redirect/cookie/retry policy, `GIT_TRACE_CURL` redaction | Migrated: `http/client.rs` sends through h12tiny; `http/tls.rs` deleted; negative controls in `http::client` tests |
| Generic TLS hardening (CA dir/file fail closed, public-key pinning, protocol-version selection, client identities, insecure opt-in) | **Fold into Smolith** | `h12tiny-tls-system` | Only the Git config mapping (`http.sslVerify`, `sslCAInfo`, `sslCAPath`, `sslCert`, `sslKey`, `pinnedPubKey`, `sslVersion`) | Migrated: `http/tls.rs` deleted; config mapping stays, tested in `http::config` |
| ZIP archive serialization (`archive/zip.rs`) | **Replace, extending rawzip where Git needs it** | `laputa-systems/rawzip` 0.7.0 (rev `a7a9f078`, MIT) | Git archive policy: `export-ignore`/`export-subst`, path prefix, compression level mapping, byte-exact stream order | Migrated: `7a911933`, `c1d2aaaa`; `archive/zip.rs` uses rawzip for local headers, central directory and ZIP64; unit and workflow tests cover Git layout, boundaries and fail-closed path/stream/output errors; `t5001-archive-attr` passes 44/44 in the recorded macOS baseline |
| CoW worktree clone | **Reuse the existing git-build implementation** | git-build `worktree-cow.c` + `src/worktree_cow.rs` (MIT donor, notices preserved) | `crates/xgit-core/src/cow.rs` and `cow/clone.rs`, `worktree add --cow/--no-cow`, `worktree.cow` config, trace2 `worktree-cow` region | Migrated: APFS, XFS reflink=1 and ext4 fallback qualified by `crates/xgit-cli/tests/cow.rs` via `scripts/cow.sh` |
| CLI argument parsing | **Retain native parser** | `lexopt` is the fleet preference but is not in the resolved graph | Git option grammar: abbreviation, negation, usage output, option tables (`crates/xgit-cli/src/options.rs`) | Native parser; no `lexopt` dependency |
| Collision-detecting SHA-1 | **Keep `sha1-checked`** | — | Git requires collision detection; not a generic digest replacement | Retain (`sha1-checked` 0.10.0 on `sha1` 0.10.7) |
| SHA-256 | **Evaluate Graviola** | `graviola` (fleet crypto backend) | Object hashing and oid code stay in xgit | Evaluated: object hashing uses RustCrypto `sha2` 0.10.9; `laputa-graviola` 0.4.5 is linked through the TLS provider; one digest provider not unified |
| Trace2 JSON serialization | **Evaluate `deser`** | `deser` / `deser-json` | Trace2 event model, categories, target routing, timers | Retain hand-written event writer for now: events stream line by line; revisit when `trace2` grows structured payloads |
| Ignore matching and file traversal | **Evaluate `laputa-ignore` / `ignore`** | crate `ignore` (ripgrep) | Git's `dir.c` semantics: `.gitignore` precedence, negation, `core.ignoreCase`, exclude files | Retain native until a differential suite over t0008/t3001-style cases proves parity; then migrate traversal only |
| Regular expressions (BRE/ERE) and grep | **Keep native** | — | Git needs POSIX leftmost-longest, backreferences, byte-oriented matching, `-P` refusal; fleet regex crates are not POSIX engines | Keep; may share ancillary layers (line splitting, path filtering) if a fleet crate fits |
| Process management and signals | **Keep `rustix`/`signal-hook`** | `rustix`, `signal-hook` are fleet preferences | Hook/helper execution, environment, `GIT_PREFIX` | Already compliant |
| Randomness (temp file names, temp index) | **Evaluate `laputa-fastrand`** | `laputa-fastrand` | Temp path naming policy and collision retry | Low priority; OS randomness via `rustix` today |
| Tar serialization (`archive/tar.rs`) | **Evaluate** | — | Git PAX headers, `pax_global_header` comment, extended headers, byte-exact output | Retain native; no fleet implementation covers Git's PAX contract |
| Interactive PTY qualification | **Adopt `ptytest`** | `ptytest` | Test cases and fixtures only | Adopted: `crates/xgit-cli/tests/pty.rs` drives the compiled `xgit` binary through kernel PTYs using `laputa-ptytest` 0.5.0 as a crates.io dev-dependency; six tests cover `add -p`, `add -i` update flow, `reset -p`, `clean -i` ask-each, `stash push -p`, and Ctrl-C prompt abort, asserting semantic prompts, exit status and index/worktree/stash state; `cargo test -q -p xgit-cli --test pty` passes 6/6 |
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

- Pins follow fleet releases: the workspace uses `laputa-rustix` 1.1.7 (registry `mycrates`),
  `h12tiny-client-sync = "=0.11.2"` (features `tls`, `decode`),
  `h12tiny-tls-system = "=0.11.2"`, `laputa-rustls-graviola = "=0.4.0"`, `rustls` 0.23,
  `signal-hook` 0.4, `zlib-rs` 0.6, `rawzip` 0.7.0 at
  `a7a9f078edb37e9bada2e370e00a6b29dcfcfd6d`, `sha1-checked` 0.10, `sha2` 0.10 and `libc`
  0.2. `lexopt` is not a dependency; `crates/xgit-cli/src/options.rs` owns the Git option
  parser.
- `ring` appears in `Cargo.lock` only as an unresolved optional dependency of
  `rustls-webpki`; `cargo tree -p xgit-cli -i ring` is empty, so it is not compiled or
  linked. The same check is empty for `openssl-sys`, `curl-sys`, `libz-sys`, `aws-lc-rs`
  and `native-tls`. `scripts/verify-deps.sh` verifies the three locked product graphs:
  47 package IDs on `aarch64-apple-darwin` (45 third-party + 2 workspace) and 42 on both
  musl Linux targets (40 third-party + 2 workspace). The HTTP/TLS path is
  `h12tiny-client-sync` and `h12tiny-tls-system` over `rustls`,
  `laputa-rustls-graviola` (and the Graviola it wraps, `laputa-graviola`),
  `rustls-webpki`, `rustls-pki-types`, `rustls-native-certs` (with
  `security-framework` and `rustls-platform-verifier` on macOS), `openssl-probe` and
  `http`, plus `sha1-checked` (on RustCrypto `sha1`), `sha2` and `zlib-rs`.
  `rustls-pemfile` and `webpki-roots` are no longer in any product graph. The gate
  repeats this check on the resolved graph and on the built binaries
  (`scripts/verify-binary.sh`): no prohibited crypto provider symbols, Rustls with
  Graviola, collision-detecting SHA-1 retained.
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

## G6 hardening verification (2026-12-30, `g6/g6-hardening`)

Run from the commit that adds this section; binaries are scratch build artifacts kept out
of git. The verification scripts pass `shellcheck --shell=sh
--enable=check-extra-masked-returns` and run under `dash`; `conform lint` and `conform
audit` pass. On a violating input, `scripts/verify-binary.sh` exits nonzero without
claiming a pass (tested against a dynamic ELF with `INTERP`/`DT_NEEDED` and against a
Mach-O with unapproved imports; a missing inspection tool exits 2).

- **Dependency graph.** `sh scripts/verify-deps.sh` passes. It checks `cargo tree --locked
  --workspace --all-features` and each locked product target graph: 47 package IDs on
  `aarch64-apple-darwin` (45 third-party + 2 workspace) and 42 on each musl Linux target
  (40 third-party + 2 workspace), all in the recorded set above; all pins present at the
  recorded versions; `rawzip` at `a7a9f078...`; `h12tiny-client-sync` with `decode,tls`; no
  prohibited crate; no `crates/xgit-core/src/http/tls.rs`. `cargo tree --locked -p
  xgit-cli -i <crate>` is empty for `ring`, `openssl-sys`, `curl-sys`, `libz-sys`,
  `aws-lc-rs`, `native-tls`, `libgit2-sys`, `gix` and `git2`. `Cargo.lock` still lists
  `ring` only as an optional edge of `rustls-webpki` (and `cc` only under it), plus `jni`,
  `schannel`, `webpki-root-certs` and Windows targets used outside the three product
  graphs.
- **Negative controls.** `cargo test -q -j 1 --workspace` passes (exit 0). HTTP/TLS
  fail-closed tests in `crates/xgit-core/src/http/client.rs`:
  `ssl_version_mapping_and_refusals`, `explicit_ca_loaders_fail_closed_before_request`,
  `pin_mismatch_and_certificate_failure_are_classified`,
  `expired_and_wrong_host_certificates_fail_validation`,
  `matching_pin_passes_with_certificate_verification_enabled`,
  `redirect_policy_respects_follow_and_strips_authorization_across_hosts`,
  `interrupted_stream_reports_unexpected_eof`, `credentials_do_not_appear_in_errors`,
  `trace_redacts_credentials_and_cookies`; config tests in `http/config.rs`:
  `pinned_pubkey_accepts_hashes_and_paths`, `malformed_pinned_pubkeys_fail_closed`,
  `tls_settings_keep_paths_and_versions`. ZIP negative controls in `archive/zip.rs`:
  `oversized_paths_and_streaming_entries_fail_closed`,
  `output_failures_are_preserved_through_rawzip`. CoW controls in
  `crates/xgit-cli/tests/cow.rs`, qualified on APFS, XFS reflink=1 and ext4 through
  `scripts/cow.sh`:
  `cow_rejects_corrupt_and_failed_clones_and_compatibility_fallbacks`,
  `cow_filter_fallback_smudges_once` and `cow_worktree_lifecycle_is_native_and_verified`.
- **aarch64-apple-darwin.** `cargo build --release --locked -p xgit-cli` with the pinned
  `nightly-2026-11-09` toolchain (rustc 1.102.0-nightly 5b7b37aef). `sh
  scripts/verify-binary.sh target/release/xgit aarch64-apple-darwin` passes: `otool -hv`
  reports `MH_MAGIC_64 ARM64 ALL EXECUTE ... PIE`; `otool -L` imports only
  `/usr/lib/libSystem.B.dylib`, `/usr/lib/libiconv.2.dylib`,
  `/System/Library/Frameworks/Security.framework/Versions/A/Security` and
  `/System/Library/Frameworks/CoreFoundation.framework/Versions/A/CoreFoundation`
  (Apple OS ABI; `libiconv` comes from the `libc` crate's Apple extern block); no
  `LC_RPATH`, no prohibited symbols or strings.
- **x86_64-unknown-linux-musl.** Built in `xgit-linux-amd64:latest` on threadripper
  (pinned musl toolchain, rustc 1.102.0-nightly 5b7b37aef, linker
  `/opt/llvm-musl/bin/clang`) with `cargo build --release --locked --target
  x86_64-unknown-linux-musl -p xgit-cli`. `sh scripts/verify-binary.sh` passes: `file`
  reports `ELF 64-bit LSB pie executable, x86-64 ... static-pie linked`; `readelf` shows
  ET_DYN, GNU_RELRO, GNU_STACK `RW`, no `INTERP`, no `DT_NEEDED`, no `TEXTREL`,
  `FLAGS BIND_NOW`, `FLAGS_1 NOW PIE`; `.comment` has `rustc version 1.102.0-nightly
  (5b7b37aef 2026-11-08)`; five weak undefined static-libc symbols and no prohibited
  symbols or strings.
- **aarch64-unknown-linux-musl.** Built in `xgit-linux-amd64:latest` on threadripper
  (pinned nightly-2026-11-09 and its installed aarch64-unknown-linux-musl std) using the
  toolchain's self-contained aarch64 musl sysroot and a linker wrapper that maps the
  pinned target's `-static -no-pie` and `crt1.o` to `-static-pie` and `rcrt1.o` (the
  image's `clang.cfg` hardcodes x86_64 musl paths and was emptied in the ephemeral build
  container). `sh scripts/verify-binary.sh` passes: `file` reports `ELF 64-bit LSB pie
  executable, ARM aarch64 ... static-pie linked`; `readelf` shows ET_DYN, GNU_RELRO,
  GNU_STACK `RW`, no `INTERP`, no `DT_NEEDED`, no `TEXTREL`, `FLAGS BIND_NOW`,
  `FLAGS_1 NOW PIE`; `.comment` has `rustc version 1.102.0-nightly (5b7b37aef
  2026-11-08)`; eight weak undefined static-libc symbols and no prohibited symbols or
  strings.
- **Gate closure status (2026-12-31, candidate `8e765f29`).** The aarch64 static-PIE link
  is reproducible through the in-tree `tools/linux/musl-pie-linker.sh`, and the release
  binaries for macOS arm64, x86_64-unknown-linux-musl and aarch64-unknown-linux-musl pass
  `scripts/verify-binary.sh`. Buildlib release packaging is in this tree
  (`scripts/package.sh`, `scripts/verify-archive.sh`) and the three candidate archives pass
  verification. Interactive PTY qualification is adopted: `laputa-ptytest` 0.5.0 (crates.io,
  checksum `7517a97d204c93f422baac74e1c6aeb4b65de7f5ad102b0da061d7b20805f433`) is an
  `xgit-cli` dev-dependency and `crates/xgit-cli/tests/pty.rs` exercises `add -p`, `add -i`,
  `reset -p`, `clean -i`, `stash push -p` and a Ctrl-C prompt abort through real kernel PTYs.
  Its locked dev-only packages are `rustix` 1.1.7 (crates.io, separate from `laputa-rustix`),
  `vt100` 0.18.1, `vte` 0.15.0, `unicode-width` 0.2.3, `arrayvec` 0.7.9 and `memchr` 2.8.4;
  none enter the product binary graph, which `scripts/verify-deps.sh` checks with
  `-e normal,build`.
