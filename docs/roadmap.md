# xgit campaign

## Status

Tier 2, campaign-led. The harness, scoring and work allocation are ready, and commands are landing through them. All implementation and qualification gates are open. No production rollout, no performance work before G6.

The owner asked on 2026-12-24 for this roadmap to be carried to completion. The coordinator works through the gates in order without asking between units; G8 and the decisions listed below still need the owner.

**Resume here:** `make status` prints the score, `make next` the units that can start. Follow [coordinating](coordinating.md) to hand out and land them; a worker needs only [hillclimb](hillclimb.md). A command counts as landed when it is in `conformance/debt/`, which also lists every case it still fails. The norm is the unmodified test suite of upstream Git **2.98.0** (dec13ab65fd1479d0d70a320aeac692fd289dcf2). The base profile requires 26,132 cases in 810 scripts, all of which upstream passes on macOS arm64.

**Order:** semantics that many commands share come before more commands. Five commands written at the same time each had their own object writer with the same bugs, which is what this order prevents. First config, the index, pack ingestion, references with reftable, Trace2, dates and checkout conversion; then `compatObjectFormat`, which is done; then commands, which can run about twenty at a time once those have landed. The dependency table needs 14 waves in all.

**Work that cuts across commands.** Where a script is named, `make claim UNIT=<script>` hands it out. An open `hill/` or `lane/` branch on origin means that someone has it:

- Trace2 output: `xgit_core::trace2` writes it. Left are t0213 (process ancestry, in `system.rs`), child processes, and the events of index reading, fsync and packed refs.
- Reftable: reading, transactions and compaction work. Left are its fsck, migration between formats, and rejecting single refs of a batch.
- Index features that callers need and xgit refuses before it writes: split and sparse index, the untracked cache, the file system monitor, and the `post-index-change` hook.
- Configuration: one reader serves every command. Left is the pager of `git config`.
- Hooks: `xgit_core::hooks` finds them and refuses; nothing runs them yet.
- Conversion: `xgit_core::convert` works in both directions, with filter processes, and `xgit_core::run_command` and `pktline` serve later commands. Left are `cat-file --filters` (t8010-cat-file-filters), attributes that exist only in the index, streaming filters, and the warnings of `attributes`.
- `extensions.submodulePathConfig` (t7425 7): xgit refuses such repositories.
- Objects that only a `multi-pack-index` covers, and its checks for damaged offsets (t5319 87 and 96). Packs with their own `.idx` work.
- A running `cat-file --batch` does not notice alternates added after it started (t1006 424).
- `core.fsync` for references: `xgit_core::durability` exists, and the reference backends do not call it yet.
- Streaming of blobs that do not fit in memory: t1050 1, and index-pack when it compares a large blob with the copy it has.
- Fetching a missing object from the promisor remote. xgit refuses, which ends t5702 at case 37 and hides the 52 cases after it. It needs `fetch`.
- `extensions.objectStorage` (t5601 20, 21, 25 and 26): xgit refuses such repositories.
- `--git-completion-helper`, which shell completion asks of every command (t9902, conditional). It belongs in `options.rs`, once for all.
- A bare `git`, aliases, and `help`. Routed runs send them to upstream, so only `make pure` shows them.

**Decisions for the owner:**

- t5584 9 is skipped unless `git version --build-options` names a libcurl version. xgit has no libcurl and does not claim one. The case needs a waiver, or its behavior a test of our own.
- 47 scripts are still `conditional` in `conformance/suites.tsv`, because the census found no caller. Each needs a yes or no before G6.

**Not done yet:**

- G0: the oracle for the deployed git-build 2.56.0. git-build 2.98.0 is released ([lane J](git-build-upgrade.md)); moving consumers to it needs the owner's approval.
- Linux: `alt` and `next` baselines, and amd64. The base baseline is measured on arm64.
- Required scripts that call an excluded command. Routed runs send those calls to upstream; a pure run fails them. No upstream test is edited and no assertion is weakened for this. Before G6, by kind:
  - The command only prepares or serves: `git daemon` in t1017, t5700 and t5702, where a failed start ends the whole script, and `filter-branch` in t3427. The harness provides upstream's command as a fixture outside the sandbox. The daemon has to start xgit's `upload-pack` and `receive-pack`, and xgit itself must still find no other Git.
  - The command drives behavior that is required: `ext::` in t5509 (ref namespaces), t5802, t5814 and t5815 (protocol policy), `replay` in t6429 (rename caching across picks), `verify-commit` in t7510 and t6050 (OpenPGP checks). Test the same behavior through a command in scope, such as `--upload-pack='git --namespace=x upload-pack'` or `verify-tag`. If that is not possible, ask the owner to bring the command back.
  - The command is the subject: `format-rev` in t6120, `verify-commit` options in t7510, `bugreport` in t1800, `scalar diagnose` in t9210, `request-pull` in t7006. The harness lists these cases with the reason, and they count neither as done nor as debt.
- The oracle's helper programs report a plain upstream version, so xgit cannot match them in t0210 to t0212, t4013 and t4014. `scripts/oracle.sh` has to build them with xgit's identity.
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
