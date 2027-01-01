#!/bin/sh
# Run the Niceforge hosted consumer suite with xgit selected as the pinned git tool.
#
# Usage:
#   sh scripts/niceforge-hosted-xgit.sh [vitest arguments...]
#
# The script creates a disposable Niceforge copy at the pinned revision under
# .work/tmp/niceforge-hosted (or NICEFORGE_HOSTED_WORK), applies
# scripts/niceforge-xgit.patch, replaces the `git` release in
# native/git-host-pins.json with archives staged from the candidate xgit release
# archives (scripts/niceforge-hosted-pins.py pins every staged entry, archive
# checksum, executable format and the version smoke check), fills the download
# cache with the pinned ssh/oxish archives (local cache or their public release
# URLs), builds apps/forge, the web workbench and apps/controller as
# `make forge-test-hosted` does, and runs the hosted vitest config.
# Pin verification in Niceforge stays enabled: `forge tools install` verifies the
# xgit archives against the generated pins exactly as it does the original ones.
#
# Environment:
#   NICEFORGE_HOSTED_WORK    disposable work directory (default .work/tmp/niceforge-hosted in this repo)
#   NICEFORGE_REPO           Niceforge source checkout (default ~/repos/niceforge)
#   NICEFORGE_REV            pinned Niceforge revision (default 24127d6e72aceee18c38bf875841bf03c6bd45fa)
#   XGIT_RELEASE_DIR         xgit release output directory (default release-out-8e76 in this repo's shared .work/tmp)
#   XGIT_EXPECTED_REVISION   candidate revision the xgit archives must report (default 8e765f29723bb0aa6a2ad9ddd23e3d903ddab8ae; empty accepts any)
#   NICEFORGE_HOST_CACHE     directory with cached pinned ssh/oxish release archives
#   NICEFORGE_PNPM_STORE     pnpm store directory (default an existing store under .work/tmp)
#   NICEFORGE_NODE           node binary matching Niceforge's .node-version
#
# The vitest log and step logs live in WORK/logs. The script prints a pass/fail
# summary and exits nonzero on any test failure.
set -eu

root=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd -P)
host_git=$(command -v git)
real_home=${HOME:-/}
work=${NICEFORGE_HOSTED_WORK:-$root/.work/tmp/niceforge-hosted}
nf_repo=${NICEFORGE_REPO:-$real_home/repos/niceforge}
nf_rev=${NICEFORGE_REV:-24127d6e72aceee18c38bf875841bf03c6bd45fa}
expected_revision=${XGIT_EXPECTED_REVISION-8e765f29723bb0aa6a2ad9ddd23e3d903ddab8ae}

