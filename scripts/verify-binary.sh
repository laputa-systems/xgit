#!/bin/sh
# Verifies linkage and hardening of one built xgit binary for a supported target triple.
# Usage: verify-binary.sh BINARY TRIPLE
# Supported triples: aarch64-apple-darwin x86_64-unknown-linux-musl aarch64-unknown-linux-musl
# Exits 0 only when every check passes; a missing inspection tool is an error.
set -eu

binary=${1:?usage: verify-binary.sh BINARY TRIPLE}
triple=${2:?usage: verify-binary.sh BINARY TRIPLE}
[ -f "$binary" ] || { echo "verify-binary: $binary: not a file" >&2; exit 2; }

script_dir=$(dirname "$0")
cd "$script_dir/.."
root=$PWD
scratch_dir=$root/.work/tmp
mkdir -p "$scratch_dir"
scratch=$(mktemp "$scratch_dir/verify-binary.XXXXXX")
cleanup() {
	rm -f "$scratch"
}
on_signal() {
	cleanup
	trap - "$1"
	kill -s "$1" "$$"
}
trap cleanup EXIT
trap 'on_signal HUP' HUP
trap 'on_signal INT' INT
trap 'on_signal TERM' TERM
binary_dir=$(dirname "$binary")
binary_name=$(basename "$binary")
binary_dir=$(cd "$binary_dir" && pwd)
binary=$binary_dir/$binary_name

fail=0
note() { printf 'verify-binary: %s: %s\n' "$triple" "$*"; }
violation() { printf 'verify-binary: %s: VIOLATION: %s\n' "$triple" "$*" >&2; fail=1; }
need() {
	command -v "$1" >/dev/null 2>&1 || {
		echo "verify-binary: missing required inspection tool: $1" >&2
		exit 2
	}
}

# Prints at most five unique matches of an extended regular expression in a file's lines.
first_matches() {
	awk -v pattern="$1" '
		{
			line = $0
			while (match(line, pattern)) {
				text = substr(line, RSTART, RLENGTH)
				if (!seen[text]++) {
					printf "%s%s", sep, text
					sep = " "
					if (++count >= 5) {
						exit
					}
				}
				line = substr(line, RSTART + RLENGTH)
			}
		}
		END { if (count > 0) printf "\n" }
	' "$2"
}

