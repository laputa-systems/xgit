#!/bin/sh
# Replays the required Git workflows against an extracted release prefix with a PATH
# that cannot reach another Git. The prefix is a directory containing bin/git, the
# helper aliases, libexec/git-core and share/git-core/templates (scripts/stage-prefix.sh
# or an extracted release archive).
# Usage: sh scripts/archive-workflows.sh <prefix_dir>
set -eu

[ "$#" -eq 1 ] || { echo "usage: sh scripts/archive-workflows.sh <prefix_dir>" >&2; exit 2; }
prefix=$(CDPATH='' cd -- "$1" 2>/dev/null && pwd -P) || { echo "prefix $1 is not a directory" >&2; exit 2; }
bin=$prefix/bin/git
[ -x "$bin" ] || { echo "$bin is not executable" >&2; exit 2; }

work=$(mktemp -d "${TMPDIR:-/tmp}/xgit-workflows.XXXXXX")
trap 'rm -rf "$work"' EXIT HUP INT TERM
home=$work/home
tmp=$work/tmp
mkdir -p "$home" "$tmp"

# Run git with only the extracted prefix on PATH and a clean configuration environment.
git_clean() {
    env -i PATH="$prefix/bin:/usr/bin:/bin:/usr/sbin:/sbin" HOME="$home" TMPDIR="$tmp" \
        GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL="$home/.gitconfig" \
        GIT_AUTHOR_NAME=Workflow GIT_AUTHOR_EMAIL=workflow@example.invalid \
        GIT_COMMITTER_NAME=Workflow GIT_COMMITTER_EMAIL=workflow@example.invalid \
        GIT_TERMINAL_PROMPT=0 LC_ALL=C TZ=UTC "$bin" "$@"
}

step_count=0
step() {
    description=$1
    shift
    step_count=$((step_count + 1))
    if ! git_clean "$@" >"$work/step.out" 2>"$work/step.err"; then
        echo "FAIL: $description" >&2
        cat "$work/step.err" >&2
        exit 1
    fi
    echo "ok $step_count - $description"
}

expect_fail() {
    description=$1
    shift
    step_count=$((step_count + 1))
    if git_clean "$@" >"$work/step.out" 2>"$work/step.err"; then
        echo "FAIL: $description (unexpected success)" >&2
        exit 1
    fi
    echo "ok $step_count - $description"
}

expect_out() {
    description=$1
    pattern=$2
    if ! grep -q -- "$pattern" "$work/step.out"; then
        echo "FAIL: $description (output lacks $pattern)" >&2
        cat "$work/step.out" >&2
        exit 1
    fi
    echo "ok $step_count - $description"
}

git_clean config --global user.name "Workflow"
git_clean config --global user.email "workflow@example.invalid"

mkdir -p "$work/repo"
cd "$work/repo"
step "init repository" init -q -b main
printf 'alpha\nbeta\ngamma\n' > file.txt
printf 'one\ntwo\n' > other.txt
step "add and commit initial files" add file.txt other.txt
step "commit initial files" commit -q -m initial
step "status is clean" status --porcelain
test -z "$(cat "$work/step.out")" || { echo "FAIL: status not clean" >&2; cat "$work/step.out" >&2; exit 1; }

printf 'alpha\nbeta changed\ngamma\n' > file.txt
step "diff reports changed file" diff --name-only
expect_out "diff names file.txt" '^file.txt$'
step "log reports commit" log --oneline
expect_out "log lists initial" 'initial'

# Index, branches, switch, restore, reset and stash.
step "add modified file" add file.txt
step "staged diff lists file" diff --cached --name-only
expect_out "staged diff names file.txt" '^file.txt$'
step "reset unstages file" reset -q HEAD -- file.txt
step "restore worktree file" restore --source=HEAD --worktree file.txt
test "$(cat file.txt)" = "$(printf 'alpha\nbeta\ngamma')" || { echo "FAIL: restore did not restore file.txt" >&2; exit 1; }
step "create topic branch" switch -q -c topic
printf 'topic\n' > topic.txt
step "add topic file" add topic.txt
step "commit topic file" commit -q -m topic-commit
topic_oid=$(git_clean rev-parse HEAD)
step "switch back to main" switch -q main
step "merge topic branch" merge -q --no-edit topic
step "log includes topic commit" log --oneline --all
expect_out "log shows topic commit" 'topic-commit'
step "cherry-pick a commit" checkout -q -b picks "$topic_oid^"
step "cherry-pick topic commit" cherry-pick "$topic_oid"
test -f topic.txt || { echo "FAIL: cherry-pick did not apply topic.txt" >&2; exit 1; }
step "revert cherry-picked commit" revert --no-edit HEAD
step "switch to main for stash" switch -q main
printf 'stashed change\n' >> other.txt
step "stash worktree change" stash push -q -m workflow-stash
test "$(cat other.txt)" = "$(printf 'one\ntwo')" || { echo "FAIL: stash did not clean worktree" >&2; exit 1; }
step "stash list" stash list
expect_out "stash list shows entry" 'workflow-stash'
step "stash pop" stash pop -q
grep -q 'stashed change' other.txt || { echo "FAIL: stash pop did not restore change" >&2; exit 1; }
git_clean restore --source=HEAD --worktree other.txt