common=$("$host_git" -C "$root" rev-parse --git-common-dir)
case $common in
    /*) ;;
    *) common=$root/$common ;;
esac
shared_checkout=$(dirname -- "$common")

if [ -n "${XGIT_RELEASE_DIR:-}" ]; then
    release_dir=$XGIT_RELEASE_DIR
else
    release_dir=
    for candidate in "$root/.work/tmp/release-out-8e76" "$shared_checkout/.work/tmp/release-out-8e76"; do
        if [ -d "$candidate" ]; then
            release_dir=$candidate
            break
        fi
    done
fi
[ -n "$release_dir" ] && [ -d "$release_dir" ] || {
    printf 'niceforge-hosted: set XGIT_RELEASE_DIR to an xgit release output directory (no release-out-8e76 found)\n' >&2
    exit 2
}

[ -d "$nf_repo/.git" ] || { printf 'niceforge-hosted: %s is not a git repository (set NICEFORGE_REPO)\n' "$nf_repo" >&2; exit 2; }
"$host_git" -C "$nf_repo" cat-file -e "$nf_rev^{commit}" 2>/dev/null || {
    printf 'niceforge-hosted: %s does not contain pinned revision %s\n' "$nf_repo" "$nf_rev" >&2
    exit 2
}

mkdir -p "$work/tmp" "$work/home" "$work/cache" "$work/config" "$work/logs" "$work/bin"
rm -f "$work/bin/pnpm" "$work/bin/python3" "$work/bin/cc"

python3_bin=$(command -v python3 2>/dev/null || true)
[ -n "$python3_bin" ] || python3_bin=/usr/bin/python3
[ -x "$python3_bin" ] || { printf 'niceforge-hosted: python3 is required\n' >&2; exit 2; }
cc_bin=$(command -v cc 2>/dev/null || true)
[ -n "$cc_bin" ] || cc_bin=/usr/bin/cc

# ---- disposable Niceforge copy ------------------------------------------

nf=$work/niceforge
if [ ! -d "$nf/.git" ]; then
    rm -rf "$nf"
    "$host_git" clone -q --no-hardlinks "$nf_repo" "$nf" || {
        printf 'niceforge-hosted: clone of %s failed\n' "$nf_repo" >&2
        exit 1
    }
fi
if [ "$("$host_git" -C "$nf" rev-parse --verify -q HEAD || true)" != "$nf_rev" ]; then
    "$host_git" -C "$nf" checkout -q "$nf_rev" || {
        printf 'niceforge-hosted: checkout %s failed in %s\n' "$nf_rev" "$nf" >&2
        exit 1
    }
fi
cur=$("$host_git" -C "$nf" rev-parse HEAD)
[ "$cur" = "$nf_rev" ] || {
    printf 'niceforge-hosted: %s is at %s, expected %s; remove the copy to re-clone\n' "$nf" "$cur" "$nf_rev" >&2
    exit 2
}
"$host_git" -C "$nf" reset -q --hard "$nf_rev"
"$host_git" -C "$nf" clean -q -fd
"$host_git" -C "$nf" apply "$root/scripts/niceforge-xgit.patch"
printf 'niceforge-hosted: copy %s at %s (patch applied)\n' "$nf" "$nf_rev"

# ---- node and pnpm versions ---------------------------------------------

node_required=$(tr -d '[:space:]' < "$nf/.node-version")
node_bin=
try_node() {
    [ -n "${1:-}" ] || return 1
    [ -x "$1" ] || return 1
    [ "$("$1" --version 2>/dev/null || true)" = "v$node_required" ] || return 1
    node_bin=$(dirname -- "$1")
}
if try_node "${NICEFORGE_NODE:-}"; then :
elif try_node "$(command -v node 2>/dev/null || true)"; then :
elif try_node "$real_home/.local/share/mise/installs/node/$node_required/bin/node"; then :
elif try_node "$real_home/.nvm/versions/node/v$node_required/bin/node"; then :
elif try_node "$real_home/.volta/tools/image/node/$node_required/bin/node"; then :
fi
[ -n "$node_bin" ] || {
    printf 'niceforge-hosted: need Node v%s (see %s/.node-version); set NICEFORGE_NODE\n' "$node_required" "$nf" >&2
    exit 2
}
initial_path=${PATH:-/usr/bin:/bin}
pnpm_src=$(PATH="$node_bin:$initial_path" command -v pnpm 2>/dev/null || true)
[ -n "$pnpm_src" ] || { printf 'niceforge-hosted: pnpm is required\n' >&2; exit 2; }
pnpm_required=$(cd "$nf" && "$node_bin/node" -p "require('./package.json').packageManager")
pnpm_actual=$(cd "$nf" && PATH="$node_bin:$initial_path" "$pnpm_src" --version)
[ "pnpm@$pnpm_actual" = "$pnpm_required" ] || {
    printf 'niceforge-hosted: pnpm %s is required, found pnpm@%s\n' "$pnpm_required" "$pnpm_actual" >&2
    exit 2
}
ln -s "$pnpm_src" "$work/bin/pnpm"
ln -s "$python3_bin" "$work/bin/python3"
ln -s "$cc_bin" "$work/bin/cc"

test_path=$work/bin:$node_bin:/usr/bin:/bin:/usr/sbin:/sbin
mkdir -p "$nf/.work/git-host-downloads"
host_cache=${NICEFORGE_HOST_CACHE:-}
if [ -z "$host_cache" ]; then
    for candidate in "$shared_checkout/.work/tmp/consumers/niceforge/.work/git-host-downloads" "$nf_repo/.work/git-host-downloads"; do
        if [ -d "$candidate" ]; then
            host_cache=$candidate
            break
        fi
    done
fi

store=${NICEFORGE_PNPM_STORE:-}
if [ -z "$store" ]; then
    for candidate in "$shared_checkout/.work/tmp/consumers/pnpm-store" "$work/pnpm-store"; do
        if [ -d "$candidate" ]; then
            store=$candidate
            break
        fi
    done
    [ -n "$store" ] || store=$work/pnpm-store
fi

node_version=$("$node_bin/node" --version || true)
printf 'niceforge-hosted: node %s (%s), pnpm %s, python3 %s\n' "$node_version" "$node_bin" "$pnpm_actual" "$python3_bin"
printf 'niceforge-hosted: xgit release dir %s, host cache %s\n' "$release_dir" "${host_cache:-none}"

# ---- pins and download cache --------------------------------------------

"$python3_bin" "$root/scripts/niceforge-hosted-pins.py" \
    "$release_dir" "$nf/native/git-host-pins.json" "$nf/native/git-host-pins.json" \
    "$nf/.work/git-host-downloads" "$host_cache" "$expected_revision" || {
    printf 'niceforge-hosted: pin preparation failed\n' >&2
    exit 1
}

# ---- build and test environment -----------------------------------------

PATH=$test_path
HOME=$work/home
TMPDIR=$work/tmp
XDG_CACHE_HOME=$work/cache
XDG_CONFIG_HOME=$work/config
NICEFORGE_FORGE_DOWNLOADS=$nf/.work/git-host-downloads
NO_COLOR=1
# Resolve links through the real environment before replacing HOME/PATH so
# pnpm keeps its project registry from .npmrc and no ambient NICEFORGE_* state
# selects something other than the installed pinned tool.
export PATH HOME TMPDIR XDG_CACHE_HOME XDG_CONFIG_HOME NICEFORGE_FORGE_DOWNLOADS NO_COLOR
unset NICEFORGE_XGIT_PREFIX NICEFORGE_TEST_OXISH_BIN NICEFORGE_FORGE_ROOT NICEFORGE_FORGE_TOKEN \
    NICEFORGE_PUBLIC_ORIGIN NICEFORGE_GITHUB_API NICEFORGE_STATS_ENDPOINT NICEFORGE_STATS_TOKEN \
    NICEFORGE_STATS_SERVICE NICEFORGE_STATS_RELEASE NICEFORGE_RELEASE NICEFORGE_STATS_INSTANCE \
    NICEFORGE_STATS_HOST FORCE_COLOR 2>/dev/null || true

run_logged() {
    label=$1
    shift
    log=$work/logs/$label.log
    printf 'niceforge-hosted: running %s (log %s)\n' "$label" "$log"
    set +e
    "$@" > "$log" 2>&1
    rc=$?
    set -e
    cat "$log"
    return "$rc"
}

step_failed() {
    label=$1
    printf 'niceforge-hosted: %s failed; last log lines:\n' "$label" >&2
    tail -n 40 "$work/logs/$label.log" >&2 2>/dev/null || true
    exit 1
}

( cd "$nf" && run_logged bootstrap pnpm install --frozen-lockfile --filter '!smolrunners-web' --store-dir "$store" ) || step_failed bootstrap
( cd "$nf" && run_logged forge-build pnpm exec tsc -b apps/forge ) || step_failed forge-build
( cd "$nf" && run_logged forge-assets node scripts/check-ghostty-vt.mjs ) || step_failed forge-assets
( cd "$nf" && run_logged web-build pnpm --filter niceforge-web exec vite build --logLevel warn ) || step_failed web-build
( cd "$nf" && run_logged controller-build pnpm exec tsc -b apps/controller ) || step_failed controller-build

# ---- hosted suite --------------------------------------------------------

set +e
( cd "$nf" && run_logged hosted pnpm exec vitest run -c vitest.forge-hosted.config.ts "$@" )
rc=$?
set -e

log=$work/logs/hosted.log
plain=$work/logs/hosted.plain.log
esc=$(printf '\033')
sed "s/${esc}\\[[0-9;]*m//g" "$log" > "$plain" 2>/dev/null || cp "$log" "$plain" || :
files=$(awk '/^[[:space:]]*Test Files[[:space:]]/ { line = $0 } END { sub(/^[[:space:]]+/, "", line); print line }' "$plain")
tests=$(awk '/^[[:space:]]*Tests[[:space:]]/ { line = $0 } END { sub(/^[[:space:]]+/, "", line); print line }' "$plain")
if [ "$rc" -eq 0 ]; then
    printf 'niceforge hosted xgit: PASS\n'
else
    printf 'niceforge hosted xgit: FAIL (vitest exit %s)\n' "$rc"
fi
[ -n "$files" ] && printf 'niceforge hosted xgit: %s\n' "$files"
[ -n "$tests" ] && printf 'niceforge hosted xgit: %s\n' "$tests"
printf 'niceforge hosted xgit: pinned git release and archives under %s; log %s\n' "$nf/.work/git-host-downloads" "$log"
exit "$rc"
