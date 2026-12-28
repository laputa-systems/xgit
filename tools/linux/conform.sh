#!/bin/sh
# Inside the container: builds the oracle and xgit, runs conform, and hands back Linux scores.
set -eu

RUSTUP_TOOLCHAIN=$(sed -n 's/^channel = "\(.*\)"$/\1/p' rust-toolchain.toml)
export RUSTUP_TOOLCHAIN

# XGIT_LIBC=crabc links xgit against the Crabc static libc product mounted at /opt/crabc.
if [ "${XGIT_LIBC:-musl}" = crabc ]; then
	export XGIT_CRABC=/opt/crabc
	export CARGO_UNSTABLE_TARGET_APPLIES_TO_HOST=true CARGO_TARGET_APPLIES_TO_HOST=false CARGO_UNSTABLE_HOST_CONFIG=true
	export CARGO_HOST_LINKER="${CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER:-/opt/llvm-musl/bin/clang}"
	export CC_aarch64_unknown_linux_musl="$PWD/tools/linux/crabc-cc.sh"
	export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER="$PWD/tools/linux/crabc-linker.sh"
	export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_RUSTFLAGS='--cfg=rustix_use_libc -C link-self-contained=no -C link-arg=-static-pie'
fi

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
