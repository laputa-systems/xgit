# Native scripts

Behavior that no pinned upstream script covers: the exec-path contract, verified copy-on-write
worktrees, and refusals. A script is `x####-name.sh`, uses upstream's `t/test-lib.sh`, and needs a
row in `conformance/suites.tsv` and a recorded baseline. Behavior specific to xgit cannot pass on the
oracle, so it belongs in Rust tests instead. Only the coordinator adds scripts here.
