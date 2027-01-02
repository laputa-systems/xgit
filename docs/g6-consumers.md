# G6 consumer qualification

Product qualification for actual `usr`, Niceforge and Laputa workflows against xgit, in
disposable clones at the fleet pins in `sources.lock.json`:

- `joshuarli/usr` `e2b521af711d61528a5a19cf72f526e519e547cb`
- `joshuarli/niceforge` `24127d6e72aceee18c38bf875841bf03c6bd45fa`
- `laputa-systems/laputa` `b7311cbeded4d95011d2ea4889e10dff91585099`

`scripts/consumers.sh` replays the workflows against an xgit staged prefix
(`make -s prefix`). It copies the prefix to its work directory and stages
`share/git-core/templates` when absent (from the xgit shared oracle tree), removes
`~/.local/bin` from `PATH` so usr's `sh` shim cannot reset `PATH` to a host Git, and
places the run prefix first. With `GIT_TRACE=1` the shell-level logs show
`main.rs:226 trace: built-in: git ...` (xgit) and no `git.c:` (C Git); the other
workflows resolve `git` from the same prefixed `PATH`.

```sh
sh scripts/consumers.sh "$PWD/target/prefix" \
  ~/repos/usr e2b521af711d61528a5a19cf72f526e519e547cb \
  ~/repos/niceforge 24127d6e72aceee18c38bf875841bf03c6bd45fa \
  ~/repos/laputa-systems/laputa b7311cbeded4d95011d2ea4889e10dff91585099 \
  ~/repos/laputa-systems/xsh
```

`CONSUMERS_ONLY=usr` or comma-separated workflow names selects a subset. Logs and
`summary.tsv` are under `.work/tmp/consumers/`.

## Results

| Workflow | Result | Evidence |
|---|---|---|
| usr pre-push hook (`.githooks/pre-push-test.sh`) | PASS | 12 cases ok; 15 xgit trace lines, 0 `git.c:` |
| usr owned hooks (`dotfiles/xsh-test.sh owned-git-hook`) | PASS | 9 PASS, 2 SKIP (`prek` not installed), exit 0 |
| usr worktree-retire (`dotfiles/xsh-test.sh worktree-retire`) | PASS with staged templates | 47 cases passed, exit 0; strict `make prefix` fails 3/47 (finding 4) |
| usr ci-campaign (`tools/ci-campaign/tests/test.sh`) | PASS | exit 0, `collect`/`surface` suites ok |
| usr sync ownership (`tools/sync/run-xsh.sh test_xsh_ownership`) | PASS | 16 cases passed, exit 0 |
| usr sync fleet (`tools/sync/run-xsh.sh test_xsh_fleet`) | PASS | 22 cases passed, exit 0 |
| usr swarm untrusted (`tools/swarm/tests/test.sh untrusted`) | PASS | exit 0 at candidate `8e765f29`; findings 2 and the 3 GiB allocation limit fixed |
| usr subagent-bridge node tests (at pinned TS layout) | PARTIAL | 128 checks passed before tool timeout; no failure seen; `integration.test.ts` needs uninstalled optional deps |
| Niceforge bootstrap (`pnpm install`, `tsc -b apps/forge`) | PASS | exit 0 |
| Niceforge forge Git/hosting tests (11 files, 169 tests) | PASS | 169/169 at candidate `8e765f29` on a quiet host; 168/169 on the loaded full replay (one 10 s `ReadTimeout` in the huge-tree test) |
| Niceforge read suite without `diff-tree --end-of-options` (disposable diagnostic) | PASS | 41/41 `read.test.ts` pass |
| Niceforge hosted forge suite (`make forge-test-hosted`, 13 files, 121 tests) | PASS | 121/121 at candidate `a907ed79` with the candidate xgit 0.1.0 archives as the pinned `git` tool; fixed findings 6 (`receive-pack` argv[0]), 7 (`receive.maxinputsize` deadlock) and 8 (killed hook leaves a temp file) |
| Laputa host tools (`sh ci/xsh-release fetch`) | PASS | xsh release installed in `.out/host/aarch64` |
| Laputa PM developer recipes (`tests/pm/developer_recipes.xsh`) | PASS | 9 passed; includes git recipe install/refusal |
| Laputa asterinas host inputs (`tests/system/asterinas_host_inputs.xsh`) | PASS | 9 passed; includes real gitlink checkout with xgit |
| Laputa git package proof (`packages/git/proof.xsh`) | SKIP/FAIL | strict proof cannot run its readelf ELF check on macOS; on Linux it pins `git version 2.56.0` (finding 5) |
| Laputa xgit-adapted git proof (`scripts/laputa-git-proof-xgit.xsh`) | PASS | exec-path relocation, init, commit, clone, HEAD equality; prints `git version 2.98.0 (xgit 0.1.0)` |
| Laputa local sshd fixture (clone, push, clone, host key refusal) | PASS | unknown and changed host keys refused; push stderr carries `error: unknown option 'auto'` (finding 3) |

