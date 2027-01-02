# Qualification contract

The upstream `t/` suite runs today through `tools/conform`; [coordinating](coordinating.md) explains its profiles and score files, and the score is in `conformance/`. Nothing is qualified, and the other layers below have no evidence yet. Pin [sources](../sources.lock.json); build upstream 2.98.0 (normal and WITH_BREAKING_CHANGES=YesPlease) and current git-build 2.56.0 in isolated test roots. Add the rebased/qualified git-build 2.98.0 oracle before G6; if Git 3.0 ships, pin and test it and upgrade git-build before G6 closure. They are development oracles only. Upstream provides primary semantics; git-build preserves deployed custom CoW, prefix, TLS and footer contracts. When behavior differs, record version/config and resolve against the supported contract, not a convenient pass. Verify annotated tag provenance and archive SHA256 before building; record verified artifact digests. Never use a rolling branch or host Git silently.

## Test pyramid

- Unit/property tests: binary formats (loose objects, pack/idx/deltas, index 2/3/4, reftable, commit graph/MIDX/bitmap), path/ref validation, revision algebra, packet framing and config; malformed/truncated/oversize input fails deterministically, bounded allocations. Use existing Rust primitives, not gix test helpers. Fuzz parsers and generate operation sequences against isolated repositories; seed/reproduce.
- Differential commands: run identical argv/env/stdin/cwd on paired fixtures with fixed locale, time, identity, config and pager disabled. Compare byte stdout, exit status, semantic stderr and state; normalize only documented nondeterministic paths/times/progress/pack ordering. Compare exact object IDs where deterministic, index entries/stages/flags, refs/reflogs, worktree bytes/modes/symlinks, graph reachability and recoverability. Never judge only by clean status. Include unusual Unix paths, NUL output, ranges, pathspecs and exit distinctions.
- Cross-tool lifecycle: alternate xgit/upstream after every state transition, run upstream fsck, verify no silent format loss; both object hash types, files/reftable (cross-product), bare/linked, shallow/submodules, pack/delta, dirty/conflicted worktrees. Test C -> Rust and Rust -> C for ongoing merge/rebase/stash where formats agree.
- Upstream t/ suite: map selected tests by subsystem against pinned source; adapt harness invocation without weakening expected behavior, list every skipped case and reason. Separate unsupported from unexpected failures. Run full selected suite on Linux and applicable macOS tests; do not claim full upstream parity. Keep native tests as fast local loop. Cumulative workflows run natively in `crates/xgit-cli/tests/workflow.rs`: each test executes one lifecycle end to end through xgit only, with no other Git started or consulted, and covers only commands that have landed; the layer grows as commands land and never replaces or weakens the pure conformance suite.
- Product: reuse git-build test/runtime.sh, tests/cow-worktree.*, tests/https-remote.sh, tests/http-backend.py, relocatable-layout, package-archive, owned-version and qualification scripts at pinned revision. Replace C-specific linkage/version checks with truthful identity, no native Git dependency, provider audit, static PIE and equivalent hardening. Both HTTP directions, rejected cert/pin, credential helper, GitHub public clone, local private fixture. Never use production credentials or modify production repo. Native CoW qualification is `scripts/cow.sh <mounted-root>`: `crates/xgit-cli/tests/cow.rs` proves shared extents (APFS `F_LOG2PHYS_EXT`, Linux `FIEMAP_EXTENT_SHARED`), single-file block divergence, donor and object-store integrity, metadata, clone verification, commit/checkout usability, donor-deletion isolation, and the non-CoW ordinary-copy fallback on ext4.
- Consumer: run usr subagent bridge/retire/CI-campaign/sync/swarm/git hooks and Niceforge Git/hosting/recovery fixture tests with xgit explicitly selected. Laputa Git package proof, SSH integration and representative buildlib/git-fetch consumers; use isolated copies of actual repos. More consumers from census; no skipped dynamic sites labeled complete. Dependency callers that embed libgit2 are separate migration, not magically fixed by replacing CLI.
- Safety: interrupted ref/index/pack/checkout/GC operations and concurrent processes; no lost updates, no foreign lock removal, no untracked overwrite, no destructive cleanup outside requested paths, no escaping repository/checkout roots. Verify refs transaction CAS and reflog ordering, bounded object processing and fsck/quarantine policy. Test symlink/casefold hazards, trust/config scope and disabled hooks, no implicit network reads when requested, transport certificate checks. Unsupported feature preflight must not mutate anything. Keep unsafe limited to OS ABI with safety contracts. Test Git 3.0 preview profiles for SHA-256/reftable/main defaults, explicit bare discovery, config/CLI overrides and documented removals; mixed 2.x/3.x repository interoperability. Formal proof pilot (Lean) on delta bounds, ref transaction model, ancestry and CoW isolation only if it strengthens executable invariants; distinguish proof from tests.