verify_elf() {
	case $triple in
	x86_64-unknown-linux-musl) machine='X86-64' ;;
	aarch64-unknown-linux-musl) machine='AArch64' ;;
	esac
	if command -v readelf >/dev/null 2>&1; then
		readelf=readelf
	elif command -v llvm-readelf >/dev/null 2>&1; then
		readelf=llvm-readelf
	else
		echo 'verify-binary: missing required inspection tool: readelf' >&2
		exit 2
	fi
	need strings

	"$readelf" -hW "$binary" >"$scratch"
	if ! awk '$1 == "Class:" && $2 == "ELF64" { found = 1 } END { exit !found }' "$scratch"; then
		violation 'ELF is not 64-bit'
	fi
	if ! awk '$1 == "Data:" && /2'\''s complement/ && /little endian/ { found = 1 } END { exit !found }' "$scratch"; then
		violation 'ELF is not little-endian'
	fi
	if ! awk -v machine="$machine" '$1 == "Machine:" && index($0, machine) { found = 1 } END { exit !found }' "$scratch"; then
		violation "ELF machine is not $machine"
	fi
	if awk '$1 == "Type:" && $2 == "DYN" { found = 1 } END { exit !found }' "$scratch"; then
		note 'ELF type DYN (PIE)'
	else
		violation 'ELF type is not DYN (PIE)'
	fi

	"$readelf" -lW "$binary" >"$scratch"
	if ! awk '$1 == "GNU_RELRO" { found = 1 } END { exit !found }' "$scratch"; then
		violation 'GNU_RELRO segment is missing'
	fi
	if awk '$1 == "INTERP" { found = 1 } END { exit !found }' "$scratch"; then
		violation 'PT_INTERP is present; the binary is not static'
	fi
	stack=$(awk '$1 == "GNU_STACK" { print $(NF-1); exit }' "$scratch")
	if [ -z "$stack" ]; then
		violation 'GNU_STACK segment is missing'
	else
		case $stack in
		*E*) violation "GNU_STACK is executable ($stack)" ;;
		*R*W*) ;;
		*) violation "GNU_STACK is not RW ($stack)" ;;
		esac
	fi

	dynamic=$("$readelf" -dW "$binary" 2>&1 || true)
	case $dynamic in
	*'no dynamic section'*)
		note 'no dynamic section: no DT_NEEDED and no lazy PLT binding'
		;;
	*)
		printf '%s\n' "$dynamic" >"$scratch"
		needed=$(awk '/\(NEEDED\)/ { print; exit }' "$scratch")
		if [ -n "$needed" ]; then
			violation "DT_NEEDED entries are present: $needed"
		fi
		if flags_out=$(awk '/\(FLAGS\)/ || /\(FLAGS_1\)/ { text = text $0 " "; if ($0 ~ /BIND_NOW/ || $0 ~ /\(NOW\)/) found = 1 } END { sub(/ $/, "", text); print text; exit !found }' "$scratch"); then
			note "dynamic flags: $flags_out"
		else
			violation 'BIND_NOW is missing from dynamic flags'
		fi
		if awk '/\(FLAGS\)/ || /\(FLAGS_1\)/ { if ($0 ~ /TEXTREL/) found = 1 } END { exit !found }' "$scratch"; then
			violation 'TEXTREL is set in dynamic flags'
		fi
		if awk '/\(TEXTREL\)/ { found = 1 } END { exit !found }' "$scratch"; then
			violation 'DT_TEXTREL is present'
		fi
		;;
	esac

	symbols=$("$readelf" -sW "$binary")
	printf '%s\n' "$symbols" >"$scratch"
	undefined=$(awk '$7 == "UND" && $8 != "" && $5 != "WEAK" { printf "%s%s", sep, $8; sep = " "; if (++n >= 5) exit } END { if (n > 0) printf "\n" }' "$scratch")
	if [ -n "$undefined" ]; then
		violation "strong undefined symbols remain: $undefined"
	fi
	weak=$(awk '$7 == "UND" && $8 != "" && $5 == "WEAK" { n++ } END { print n + 0 }' "$scratch")
	if [ "$weak" -gt 0 ]; then
		note "$weak weak undefined symbols (static libc optional symbols), none prohibited"
	fi
	bad_symbols=$(awk '$8 ~ /(^|_)(SSL_|OPENSSL_|EVP_|X509_|BIO_|CRYPTO_|curl_easy|curl_multi|curl_global|curl_version|git_libgit2|libgit2|ring_core_|aws_lc_)/ { printf "%s%s", sep, $8; sep = " "; if (++n >= 5) exit } END { if (n > 0) printf "\n" }' "$scratch")
	if [ -n "$bad_symbols" ]; then
		violation "prohibited symbols are present: $bad_symbols"
	fi

	comment=$("$readelf" -p .comment "$binary" 2>&1 || true)
	printf '%s\n' "$comment" >"$scratch"
	rustc_line=$(awk '/rustc/ { gsub(/^[ \t]+/, ""); print; exit }' "$scratch")
	case $comment in
	*rustc*) note "$rustc_line" ;;
	*) violation '.comment has no rustc marker' ;;
	esac

	if ! strings -a "$binary" >"$scratch"; then
		echo 'verify-binary: strings failed' >&2
		exit 2
	fi
	bad_strings=$(first_matches '[A-Za-z0-9_./@-]*(libssl\\.so|libcrypto\\.so|libcurl\\.so|libgit2\\.so|ring_core_|aws_lc_|OpenSSL)[A-Za-z0-9_./@-]*' "$scratch")
	if [ -n "$bad_strings" ]; then
		violation "prohibited library/provider strings are present: $bad_strings"
	fi
	if [ "$fail" -eq 0 ]; then
		note 'ELF static PIE, RELRO, NX stack, no interpreter or DT_NEEDED, no prohibited symbols'
	fi
}