Niceforge hosted tests run with `sh scripts/niceforge-hosted-xgit.sh` in a disposable Niceforge copy
at `24127d6e`. `scripts/niceforge-hosted-pins.py` stages the candidate xgit 0.1.0 release archives
as the pinned `git` tool (staged entries, checksums, executable format and `--version` smoke are
pinned in `native/git-host-pins.json`, keeping pin verification strict), copies or downloads the
pinned ssh/oxish archives, and the script builds `apps/forge`, the web workbench and
`apps/controller` as `make forge-test-hosted` does before running
`vitest.forge-hosted.config.ts`. Logs are under `.work/tmp/niceforge-hosted/logs/`.

Full consumer replay against the extracted `a907ed79` darwin archive as the run prefix
(`sh scripts/consumers.sh <extracted-prefix> usr ... niceforge ... laputa ... xsh`):
**15 PASS, 0 FAIL, 1 SKIP** (`laputa/git-proof-strict` is macOS-only). The earlier replay at
`8e765f29` was 14 PASS, 1 load-induced `ReadTimeout` in `niceforge/forge-git` (169/169 on a
quiet rerun), 1 SKIP; the archive workflow replay (`scripts/archive-workflows.sh`) is 53/53
against the `a907ed79` darwin archive and `verify-archive.sh` passes for it.

On linux-x86_64 the extracted `a907ed79` x86_64 archive was replayed two ways: in the
`xgit-linux-amd64` image, the usr pre-push hook test passes 10/10 (rc 0, 15 xgit trace lines,
0 `git.c:`) and `scripts/archive-workflows.sh` passes 53/53; on the threadripper host,
`scripts/consumers.sh` with that prefix gives **14 PASS, 1 FAIL, 1 SKIP**. The failure is the
known finding 5: `laputa/git-proof-strict` pins `git version 2.56.0` on Linux; the skip is
`laputa/ssh-fixture`, which needs sshd. All usr, Niceforge, Laputa host-tools, PM recipes and
host-inputs workflows pass.

### Replay at current fleet revisions (2027-01-02)

Replayed `main` `4aa91a2e` with the fleet revisions current on 2027-01-02:
`joshuarli/usr` `8931d412`, `joshuarli/niceforge` `51857263` and `laputa-systems/laputa`
`a68cb17a` (its XSH pin `086ec50a`). `scripts/consumers.sh` (`4aa91a2e`) follows usr's
replaced XSH bridge suite: it runs `dotfiles/xsh-test.sh bridge-scope-check` (13 cases)
instead of the deleted TypeScript tests and accepts the runner's current passed counts
(`worktree-retire` 48, `sync-ownership` 17).

macOS arm64 with the new staged prefix: usr 8/8 PASS, Niceforge bootstrap and
`forge-git` PASS, `laputa/ssh-fixture` PASS. The other Laputa workflows fail before
invoking xgit because laputa's pinned XSH release `086ec50a` publishes only Linux
archives, so `ci/xsh-release.sums` has no digest for
`xsh-release-086ec50a…-aarch64-apple-darwin.tar.xz` and `laputa/host-tools` fails; the
four xsht-based Laputa workflows depend on it.

On Linux x86_64 with the new x86_64 staged prefix, the laputa workflows give
**4 PASS, 1 FAIL, 1 SKIP**: `host-tools`, `pm-recipes`, `host-inputs` and
`git-proof-xgit` pass, `git-proof-strict` fails on finding 5 (pins
`git version 2.56.0`) and `ssh-fixture` skips because the host has no sshd.