# Tags and worktrees.
step "create annotated tag" tag -a v1 -m "release v1"
step "list tags" tag --list
expect_out "tag list shows v1" '^v1$'
step "add a worktree" worktree add -q "$work/wt-topic" topic
test -f "$work/wt-topic/topic.txt" || { echo "FAIL: worktree lacked topic.txt" >&2; exit 1; }
step "list worktrees" worktree list
expect_out "worktree list shows added tree" 'wt-topic'
step "remove worktree" worktree remove "$work/wt-topic"

# Hooks stop a commit, then allow it once removed.
mkdir -p .git/hooks
cat >.git/hooks/pre-commit <<'EOF'
#!/bin/sh
echo hook-ran
exit 1
EOF
chmod +x .git/hooks/pre-commit
printf 'hooked\n' > hook.txt
step "stage hook file" add hook.txt
expect_fail "pre-commit hook rejects commit" commit -q -m hooked
grep -q hook-ran "$work/step.err" || { echo "FAIL: pre-commit hook did not run" >&2; cat "$work/step.err" >&2; exit 1; }
rm -f .git/hooks/pre-commit
step "commit succeeds after hook removal" commit -q -m hooked

# Bare remote, push, clone, fetch, and bundles.
step "init bare remote" init -q --bare "$work/remote.git"
step "add origin" remote add origin "$work/remote.git"
step "push main to bare remote" push -q origin main
step "set bare remote HEAD" -C "$work/remote.git" symbolic-ref HEAD refs/heads/main
step "clone from bare remote" clone -q "$work/remote.git" "$work/clone"
test -f "$work/clone/file.txt" || { echo "FAIL: clone lacked file.txt" >&2; exit 1; }
cd "$work/clone"
printf 'clone change\n' > clone.txt
step "clone add file" add clone.txt
step "clone commit" commit -q -m clone-commit
clone_oid=$(git_clean rev-parse HEAD)
step "push from clone" push -q origin HEAD:main
cd "$work/repo"
step "fetch from bare remote" fetch -q origin
step "fetched clone commit" rev-parse origin/main
expect_out "fetch updated origin/main" "$clone_oid"
step "archive tar" archive --format=tar HEAD -o "$work/archive.tar"
test -s "$work/archive.tar" || { echo "FAIL: archive was empty" >&2; exit 1; }
grep -a -q file.txt "$work/archive.tar" || { echo "FAIL: archive lacks file.txt" >&2; exit 1; }
step "create bundle" bundle create -q "$work/repo.bundle" --all
test -s "$work/repo.bundle" || { echo "FAIL: bundle was empty" >&2; exit 1; }
step "verify bundle" bundle verify "$work/repo.bundle"

# Format-patch and am.
step "format patch" format-patch -1 -o "$work/patches" HEAD
test -n "$(ls "$work/patches" 2>/dev/null)" || { echo "FAIL: format-patch wrote nothing" >&2; exit 1; }
step "am patch into new branch" checkout -q -b am-test HEAD^
step "apply patch with am" am -q --3way "$work/patches"/*.patch

# Pack maintenance and integrity.
step "incremental repack" repack -q -a
step "commit graph write" commit-graph write --reachable
step "multi-pack-index write" multi-pack-index write
step "gc" gc -q
step "fsck" fsck --no-progress
step "count objects" count-objects -v
expect_out "count objects reports zero loose" '^count: 0$'

printf 'archive-workflows: %s steps passed for %s\n' "$step_count" "$prefix"
