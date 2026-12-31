# Working on one unit

You own one unit: a Git command to implement, or an upstream test script whose failures you fix.
Your brief (`make brief UNIT=x`) names the files you may change, what to read, and the check that
decides whether you are done. The score is upstream Git's own test suite, unmodified, run against
xgit. Nothing you write about your work changes the score.

## Loop

1. Read the specification and the upstream C source in your brief. They define the behavior. The
   donor is a head start, not an authority: where it differs from upstream, upstream is right.
2. Write or port the smallest piece that makes the next failing case pass.
3. `make prefix && target/debug/conform run SCRIPT`: lists the failing cases.
4. `target/debug/conform show SCRIPT CASE`: replays the script up to that case and prints its body
   and output. Add `--subject oracle` to see what upstream prints. Fix the lowest failing case
   first, because later cases often fail for the same reason.
   Write files in steps of under 200 lines; a longer single write can exceed your output limit.
5. `target/debug/conform blockers SCRIPT`: ranks error messages when many cases fail. When your output
   differs from upstream's in ways no case shows, run the same command line with `.work/src/git/git`
   and compare.
6. Commit each step that raises the score and builds. Push your branch.
7. `make unit UNIT=x` must end in `ACCEPTANCE: met`. It runs your scripts and a sample of the others
   that call your command.

If your brief says `leave alone` for a case, it waits for other work; do not try to fix it.

In these runs, commands xgit has go to xgit and every other command goes to upstream Git, so a
failure in your script points at your command. If xgit itself starts `git`, the router stops it with
`conform-router: xgit delegated`: call the xgit function instead.

## Rules

- **Change only the files in your brief.** Never change `conformance/`, `tools/`, `scripts/`,
  `Cargo.toml`, `Cargo.lock`, shared modules, or anything in `.work/src/`.
- **Refuse what you do not implement.** An option, config value or repository format you do not
  handle returns `Error::unsupported("...")` before anything is written. Never ignore it, guess, or
  report success. A case that fails with a refusal is honest; a case that passes by accident is a bug.
- **One home for each concept.** `conformance/modules.tsv` says which module holds what, and your brief
  lists the ones you own and the ones already written. Put shared logic in its module, and call modules
  that exist. Never write a small private version of one you lack, and never catch another module's
  refusal to go around it. Unfinished parts of your own module refuse.
- **Replace, do not add beside.** A better version of shared code takes over every caller and the old
  code goes in the same change. If a caller is outside your files, stop and report it. A refusal in
  shared code may become behavior, never silence: other commands rely on it to be told.
- **Use the harness as it is.** Runs wait for a slot shared by the whole machine; waiting is normal.
  Never wrap, redirect or copy the harness, its slots or the router to get around it.
- **Implement behavior, not cases.** Code that recognizes a test, its paths, its environment or its
  expected output is rejected, and so is output that is printed without doing the work.
- **No other Git.** No `git` subprocess, no Git library, no new dependency. SSH, hooks, filters,
  editors, pagers and credential helpers are the only programs xgit starts.
- **Bytes, not strings.** Paths, ref names, config values and messages are `&[u8]`, `OsStr` or
  `Path`. Never convert them with `from_utf8_lossy` except to print a diagnostic.
- **Both hashes.** Use `HashKind` and `Oid`; never write 20, 40, 32 or 64.
- **Errors return.** No `unwrap`, `expect`, `panic!` or `print!` outside tests. Write output through
  `Context`; return `Error::Fatal` for upstream `die` and `Error::Failed` for `return error`.
- **Replace files with `Lock`.** Anything another process can read is written to a lock file or a
  temporary file and renamed.
- **Never touch the real Git configuration.** A script of yours that runs any Git sets `HOME`,
  `XDG_CONFIG_HOME` and `GIT_CONFIG_GLOBAL` to paths under `.work/tmp`, and `GIT_CONFIG_NOSYSTEM=1`.
  Setting only `HOME` is not enough. Before each commit, `git config user.name` must print the owner's
  name.
- **Answer as you read.** A command that takes a list on standard input answers each line before it
  waits for the next one. Upstream does, and a program that talks to it would hang otherwise.
- **Correct first.** No caching, threads or tuning beyond what the behavior needs.
- **Fit the 128 KiB stack.** `t5551-http-fetch-smart` case 30 runs `git clone --ref-format=reftable` under
  `ulimit -s 128` in a debug build. Keep large buffers and run state off the stack in the clone, checkout
  and inflate paths: box state structs, allocate chunks with `vec!`, and split rare branches into helpers.
  A `ulimit -s 128 && git clone <path> dst` or `git checkout -f` is the quick check.
