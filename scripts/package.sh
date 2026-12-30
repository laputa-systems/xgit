#!/bin/sh
# Packages one staged relocatable prefix as a release archive, manifest and sorted SHA256SUMS
# through Buildlib's release_assets module.
# Usage: sh scripts/package.sh <prefix_dir> <triple> <out_dir> [toolchain]
# Triples: aarch64-apple-darwin, aarch64-unknown-linux-musl, x86_64-unknown-linux-musl.
# Environment: BUILDLIB_DIR names the laputa-systems/buildlib checkout, XSH names the pinned
# XSH runtime, XGIT_UPSTREAM_SRC names the pinned upstream Git tree, and SOURCE_DATE_EPOCH
# sets the archive mtime.
set -eu

if [ "$#" -lt 3 ] || [ "$#" -gt 4 ]; then
	echo "usage: sh scripts/package.sh <prefix_dir> <triple> <out_dir> [toolchain]" >&2
	exit 1
fi

prefix_dir=$1
triple=$2
out_dir=$3
toolchain=${4-}

case "$triple" in
	aarch64-apple-darwin | aarch64-unknown-linux-musl | x86_64-unknown-linux-musl) ;;
	*) echo "package: unknown triple $triple" >&2; exit 1 ;;
esac

fail() {
	echo "package: $1" >&2
	exit 1
}

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
repo_root=$(CDPATH= cd -- "$script_dir/.." && pwd -P)
prefix_dir=$(CDPATH= cd -- "$prefix_dir" 2>/dev/null && pwd -P) || fail "$1 is missing"

[ -f "$prefix_dir/bin/git" ] || fail "$prefix_dir/bin/git is missing"
[ -x "$prefix_dir/bin/git" ] || fail "$prefix_dir/bin/git is not executable"
[ ! -L "$prefix_dir/bin/git" ] || fail "$prefix_dir/bin/git must be a file"
for helper in git-receive-pack git-upload-archive git-upload-pack git-shell scalar; do
	[ -L "$prefix_dir/bin/$helper" ] || fail "$prefix_dir/bin/$helper is missing"
	[ "$(readlink "$prefix_dir/bin/$helper")" = git ] || fail "$prefix_dir/bin/$helper does not link to git"
done
[ -L "$prefix_dir/libexec/git-core/git" ] || fail "$prefix_dir/libexec/git-core/git is missing"
[ "$(readlink "$prefix_dir/libexec/git-core/git")" = ../../bin/git ] \
	|| fail "$prefix_dir/libexec/git-core/git does not link to ../../bin/git"
for helper in git-upload-pack git-receive-pack git-upload-archive git-submodule--helper git-sh-i18n--envsubst \
	git-http-backend git-merge-octopus git-merge-one-file git-merge-resolve git-remote-http git-remote-https \
	git-shell git-submodule; do
	[ -L "$prefix_dir/libexec/git-core/$helper" ] || fail "$prefix_dir/libexec/git-core/$helper is missing"
	[ "$(readlink "$prefix_dir/libexec/git-core/$helper")" = git ] \
		|| fail "$prefix_dir/libexec/git-core/$helper does not link to git"
done
for library in git-sh-i18n git-sh-setup git-mergetool--lib; do
	[ -s "$prefix_dir/libexec/git-core/$library" ] || fail "$prefix_dir/libexec/git-core/$library is missing"
	[ ! -L "$prefix_dir/libexec/git-core/$library" ] || fail "$prefix_dir/libexec/git-core/$library must be a file"
done
[ -d "$prefix_dir/share/git-core/templates/hooks" ] || fail "$prefix_dir/share/git-core/templates/hooks is missing"
[ -s "$prefix_dir/share/git-core/templates/info/exclude" ] || fail "packaged templates have no info/exclude"

sha256_file() {
	if command -v sha256sum >/dev/null 2>&1; then
		sha256sum "$1" | awk '{ print $1 }'
	else
		shasum -a 256 "$1" | awk '{ print $1 }'
	fi
}

version=$(awk -F'"' '/^\[workspace\.package\]$/ { package = 1 } package && /^version = "/ { print $2; exit }' "$repo_root/Cargo.toml")
compat=$(sed -n 's/^pub const COMPATIBLE_WITH: &str = "\(.*\)";$/\1/p' "$repo_root/crates/xgit-core/src/lib.rs")
[ -n "$version" ] || fail "cannot read the workspace version from Cargo.toml"
[ -n "$compat" ] || fail "cannot read COMPATIBLE_WITH from crates/xgit-core/src/lib.rs"
version_line="git version $compat (xgit $version)"

# When the binary runs on this host, its reported identity must match the source constants.
reported=$("$prefix_dir/bin/git" --version 2>/dev/null || true)
if [ -n "$reported" ]; then
	[ "$reported" = "$version_line" ] \
		|| fail "$prefix_dir/bin/git --version reported '$reported', want '$version_line'"
