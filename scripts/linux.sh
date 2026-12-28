#!/bin/sh
# Runs conform on Linux in a container, over this worktree's files as they are now, through
# the fleet's ctrs Docker context.
# Usage: linux.sh CONFORM-ARGUMENT...
#   LINUX_CPUS  processors the container may use (default 6). Its script slots are its own,
#               not the pool that macOS runs share, so leave room for those.
#   LINUX_ARCH  the platform to run, amd64 or the docker server's own (default). Emulated
#               platforms need binfmt and run much slower.
#   XGIT_LIBC   musl (default) or crabc: link the Linux build with the pinned Crabc static
#               libc product (tools/linux/crabc.lock) instead of musl. arm64 only.
# All state is in the volume xgit-linux-ARCH: the pinned sources, both oracle builds, Cargo's
# home and one worktree per checkout. Score files for Linux are written back to conformance/.
set -eu

export DOCKER_CONTEXT="${DOCKER_CONTEXT:-ctrs}"

root=$(git rev-parse --show-toplevel)
cd "$root"
name=$(basename "$root")
arch=${LINUX_ARCH:-$(docker version --format '{{.Server.Arch}}')}
platform=linux/$arch
image=xgit-linux-$arch
uid=$(id -u)
docker build -q --platform "$platform" -t "$image" --build-arg "USER_ID=$uid" tools/linux >/dev/null

scratch=$root/.work/tmp/linux-$$
trap 'rm -rf "$scratch"' EXIT
trap 'exit 130' HUP INT TERM
mkdir -p "$scratch"

# XGIT_LIBC=crabc links xgit with the pinned Crabc static libc product instead of musl. The
# archive is installed under the shared Crabc cache on first use after its size and SHA-256
# match tools/linux/crabc.lock, and mounted read-only at /opt/crabc.
crabc_product=''
if [ "${XGIT_LIBC:-musl}" = crabc ]; then
	[ "$arch" = arm64 ] || { echo "XGIT_LIBC=crabc supports linux/arm64 only" >&2; exit 2; }
	pin=tools/linux/crabc.lock
	url=$(awk '$1 == "aarch64-unknown-linux-musl" { print $2 }' "$pin")
	size=$(awk '$1 == "aarch64-unknown-linux-musl" { print $3 }' "$pin")
	sum=$(awk '$1 == "aarch64-unknown-linux-musl" { print $4 }' "$pin")
	[ -n "$url" ] && [ -n "$size" ] && [ -n "$sum" ] || { echo "$pin pins no aarch64-unknown-linux-musl archive" >&2; exit 2; }
	crabc_product=${XDG_CACHE_HOME:-$HOME/.cache}/laputa-tools/crabc/$sum
	if [ ! -f "$crabc_product/sysroot/usr/lib/rcrt1.o" ]; then
		stage=$scratch/crabc
		mkdir -p "$stage"
		curl -fsSL --retry 3 -o "$stage/archive.tar.xz" "$url"
		if got=$(stat -c %s "$stage/archive.tar.xz" 2>/dev/null); then
			:
		else
			got=$(stat -f %z "$stage/archive.tar.xz")
		fi
		if command -v sha256sum >/dev/null 2>&1; then
			digest=$(sha256sum "$stage/archive.tar.xz")
		else
			digest=$(shasum -a 256 "$stage/archive.tar.xz")
		fi
		digest=${digest%% *}
		[ "$got" = "$size" ] && [ "$digest" = "$sum" ] || {
			echo "crabc archive is $got bytes with sha256 $digest; $pin pins $size bytes with $sum" >&2
			exit 2
		}
		mkdir -p "$stage/extracted" "${crabc_product%/*}"
		tar -xJf "$stage/archive.tar.xz" -C "$stage/extracted"
		mv "$stage/extracted/crabc-static-aarch64-unknown-linux-musl" "$crabc_product"
	fi
fi

git ls-files -coz --exclude-standard >"$scratch/files"
xargs -0 sh -c "for path do [ ! -e \"\$path\" ] || printf '%s\\0' \"\$path\"; done" sh <"$scratch/files" >"$scratch/present"
COPYFILE_DISABLE=1 tar --no-xattrs --null -T "$scratch/present" -cf "$scratch/tree.tar"

cat >"$scratch/inside.sh" <<'INSIDE'
set -eu
primary=/work/xgit
tree=$primary/.work/wt/$1
shift
if [ ! -d "$primary/.git" ]; then
	git init -q "$primary"
	git -C "$primary" -c user.name=xgit -c user.email=xgit@localhost \
		commit -q --allow-empty -m "chore: hold worktrees"
fi
[ -e "$tree/.git" ] || git -C "$primary" worktree add -q --detach "$tree"
cd "$tree"
find . -mindepth 1 -maxdepth 1 ! -name .git ! -name target -exec rm -rf {} +
tar -xf -
exec sh tools/linux/conform.sh "$@"
INSIDE

docker_run() {
	docker run --rm -i --init --platform "$platform" --name "xgit-linux-$name" --hostname xgit.localdomain --cpus "${LINUX_CPUS:-6}" \
		--security-opt seccomp=unconfined \
		-v "$image:/work" -v "$root/conformance:/conformance" -v "$scratch:/scratch:ro" "$@"
}

if [ -n "$crabc_product" ]; then
	docker_run -v "$crabc_product:/opt/crabc:ro" -e XGIT_LIBC=crabc "$image" sh /scratch/inside.sh "$name" "$@" <"$scratch/tree.tar"
else
	docker_run "$image" sh /scratch/inside.sh "$name" "$@" <"$scratch/tree.tar"
fi
