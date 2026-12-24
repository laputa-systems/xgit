#!/bin/sh
# Coordinator only. Merges hill/UNIT into main if it passes, records the new score in the
# same commit, publishes it and releases the claim. A refused lane leaves main untouched.
# TRAILER, when set, ends the commit message.
set -eu

unit=${1:?usage: land.sh UNIT [--allow-debt]}
shift
cd "$(git rev-parse --show-toplevel)"
branch=hill/$unit
tree=.work/wt/$unit

refuse() {
	echo "land.sh: $1" >&2
	exit 1
}
[ "$(git symbolic-ref --short HEAD)" = main ] || refuse "main is not checked out"
[ -z "$(git status --porcelain)" ] || refuse "the checkout has local changes"
git fetch -q origin
git merge-base --is-ancestor origin/main HEAD || refuse "main is behind origin/main"
if [ "$(git rev-parse "$branch")" != "$(git rev-parse "origin/$branch")" ]; then
	refuse "$branch differs from its published copy"
fi
if git diff --quiet "main...$branch"; then
	refuse "$branch changes nothing"
fi

landed=
undo() {
	if [ -z "$landed" ] && git rev-parse -q --verify MERGE_HEAD >/dev/null; then
		git merge --abort
	fi
}
trap undo EXIT
trap 'exit 130' INT TERM

git merge -q --no-ff --no-commit "$branch" || refuse "$branch conflicts with main; merge main into the lane"
make -s test lint prefix
target/debug/conform unit "$unit" --accept "$@"

git add conformance/debt
score=$(target/debug/conform status)
kind=feat
case $unit in
t[0-9]*) kind=fix ;;
esac
{
	printf '%s(units): land %s\n\n' "$kind" "$unit"
	printf '%s\n' "$score" | sed -n '1p'
	if [ -n "${TRAILER:-}" ]; then
		printf '\n%s\n' "$TRAILER"
	fi
} | git commit -q -F -
landed=1
git push -q origin main
if [ -d "$tree" ]; then
	worktree-retire "$tree" --into main
fi
git push -q origin --delete "$branch"
git log -1 --stat --format='%h %s'
