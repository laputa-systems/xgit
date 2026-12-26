#!/bin/sh
# Coordinator only. Merges each hill/UNIT into main, checks the merged tree once, records the
# new score, publishes main and releases the claims. A refusal leaves main as it was.
# TRAILER, when set, ends the commit messages.
set -eu

usage="usage: land.sh UNIT... [--allow-debt]"
flags=
units=
for argument in "$@"; do
	case $argument in
	--allow-debt) flags=$argument ;;
	-*) echo "$usage" >&2 && exit 1 ;;
	*) units="$units $argument" ;;
	esac
done
[ -n "$units" ] || { echo "$usage" >&2 && exit 1; }
cd "$(git rev-parse --show-toplevel)"

refuse() {
	echo "land.sh: $1" >&2
	exit 1
}
[ "$(git symbolic-ref --short HEAD)" = main ] || refuse "main is not checked out"
[ -z "$(git status --porcelain)" ] || refuse "the checkout has local changes"
git fetch -q origin
git merge-base --is-ancestor origin/main HEAD || refuse "main is behind origin/main"
for unit in $units; do
	branch=hill/$unit
	if [ "$(git rev-parse "$branch")" != "$(git rev-parse "origin/$branch")" ]; then
		refuse "$branch differs from its published copy"
	fi
	if git diff --quiet "main...$branch"; then
		refuse "$branch changes nothing"
	fi
done

message() {
	printf '%s\n' "$1"
	if [ -n "${TRAILER:-}" ]; then
		printf '\n%s\n' "$TRAILER"
	fi
}

base=$(git rev-parse HEAD)
landed=
undo() {
	[ -n "$landed" ] || git reset -q --hard "$base"
}
trap undo EXIT
trap 'exit 130' INT TERM

for unit in $units; do
	git merge -q --no-ff -m "$(message "feat(units): merge $unit")" "hill/$unit" ||
		refuse "hill/$unit conflicts with main; merge main into the lane"
done
make -s test lint prefix
# shellcheck disable=SC2086
target/debug/conform unit $units --accept $flags

git add conformance/debt
score=$(target/debug/conform status | sed -n '1p')
if ! git diff --cached --quiet; then
	subject="test(conformance): record the score of$units"
	count=0
	for unit in $units; do count=$((count + 1)); done
	if [ "${#subject}" -gt 72 ]; then
		subject="test(conformance): record the score of $count landed units"
	fi
	git commit -q -m "$(message "$subject

$score")"
fi
landed=1
git push -q origin main
for unit in $units; do
	tree=.work/wt/$unit
	if [ -d "$tree" ]; then
		worktree-retire "$tree" --into main
	fi
	git push -q origin --delete "hill/$unit"
done
git log --oneline "$base..HEAD" --first-parent
