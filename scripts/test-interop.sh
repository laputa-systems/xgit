#!/bin/sh
set -eu

if [ "$#" -ne 2 ]; then
	echo 'usage: sh scripts/test-interop.sh ABSOLUTE_XGIT ABSOLUTE_GIT' >&2
	exit 2
fi
case $1:$2 in
/*:/*) ;;
*) echo 'both executables must be absolute paths' >&2; exit 2 ;;
esac
xgit=$1
git=$2
root=$PWD
mkdir -p "$root/.work/tmp"
fixture=$(mktemp -d "$root/.work/tmp/interop.XXXXXXXX")
cleanup() {
	status=$?
	trap - EXIT
	if ! rm -rf "$fixture"; then
		echo "failed to remove fixture: $fixture" >&2
		if [ "$status" -eq 0 ]; then
			status=1
		fi
	fi
	exit "$status"
}
trap cleanup EXIT
interrupted() {
	signal=$1
	trap - EXIT HUP INT QUIT TERM
	if ! rm -rf "$fixture"; then
		echo "failed to remove fixture: $fixture" >&2
	fi
	kill -s "$signal" "$$"
}
trap 'interrupted HUP' HUP
trap 'interrupted INT' INT
trap 'interrupted QUIT' QUIT
trap 'interrupted TERM' TERM
mkdir "$fixture/home"
export HOME="$fixture/home" XDG_CONFIG_HOME="$fixture/home/xdg"
export GIT_CONFIG_GLOBAL="$fixture/home/gitconfig" GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME='Workflow Tester' GIT_AUTHOR_EMAIL=workflow@example.com
export GIT_COMMITTER_NAME='Workflow Tester' GIT_COMMITTER_EMAIL=workflow@example.com
export GIT_AUTHOR_DATE='1700000000 +0000' GIT_COMMITTER_DATE='1700000000 +0000'
export GIT_TERMINAL_PROMPT=0
: > "$GIT_CONFIG_GLOBAL"
run() {
	env -i PATH="$PATH" HOME="$HOME" XDG_CONFIG_HOME="$XDG_CONFIG_HOME" \
		GIT_CONFIG_GLOBAL="$GIT_CONFIG_GLOBAL" GIT_CONFIG_NOSYSTEM=1 \
		GIT_AUTHOR_NAME="$GIT_AUTHOR_NAME" GIT_AUTHOR_EMAIL="$GIT_AUTHOR_EMAIL" \
		GIT_COMMITTER_NAME="$GIT_COMMITTER_NAME" GIT_COMMITTER_EMAIL="$GIT_COMMITTER_EMAIL" \
		GIT_AUTHOR_DATE="$GIT_AUTHOR_DATE" GIT_COMMITTER_DATE="$GIT_COMMITTER_DATE" \
		GIT_TERMINAL_PROMPT=0 "$@"
}
run "$git" --version
run "$xgit" --version

for format in sha1 sha256; do
	repo="$fixture/$format"
	run "$xgit" init --initial-branch=main --object-format="$format" "$repo"
	printf 'one\n' > "$repo/file"
	run "$git" -C "$repo" add file
	run "$git" -C "$repo" commit -m one
	first=$(run "$git" -C "$repo" rev-parse HEAD)
	xgit_head=$(run "$xgit" -C "$repo" rev-parse HEAD)
	test "$xgit_head" = "$first"
	content=$(run "$xgit" -C "$repo" show HEAD:file)
	test "$content" = one
	printf 'one\ntwo\n' > "$repo/file"
	run "$xgit" -C "$repo" add file
	run "$xgit" -C "$repo" commit -m two
	second=$(run "$xgit" -C "$repo" rev-parse HEAD)
	parent=$(run "$git" -C "$repo" rev-parse HEAD^)
	test "$parent" = "$first"
	git_head=$(run "$git" -C "$repo" rev-parse HEAD)
	test "$git_head" = "$second"
	printf 'one\ntwo\n' > "$fixture/expected"
	run "$git" -C "$repo" show HEAD:file > "$fixture/actual"
	cmp "$fixture/expected" "$fixture/actual"
	git_status=$(run "$git" -C "$repo" status --porcelain)
	test -z "$git_status"
	xgit_status=$(run "$xgit" -C "$repo" status --porcelain)
	test -z "$xgit_status"
	run "$git" -C "$repo" fsck --full

	repo="$fixture/merge-$format"
	run "$git" init --initial-branch=main --object-format="$format" "$repo"
	printf 'base\n' > "$repo/file"
	run "$git" -C "$repo" add file
	run "$git" -C "$repo" commit -m base
	run "$git" -C "$repo" switch -c topic
	printf 'topic\n' > "$repo/file"
	run "$git" -C "$repo" commit -am topic
	topic=$(run "$git" -C "$repo" rev-parse HEAD)
	run "$git" -C "$repo" switch main
	printf 'main\n' > "$repo/file"
	run "$git" -C "$repo" commit -am main
	main=$(run "$git" -C "$repo" rev-parse HEAD)
	if run "$git" -C "$repo" merge topic; then
		echo 'expected a merge conflict' >&2
		exit 1
	else
		status=$?
		test "$status" -eq 1
	fi
	unmerged=$(run "$git" -C "$repo" ls-files -u)
	test -n "$unmerged"
	xgit_unmerged=$(run "$xgit" -C "$repo" ls-files -u)
	test "$unmerged" = "$xgit_unmerged"
	printf 'resolved\n' > "$repo/file"
	run "$xgit" -C "$repo" add file
	unmerged=$(run "$git" -C "$repo" ls-files -u)
	test -z "$unmerged"
	run "$git" -C "$repo" -c core.editor=true merge --continue
	parent=$(run "$git" -C "$repo" rev-parse HEAD^1)
	test "$parent" = "$main"
	parent=$(run "$git" -C "$repo" rev-parse HEAD^2)
	test "$parent" = "$topic"
	content=$(run "$xgit" -C "$repo" show HEAD:file)
	test "$content" = resolved
	git_status=$(run "$git" -C "$repo" status --porcelain)
	test -z "$git_status"
	run "$git" -C "$repo" fsck --full
done
