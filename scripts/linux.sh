#!/bin/sh
# Runs conform on Linux in a container, over this worktree's files as they are now, through
# the fleet's ctrs Docker context.
# Usage: linux.sh CONFORM-ARGUMENT...
#   LINUX_CPUS  processors the container may use (default 6). Its script slots are its own,
#               not the pool that macOS runs share, so leave room for those.
#   LINUX_ARCH  the platform to run, amd64 or the docker server's own (default). Emulated
#               platforms need binfmt and run much slower.
# All state is in the volume xgit-linux-ARCH: the pinned sources, both oracle builds, Cargo's
# home and one worktree per checkout. Score files for Linux are written back to conformance/.
set -eu

export DOCKER_CONTEXT=${DOCKER_CONTEXT:-ctrs}

root=$(git rev-parse --show-toplevel)
cd "$root"
name=$(basename "$root")
arch=${LINUX_ARCH:-$(docker version --format '{{.Server.Arch}}')}
platform=linux/$arch
image=xgit-linux-$arch
docker build -q --platform "$platform" -t "$image" --build-arg "USER_ID=$(id -u)" tools/linux >/dev/null

scratch=$root/.work/tmp/linux-$$
trap 'rm -rf "$scratch"' EXIT
trap 'exit 130' HUP INT TERM
mkdir -p "$scratch"
git ls-files -coz --exclude-standard >"$scratch/files"
xargs -0 sh -c "for path do [ ! -e \"\$path\" ] || printf '%s\\0' \"\$path\"; done" sh <"$scratch/files" >"$scratch/present"
COPYFILE_DISABLE=1 tar --no-xattrs --null -T "$scratch/present" -cf "$scratch/tree.tar"

docker run --rm -i --init --platform "$platform" --name "xgit-linux-$name" --hostname xgit.localdomain --cpus "${LINUX_CPUS:-6}" \
	--security-opt seccomp=unconfined \
	-v "$image:/work" -v "$root/conformance:/conformance" "$image" sh -c '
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
	' sh "$name" "$@" <"$scratch/tree.tar"
