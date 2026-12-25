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

# The oracle's helpers and test-tool report the version xgit reports, so the scripts that
# derive the expected version from `git version` match it. The protocol agent names only
# the compatible upstream release, as xgit's does.
compat=$(sed -n 's/^pub const COMPATIBLE_WITH: &str = "\(.*\)";$/\1/p' "$root/crates/xgit-core/src/lib.rs")
version=$(awk -F'"' '/^\[workspace\.package\]$/ { package = 1 } package && /^version = "/ { print $2; exit }' "$root/Cargo.toml")
if [ -z "$compat" ] || [ -z "$version" ]; then
	echo "oracle: cannot read xgit's version identity" >&2
	exit 1
fi
identity="$compat (xgit $version)"
expected="git version $identity"

fail() {
	tail -n 40 "$2" >&2
	echo "oracle: building $1 failed; full log: $2" >&2
	exit 1
}

build() {
	name=$1
	shift
	tree=$shared/src/$name
	if [ -e "$tree/.xgit-oracle" ] && [ "$(cat "$tree/.xgit-oracle")" = "$expected" ]; then
		return 0
	fi
	log=$TMPDIR/oracle-$name.log
	: >"$log"
	# GIT-VERSION-FILE carries the version as a bare word that generated shell scripts
	# source, so the tree keeps upstream's release there. The compiled version string is
	# the one the helpers and test-tool print, and that one carries xgit's identity.
	if ! make -C "$tree" -j"$jobs" NO_GETTEXT=1 NO_TCLTK=1 NO_PYTHON=1 NO_OPENSSL=1 \
		NO_DARWIN_PORTS=1 NO_HOMEBREW=1 NO_FINK=1 "$@" all >>"$log" 2>&1; then
		fail "$name" "$log"
	fi
	if ! GIT_VERSION="$identity" GIT_USER_AGENT="git/$compat" \
		"$tree/GIT-VERSION-GEN" "$tree" "$tree/version-def.h.in" "$tree/version-def.h" >>"$log" 2>&1; then
		fail "$name" "$log"
	fi
	if ! make -C "$tree" -j"$jobs" NO_GETTEXT=1 NO_TCLTK=1 NO_PYTHON=1 NO_OPENSSL=1 \
		NO_DARWIN_PORTS=1 NO_HOMEBREW=1 NO_FINK=1 "$@" all >>"$log" 2>&1; then
		fail "$name" "$log"
	fi
	grep -qxF /.xgit-oracle "$tree/.git/info/exclude" ||
		echo /.xgit-oracle >>"$tree/.git/info/exclude"
	"$tree/git" version >"$tree/.xgit-oracle"
}
build git
build git-next WITH_BREAKING_CHANGES=YesPlease
cat "$shared/src/git/.xgit-oracle" "$shared/src/git-next/.xgit-oracle"