The Niceforge hosted forge suite at `51857263` with the `4aa91a2e` archives
(`scripts/niceforge-hosted-xgit.sh`, pinned archives staged by
`scripts/niceforge-hosted-pins.py`) passes: 13 files, 121/121 tests in 363 s. Rerun
with the rebuilt `2a090c51` archives (manifest `source_revision`
`2a090c516ff34f4310aab7257cf238fb24dcd97e`): 13 files, 121/121 tests again.

## Resolution at candidate a907ed79

- Finding 6 (local receive-pack argv[0]): fixed in main (`f491efa4`). A local `--receive-pack`
  command now starts xgit with `argv[0]` set to `git` or `git-receive-pack` as written, so the
  child command line reads `git -c niceforge.push=core receive-pack <dir>` like upstream;
  `connect::connect_receive_pack` spawns it from the split command words.
- Finding 7 (`receive.maxinputsize` push deadlock): fixed in main (`f491efa4`). When writing the
  pack to receive-pack fails, `send_pack_data` closes pack-objects' output so it exits on
  SIGPIPE, and `exchange` still reads the remote status report before failing, so the push exits
  1 with `remote: fatal: pack exceeds maximum allowed size`.
- Finding 8 (killed receive-pack leaves `.receive-hook-*` in the repository): fixed in main
  (`a907ed79`). Hook stdin is written to a read-write temporary file that is unlinked before the
  hook runs (each hook reopens it), and the `proc-receive` stderr capture uses the same unlinked
  file, so a SIGKILLed receive-pack leaves no unknown top-level entry and a restarted host no
  longer refuses the repository (`unsafe_entry`).
- Niceforge hosted suite: 121/121 at `a907ed79` with the candidate archives
  (`scripts/niceforge-hosted-xgit.sh`, `HOSTED_EXIT=0`, 13 files passed).

## Resolution at candidate 8e765f29

- Finding 1 (`diff-tree --end-of-options`): fixed in main (`9ae45e81`, `97607beb`); Niceforge
  `forge-git` is 169/169.
- Finding 2 (`core.hooksPath` path expansion): fixed in main (`b12c9777`, `fda36d42`). The other
  refusal the swarm test needed, `GIT_ALLOC_LIMIT` in the index-pack path, is fixed at `a8326d0d`;
  `a small object that claims 3 GiB` now dies with `fatal: attempting to allocate 3221225475
  over limit 134217728` like upstream. `usr/swarm-untrusted` passes.
- The Niceforge read layer's other separator use, `log ... --end-of-options <commit> -- <path>`,
  is fixed at `542dde24` in `log` and `show`.
- Finding 3 (auto-maintenance through the `git-receive-pack` symlink): fixed in main (`bce5939e`,
  `260153a8`); the Laputa ssh fixture no longer prints `unknown option 'auto'`.
- Finding 4 (debug `make prefix` omits templates): the release prefix carries
  `share/git-core/templates` and the harness stages them for the debug prefix; unchanged by design.
- Finding 5 (Laputa package proof pins git-build 2.56.0): a consumer pin update, not xgit core; the
  strict proof skips on macOS.

## Findings

### 1. `diff-tree` rejects `--end-of-options` (xgit conformance gap)

Niceforge's read layer calls `git diff-tree ... --end-of-options <against> <head>` for
raw, patch and numstat diffs. xgit exits 129. Removing `--end-of-options` from three
`diff-tree` invocations in a disposable Niceforge copy makes `tests/forge/read.test.ts`
pass 41/41 (previously 8 failed); the other failing files (`github-git`, `github-scope`,
`github-import`, `read-http`, `many-refs`) exercise the same read/diff layer.

