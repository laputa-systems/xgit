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
identical bytes.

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
already extracted prefix on a host of the target platform, which is how the Linux maps are
verified on Linux.