- **Record every source.** Each new file needs a row in `docs/provenance.tsv`. Port from Grit,
  Gitoxide (MIT) or historical grit-git and upstream (GPL-2.0-only). Check the donor file's own
  header first and keep its notices.
- **Comments** only for a constraint the code cannot show. No formatter runs.
- **Commits** read `type(scope): lowercase imperative subject`, at most 72 characters, no final
  period. The body says why. Push only your own `hill/` branch; never force-push, rebase or merge
  unless the coordinator asks.

Copy the shape of `crates/xgit-cli/src/commands/stripspace.rs`: options as data, a thin command, and
the logic with unit tests in `crates/xgit-core`.

## Shared code

| Need | Use |
|---|---|
| Options, usage text, status 129 | `xgit-cli/src/options.rs` |
| Current directory, environment, output, repository, config | `Context` in `xgit-cli/src/context.rs` |
| Object ids and hashing | `xgit_core::oid` |
| Repository layout, formats, prefix | `xgit_core::repository` |
| Settings | `xgit_core::config` |
| `<path>.lock` | `xgit_core::lockfile` |
| Other temporary files, removed if a signal arrives | `xgit_core::interrupt` |
| New files with random names that stay | `xgit_core::tempfile` |
| Writing objects: `-w`, new trees, commits, tags | `xgit_core::loose::Writer`, one per invocation |
| `core.fsync` for any file but a loose object | `xgit_core::durability` |
| C `strtol` at the start of a text | `xgit_core::number` |
| `core.sharedRepository` | `xgit_core::permissions` |
| Traces, and errors that must reach them | `xgit_core::trace2` |
| Progress lines | `xgit_core::progress` |
| Approximate dates and date formats | `xgit_core::date` |
| Extended and basic regular expressions | `xgit_core::regex` |
| Finding and running hooks | `xgit_core::hooks` |
| `.gitattributes` and `.gitignore` | `xgit_core::attributes`, `xgit_core::ignore` |
| Path arguments as seen from the worktree root, relative paths | `xgit_core::path` |
| Pathspecs | `xgit_core::pathspec` |
| Turning revision text into an id | `xgit_core::object_name` |
| Writing index entries to the worktree | `xgit_core::entry` |
| Trees from the index | `xgit_core::cache_tree` |
| Usernames and passwords | `xgit_core::credential` |
| Hints and `advice.*` | `xgit_core::advice` |
| What C calls a space, trimming, control characters in messages | `xgit_core::ctype`, never `is_ascii_whitespace` |
| Starting any other program: SSH, filters, editors, helpers | `xgit_core::run_command` |
| Files to blobs and back: line endings, filters, encodings | `xgit_core::convert` |
| Entries, `stat` checks and writing `.git/index` | `xgit_core::index` |
| Reading and updating refs, whatever the backend | `xgit_core::refs` |
| DEFLATE | `xgit_core::zlib` |
| Shell and C-style quoting | `xgit_core::quote` |
| User account, host name, local time (the only `unsafe` code) | `xgit_core::system` |
| Version strings: traces, signatures, protocol agent | `xgit_core::VERSION`, `xgit_core::COMPATIBLE_WITH` |
| Behavior that only the Git 3.0 build has | `if xgit_core::BREAKING_CHANGES`, where upstream has `#ifdef WITH_BREAKING_CHANGES` |
| Ref name rules | `xgit_core::refname` |
| Glob patterns | `xgit_core::wildmatch` |
| Usage for a command that does not use parse-options | `usage_if_asked` and `usage` in `xgit-cli/src/options.rs` |
| Errors and exit statuses | `xgit_core::error` |

## Stop and report

Stop, push what you have, and say exactly what you need when:

- a file outside your brief must change, or a shared interface is missing or wrong;
- you need a module from `conformance/modules.tsv` that is neither yours nor written yet;
- you need a new dependency or `unsafe` code;
- a case needs a command that is not implemented and not in your unit;
- you believe a test or the baseline is wrong (name the case and show the oracle's output);
- the same case has survived three different fixes.

Finish with the exact commands you ran, their exit status and last lines, the cases still failing and
why, and one final line: `ACCEPTANCE: met` or `ACCEPTANCE: not met`. "Not met" with a clear reason is
a useful result.
