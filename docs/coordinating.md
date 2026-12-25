# Coordinating the swarm

One coordinator hands out units, reviews and lands them. Workers follow [hillclimb.md](hillclimb.md)
and need nothing else. All state is in Git: a branch `hill/UNIT` is a claim, `conformance/` holds the
score, and **Status** in [roadmap.md](roadmap.md) holds decisions.

## Setup, once per machine

`make oracle` fetches the pinned upstream and donor sources into `.work/src` and builds both upstream
variants. Worktrees share them. A run refuses to start if the upstream tree differs from its pin;
`make oracle-reset` restores it.

## Cycle

1. `make next` lists the units that can start now. A command is ready when the commands it needs have
   landed and no open claim writes its modules. Take debt first if it blocks others, then the commands
   that unlock the most. Work that waits for `coordinator` in `conformance/waiting.tsv` is yours.
2. `make claim UNIT=x` creates `.work/wt/x` on branch `hill/x`, publishes the branch and prints the brief.
3. Start a worker with that brief, the worktree and `docs/hillclimb.md`. `target/debug/conform scope x`
   prints the same assignment as a `subagent-bridge` scope. Worker tier suits commands
   with a donor. Use an expert for `merge-tree`, `rebase`, `pack-objects`, `update-ref` (reftable) and
   anything that failed twice for reasoning rather than for a missing interface.
4. When it stops, read `git diff main...hill/x` and its report. The checks cannot see everything. Look for:
   refusals that should be behavior, output that does not depend on input, ignored options, removed or
   weakened Rust tests, unbounded reads, standard input read to its end before the first answer, code
   bent to satisfy the router or a test, writes before validation, and wrong provenance. The quickest
   check finds the most: run a hundred random inputs through xgit and `.work/src/git/git` and compare. Look hardest for
   private copies of a concept in `conformance/modules.tsv`: a lane that lacks a module writes a
   simplified one, its own cases pass, and the simplification is silent. Move such code to its module
   before landing, or give the lane that module. When a lane extends shared code, check that every
   command got the new behavior: upstream tests a setting through one command, so a second reader or
   writer beside the old one passes everything.
5. `make land UNIT="x y"` merges the lanes, runs every check once on the merged tree, records the new
   score, pushes, and removes the worktrees and claims. If anything fails, `main` stays as it was.
   `LAND_FLAGS=--allow-debt` accepts failures in the unit's own scripts; use it when the remaining cases
   need commands that do not exist yet, and say so in the roadmap if they are not obvious.
   To give up a claim, delete its branch on origin and run `worktree-retire .work/wt/x --into main`. If the
   branch has commits worth keeping, start the next worker in the same worktree instead.
6. After about ten landings, or any landing that touched a shared module, sweep the base profile in its own
   worktree with `make -s prefix && target/debug/conform run --allow-debt --accept` and commit the ratchet.
   It takes about an hour of the whole machine, so start it when no worker needs the slots. New failures
   it prints are yours: fix them or give them a row in `conformance/waiting.tsv`. `make sweep` does all
   three profiles and takes three times as long; a gate needs it. Run `make pure` when a gate is close.

Acceptance and landing run the scripts that specify the unit and a bounded sample of its other callers,
because some commands are called by every script. `make sweep` runs everything. Until then the debt file
lists the command as not in a full run yet, and new failures in scripts that call it count as debt, not
as regressions. A sweep leaves half of the slots to lanes. Runs of up to five scripts, an agent's inner loop, always have a
quarter of the slots to themselves.

Keep as many workers as there are ready units you can review. Conform limits running scripts to one
pool for the whole machine, so more workers wait instead of causing timeouts.

## Shared code

`xgit_core::system` is the only module with `unsafe` code; an OS call that has no safe equivalent goes there.
Only the coordinator changes `Cargo.toml`, `Cargo.lock`, `options.rs`, `context.rs`, `main.rs`, the core
modules in the table in hillclimb.md, `conformance/` and `tools/`. When a worker stops on a missing
interface, add it on `main`, then merge `main` into the
lane yourself. `subagent-bridge` cannot resume a worker across that merge: start a new one in the same
worktree, with the corrections first and the brief after them. When two units want one module, change
`needs` or `modules` in `conformance/commands.tsv` instead of negotiating. The first unit that needs a
module writes it; a concept without a row in `conformance/modules.tsv` gets one before anyone writes it.

Work that cuts across commands, such as trace2 output, is a unit too: the script that specifies it.
`owns` in `conformance/suites.tsv` lets that unit create the module and change `main.rs` or
`repository.rs`. `make next` hides scripts whose modules another claimed script may write.

## What the score means

| File | Meaning | May change |
|---|---|---|
| `conformance/suites.tsv` | lane, surface row and disposition of every upstream script; `owns` gives a script's unit modules or files that no command has | with a reason |
| `conformance/commands.tsv` | commands, dependencies and exclusive modules | freely |
| `conformance/modules.tsv` | the one home, sources and contents of each shared concept | freely |
| `conformance/baseline/` | cases the oracle passes twice, once directly and once through the router | `conform baseline` |
| `conformance/excluded-cases.tsv` | cases whose subject is an excluded command, or that the owner waived; [qualification](qualification.md) says what may be listed | with a reason and a measured call |
| `conformance/waiting.tsv` | debt that needs a later command, you or the owner first; `make next` does not hand it out and a unit is accepted without it | with a reason; delete a row when its reason is gone |
| `conformance/debt/` | failing cases in scripts that use landed commands | only shrinks, except for a new command |
| `conformance/passing/` | cases xgit passes with no other Git in reach | only grows |
| `conformance/donor/` | cases historical grit-git passes, as a guide to its quality | on a new donor pin |

There are three profiles: `base` (SHA-1, files), `alt` (SHA-256, reftable) and `next` (the Git 3.0
preview build). Finished means `make pure` passes every required case in all three on every target,
which needs every command.

A routed run cannot see everything. Aliases and commands without a name go to the oracle until the
pure run, and a case can pass because xgit was never called. The pure run is the only proof; it denies
every other Git to the subject and checks that first; [qualification](qualification.md) says how, and
how to run it on Linux.

## When it stalls

Look at `target/debug/conform blockers` before adding workers. The same message across many scripts is
one fix, usually in shared code. A unit that comes back twice is too large, needs an interface, or needs
a stronger tier; change one of those instead of retrying. Never exclude a script, edit an upstream test
or accept a regression to raise the number.
