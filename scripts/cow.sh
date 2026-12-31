#!/bin/sh
# Runs the native CoW qualification tests against one mounted filesystem: APFS or XFS
# with reflink=1 proves extent sharing, divergence and donor isolation; any other
# filesystem (ext4, tmpfs, XFS reflink=0) proves the ordinary-copy fallback.
# Usage: sh scripts/cow.sh <test-root> [test-name-filter...]
set -eu

if [ "$#" -lt 1 ] || [ -z "$1" ]; then
	echo "usage: sh scripts/cow.sh <test-root> [test-name-filter...]" >&2
	exit 2
fi

root=$(git rev-parse --show-toplevel)
cd "$root"
case "$1" in
/*) volume=$1 ;;
*) volume=$PWD/$1 ;;
esac
mkdir -p "$volume"
volume=$(CDPATH='' cd "$volume" && pwd -P)
shift

printf 'CoW qualification root: %s\n' "$volume"
df -P "$volume"
if command -v xfs_info >/dev/null 2>&1; then
	# xfs_info fails on non-XFS roots; the ext4 negative control is expected to fail it.
	xfs_info "$volume" || true
fi

XGIT_COW_TEST_ROOT=$volume
export XGIT_COW_TEST_ROOT
cargo test -q -p xgit-cli --test cow -- --nocapture "$@"