fi

source_revision=$(git -C "$repo_root" rev-parse --verify HEAD) || fail "cannot read the source revision"
printf '%s\n' "$source_revision" | grep -Eq '^[0-9a-f]{40}$' || fail "bad source revision $source_revision"
build_dirty=false
[ -z "$(git -C "$repo_root" status --porcelain)" ] || build_dirty=true

upstream_commit=$(awk -F'"' '/"upstream": *\{/ { upstream = 1 } upstream && /"commit":/ { print $4; exit }' "$repo_root/sources.lock.json")
[ -n "$upstream_commit" ] || fail "cannot read the upstream commit from sources.lock.json"
upstream=${XGIT_UPSTREAM_SRC:-$(dirname "$(git -C "$repo_root" rev-parse --path-format=absolute --git-common-dir)")/.work/src/git}
if [ -d "$upstream/.git" ]; then
	upstream_head=$(git -C "$upstream" rev-parse HEAD)
	[ "$upstream_head" = "$upstream_commit" ] \
		|| fail "upstream source $upstream is at $upstream_head, want pinned $upstream_commit"
else
	fail "upstream source $upstream is missing; run scripts/sources.sh git"
fi

sources_lock_sha256=$(sha256_file "$repo_root/sources.lock.json")
cargo_lock_sha256=$(sha256_file "$repo_root/Cargo.lock")
rust_channel=$(sed -n 's/^channel = "\(.*\)"$/\1/p' "$repo_root/rust-toolchain.toml")
[ -n "$rust_channel" ] || fail "cannot read the Rust channel from rust-toolchain.toml"
if [ -z "$toolchain" ]; then
	toolchain=$(rustc --version 2>/dev/null || true)
fi
[ -n "$toolchain" ] || fail "pass the build toolchain as the fourth argument"
if printf '%s' "$toolchain" | grep -q -e '"' -e '\\' -e "$(printf '\t')"; then
	fail "toolchain must not contain quotes, backslashes or tabs"
fi
[ "$(printf '%s' "$toolchain" | wc -l | tr -d ' ')" = 0 ] || fail "toolchain must not contain newlines"

buildlib=${BUILDLIB_DIR-}
if [ -z "$buildlib" ]; then
	for candidate in "$repo_root/../buildlib" "$HOME/repos/laputa-systems/buildlib"; do
		if [ -f "$candidate/src/buildlib/xsh/release_assets.xsh" ]; then
			buildlib=$candidate
			break
		fi
	done
fi
[ -n "$buildlib" ] && [ -f "$buildlib/src/buildlib/xsh/release_assets.xsh" ] \
	|| fail "set BUILDLIB_DIR to a laputa-systems/buildlib checkout"
buildlib=$(CDPATH= cd -- "$buildlib" && pwd -P)

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xgit-package.XXXXXX")
trap 'rm -rf "$scratch"' EXIT HUP INT TERM

if [ -n "${XSH-}" ]; then
	xsh=$XSH
elif command -v xsh >/dev/null 2>&1; then
	xsh=$(command -v xsh)
else
	sh "$buildlib/bootstrap/xsh-products" "$scratch/provenance.json" >"$scratch/products"
	xsh=$(sed -n 's/^XSH=//p' "$scratch/products")
fi
[ -n "$xsh" ] && [ -x "$xsh" ] || fail "cannot locate an executable XSH runtime"

mkdir -p "$out_dir"
out_dir=$(CDPATH= cd -- "$out_dir" && pwd -P)

extra=$(printf '{"build_dirty":%s,"build_profile":"release","cargo_lock_sha256":"%s","compatible_with":"%s","rust_channel":"%s","templates_origin":"git %s","toolchain":"%s","version_string":"%s"}' \
	"$build_dirty" "$cargo_lock_sha256" "$compat" "$rust_channel" "$upstream_commit" "$toolchain" "$version_line")

XSH_MODULE_PATH="$buildlib/src/buildlib/xsh${XSH_MODULE_PATH:+:$XSH_MODULE_PATH}" \
XGIT_PACKAGE_EXTRA_JSON="$extra" \
	"$xsh" "$script_dir/package_assets.xsh" -- \
	"$prefix_dir" xgit "$version" "$triple" "$out_dir" "$source_revision" "$sources_lock_sha256"

archive_name="xgit-$version-$triple.tar.xz"
manifest_name="xgit-$version-$triple.manifest.json"
[ -f "$out_dir/$archive_name" ] || fail "$out_dir/$archive_name was not written"
[ -f "$out_dir/$manifest_name" ] || fail "$out_dir/$manifest_name was not written"
printf 'Packaged %s and %s: archive sha256 %s\n' "$archive_name" "$manifest_name" "$(sha256_file "$out_dir/$archive_name")"
