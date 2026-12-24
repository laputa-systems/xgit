# xgit

Read [roadmap](docs/roadmap.md), [surface](docs/surface.md), and [qualification](docs/qualification.md). Roadmap Status is the resume point. Tier 2 campaign-led; no Tier 1 diversion. Follow usr working contract and existing orchestration; coordinator owns interfaces, workspace/lockfile and integration, one writer per overlapping module. Small tested merges; no bespoke queue or status bureaucracy.

Native Rust Git-specific implementation only: no gix (any crate), libgit2, git2, C Git, C-to-Rust transpilation, libcurl, runtime oracle, or hidden delegation. Generic Rust dependencies permitted after graph audit; OS ABI and system SSH/hooks/helpers explicitly allowed as external boundaries. Port upstream GPL-2.0-only code with notices, document donor paths and preserve other applicable licenses. Do not claim independent clean-room licensing.

Use Buildlib pinned owned tools, native Cargo/Forge where appropriate and existing fleet policy. No CI changes unless requested; local Make targets and native qualification first. Scratch only .work/tmp; no real credentials in tests. Never test mutations on a live fleet checkout or production forge. No installation/default switch, consumer pin changes or format migration until owner approval and qualification. Never silently accept an unsupported option or semantic configuration. Do not weaken qualification tests to make a port pass.
