# Packaging

Release archives are relocatable prefixes like the `target/prefix` layout the tests use:
`bin/git`, the helper aliases in `bin/` and `libexec/git-core/`, the upstream shell libraries
that scripts source through `$(git --exec-path)`, and the templates under
`share/git-core/templates/`. The binary finds `libexec/git-core` and the templates from its own
path, so an archive works from any directory name and through a symlink.

`scripts/stage-prefix.sh <binary> <prefix_dir>` stages that layout from a release binary and the
pinned upstream tree in `.work/src/git` (templates come from its built `templates/blt`, shell
libraries from its source root). `scripts/package.sh <prefix_dir> <triple> <out_dir>` then writes
`xgit-<version>-<triple>.tar.xz`, `xgit-<version>-<triple>.manifest.json` and a sorted
`SHA256SUMS` through Buildlib's `release_assets` module. `BUILDLIB_DIR` may name the Buildlib
checkout (default: the sibling `../buildlib`); the pinned XSH runtime is reused from Buildlib's
cache. The archive timestamp is `SOURCE_DATE_EPOCH`, or zero when unset, so identical trees give
identical bytes. Extra files in the output directory stay in `SHA256SUMS`, so one directory can
hold all targets.

The manifest's required fields carry the xgit workspace version, the triple, the source commit
and the `sources.lock.json` digest; extras record the truthful identity line
`git version 2.98.0 (xgit 0.1.0)`, the upstream compatibility (`compatible_with`), the Rust
channel, `Cargo.lock` digest, template origin, toolchain and dirty state. xgit reports its own
identity and supported upstream compatibility separately instead of claiming a C Git version.

`scripts/verify-archive.sh <out_dir> <triple>` checks `SHA256SUMS`, the manifest fields and the
archive members, extracts the archive under an arbitrary temporary directory and runs the layout,
identity and lifecycle checks (`init`, `add`, `commit`, `log`, `branch`, `worktree add`, clone,
fetch and push through the packaged `git-upload-pack`/`git-receive-pack` helpers, `archive` and
`upload-archive`) with a scrubbed `PATH` that contains only the packaged `bin/`. The
`--prefix <dir> <triple> <expected_version>` form runs the same runtime checks against an
already extracted prefix on a host of the target platform. Linkage and hardening are checked by
[`scripts/verify-binary.sh`](../scripts/verify-binary.sh); the archive check adds the macOS
minimum-OS floor and code signature. `git init` must copy the packaged templates
(`.git/info/exclude`, `hooks/*.sample`) without a "templates not found" warning, and the smoke
`stderr` scan fails on missing helper, remote-helper, template or exec errors.

## Release builds

All release binaries are built `--locked` from the pinned toolchain in `rust-toolchain.toml`.

- **aarch64-apple-darwin** (natively on this host):
  `TMPDIR=$PWD/.work/tmp CARGO_BUILD_RUSTC_WRAPPER= cargo build --release --locked -p xgit-cli`.
- **x86_64-unknown-linux-musl**: in the `xgit-linux-amd64:latest` image on `threadripper` with the
  source tree mounted at `/src`, `CARGO_HOME=/work/cargo`, `CARGO_TARGET_DIR=/target`,
  `CARGO_BUILD_RUSTC_WRAPPER=`: `cargo build --release --locked -p xgit-cli --target
  x86_64-unknown-linux-musl`. The image links with `/opt/llvm-musl/bin/clang` (musl-toolchain,
  clang 23.1.5) for that triple.
- **aarch64-unknown-linux-musl**: the same image and variables, plus
  `CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=<checkout>/tools/linux/musl-pie-linker.sh`.
  The pinned target spec links aarch64 static executables as ET_EXEC, so that wrapper maps
  `-static -no-pie` and `crt1.o`/`crtbegin.o`/`crtend.o` to `-static-pie` and
  `rcrt1.o`/`crtbeginS.o`/`crtendS.o`, and runs clang with
  `--target=aarch64-unknown-linux-musl --no-default-config -fuse-ld=lld`.