```sh
git init -q -b main r && cd r && echo x > f && git add f
git -c user.name=t -c user.email=t@x commit -qm one
git diff-tree -r -M --raw --no-abbrev --end-of-options HEAD HEAD
# xgit: error: unknown option `--end-of-options' (exit 129)
# upstream git 2.98.0: exit 0
```

Route: conformance (`diff-tree` option parsing, `--end-of-options` accepted by upstream).

### 2. `core.hooksPath` with `~/` is not expanded by `rev-parse --git-path hooks` (xgit conformance gap)

usr's swarm refuses a bundle that changes the repository's hook location. With
`core.hooksPath = ~/../here/.githooks`, upstream Git expands `~/` to `$HOME` and sees
`$HOME/../here/.githooks`, which is inside the receiving repository. xgit treats `~` as
a literal path component, so it does not match and the bundle is accepted.

```sh
HOME=$PWD/home; mkdir -p "$HOME/state/here"; cd "$HOME/state/here"
git init -q -b main .
git config core.hooksPath '~/../here/.githooks'
git rev-parse --git-path hooks
# xgit: $HOME/state/here/here/.githooks
# upstream git 2.98.0: $HOME/../here/.githooks (normalized)
```

Fails `xsh tools/swarm/tests/test.sh untrusted` at
`tools/swarm/tests/untrusted.xsh:185` (`hooks in ~/../here/.githooks, a change in
.githooks: `). Route: conformance (`core.hooksPath` tilde expansion / hook location).

### 3. Auto-maintenance after `receive-pack` mis-dispatches through a helper symlink (xgit bug, macOS)

When the push server is started as the `git-receive-pack` symlink (as sshd does), xgit's
receive-pack spawns its detached auto-maintenance through
`std::env::current_exe()`, which on macOS yields the symlink path. The child re-enters as
`receive-pack` with arguments `maintenance run --auto --quiet --detach` and prints:

```
error: unknown option `auto'
usage: git receive-pack <git-dir>
```

Push data still lands, so the local sshd fixture's clone/push/clone succeeds, but every
SSH push logs the error and auto-maintenance never runs. Local push does not show it
because xgit invokes `<prefix>/bin/git receive-pack`. Relevant source:
`crates/xgit-core/src/maintenance.rs` `spawn_git_streams` and
`crates/xgit-core/src/receive_pack.rs` auto-GC call.

Repro: `sh scripts/consumers.sh ...` (`laputa/ssh-fixture` log) or any local sshd whose
`PATH` resolves `git-receive-pack` to the xgit prefix symlink. Route: conformance /
maintenance + receive-pack.

### 4. `make prefix` lacks `share/git-core/templates` (qualification packaging, not xgit core)

`scripts/prefix.sh` stages `bin` and `libexec/git-core` but not
`share/git-core/templates`. xgit `init` then warns `warning: templates not found in
<prefix>/share/git-core/templates` and omits `.git/info/exclude`. Upstream Git warns and
omits the same file when its template directory is missing, so xgit's behavior is
conformant; the staged layout is incomplete. usr `worktree-retire` fails three cases
because it expects `.git/info/exclude` after init. Staging the oracle templates into the
prefix makes all 47 cases pass (the harness does this by default; set
`CONSUMERS_STRICT_PREFIX=1` to test the raw prefix).

Route: xgit qualification packaging (`scripts/prefix.sh` / relocatable archive should
carry `share/git-core/templates`).

### 5. Laputa git package proof pins the C release version (consumer pin)

`packages/git/proof.xsh` expects `git version 2.56.0` exactly and checks target ELF
headers with `readelf`. xgit truthfully reports `git version 2.98.0 (xgit 0.1.0)`, so
the proof fails on Linux at its version assertion, and cannot run its ELF checks on the
macOS host (Mach-O binary, no `readelf`). The adapted diagnostic proof (`scripts/laputa-git-proof-xgit.xsh`) passes
exec-path relocation, init, commit, clone and HEAD equality. Route: consumer packaging
pin/proof update when xgit replaces git-build, consistent with the Product bullet's
"truthful identity, no native Git dependency" replacement for C-specific checks.

### 6. Local push rewrite gives the receive-pack child an absolute argv[0] (xgit conformance gap)

