#!/bin/sh
# Claims a unit: creates branch hill/UNIT and its worktree, publishes the branch, prints
# the brief. The branch is the claim; there is no other record.
set -eu

unit=${1:?usage: claim.sh UNIT}
cd "$(git rev-parse --show-toplevel)"
root=$PWD
branch=hill/$unit
tree=$root/.work/wt/$unit

if [ "$(git rev-parse --path-format=absolute --git-common-dir)" != "$root/.git" ]; then
	echo "claim.sh: run this in the primary checkout" >&2
	exit 1
fi
cargo build -q -p conform
brief=$(target/debug/conform brief "$unit")
case $brief in
*"NOT READY"*)
	printf '%s\n' "$brief" | sed -n '1p;/NOT READY/p' >&2
	exit 1
	;;
esac
if [ -n "$(git ls-remote origin "refs/heads/$branch")" ]; then
	echo "claim.sh: $unit is already claimed on origin" >&2
	exit 1
fi
git worktree add -q "$tree" -b "$branch" main
git push -q -u origin "$branch"
printf '%s\n\nWork only in: %s\nPush to:      %s\n' "$brief" "$tree" "$branch"
