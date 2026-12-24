# xgit

A native Rust implementation of the Git surface required by Laputa and the owned fleet. Tier 2, campaign-led. A drop-in Git CLI and repository-compatible engine, not a wrapper, fork of gitoxide, or new VCS.

**Status:** early. A few commands work, none is qualified. `make status` prints the score against the upstream test suite.

- [Donor code and assimilation plan](docs/donors.md)
- [git-build 2.98.0 upgrade](docs/git-build-upgrade.md)
- [Roadmap and execution contract](docs/roadmap.md)
- [Required feature surface and census](docs/surface.md)
- [Oracle and qualification contract](docs/qualification.md)
- [Working on one unit](docs/hillclimb.md)
- [Handing out and landing units](docs/coordinating.md)
- [Agent instructions](AGENTS.md)

The current production Git remains [git-build](https://github.com/laputa-systems/git-build). xgit targets its shipped product and the fleet's actual usage, including APFS/XFS verified CoW worktrees, smart HTTP/SSH client and server, and agent/forge plumbing. Upstream Git 2.98.0 (commit dec13ab65fd1479d0d70a320aeac692fd289dcf2) is the normative behavior oracle, including its Git 3.0 breaking-changes build. Grit and Gitoxide provide source donors. Rebase git-build onto 2.98.0 as part of this campaign; retain the pinned 2.56.0 release as historical compatibility oracle. No oracle runs in xgit at runtime. Full correctness and feature parity precede all performance work. Source-level reuse of Grit, historical grit-git and Gitoxide is encouraged; no Git implementation crates (including gix), libgit2, C Git, generated C-to-Rust translation, runtime Git fallback, or C libraries for Git-specific functionality. Generic Rust primitives are allowed under the dependency policy in the roadmap.

Targets: macOS arm64 and static PIE Linux musl amd64/arm64. Native Rust first; future typed XSH integration over the same engine. Existing repositories must remain readable and writable by ordinary Git.

Do not install as the fleet default until all applicable qualification gates pass. No adoption is authorized yet.
