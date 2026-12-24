#!/bin/sh
# Materializes the pinned upstream and donor trees under the shared .work/src.
# Usage: sources.sh [NAME...]   (default: git git-next grit grit-git gitoxide)
set -eu

root=$(git rev-parse --show-toplevel)
shared=$(dirname "$(git rev-parse --path-format=absolute --git-common-dir)")/.work
lock=$root/sources.lock.json
[ $# -gt 0 ] || set -- git git-next grit grit-git gitoxide

for name in "$@"; do
	case $name in
	git | git-next) query='.upstream | "\(.repository) \(.commit)"' ;;
	*) query='.donors[] | select(.name == $name) | "https://github.com/\(.repo) \(.commit)"' ;;
	esac
	pin=$(jaq -er --arg name "$name" "$query" "$lock") || {
		echo "sources: $name is not in sources.lock.json" >&2
		exit 1
	}
	url=${pin% *}
	commit=${pin#* }
	tree=$shared/src/$name
	mkdir -p "$tree"
	[ -d "$tree/.git" ] || git init -q "$tree"
	if [ "$(git -C "$tree" rev-parse -q --verify HEAD || :)" != "$commit" ]; then
		git -C "$tree" fetch -q --depth 1 "$url" "$commit"
		git -C "$tree" checkout -q --detach "$commit"
	fi
	echo "$name $commit"
done
