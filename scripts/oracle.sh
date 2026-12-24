#!/bin/sh
# Builds the pinned upstream Git as the behavior oracle.
# Usage: oracle.sh [--reset]
#   git       normal build
#   git-next  WITH_BREAKING_CHANGES build, the Git 3.0 preview
set -eu

root=$(git rev-parse --show-toplevel)
shared=$(dirname "$(git rev-parse --path-format=absolute --git-common-dir)")/.work
jobs=$(getconf _NPROCESSORS_ONLN)
export TMPDIR="$shared/tmp"
mkdir -p "$TMPDIR"

if [ "${1-}" = --reset ]; then
	for name in git git-next; do
		[ ! -d "$shared/src/$name/.git" ] || git -C "$shared/src/$name" clean -qfdx
		[ ! -d "$shared/src/$name/.git" ] || git -C "$shared/src/$name" checkout -qf HEAD
	done
fi
sh "$root/scripts/sources.sh" git git-next

build() {
	name=$1
	shift
	tree=$shared/src/$name
	[ ! -e "$tree/.xgit-oracle" ] || return 0
	log=$TMPDIR/oracle-$name.log
	if ! make -C "$tree" -j"$jobs" NO_GETTEXT=1 NO_TCLTK=1 NO_PYTHON=1 NO_OPENSSL=1 \
		NO_DARWIN_PORTS=1 NO_HOMEBREW=1 NO_FINK=1 "$@" all >"$log" 2>&1; then
		tail -n 40 "$log" >&2
		echo "oracle: building $name failed; full log: $log" >&2
		exit 1
	fi
	echo /.xgit-oracle >>"$tree/.git/info/exclude"
	"$tree/git" version >"$tree/.xgit-oracle"
}
build git
build git-next WITH_BREAKING_CHANGES=YesPlease
cat "$shared/src/git/.xgit-oracle" "$shared/src/git-next/.xgit-oracle"
