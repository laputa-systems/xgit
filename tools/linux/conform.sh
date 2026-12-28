#!/bin/sh
# Inside the container: builds the oracle and xgit, runs conform, and hands back Linux scores.
set -eu

RUSTUP_TOOLCHAIN=$(sed -n 's/^channel = "\(.*\)"$/\1/p' rust-toolchain.toml)
export RUSTUP_TOOLCHAIN

# musl's regex has no REG_STARTEND, its iconv writes no byte order mark, and the image has no `cc`.
MAKEFLAGS='CC=clang NO_REGEX=NeedsStartEnd ICONV_OMITS_BOM=Yes' flock /work/oracle.lock sh scripts/oracle.sh
sh scripts/prefix.sh
case " $* " in
*" next "* | *"=next "* | *" pure-matrix "*) sh scripts/prefix.sh next ;;
esac

status=0
target/debug/conform "$@" || status=$?
for score in conformance/*/*.linux-*.tsv; do
	[ -e "$score" ] || continue
	cmp -s "$score" "/$score" && continue
	mkdir -p "/${score%/*}"
	cp "$score" "/$score"
done
exit "$status"
