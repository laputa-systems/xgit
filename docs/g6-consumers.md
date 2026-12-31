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
| Laputa host tools (`sh ci/xsh-release fetch`) | PASS | xsh release installed in `.out/host/aarch64` |
| Laputa PM developer recipes (`tests/pm/developer_recipes.xsh`) | PASS | 9 passed; includes git recipe install/refusal |
| Laputa asterinas host inputs (`tests/system/asterinas_host_inputs.xsh`) | PASS | 9 passed; includes real gitlink checkout with xgit |
| Laputa git package proof (`packages/git/proof.xsh`) | SKIP/FAIL | strict proof cannot run its readelf ELF check on macOS; on Linux it pins `git version 2.56.0` (finding 5) |
| Laputa xgit-adapted git proof (`scripts/laputa-git-proof-xgit.xsh`) | PASS | exec-path relocation, init, commit, clone, HEAD equality; prints `git version 2.98.0 (xgit 0.1.0)` |
| Laputa local sshd fixture (clone, push, clone, host key refusal) | PASS | unknown and changed host keys refused; push stderr carries `error: unknown option 'auto'` (finding 3) |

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

## Leftovers

- Niceforge hosted tests (`make forge-test-hosted`, including `hosted/recovery.hosted.ts`)
  were not run: they install the pinned Git, SSH and OxiSH archives and verify pins in
  `native/git-host-pins.json`; selecting xgit there needs an xgit archive matching the
  pin manifest or a disposable selection patch in `hosting/tools.ts` and the hosted
  harness. Non-hosted `forge-test` files above cover hosting reads, pushes, spools and
  repository creation.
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