verify_macho() {
	need otool
	need nm
	need strings

	case $triple in
	aarch64-apple-darwin) machine=ARM64 ;;
	esac
	otool -hv "$binary" >"$scratch"
	header=$(awk '$1 ~ /^MH_MAGIC/ { print; exit }' "$scratch")
	if [ -z "$header" ]; then
		violation 'could not read Mach-O header'
	else
		case " $header " in
		*" $machine "*) ;;
		*) violation "Mach-O cputype is not $machine" ;;
		esac
		case " $header " in
		*' EXECUTE '*) ;;
		*) violation 'Mach-O filetype is not EXECUTE' ;;
		esac
		case " $header " in
		*' PIE '*) note 'Mach-O header has PIE' ;;
		*) violation 'Mach-O header lacks PIE' ;;
		esac
	fi

	# Only Apple-provided OS ABI dylibs are allowed. Security and CoreFoundation are
	# reached through rustls-platform-verifier's system trust, libiconv through the Rust
	# libc crate's Apple ABI link, and libSystem carries the POSIX ABI.
	otool -L "$binary" >"$scratch"
	imports=$(awk 'NR > 1 && NF { print $1 }' "$scratch")
	if [ -z "$imports" ]; then
		violation 'no Mach-O dylib imports were found'
	fi
	for dylib in $imports; do
		case $dylib in
		/usr/lib/libSystem.B.dylib | /usr/lib/libiconv.2.dylib)
			note "OS ABI import: $dylib"
			;;
		/System/Library/Frameworks/Security.framework/Versions/A/Security | /System/Library/Frameworks/CoreFoundation.framework/Versions/A/CoreFoundation)
			note "OS ABI framework import: $dylib"
			;;
		*) violation "unexpected Mach-O import: $dylib" ;;
		esac
	done

	otool -l "$binary" >"$scratch"
	if awk '$1 == "cmd" && $2 == "LC_RPATH" { found = 1 } END { exit !found }' "$scratch"; then
		violation 'LC_RPATH is present'
	fi

	nm -u "$binary" >"$scratch"
	bad_symbols=$(awk '$NF ~ /^_(SSL_|OPENSSL_|EVP_|X509_|BIO_|CRYPTO_|curl_|git_libgit2|libgit2|ring_core_|aws_lc_)/ { printf "%s%s", sep, $NF; sep = " "; if (++n >= 5) exit } END { if (n > 0) printf "\n" }' "$scratch")
	if [ -n "$bad_symbols" ]; then
		violation "prohibited imports are present: $bad_symbols"
	fi

	if ! strings -a "$binary" >"$scratch"; then
		echo 'verify-binary: strings failed' >&2
		exit 2
	fi
	bad_strings=$(first_matches '[A-Za-z0-9_./@-]*(libssl\\.|libcrypto\\.|libcurl\\.|libgit2\\.|ring_core_|aws_lc_|OpenSSL)[A-Za-z0-9_./@-]*' "$scratch")
	if [ -n "$bad_strings" ]; then
		violation "prohibited library/provider strings are present: $bad_strings"
	fi
	if [ "$fail" -eq 0 ]; then
		note 'Mach-O PIE with only approved OS ABI imports and no prohibited symbols'
	fi
}

case $triple in
x86_64-unknown-linux-musl | aarch64-unknown-linux-musl) verify_elf ;;
aarch64-apple-darwin) verify_macho ;;
*)
	echo "verify-binary: unsupported triple: $triple" >&2
	exit 2
	;;
esac

if [ "$fail" -ne 0 ]; then
	exit 1
fi
note 'PASS'
