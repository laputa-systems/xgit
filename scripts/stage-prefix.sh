#!/bin/sh
# Stages the relocatable xgit prefix layout: bin/git, the helper aliases in bin/ and
# libexec/git-core/, the upstream templates and the shell libraries the suite sources through
# `$(git --exec-path)`.
# Usage: sh scripts/stage-prefix.sh <binary> <prefix_dir> [upstream_source]
# upstream_source defaults to the pinned upstream tree in the shared .work/src/git.
set -eu

if [ "$#" -lt 2 ] || [ "$#" -gt 3 ]; then
	echo "usage: sh scripts/stage-prefix.sh <binary> <prefix_dir> [upstream_source]" >&2
	exit 1
fi

binary=$1
prefix=$2
script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
repo_root=$(CDPATH= cd -- "$script_dir/.." && pwd -P)

if [ -n "${3-}" ]; then
	upstream=$3
else
	shared=$(dirname "$(git -C "$repo_root" rev-parse --path-format=absolute --git-common-dir)")/.work
	upstream=${XGIT_UPSTREAM_SRC:-$shared/src/git}
fi

fail() {
	echo "stage: $1" >&2
	exit 1
}

[ -f "$binary" ] || fail "$binary is missing"
[ -x "$binary" ] || fail "$binary is not executable"
[ -d "$upstream/templates/blt/hooks" ] || fail "$upstream/templates/blt is missing; run scripts/sources.sh git and scripts/oracle.sh"
for library in git-sh-i18n git-sh-setup git-mergetool--lib; do
	[ -f "$upstream/$library" ] || fail "$upstream/$library is missing"
done

case "$prefix" in
	'' | /) fail "refusing to stage into '$prefix'" ;;
esac
prefix=$(CDPATH= cd -- "$(dirname -- "$prefix")" 2>/dev/null && pwd -P)/$(basename -- "$prefix") || fail "cannot resolve $prefix"
[ "$prefix" != "$repo_root" ] || fail "refusing to replace the repository root"

rm -rf "$prefix"
mkdir -p "$prefix/bin" "$prefix/libexec/git-core" "$prefix/share/git-core"

cp "$binary" "$prefix/bin/git"
chmod 755 "$prefix/bin/git"

for name in git-receive-pack git-upload-archive git-upload-pack git-shell scalar; do
	ln -s git "$prefix/bin/$name"
done

ln -s ../../bin/git "$prefix/libexec/git-core/git"
ln -s ../../bin/scalar "$prefix/libexec/git-core/scalar"
for helper in git-receive-pack git-upload-archive git-upload-pack git-submodule--helper git-sh-i18n--envsubst \
	git-http-backend git-merge-octopus git-merge-one-file git-merge-resolve git-remote-http git-remote-https \
	git-shell git-submodule; do
	ln -s git "$prefix/libexec/git-core/$helper"
done

for library in git-sh-i18n git-sh-setup git-mergetool--lib; do
	cp "$upstream/$library" "$prefix/libexec/git-core/$library"
	chmod 644 "$prefix/libexec/git-core/$library"
done

cp -R "$upstream/templates/blt" "$prefix/share/git-core/templates"
