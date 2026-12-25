# xgit campaign

## Status

Tier 2, campaign-led. The harness, scoring and work allocation are ready, and commands are landing through them. All implementation and qualification gates are open. No production rollout, no performance work before G6.

The owner asked on 2026-12-24 for this roadmap to be carried to completion. The coordinator works through the gates in order without asking between units; G8 and the decisions listed below still need the owner.

**Resume here:** `make status` prints the score, `make next` the units that can start. Follow [coordinating](coordinating.md) to hand out and land them; a worker needs only [hillclimb](hillclimb.md). A command counts as landed when it is in `conformance/debt/`, which also lists every case it still fails. The norm is the unmodified test suite of upstream Git **2.98.0** (dec13ab65fd1479d0d70a320aeac692fd289dcf2). On macOS arm64 the base profile requires 30,190 cases in 878 scripts and `alt` 30,157; upstream passes them all. The full base run of 2026-12-24 passed 29,819 with 32 of 145 commands native and upstream behind the rest; that number says that nothing landed is broken, not that xgit is nearly done. `make pure` measures that.

**Order:** semantics that many commands share come before more commands. Five commands written at the same time each had their own object writer with the same bugs, which is what this order prevents. Config, the index, pack ingestion, references with reftable, Trace2, dates, checkout conversion, `compatObjectFormat`, `extensions.objectStorage`, object transactions and userdiff textconv have landed. Now come commands, as many at a time as `make next` offers and you can review. The dependency table needs 14 waves in all.

**Work that cuts across commands.** Where a script is named, `make claim UNIT=<script>` hands it out. An open `hill/` branch on origin means that someone has it. Failing cases that need something else first are in `conformance/waiting.tsv`:

- Trace2 output: `xgit_core::trace2` writes it. Left are t0213 (process ancestry, in `system.rs`), child processes, the events of index reading and packed refs, and the credential regions.
- Reftable: reading, transactions and compaction work. Left are its fsck, migration between formats, and rejecting single refs of a batch.
- Index features that callers need and xgit refuses before it writes: the split index (t1700, t1701), the sparse index (also in `checkout-index` and `check-attr`), the untracked cache and the file system monitor.
- Configuration: one reader serves every command. Left is the pager of `git config`.
- Hooks: `xgit_core::hooks` finds and runs them, and `post-index-change` runs after every index write. Left are hooks fed by a pipe or with their own standard output, for `receive-pack`, `reference-transaction` and `push`. Until then xgit refuses to change refs when a `reference-transaction` hook is active.
- Conversion: `xgit_core::convert` works in both directions, with filter processes and attributes from the index. `cat-file --filters` and `--textconv` work, the latter through `xgit_core::userdiff`. Left is streaming filters.
- Child processes: only hooks get the `GIT_PREFIX` and `GIT_DIR` that upstream's setup exports; helpers and filters do not. The exec path is not at the front of `PATH` for any child.
- `extensions.submodulePathConfig` (t7425 7) and `init.defaultSubmodulePathConfig`: xgit refuses both.
- Objects that only a `multi-pack-index` covers, its checks for damaged offsets (t5319 87 and 96), and its part in the length of short ids. Packs with their own `.idx` work.
- A running `cat-file --batch` does not notice alternates added after it started (t1006 424).
- Streaming of blobs that do not fit in memory, and index-pack when it compares a large blob with the copy it has.
- Fetching a missing object from the promisor remote (t5616 35 and 36, and t5702 from case 37 on). It needs `fetch`.
- `init --separate-git-dir` for a repository with linked worktrees (t0001 44-47). It needs `worktree`.
- Parallel checkout: `checkout--worker` speaks the worker protocol, but nothing enqueues work yet. `unpack_trees`/`read-tree` check out sequentially, so a submodule checkout starts no workers (t2080 8).
- `fast-import` writes objects without upstream's delta window: `store_object` deltas each object against the previous one of its type up to `--depth`, and xgit writes full objects, so trees take 11.82 MiB where upstream takes 278 KiB in t1901's repository. `--depth` is accepted and unused.
- `ls-remote` refuses transports that wait on `http`, `bundle` and `transport-helper`, namespaced local listing, and starting another Git as `--upload-pack`; the cases that call them are in its debt rows.
- A bare `git`, aliases, and `help`. Routed runs send them to upstream, so only `make pure` shows them.