## Isolation of pure runs

`conform run --pure` proves that no other Git did the work. Before it runs a script, and in
`conform self-check`, conform delegates to every other Git it can name: each `git` on `PATH`, the
oracle build and, on Linux, every Git file in the system directories. It refuses to run if one
attempt succeeds, if the isolation cannot be set up, or if the same attempt does not succeed without
isolation, because then the check proves nothing. `conform self-check --unconfined` leaves the
isolation out and must fail; no graded run accepts that option. Both also start the daemon fixture
below with a probe in the subject's place and repeat every attempt from the `upload-pack` and the
`receive-pack` that the daemon starts.

| | macOS | Linux |
|---|---|---|
| Mechanism | `sandbox-exec` policy | `/usr/bin/bwrap`: a mount namespace inside a user namespace, no capabilities, no new privileges |
| Another Git | cannot be started under the names `git`, `git-*` and `scalar` | is absent or masked: it can be neither started nor read |
| Visible | everything | the system directories, the parts of the oracle tree that the suite reads, the subject, the native scripts and the scratch directory, which alone is writable besides `/tmp` and `/dev` |
| Test helpers | `t/helper` | `t/helper` |

Limits: `test-tool` contains upstream code and stays reachable on both. macOS does not stop reading,
nor a Git under another name. Linux finds Gits in system directories by name (`git`, `git-*`,
`scalar`, `libgit2*`, `git-core/`), so a renamed one there would be missed; the pinned image has none.
The macOS policy lets the two remote-helper test fixtures in the oracle's `t/t5801` directory
(`git-remote-testgit`, `git-remote-nourl`) start by exact path, because the script runs them from
there and they are fixtures rather than Git; no other program in the oracle tree is allowed.

## Nine-cell pure matrix

The authoritative correctness ratchet is the pure score of every platform and profile: three
platforms (`macos-aarch64`, `linux-x86_64`, `linux-aarch64`) times three profiles (`base`, `alt`,
`next`). Each cell is two committed files in `conformance/`:

| file | meaning |
|---|---|
| `baseline/<profile>.<platform>.tsv` | what the pinned oracle passes: the required cases, measured by `conform baseline` on that platform |
| `passing/<profile>.<platform>.tsv` | what xgit passes with no oracle in reach: the pure ratchet, written by `conform run --pure --accept` |

The denominator of a cell is the required cases of the required scripts of its baseline after
`conformance/excluded-cases.tsv`; excluded scripts never enter one. `conform matrix` (or
`make matrix`) prints the nine cells and exits 1 when a cell is missing.

One reproducible entrypoint runs the three pure sweeps of the current platform in order (base, then
alt, then next) and prints the matrix:

```sh
make pure-matrix                    # macOS
LINUX_RUN=pure-matrix make linux    # Linux, in the pinned image; LINUX_ARCH=amd64 or arm64
```

Every abnormal line of a pure run is classified before it enters a score:

- `DIED`: the script did not finish a plan. An environment cause (a missing program in the prefix or
  the image) is fixed in `scripts/prefix.sh` or `tools/linux/Dockerfile`; it is not a product defect.
  `scripts/prefix.sh` stages the shell libraries the suite sources through `$(git --exec-path)`
  (`git-sh-i18n`, `git-sh-setup`, `git-mergetool--lib`).
