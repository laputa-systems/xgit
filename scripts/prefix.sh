#!/bin/sh
# Builds xgit and stages target/prefix, the relocatable layout the tests run against.
set -eu

root=$(git rev-parse --show-toplevel)
cd "$root"
cargo build -q -p xgit-cli -p conform
prefix=$root/target/prefix
rm -rf "$prefix"
mkdir -p "$prefix/bin" "$prefix/libexec/git-core"
cp target/debug/xgit "$prefix/bin/git"
ln -s ../../bin/git "$prefix/libexec/git-core/git"
for name in git-receive-pack git-upload-archive git-upload-pack; do
	ln -s git "$prefix/bin/$name"
done
commands=$("$prefix/bin/git" --list-cmds=builtins)
for command in $commands; do
	case $command in
	http-backend | merge-octopus | merge-one-file | merge-resolve | remote-http | remote-https | shell | submodule | submodule--helper)
		ln -s git "$prefix/libexec/git-core/git-$command"
		;;
	esac
done