**Small known differences** that no case shows. Fix one when you are in the file:

- A warning about configuration or a `replace` ref can appear twice when a command reads the source twice, and once where upstream repeats a warning about `.gitattributes` for each directory it enters. That warning names `info/attributes` by its absolute path.
- `git config` with a directory as its file exits 1, not 128; `git config -f ''` exits 4, not 3.
- `ls-tree -r` reports a missing subtree after other entries instead of before.
- `init --shared=maybe` names `core.sharedrepository` in its error, not `arg`; `init --ref=` counts as ambiguous; a wrong `GIT_DIR` gets another text.
- A password prompt that a signal ends leaves the terminal without echo.
- `hook run -j` words a bad number differently. `checkout-index` refuses `submodule.recurse`.

**Decisions for the owner:**

- Which consumer moves to git-build 2.98.0 next. ssh-build was the first ([#59](https://github.com/laputa-systems/ssh-build/pull/59)); it uses Git only in its end-to-end test. A consumer that expects `git` at the top of the archive has to look in `bin/` now.

**Not done yet:**

- The first full sweeps of the `alt` (SHA-256, reftable) and `next` (Git 3.0 preview) profiles are recorded in `conformance/debt/`: 29,833/30,157 cases in 891 scripts for `alt` and 29,702/30,034 in 891 scripts for `next`. They ran while transactions, Trace2 progress, odb and command work was landing, so their debt rows still name cases that now pass; `make sweep` refreshes the ratchets as a gate on each landing batch.
- G0: the oracle for the deployed git-build 2.56.0. git-build 2.98.0 is released ([lane J](git-build-upgrade.md)); ssh-build uses it, and moving the other consumers needs the owner's approval.
- The defect review covered every core module and command that has landed except `git config` (`commands/config/`), the tests of `regex`, most of `git var`, `check-mailmap`, and `mktag` with `fsck.*` settings. Storage on a full disk and a killed dual-hash publication are covered by `crates/xgit-cli/tests/storage.rs` and the `odb::transaction` tests.
- Baselines: `alt` and `next` on Linux arm64, and everything on amd64. On macOS the three profiles have baselines and debt files.
- Defect review and coding-standards gate over the commits landed since `ffdbe65` (progress regions, odb alternates reload, ancestry, cat-file filters and textconv, ls-files, symbolic-ref, for-each-repo, column) has not had a separate reviewer pass yet.
- Required scripts that call an excluded command. [Qualification](qualification.md) describes the list of cases that do not count and the `git daemon` fixture of pure runs. No upstream test is edited and no assertion is weakened for this. What is left before G6:
  - Measure on Linux: `make linux LINUX_RUN='baseline t5802 t6120 t6429 t7510 t9210 x5584'`. Until then the 19 cases listed for t6120 (`format-rev`) and t9210 (`scalar diagnose`) still count there, as do those for t6429 and t5802; add both to the run. Then list t7510 1 (`verify-commit -h`): only Linux has gpg, so no baseline shows the call yet.
  - These cases stay required, and a command in scope reaches the same behavior. Each group needs a test of our own through that command. The replacements marked * were tried with upstream; the others are read from its source.
    - `ext::` for ref namespaces, t5509 2, 3, 5-11 and 15: `--upload-pack='git --namespace=x upload-pack'` and `--receive-pack='git --namespace=x receive-pack'`, with `-c transfer.hideRefs=...` inside the quotes, because a local connection drops the client's `-c`.*
    - `ext::` as a `connect` helper, t5802 2-5: a `git-remote-NAME` script on `PATH` that offers `connect`.* This needs third-party remote helpers (t5801).
    - `ext::` for protocol policy, t5814 3-27: t5810, t5812 and t5813 run the same cases over file, http and ssh. Only the default of `never` for ext is its own, and xgit has no ext to allow.
    - `ext::` in submodules, t5815 3-8: ssh with `protocol.ssh.allow=user`, which `submodule update` refuses and `GIT_ALLOW_PROTOCOL=ssh` allows.*
    - `verify-commit` for OpenPGP checks, t7510 3-9, 11-15, 25, 27 and 29, t6050 33 and 34, and the signature cases that t6300 and t1461 share: `log --format=%G?%GG%GT` and `show --show-signature` for the result, `verify-tag` with `--raw` and `gpg.minTrustLevel` for the exit status.
    - `bugreport` as a probe of `hook_exists`, t1800 41 and 42: a push to a repository whose `receive-pack` hooks are disabled, and `prepare-commit-msg` in the sequencer, ask the same function. Not tried yet.
    - `replay` after `backfill`, t5620 23: `merge-tree --write-tree --merge-base=...` in the same partial clone.*
    - `http-fetch` for trace2 in a dashed command, t0211 14: t0211 13 checks the same with `remote-http`.
  - No command in scope reaches these, and they are given up in `excluded-cases.tsv`:
    - `replay` for rename caching across picks, t6429 1-9, 11 and 12. Upstream's sequencer drops the cache after each pick, and `merge-tree` starts every merge without one. Case 10 uses `rebase` and stays required.
    - `%G` and `%V` of `ext::` with `git daemon --inetd`, t5802 7 and 8. Both sides are excluded commands.
  - Not a matter of single cases: t0012 and t1517 make one case per command that `git --list-cmds` prints, so xgit's shorter list changes their shape and none of their cases count. t0014 10 expects a usage text from `interpret-trailers` and `diagnose`.
  - Nothing to do: t3427 names `filter-branch` only in a comment, and `request-pull` in t7006 70-74 needs a terminal, which no measured platform offers, so those cases are in no baseline.
- OpenPGP signatures: the measured machine has no gpg, so upstream skipped those cases and they are not in the base. Measure again with gpg before G4 closes.

Sources: [donors](donors.md), [pins](../sources.lock.json), [git-build upgrade](git-build-upgrade.md), [surface](surface.md), [qualification](qualification.md).

## Goal and constraints

Replace git-build for the owned fleet without gix crates, libgit2, C Git or runtime fallback. Native Rust implementation of every admitted operation, repository format and protocol. Prefer source-level assimilation of existing Rust implementations per donors.md; no Git engine crate dependency or inherited donor architecture. Direct idiomatic upstream ports fill gaps. GPL-2.0-only product; preserve MIT notices (elect MIT where dual MIT/Apache) and GPL upstream/historical CLI notices; verify every copied file. No mechanical translation or C ABI shim around Git. Preserve Git on-disk/wire semantics, CLI stdout/stderr/exit codes for supported variants, arbitrary Unix path bytes, and the current relocatable prefix. No private repository format. No conversion required when alternating xgit and upstream Git. An unsupported semantic option, extension or configuration must fail before mutation; no success stubs.

Target macOS arm64, Linux amd64/arm64 musl hardened static PIE. Generic dependencies permitted: lexopt, zlib-rs for DEFLATE, audited collision-detecting SHA-1 Rust implementation (not ordinary SHA-1 alone), SHA-256 Rust implementation, rustix and small OS-specific bindings, Rustls with fleet Graviola provider, native HTTP/1.1 via a narrow Rust transport. Use owned releases first; lock exact dependency versions/revisions at G0 and audit all transitive native code. No OpenSSL, ring, AWS-LC, curl, zlib C, Git-specific third-party implementation. Existing oxish/SSH process, credential helpers, configured hooks/filters, editor/pager/signing programs are explicit external interoperability boundaries, not Git delegation. No crypto invention. Reuse existing CoW Rust code from git-build after removing C callbacks, and the pinned Twig donor only where necessary. No unapproved changes to the fleet's Rust nightly. Linux target musl only. XSH typed API is a later consumer of the same Rust engine, not a second implementation.

## Architecture and ownership

One Rust workspace; begin with xgit-core and xgit-cli, internal modules below. Assimilate a coherent Grit engine slice first, then selectively adopt Gitoxide plumbing and historic grit-git CLI contracts; do not reimplement mature Rust code merely for novelty. Split crates only when an actual independent interface warrants it. Coordinator owns Cargo workspace/lockfile, CLI dispatch, shared error/byte-path/OID/repository types and integration. Shared contracts: Oid tagged by HashKind (20/32 bytes); validated byte-oriented RefName/RepoPath; RepoLayout distinguishing gitdir/common dir/worktree; object reader/writer, ref transaction with expected-old CAS, index transaction, checkout plan, object reachability; bounded streams; typed config and capability/error classes. No global implicit repository, UTF-8 lossy path conversion or unconditional object reads into memory. Read-only entrypoints do not write if optional locks disabled.

| Lane | Exclusive ownership | Inputs | First proof |
|---|---|---|---|
| A storage | objects, pack, pack index, delta, alternates, fsck | shared types | cat-file exact bytes on real packed repositories, both hashes |
| B references | refs, reflogs, reftable, config, repo discovery, transactions | shared types | upstream interop, failed CAS, config/include precedence |
| C index/worktree | index, pathspec, ignore/attributes, filters, status, checkout, worktree, CoW | A/B interfaces | linked worktree, status and commit round trip, native CoW |
| D graph/history | revision parser, traversal, log, tree compare, ancestry, commit graph | A/B interfaces | rev-list/merge-base/log parity on real history |
| E diff/integration | diff, xdiff port, merge-ort, apply, sequencer, stash, rerere | A/B/C/D interfaces | three-way conflict and abort/resume cross-tool |
| F transport | pkt-line, negotiation, fetch/push, SSH, HTTP, bundle, server | A/B interfaces | upstream client to xgit server and reverse |
| G maintenance | pack generation/selection, GC, prune, MIDX/bitmap, maintenance, scalar (correctness only) | A/B/D interfaces | upstream accepts generated packs and graphs |
| J git-build | upstream 2.98 rebase, release qualification, breaking-changes oracle | independent of xgit modules | native release archive passes deployed contract and future-default fixtures |
| H verification | fixtures, oracle adapter, trace census, native fault harness | shared invocation contract | independent failing differential tests before implementation |
| I product | packaging, dispatch helpers, templates, compatibility manifests | coordinator CLI contract | relocatable archive, no runtime C Git; integrates last |

J and H start immediately; A/B start after shared types; C/D/F/E/G can work against synthetic trait fixtures and port algorithm tests without waiting for complete backends. Integrate real backends as soon as interfaces stabilize. Coordinator assigns nonoverlapping module paths; prefer small end-to-end slices and rerun only affected tests then integration gates. No artificial serialized milestone barriers. Reuse usr orchestration; workers never edit shared interfaces or lockfile without coordinator. Reassign lanes when prerequisites land.

## Gates (integration milestones, not serialized phases)

- **G0 Contract/boot:** pin upstream source and deployed release checksums; materialize immutable upstream and Rust donor source snapshots and relevant t/ tests offline, preserve notices and establish source provenance; bootstrap Buildlib owned tools with approved pin, native Make targets (build/test/lint/verify; bench added only in G7), compiler and dependency lock. Exhaustively inventory every fleet repo at pinned revision plus observed argv and dynamic call sites per surface.md, classify all upstream commands/options with default explicit refusal, freeze first surface ledger. Get current source tree's actual donor filenames from pinned Git (not assumed old paths). Establish format fixtures and oracle adapter for normal upstream 2.98, breaking-changes upstream 2.98, old deployed git-build and rebased git-build. J begins concurrently; no G6 signoff without the upgraded oracle. No implementation claims.
- **G1 Read-only:** repo discovery, config, both hash kinds, loose/packed reads, refs (files and reftable), index v2/v3/v4, status/graph/revision/diff read plumbing; first real repo differential. Unsupported formats fail clearly. No writes to oracle fixture.
- **G2 Local lifecycle:** init/add/commit/branch/switch/checkout/restore/reset, reflogs/refs, index mutations, hooks, ordinary linked worktrees; first end-to-end slice on real packed fixture: inspect -> create worktree -> edit -> stage -> commit -> inspect with upstream -> continue with xgit. Round trip every file mode and arbitrary path. No destructive fallback.
- **G3 Client/server:** local and SSH, HTTP/HTTPS v1.1, fetch v0/v1/v2 and push compatible receive-pack, bundles, refspecs, tags, shallow, submodules, credentials and config policy; server CGI, upload-archive, upload-pack/receive-pack, quarantine and hook semantics. GitHub read canary and disposable authenticated repository push only if authorized. Niceforge fixture round trips.
- **G4 Integration:** diff histogram/Myers/patience variants, binary apply, rename detection, merge-ort, conflict stages/zdiff3, octopus/resolve, rebase --rebase-merges, autostash, cherry-pick/revert, rerere, interactive/continue/abort/skip/quit variants in ledger. All current git-build runtime merge/rebase tests, upstream conflict/recovery suites and mixed-tool sequencer cases.
- **G5 Storage and CoW correctness:** verified APFS/XFS CoW, donor/clone races, metadata, required parallel-operation semantics and index extensions, commit graph/changed-path filters, MIDX, bitmap, repack/GC/maintenance, bounded memory and interruption. No optimization, performance measurement or tuning; implement the required functional semantics and resource safety only. No shortcuts on integrity.
- **G6 Complete correctness and feature parity (hard barrier):** entire admitted surface ledger green, actual installed helper contract and archive, scalar supported lifecycle (or explicit approved removal with zero callers), three targets, security boundaries and dependency audit; all current git-build qualification tests (adapt binary identity/linkage checks without weakening behavior). No fake version: report xgit identity and supported upstream compatibility separately, qualify consumers that parse version. Require all admitted surface cases and caller workflows to pass, including 3.0-preview defaults and new git-build oracle; no unexpected failures, unsupported required cases, unresolved correctness blockers or waived feature rows. If Git 3.0 is released, pin it and qualify final defaults before claiming G6. No performance work before G6 closes.
- **G7 Performance (held until G6):** establish the benchmark harness, run paired benchmarks, profile actual hot paths, optimize only after full correctness and feature parity; re-run full correctness gate after changes. Gates and targets in qualification.md. If a correctness regression opens, stop performance work until fixed.
- **G8 Adoption (held):** opt-in isolated usr/worktree fleet replay and Niceforge staging, Laputa package proof, compare qualified performance and recovery, canary with rollback using independently retained git-build, owner approval before default or release pin changes. xgit release and git-build packaging integration only after evidence. Typed XSH API design after stable native API; inventory existing usr gitops wrappers, use XSH interop pattern proven in fleet, no second Git implementation. No automatic escalation to Tier 1.

## Definition of done

All required ledger rows qualified on applicable targets; explicit unsupported inventory, upstream test selections and reasons, no ignored feature failures, cross-tool interop and transaction safety, performance gates per qualification.md. Current fleet tasks pass unchanged or documented owner-approved contract changes. All remaining blockers named with reproducer and owner. Maintain one roadmap status and surface ledger, not multiple parallel status files. Reconcile future Git updates separately; 2.98.0 does not drift with main. Treat Git 3.0 as the likely production baseline. Exercise normal 2.98 and WITH_BREAKING_CHANGES=YesPlease as separate oracle profiles: SHA-256, reftable, main, safe.bareRepository=explicit and all documented removals/changes. Preserve SHA-1/files and explicit config overrides; no automatic conversion. Review 2.99 and 3.0 on release, pin exact revisions and update ledger/oracle; if 3.0 arrives before completion, it becomes normative primary and git-build upgrade is repeated under J.