- `SHAPE(plan N, oracle M)`: the subject ran a different number of cases than the oracle because a
  command or option is refused (at `163a9e3` the shorter `--list-cmds`/help surface behind t1517,
  t0012 and t9003, fixed at `3cc18d3`, `f42f4de` and `76cf4a8`) or because the two baselines record
  different plan counts (`t1512-rev-parse-disambiguation`, plan 38 in `base` against 3 in `alt` and
  `next`). This is a product gap and counts as failing cases.
- `TIMEOUT`: the script exceeded its limit, usually host load; rerun it alone before counting it. An
  orphaned `fsmonitor--daemon` spawned by `scalar` in `t9210-scalar` holds the inherited stdout pipe
  under `--verbose-log`, so the script's shell waits after its TAP output is complete until the
  timeout; killing the daemons whose working directory is under the script's trash directory ends it.

The matrix at candidate `a907ed79` (2027-01-01) is the current measurement (scores in
[roadmap](roadmap.md)): `macos-aarch64` and `linux-aarch64` were swept at `f491efa4`,
`linux-x86_64` at `a907ed79` (the only code between them is the receive-pack hook-input
temp-file fix). Nine cells, 99.67-99.73%, no `DIED`, `SHAPE`, `REGRESSION` or `TIMEOUT` lines;
`t9210-scalar` case 23 is waived and not counted. Every cell gained cases and no passing case was
lost. The candidate's pure sweep first exposed two `pack-objects` regressions, `t1050-large` 24
(clone's `index-pack` under `GIT_ALLOC_LIMIT`) and `t5316-pack-delta-depth` 3 (`--depth=5` wrote a
chain of 6), fixed at `2c522bc0` and `8e765f29`.

Consumer, CoW (APFS, XFS reflink=1 and ext4 fallback), binary hardening and release archive results
at the candidate are in [roadmap](roadmap.md), [g6-consumers](g6-consumers.md) and
[packaging](packaging.md). The preceding 2026-12-30 sweep at pin `773a033` recorded 98.25-98.55%
with one `next` SHAPE (`t1512-rev-parse-disambiguation`, baseline plan-count mismatch) and one
environmental `t5584-http-429-retry` SHAPE in macOS `base`.

Each platform uses its own oracle-measured denominator. The macOS baselines were refreshed with gnupg installed. On 2026-12-30 the owner excluded OpenPGP signing and verification from qualification. The debt ledger retains the affected cases across t4202, t6050, t9305 and t9306 so the measured totals remain comparable; all but t6050 37 (an admitted gap below) are OpenPGP/X.509 signature cases. SSH signature checks are required and pass, including every required t7528 case and the SSH fast-import signature cases.

The baseline files were also brought to the same 891 required scripts: rows of scripts that became
excluded were dropped from `base.macos-aarch64.tsv`, `alt.macos-aarch64.tsv`,
`base.linux-aarch64.tsv` and the `t5534-push-signed` debt row. `base.linux-aarch64.tsv` is missing
the native `x5584-http-retry-after-zero` row that the other baselines have; re-recording that
baseline on linux-aarch64 adds it.

## Residual pure-conformance dispositions

Every non-passing case of the admitted matrix is listed by ID in
[`conformance/dispositions.tsv`](../conformance/dispositions.tsv) with its script, case numbers,
cells, disposition and reason. The table is the G6 acceptance checklist for the residual gaps
after the 2026-12-31 candidate fixes (see [roadmap](roadmap.md) for the candidate commits and the
per-check status). Dispositions:

- `out-of-scope:owner-openpgp-or-verify-commit`: the owner excluded OpenPGP signing and
  verification on 2026-12-30 (X.509/gpgsm cases follow the same exclusion). Covers the
  GPG/X.509 cases of t1461/t6300, t4202, t6050, t9305 and t9306. No verify-commit-only case
  remains: `verify-commit` implements the shared SSH signature verification surface, all
  required t7528 SSH cases pass, and no required SSH-signature case remains.
