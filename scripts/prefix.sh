#!/bin/sh
# Builds xgit and stages target/prefix, the relocatable layout the tests run against.
# With "next", builds the Git 3.0 preview into target/prefix-next instead.
set -eu

profile=${1:-base}
root=$(git rev-parse --show-toplevel)
cd "$root"
case $profile in
base)
	cargo build -q -p xgit-cli -p conform
	built=target/debug/xgit
	prefix=$root/target/prefix
	;;
next)
	cargo build -q -p xgit-cli --features breaking-changes --target-dir target/next
	built=target/next/debug/xgit
	prefix=$root/target/prefix-next
	;;
*)
	echo "usage: prefix.sh [next]" >&2
	exit 1
	;;
esac
rm -rf "$prefix"
mkdir -p "$prefix/bin" "$prefix/libexec/git-core"
cp "$built" "$prefix/bin/git"
ln -s ../../bin/git "$prefix/libexec/git-core/git"
# Shell libraries that the suite and upstream scripts source through `$(git --exec-path)`.
# Pure runs install this prefix with no oracle tree in reach, so stage them here.
shared=$(dirname "$(git rev-parse --path-format=absolute --git-common-dir)")/.work
case $profile in
next) oracle=$shared/src/git-next ;;
*) oracle=$shared/src/git ;;
esac
for library in git-sh-i18n git-sh-setup git-mergetool--lib; do
	if [ -f "$oracle/$library" ]; then
		cp "$oracle/$library" "$prefix/libexec/git-core/$library"
	fi
done
for name in git-receive-pack git-upload-archive git-upload-pack scalar; do
	ln -s git "$prefix/bin/$name"
done
commands=$("$prefix/bin/git" --list-cmds=implemented)
for command in $commands; do
	case $command in
	http-backend | merge-octopus | merge-one-file | merge-resolve | remote-http | remote-https | shell | submodule | submodule--helper)
		ln -s git "$prefix/libexec/git-core/git-$command"
		;;
	esac
done
