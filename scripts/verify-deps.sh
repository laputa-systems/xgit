#!/bin/sh
# Verifies the locked dependency graph against docs/dependencies.md.
# Fails closed on a prohibited package, an unapproved resolved package, a missing or
# drifted fleet pin, or a parallel HTTP/TLS backend file.
set -eu

script_dir=$(dirname "$0")
cd "$script_dir/.."
root=$PWD
scratch_dir=$root/.work/tmp
mkdir -p "$scratch_dir"
scratch=$(mktemp "$scratch_dir/verify-deps.XXXXXX")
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

cargo=${CARGO:-cargo}
fail=0

violation() {
	printf 'verify-deps: VIOLATION: %s\n' "$*" >&2
	fail=1
}

note() {
	printf 'verify-deps: %s\n' "$*"
}

targets='aarch64-apple-darwin x86_64-unknown-linux-musl aarch64-unknown-linux-musl'

# Every package the three product graphs may resolve. Transitive packages of the approved
# libraries are named explicitly, so a new crate needs a docs/dependencies.md update.
allowed='base64 bitflags block-buffer bytes cfg-if core-foundation core-foundation-sys cpufeatures crypto-common digest errno generic-array getrandom h12tiny-client-normalize h12tiny-client-sync h12tiny-tls-system http itoa laputa-graviola laputa-rustix laputa-rustls-graviola libc linux-raw-sys log once_cell openssl-probe rawzip rustc-hash rustls rustls-native-certs rustls-pki-types rustls-platform-verifier rustls-webpki security-framework security-framework-sys sha1 sha1-checked sha2 signal-hook signal-hook-registry subtle typenum untrusted version_check xgit-cli xgit-core zeroize zlib-rs'

# Prohibited Git engines, C libraries, crypto providers and build helpers.
is_forbidden() {
	case $1 in
	gix | gix-* | gitoxide | gitoxide-* | grit | grit-* | girt | girt-* | git2 | libgit2 | libgit2-sys)
		return 0
		;;
	libz-sys | libz-ng-sys | curl | curl-sys | openssl | openssl-sys | native-tls | ring | ring-*)
		return 0
		;;
	aws-lc-rs | aws-lc-sys | rustls-pemfile | webpki-roots | tokio | async-std | hyper | reqwest | ureq)
		return 0
		;;
	axum | clap | bindgen | cc | cmake | puregit | gitr)
		return 0
		;;
	esac
	return 1
}

is_allowed() {
	case " $allowed " in
	*" $1 "*) return 0 ;;
	esac
	return 1
}

# Required direct/fleet pins: "name version".
pins='h12tiny-client-sync v0.11.2
h12tiny-tls-system v0.11.2
laputa-rustls-graviola v0.4.0
laputa-graviola v0.4.5
laputa-rustix v1.1.7
rawzip v0.7.0
rustls v0.23.49
rustls-webpki v0.103.17
sha1-checked v0.10.0
sha1 v0.10.7
sha2 v0.10.9
signal-hook v0.4.6
zlib-rs v0.6.10'

if [ ! -f Cargo.lock ]; then
	violation 'Cargo.lock is missing'
fi

if [ -e crates/xgit-core/src/http/tls.rs ]; then
	violation 'crates/xgit-core/src/http/tls.rs exists; there must be no parallel TLS backend'
fi

# Workspace normal, build and dev graph: catches a forbidden crate reachable from build or dev code.
workspace=$("$cargo" tree --locked --workspace --all-features -e normal,build,dev --prefix none --format '{p}')
printf '%s\n' "$workspace" >"$scratch"
names=$(awk '!seen[$1]++ { print $1 }' "$scratch")
for name in $names; do
	if is_forbidden "$name"; then
		violation "workspace graph resolves prohibited package $name"
	fi
done

for triple in $targets; do
	graph=$("$cargo" tree --locked -p xgit-cli --target "$triple" -e normal,build --prefix none --format '{p}')
	printf '%s\n' "$graph" >"$scratch"
	names=$(awk '!seen[$1]++ { print $1 }' "$scratch")
	count=$(awk '!seen[$1]++ { n++ } END { print n + 0 }' "$scratch")
	for name in $names; do
		if is_forbidden "$name"; then
			violation "$triple resolves prohibited package $name"
		fi
		if ! is_allowed "$name"; then
			violation "$triple resolves package $name not recorded in docs/dependencies.md"
		fi
	done
	while IFS= read -r pin; do
		[ -n "$pin" ] || continue
		if ! awk -v want="$pin" '($1 " " $2) == want { found = 1 } END { exit !found }' "$scratch"; then
			violation "$triple is missing pinned package $pin"
		fi
	done <<EOF
$pins
EOF
	if ! awk '$1 == "rawzip" && $2 == "v0.7.0" && /rev=a7a9f078edb37e9bada2e370e00a6b29dcfcfd6d/ { found = 1 } END { exit !found }' "$scratch"; then
		violation "$triple rawzip is not pinned to a7a9f078edb37e9bada2e370e00a6b29dcfcfd6d"
	fi
	feature_graph=$("$cargo" tree --locked -p xgit-cli --target "$triple" -e normal,build --prefix none --format '{p} {f}')
	printf '%s\n' "$feature_graph" >"$scratch"
	feature_names=$(awk '$1 == "h12tiny-client-sync" && $2 == "v0.11.2" { text = $3; gsub(/,/, " ", text); print text; exit }' "$scratch")
	case " $feature_names " in
	*' tls '*) ;;
	*) violation "$triple h12tiny-client-sync does not enable the tls feature ($feature_names)" ;;
	esac
	case " $feature_names " in
	*' decode '*) ;;
	*) violation "$triple h12tiny-client-sync does not enable the decode feature ($feature_names)" ;;
	esac
	note "$triple: $count packages resolved from the recorded set"
done

if [ "$fail" -ne 0 ]; then
	exit 1
fi
note 'dependency graph verified'