- `out-of-scope:owner-excluded-command`: the case exercises an excluded command (http-fetch for
  dumb HTTP; replay and bugreport have no in-scope caller). Covers t0211 14, t5620 23 and
  t1800 41-42.
- `out-of-scope:explicit-unsupported`: xgit refuses SOCKS and HTTPS proxies explicitly
  ([dependencies](dependencies.md)); t5564 6 requires a SOCKS proxy.
- `leave-alone:recorded-residual`: known xgit gaps listed under `# leave alone:` in the
  `conformance/debt/` header (t0410 34, t5510 41 and 236, t7810 265), carried as debt with
  reproduction in the ledger.
- `admitted-gap:*`: admitted xgit behavior gaps not owner-excluded, tracked as debt. None
  remain: t1092 22 and t6131 4 on the Linux cells are fixed on main (skip-worktree guard in the
  sparse absent check; case-sensitive icase prefix in the tree walk), t1800 58 in the Git 3.0
  preview cells passes since `070d2eb1`, and t6050 37 (`git status` prints the deprecated
  `info/grafts` hint and an unreadable or malformed graft file warns/errors without failing the
  command).
- Known timeouts: the `t9210-scalar` orphaned `fsmonitor--daemon` that held the test-lib pipe was
  fixed at `e3760eab` (close-on-exec for descriptors above stderr around the daemon spawn); the
  script now completes 22/22 required cases in macOS `alt` and linux-aarch64 `base` without a
  timeout. `scalar diagnose` (case 23) remains waived in `excluded-cases.tsv`.

## Excluded commands

The owner excluded some commands (`excluded` in `conformance/commands.tsv`), and required upstream
scripts call them. A case fails in a pure run because of that, unless one of these applies.

**The command is the subject of the case.** `conformance/excluded-cases.tsv` lists script, cases,
command and reason. A listed case counts neither as done nor as debt nor as a regression, routed or
pure; `conform status` and every run print what is not counted. The list cannot excuse any other
failure: a case leaves the score only where the baseline of that platform and profile shows that it
calls the command. `conform baseline` measures this from the router's trace: the command started while
the case ran, and the text of the case names it. `conform lint` refuses a row whose command is not
excluded, whose script is not required, whose case no baseline has, or whose call no baseline shows.
A call is necessary but does not justify a row. A reviewer has to read the case: when the command only
prepares or probes something that commands in scope share, the case stays required. t1800 41 and 42 are
such cases: they test `hook_exists`, which `receive-pack` and the sequencer use, and `bugreport` only
prints its answer.
After adding a row, run `conform baseline SCRIPT` on each platform; until then the case counts there.
A measurement can miss a call when the log interleaves; the case then keeps counting. Measure again.

`waived` in place of a command marks a case that the owner gave up although no excluded command is
involved. It needs no measured call, so only the owner may approve one. The one such row, t5584 9, asks
`git version --build-options` for a libcurl version before it checks that `Retry-After: 0` retries at
once; [x5584](../conformance/native/x5584-http-retry-after-zero.sh) checks the same without asking.

**The command only serves.** Upstream's `git daemon` is a fixture of pure runs. The suite starts its
server through `LIB_GIT_DAEMON_COMMAND`, which a pure run sets to a small client. The client can do one
thing: ask conform, over a socket in the scratch directory, for the command line of
`t/lib-git-daemon.sh`, with paths in that script's own trash directory. Conform refuses anything else,
passes on only `HOME` and `GIT_*` (not `GIT_EXEC_PATH`), and starts the daemon outside the isolation.
The only `git` that the daemon finds first on its `PATH` is a wrapper, which enters the isolation of the
script again and runs the subject, so `upload-pack` and `receive-pack` are the subject's and can start no
other Git. The daemon ends with its client or with the script.

**The command drives behavior that stays required.** The case stays required and fails.
[Roadmap](roadmap.md) lists these cases and what can replace the command.

## Linux