- **Linux targets on sentry** (when threadripper is unavailable): `yt-builder:aarch64-unknown-linux-musl`
  in the sentry `ctrs` context with `/src` read-only, `CARGO_HOME=/out/cargo`,
  `CARGO_TARGET_DIR=/out/target`, `CARGO_BUILD_RUSTC_WRAPPER=`. aarch64 uses the same
  `musl-pie-linker.sh` and `--config "target.aarch64-unknown-linux-musl.rustflags=[]"`; x86_64
  is cross-compiled with `CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER` pointing at a wrapper
  that runs `/opt/llvm-musl/bin/clang --target=x86_64-unknown-linux-musl --no-default-config
  -fuse-ld=lld "$@"` (the toolchain's x86_64-unknown-linux-musl std and self-contained musl
  crt/libc are installed). The cross-built x86_64 binary is checked by `verify-binary.sh` but
  not executed on sentry.

## Results

Measured on 2026-12-31 at candidate `a907ed79`, with the release builds above, `bin/git` sha256:
aarch64-apple-darwin `dea8a4b666c266ea80ebc7ea992c9d87294ffa78c4d3295bd6c06a44ef638df3`
(24,145,216 bytes), x86_64-unknown-linux-musl
`7239a901a5457630802c623537c929f5de2616b72d19b4ed7ccef2828741b39d` (29,478,288 bytes),
aarch64-unknown-linux-musl `f5759eacfff5a4572871a47fe0b3f0b3736a89c8f69a994da814773a05501d9b`
(26,727,632 bytes). The manifests' `source_revision` is `a907ed79b1ebc5b5af1bb606f003bf5c8219f9b3`
and `build_dirty` is false: all three were packaged from a clean worktree at that revision.

| target | archive bytes | archive sha256 | `verify-archive.sh` |
| --- | ---: | --- | --- |
| aarch64-apple-darwin | 6,659,640 | `c9f8c8b35dc0ac9aeeb41dc04c0cc22e8a4542643562c5ae76f070afa881773c` | pass (natively) |
| x86_64-unknown-linux-musl | 7,968,448 | `feef8e18df1cbc3236c5afce577851cee96608178712efe23151976cdaa15749` | pass (in `xgit-linux-amd64:latest` on threadripper) |
| aarch64-unknown-linux-musl | 7,144,996 | `72fe776946b0255a4f1eba13371f65da30ff0dac093b03be59808b5e5ddef8e5` | pass (in `yt-builder:aarch64-unknown-linux-musl`) |

The three triples were built as follows. aarch64-apple-darwin natively on this host; x86_64
natively on threadripper in the rebuilt `xgit-linux-amd64:latest` image (`scripts/linux.sh`
builds it from `tools/linux`), with the source tree mounted at `/src`, `CARGO_TARGET_DIR` on
the image volume, `CARGO_BUILD_RUSTC_WRAPPER=`: `cargo build --release --locked -p xgit-cli
--target x86_64-unknown-linux-musl`; aarch64-unknown-linux-musl in
`yt-builder:aarch64-unknown-linux-musl` on sentry while threadripper was held, with
`CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=tools/linux/musl-pie-linker.sh` and
`--config "target.aarch64-unknown-linux-musl.rustflags=[]"`. The x86_64 archive was executed on
threadripper: `verify-archive.sh` passes, the usr pre-push replay (10/10) and the archive
workflow replay (`scripts/archive-workflows.sh`, 53/53) pass against the extracted prefix, and
`scripts/consumers.sh` on the host gives 14 PASS, 1 expected FAIL (`laputa/git-proof-strict`
pins `git version 2.56.0`, finding 5) and 1 SKIP (`laputa/ssh-fixture` needs sshd).

Repackaging the same prefix trees from the clean worktree reproduced the darwin and aarch64
archive sha256 exactly; the x86_64 archive changed from the earlier sentry cross-build
(`747d29b8…`, 7,981,540 bytes) to the native threadripper build above, and only the manifests
changed otherwise (their `build_dirty` went from true to false).

