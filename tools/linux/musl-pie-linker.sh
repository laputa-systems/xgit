#!/bin/sh
# A C compiler driver for the pinned aarch64-unknown-linux-musl release build.
#
# The pinned Rust target spec links aarch64 static executables as ET_EXEC (`-static -no-pie`,
# crt1.o/crtbegin.o/crtend.o), unlike x86_64-unknown-linux-musl. This wrapper maps that link to
# static PIE: rcrt1.o, crtbeginS.o, crtendS.o and `-static-pie`, then runs the image's clang for
# the musl target without its clang.cfg (which hardcodes x86_64 musl paths).
# Usage: CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=/path/to/musl-pie-linker.sh
#        cargo build --release --locked -p xgit-cli --target aarch64-unknown-linux-musl
set -eu

real=${XGIT_MUSL_CLANG:-/opt/llvm-musl/bin/clang}
count=$#
while [ "$count" -gt 0 ]; do
	argument=$1
	shift
	case "$argument" in
	-static) argument=-static-pie ;;
	-no-pie)
		count=$((count - 1))
		continue
		;;
	*/crt1.o) argument=${argument%crt1.o}rcrt1.o ;;
	*/crtbegin.o) argument=${argument%crtbegin.o}crtbeginS.o ;;
	*/crtend.o) argument=${argument%crtend.o}crtendS.o ;;
	esac
	set -- "$@" "$argument"
	count=$((count - 1))
done
exec "$real" --target=aarch64-unknown-linux-musl --no-default-config -fuse-ld=lld "$@"
