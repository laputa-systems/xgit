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

## Results

Measured on 2026-12-31 at candidate `45cc214a`, with the release builds above, `bin/git` sha256:
aarch64-apple-darwin `35a0ff883bdbb4d41cd3d98943737acca3f4b72da05994a47d3b75e0923b5781`
(24,101,392 bytes), x86_64-unknown-linux-musl
`9488f956e12e7cf673b259201b5b74905388e05ae521be6581bae0bfdd413b9b` (29,401,448 bytes),
aarch64-unknown-linux-musl `39ae667a6c310554a4439ac3d3fd68938c052184b2ca966ad82f525a84d73c56`
(26,665,424 bytes). The manifests' `source_revision` is `45cc214a0cf09b8882b363e1011b674e9d5836cb`.

| target | archive bytes | archive sha256 | `verify-archive.sh` |
| --- | ---: | --- | --- |
| aarch64-apple-darwin | 6,667,724 | `6d3b888dbbff654182540e3c90dbb696f6396c2f04b4fdc1f47f2a7ff71d07c4` | pass (natively) |
| x86_64-unknown-linux-musl | 7,951,428 | `b8b848c0926d54323561e4eea376f474846733c2e77ae42a9eb5582c56e852e8` | pass (in `xgit-linux-amd64:latest`) |
| aarch64-unknown-linux-musl | 7,140,664 | `d64f223ec64cc2a0bf19993bc6481c847d7dbc8f989e5acb17a700f0ed834e50` | pass (in `yt-builder:aarch64-unknown-linux-musl`) |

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