The archive bytes are deterministic: repackaging the same prefix tree produced the same sha256
for every target. `scripts/verify-binary.sh` passes for each `bin/git`: Mach-O arm64 PIE with
only `libSystem`, `libiconv`, `Security` and `CoreFoundation` imports; both Linux ELF files are
static PIE (`file`: `ELF 64-bit LSB pie executable ... static-pie linked`), with ET_DYN,
GNU_RELRO, GNU_STACK `RW`, no `INTERP`, no `DT_NEEDED`, no `TEXTREL`, `BIND_NOW` and
`FLAGS_1 NOW PIE`, and no prohibited symbols or strings. The macOS binary's `LC_BUILD_VERSION`
minimum is 11.0 (Rust's arm64 floor), not git-build's 15.0, and it has a valid ad-hoc signature.

The verifications were run with the target's release directory at `<out_dir>` holding all three
targets' assets and one `SHA256SUMS`:

```sh
sh scripts/verify-archive.sh <out_dir> aarch64-apple-darwin
docker run --rm -v <verify-tree>:/src -w /src -e TMPDIR=/tmp xgit-linux-amd64:latest \
    sh scripts/verify-archive.sh <out_dir> x86_64-unknown-linux-musl
docker --context ctrs run --rm --platform linux/arm64 -v <checkout>:/repo -w /repo -e TMPDIR=/tmp \
    yt-builder:aarch64-unknown-linux-musl \
    sh -c 'apk add --no-cache xz && sh scripts/verify-archive.sh <out_dir> aarch64-unknown-linux-musl'
```

The arm64 image's `tar` needs `xz` for `tar -xJf`, which the package installs in the ephemeral
container. `<verify-tree>` is a checkout export of the commit at `out_dir` without `.git`; a
bind-mounted worktree works too, because the archive smoke runs from the scratch directory.

Leftovers: the aarch64 static-PIE link wrapper is a build-time tool only; the archive itself
needs nothing from it. `scripts/prefix.sh` still stages the smaller debug prefix the test suite
uses and does not copy `share/git-core/templates`; the release prefix does, so `init` finds them.

## Results at candidate 2a090c51 (2027-01-02)

Release binaries rebuilt from `main` at `2a090c51` (the `git status` graft deprecation advice
fix `18cacbcb` is the last code change; `4aa91a2e` and the later passing-file refresh are the
only other commits), staged and packaged from the clean worktree (`build_dirty` false,
manifest `source_revision` `2a090c516ff34f4310aab7257cf238fb24dcd97e`):

| target | bin/git sha256 | bin/git bytes | archive bytes | archive sha256 |
| --- | --- | ---: | ---: | --- |
| aarch64-apple-darwin | `e9893ac0ef38cb80e72378bb0448fdfddc2af28c763b653c7a9e8ba63a6f45a3` | 24,137,440 | 6,664,964 | `bd236294c157bfcc597b82d8889e2321b35005dde945399d35b411116e36723f` |
| aarch64-unknown-linux-musl | `27e97c07e0332960d470ea1325558647e831ff0e887159f5023cf870ccd01e52` | 26,636,240 | 7,144,648 | `8bea276bbccf8b643923ebdbacc58eab2da3ccea89047889aa00d00de721d6a9` |
| x86_64-unknown-linux-musl | `7fc6a3fcb19832bb6f4550b732ea3107e099c89927a16a43ab9f344f5c7c28c4` | 29,517,584 | 7,988,828 | `17a0f43ed83eaf8966ae7077d5951a8e275b3b4ecb199b470d59769bb51cb4e8` |

`verify-binary.sh` passes for all three binaries. `verify-archive.sh` passes for the darwin
archive natively, the aarch64 archive in `yt-builder:aarch64-unknown-linux-musl` on the ctrs
arm64 context, and the x86_64 archive in `xgit-linux-amd64:latest` on threadripper.
`scripts/archive-workflows.sh` passes 53/53 for the extracted darwin archive on macOS and 53/53
for the extracted x86_64 archive in the Linux container.