Niceforge's `ownPushesInFlight` (`apps/forge/src/hosting/push-activity.ts`) recognizes its
in-flight push by the process line containing `" git -c niceforge.push=core receive-pack "`.
The line starts with the PID; upstream Git runs the local receive-pack command with argv[0]
`git`, so the space-prefixed command matches. xgit's `send_pack::receive_program`
(`crates/xgit-core/src/send_pack.rs`) rewrites a local `git`/`git-receive-pack` command to
`exec <absolute xgit path> ...`, so the child appears as `<prefix>/git -c niceforge.push=core
receive-pack <dir>` and the matcher finds no own push. `tests/forge/hosted/pulls.hosted.ts`
`waits for the receive-pack of its own push after that push has died` fails at
`expect(ownPushesInFlight(installation.root, "broken")).not.toEqual([])` (line 599); its held
`pre-receive` hook stays installed and later tests that push to that repository block until
their command timeouts.

```sh
# with a pre-receive hook that sleeps 5 seconds
/PATH/TO/xgit/bin/git -C src push -q --no-verify \
  --receive-pack='git -c niceforge.push=core receive-pack' dst.git HEAD:main &
ps -o command= -p $!
# xgit:      /PATH/TO/xgit/bin/git -c niceforge.push=core receive-pack dst.git
# git-build: git -c niceforge.push=core receive-pack dst.git
```

Route: conformance / transport (the rewritten local receive-pack child's argv[0] and process
command line should remain the upstream shell command).

### 7. A large push refused by `receive.maxinputsize` deadlocks (xgit bug)

When the receiver rejects a pack over `receive.maxinputsize` while `pack-objects` is still
producing it, the xgit client hangs instead of reporting `remote: fatal: pack exceeds maximum
allowed size` and exiting. `send_pack::send_pack_data` (`crates/xgit-core/src/send_pack/wire.rs`)
stops copying when writing to the receive-pack pipe fails, keeps the `pack-objects` stdout reader
in `child_out` alive, and calls `running.finish()` before checking the write error: `pack-objects`
blocks on a full pipe nobody reads while the client waits for it. Niceforge sets
`receive.maxinputsize=256 MiB` on every hosted repository; its `refuses a push above the per-push
limit and records nothing` test (270 MB random blob) times out at 120 s with empty stderr instead
of the size refusal.

```sh
# src has one commit with an 8 MiB random file; dst.git is bare
git --git-dir=dst.git config receive.maxinputsize 1048576
git -C src push dst.git main
# xgit: hangs with receive-pack and pack-objects still running; stderr empty
# a tiny push with the same limit exits 1 with
# remote: fatal: pack exceeds maximum allowed size
```

Route: conformance / transport (client must propagate the write error, close the pipe and reap
`pack-objects`).

### 8. A killed receive-pack leaves `.receive-hook-*` in the repository (xgit bug)

Hook standard input is written to a named temporary file in the repository
(`crates/xgit-core/src/receive_pack/run_hooks.rs`, `.receive-hook-XXXXXX`). When receive-pack
dies while the hook runs (SIGKILL, or the host killing its in-flight push on timeout), the file
stays at the top level of the bare repository. A restarted host refuses the repository because
`inspectRepositoryFiles` allows only a fixed set of top-level entries (`unsafe_entry`), failing
`pulls.hosted.ts` `keeps a merge prepared through a restart while its push still runs`.

```sh
# dst.git is bare with a pre-receive hook that sleeps; kill the receive-pack child mid-push
ls -a dst.git          # xgit before a907ed79: .receive-hook-XXXXXX among the top-level entries
```

Route: receive-pack (unlink hook input before running the hook; close-on-exec nothing needed
because the hook reads through stdin).

## Leftovers

- usr `test_xsh_doctor` run directly through `run-xsh.sh` reports fixture drift
  (`gdrive`/`omp` launchers and host tool-lock state vs recorded `.darwin.json`), not
  xgit behavior. `usr/bridge-node` excludes `integration.test.ts` (needs optional
  `pi-subagents`/`@earendil-works` deps) and `hybrid.test.ts` (long); 128 checks passed
  before the run's tool timeout.
- Laputa's guest-only `tests/integration/fixtures/git_over_ssh.xsh` needs a guest OxiSH
  server; the local `/usr/sbin/sshd` fixture above exercises the same clone/push/host-key
  semantics on the host.
- Laputa strict `packages/git/proof.xsh` is skipped on macOS; run it on the Linux target
  to confirm the `git version 2.56.0` assertion failure.