`make linux` runs conform in a container over this worktree's files, uncommitted ones included. It
runs through the fleet's `ctrs` Docker context (`DOCKER_CONTEXT=ctrs`, set by `scripts/linux.sh`
unless already given) with user namespaces, and builds the pinned oracle and xgit for musl on first
use. Use `LINUX_ARCH=amd64` for the amd64 profile. Do not use Colima or a Docker Desktop VM.

```sh
LINUX_ARCH=amd64 make linux LINUX_RUN=baseline   # coordinator only
make linux LINUX_RUN=self-check
make linux LINUX_RUN='run --pure t1006'
```

`tools/linux/Dockerfile` pins the image and packages. The volume `xgit-linux-ARCH` holds all state;
remove it after changing how the oracle is built. Scores named `*.linux-*` are written back to
`conformance/`. `LINUX_CPUS` (default 6) bounds the container, whose script slots are its own and not
the pool that macOS runs share.

`XGIT_LIBC=crabc` links the Linux build with the pinned Crabc static libc product instead of musl
(`tools/linux/crabc.lock`, `tools/linux/crabc-linker.sh`, `tools/linux/crabc-cc.sh`, copied from
xsh). `scripts/linux.sh` installs the pinned archive under `~/.cache/laputa-tools/crabc/SHA256`
(shared with xsh), verifies its size and digest, and mounts it read-only at `/opt/crabc`;
`tools/linux/conform.sh` then points Cargo at the Crabc linker, C compiler and rustflags. arm64
only; the default stays musl. A musl-built oracle is still used for the suite.

```sh
XGIT_LIBC=crabc LINUX_ARCH=arm64 make linux LINUX_RUN='run -j 2 t0000-basic'
```

## Correctness gate (G6)

100% of admitted feature ledger cases and selected upstream tests must pass on applicable targets, including every required product and fleet caller workflow, 2.98/3.0-preview profile, and actual 3.0 if released. No unimplemented required cases, unexpected skips, incorrect output or state, data loss, resource-safety violations, known correctness blockers, or performance-motivated semantic approximations. Explicit out-of-scope dispositions are not failures but require census evidence. Do not benchmark, profile for optimization, tune concurrency or choose donors by performance before G6 closes. Native CoW sharing and integrity, format read/write, bounded processing and concurrency safety remain required correctness properties, not performance optimization. Donor-reported test passes do not count.

## Benchmarks and thresholds (G7, held until G6)

Reference = current qualified git-build and stock pinned Git on same host, same repo/config, warm/cold separately, 5 paired randomized quiet-host runs minimum, medians and tails, raw commands/tool identities, elapsed, CPU, peak RSS, allocated disk bytes, worktree first status; no contended-host claims. Fixture matrix: small synthetic, usr, xsh, Laputa, Niceforge, a large upstream Rust/Zig snapshot, disposable packed bare mirror. No secret content leaves host. Bench read-only graph/status, checkout/add/commit, worktree 1/2/4/8 concurrent create+retire, clone/fetch/push over controlled local SSH/HTTP, diff/merge/rebase, GC/repack. Record transferred bytes, object/pack counts and extent sharing. Release target: no more than 1.25x baseline median elapsed and 1.25x peak RSS for each critical representative workflow; CoW no greater allocated bytes than git-build apart from measured filesystem noise, ordinary checkout parity; no p95 >1.5x baseline on critical orchestration. Target >=1x baseline throughput, stretch >1.2x for worktree/status. No perf waiver without owner approval and documented evidence. Do not compromise correctness to pass benchmarks.

## Release checks

Native macOS arm64, Linux musl amd64 and arm64 archives; native APFS/reflink XFS and ordinary FS fallback. Inspect ELF PIE, hardening, no dynamic interpreter/dependencies for Linux; inspect Mach-O imports for approved OS ABI only. Audit lock and actual linker output, no prohibited Git/C/crypto dependencies. Verify archive relocation, helper dispatch, templates, clean PATH without C Git, no hidden fallback, truthful version and checksums/manifest via Buildlib. No production pin changes; G8 requires approval and rollback rehearsal. Record results as implemented/tested/qualified/unsupported/blocker with exact revision and command; no green by omission.
