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
`d2f92641c638b42032367ea415bdae2e57c05ec21dfb4aeb2470942f89582515` (29,511,496 bytes),
aarch64-unknown-linux-musl `f5759eacfff5a4572871a47fe0b3f0b3736a89c8f69a994da814773a05501d9b`
(26,727,632 bytes). The manifests' `source_revision` is `a907ed79b1ebc5b5af1bb606f003bf5c8219f9b3`.

| target | archive bytes | archive sha256 | `verify-archive.sh` |
| --- | ---: | --- | --- |
| aarch64-apple-darwin | 6,659,640 | `c9f8c8b35dc0ac9aeeb41dc04c0cc22e8a4542643562c5ae76f070afa881773c` | pass (natively) |
| x86_64-unknown-linux-musl | 7,981,540 | `747d29b859c06852e86823d944e58084521b7162f6d4ff7b2fb3d54b54a25e5e` | SHA256SUMS, manifest and archive members pass; binary `verify-binary.sh` pass (not executed: no amd64 emulation) |
| aarch64-unknown-linux-musl | 7,144,996 | `72fe776946b0255a4f1eba13371f65da30ff0dac093b03be59808b5e5ddef8e5` | pass (in `yt-builder:aarch64-unknown-linux-musl`) |

The preceding `f491efa4` set had the same shape (aarch64-apple-darwin `54aa5356…`, x86_64-linux
`c2e79c37…`, aarch64-linux `863890ac…`), and the `8e765f29` set before it was built on
threadripper and verified for all three targets with the same scripts.

Threadripper was held for other work after the `8e765f29` set, so the candidate's Linux binaries
were rebuilt in `yt-builder:aarch64-unknown-linux-musl` on sentry: the aarch64 one natively with
`CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=tools/linux/musl-pie-linker.sh` and
`--config "target.aarch64-unknown-linux-musl.rustflags=[]"`, the x86_64 one by cross-compilation
with a wrapper that runs `/opt/llvm-musl/bin/clang --target=x86_64-unknown-linux-musl
--no-default-config -fuse-ld=lld "$@"`. The x86_64 archive is not executed on sentry (no
amd64 emulation); its binary passes `scripts/verify-binary.sh` (static PIE, RELRO, NX stack, no
interpreter or `DT_NEEDED`, no prohibited symbols) and the archive's `SHA256SUMS` and manifest
match the tree. The `8e765f29` set at the previous measurement was built on threadripper and
verified with the same scripts for all three targets.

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
