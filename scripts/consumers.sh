#!/bin/sh
# Replay representative usr, Niceforge and Laputa workflows against an xgit prefix
# in disposable clones at pinned revisions.
#
# Usage:
#   sh scripts/consumers.sh XGIT_PREFIX USR_REPO USR_REV NICEFORGE_REPO NICEFORGE_REV \
#       LAPUTA_REPO LAPUTA_REV [XSH_REPO]
#
# XGIT_PREFIX is the staged layout (target/prefix) whose bin/git is xgit. The harness
# copies it to the work directory and stages share/git-core/templates when absent
# (from XGIT_TEMPLATES, or the xgit shared oracle tree), so git init creates the
# files an installed Git layout carries. Set CONSUMERS_STRICT_PREFIX=1 to test the
# prefix exactly as staged.
#
# Every workflow runs with PATH starting at the harness prefix, then a scrub bin
# holding only the non-git tools the harness needs (node, pnpm, python3, jaq, rg),
# then the system directories. HOME, XDG directories and ~/.local/bin are excluded
# so usr's sh shim cannot reset PATH to a host Git. GIT_TRACE=1 is set where the
# workflow runs git from a shell so the log proves xgit handled the commands.
#
# Environment:
#   CONSUMERS_WORK          work directory (default .work/tmp/consumers in this repo)
#   CONSUMERS_ONLY          comma-separated workflow names or consumer prefixes
#   CONSUMERS_STRICT_PREFIX skip staging templates into the run prefix
#   USR_XSH_CACHE           usr pinned XSH runtime cache (default ~/.cache/usr-xsh)
#   XGIT_TEMPLATES          templates directory for the run prefix
#   NICEFORGE_PNPM_STORE    pnpm store for the Niceforge copy
#   LAPUTA_XSH_ROOT         xsh source tree carrying core/ (default sibling ../xsh)
#   SSH_PORT                loopback port for the sshd fixture (default 2298)
#
# The script writes logs under WORK/logs and a TSV under WORK/summary.tsv, prints
# one PASS/FAIL/SKIP line per workflow, and exits nonzero when a workflow fails.
set -eu

usage() {
    printf '%s\n' 'usage: sh scripts/consumers.sh XGIT_PREFIX USR_REPO USR_REV NICEFORGE_REPO NICEFORGE_REV LAPUTA_REPO LAPUTA_REV [XSH_REPO]' >&2
    exit 2
}

[ "$#" -ge 7 ] || usage
[ "$#" -le 8 ] || usage

xgit_prefix_src=$1
usr_repo=$2
usr_rev=$3
nf_repo=$4
nf_rev=$5
lp_repo=$6
lp_rev=$7
xsh_repo=${8:-${LAPUTA_XSH_ROOT:-}}

root=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd -P)
work=${CONSUMERS_WORK:-$root/.work/tmp/consumers}
host_git=$(command -v git)

[ -x "$xgit_prefix_src/bin/git" ] || { printf 'consumers: %s/bin/git is not executable\n' "$xgit_prefix_src" >&2; exit 2; }
case $("$xgit_prefix_src/bin/git" --version) in
    *'(xgit '*) ;;
    *) printf 'consumers: %s/bin/git is not xgit\n' "$xgit_prefix_src" >&2; exit 2 ;;
esac
for repo in "$usr_repo" "$nf_repo" "$lp_repo"; do
    [ -d "$repo/.git" ] || { printf 'consumers: %s is not a git repository\n' "$repo" >&2; exit 2; }
done

mkdir -p "$work/logs" "$work/home" "$work/bin" \
    "$work/tmp/usr-pre-push" "$work/tmp/usr-owned-git-hook" "$work/tmp/usr-worktree-retire" \
    "$work/tmp/usr-ci-campaign" "$work/tmp/usr-sync" "$work/tmp/usr-swarm" "$work/tmp/usr-bridge" \
    "$work/tmp/niceforge" "$work/tmp/laputa-host-tools" "$work/tmp/laputa-test" "$work/tmp/ssh"
rm -f "${work:?}/bin"/*
# Non-git host tools the workflows need; no other git may enter the scrub PATH.
for tool in node pnpm python3 jaq rg; do
    found=$(PATH="${PATH:-/usr/bin:/bin}" command -v "$tool" 2>/dev/null || true)
    case $found in
        ''|*/git|*/git-*) continue ;;
    esac
    ln -sf "$found" "$work/bin/$tool"
done

# Stage a run prefix: xgit plus the shared templates an installed relocatable Git
# carries. scripts/prefix.sh omits share/git-core/templates; see docs/g6-consumers.md.
run_prefix=$work/xgit-prefix
rm -rf "$run_prefix"
cp -R "$xgit_prefix_src" "$run_prefix"
if [ ! -d "$run_prefix/share/git-core/templates" ] && [ "${CONSUMERS_STRICT_PREFIX:-0}" != 1 ]; then
    templates=${XGIT_TEMPLATES:-}
    if [ -z "$templates" ]; then
        common=$("$host_git" -C "$root" rev-parse --git-common-dir 2>/dev/null || true)
        case $common in
            '') ;;
            /*) ;;
            *) common=$root/$common ;;
        esac
        candidate=$(dirname -- "$common")/.work/src/git/templates
        [ -d "$candidate" ] && templates=$candidate
    fi
    if [ -n "$templates" ] && [ -d "$templates" ]; then
        mkdir -p "$run_prefix/share/git-core"
        cp -R "$templates" "$run_prefix/share/git-core/templates"
    fi
fi
xgit_version=$("$run_prefix/bin/git" --version)
base_path=$run_prefix/bin:$work/bin:/usr/bin:/bin:/usr/sbin:/sbin

real_home=${HOME:-$work/home}
if [ -n "${USR_XSH_CACHE:-}" ]; then
    xsh_cache=$USR_XSH_CACHE
elif [ -d "${XDG_CACHE_HOME:-$real_home/.cache}/usr-xsh" ]; then
    xsh_cache=${XDG_CACHE_HOME:-$real_home/.cache}/usr-xsh
else
    xsh_cache=$work/home/.cache/usr-xsh
fi
mkdir -p "$work/home/.cache"

printf 'consumers: xgit=%s\n' "$xgit_version"
printf 'consumers: work=%s\n' "$work"
printf 'consumers: usr=%s@%s\n' "$usr_repo" "$usr_rev"
printf 'consumers: niceforge=%s@%s\n' "$nf_repo" "$nf_rev"
printf 'consumers: laputa=%s@%s\n' "$lp_repo" "$lp_rev"
if [ -d "$run_prefix/share/git-core/templates" ]; then
    printf 'consumers: run prefix carries share/git-core/templates\n'
else
    printf 'consumers: WARNING: run prefix has no share/git-core/templates\n'
fi

ensure_copy() {
    dest=$work/$1
    repo=$2
    rev=$3
    if [ ! -d "$dest/.git" ]; then
        rm -rf "$dest"
        "$host_git" clone -q --no-hardlinks "$repo" "$dest" || return 1
        "$host_git" -C "$dest" checkout -q "$rev" || return 1
    else
        cur=$("$host_git" -C "$dest" rev-parse HEAD 2>/dev/null || true)
        if [ "$cur" != "$rev" ]; then
            printf 'consumers: %s is at %s, expected %s; remove it to re-clone\n' "$dest" "$cur" "$rev" >&2
            return 1
        fi
        "$host_git" -C "$dest" reset -q --hard "$rev" || return 1
        "$host_git" -C "$dest" clean -q -fd || return 1
    fi
}

summary=$work/summary.tsv
: > "$summary"
record() {
    printf '%s\t%s\t%s\n' "$1" "$2" "${3:-}" >> "$summary"
    if [ -n "${3:-}" ]; then
        printf '%-4s %s (%s)\n' "$1" "$2" "$3"
    else
        printf '%-4s %s\n' "$1" "$2"
    fi
}

log=
case_name=
run_case() {
    case_name=$1
    shift
    if ! want "$case_name"; then
        return 0
    fi
    log=$work/logs/$case_name.log
    mkdir -p "$(dirname -- "$log")"
    set +e
    "$@" > "$log" 2>&1
    rc=$?
    set -e
    if [ "$rc" -eq 0 ]; then
        record PASS "$case_name" ""
    elif [ "$rc" -eq 77 ]; then
        record SKIP "$case_name" "see logs/$case_name.log"
    else
        record FAIL "$case_name" "see logs/$case_name.log"
    fi
}

want() {
    [ -z "${CONSUMERS_ONLY:-}" ] && return 0
    rest=$CONSUMERS_ONLY,
    while [ -n "$rest" ]; do
        pat=${rest%%,*}
        rest=${rest#*,}
        [ -z "$pat" ] && continue
        case $1 in
            "$pat"|"$pat"/*) return 0 ;;
        esac
    done
    return 1
}

want_consumer() {
    [ -z "${CONSUMERS_ONLY:-}" ] && return 0
    rest=$CONSUMERS_ONLY,
    while [ -n "$rest" ]; do
        pat=${rest%%,*}
        rest=${rest#*,}
        [ -z "$pat" ] && continue
        case $pat in
            "$1"|"$1"/*) return 0 ;;
        esac
    done
    return 1
}

# ---- usr ---------------------------------------------------------------

usr_prepush() {
    ( cd "$work/usr" && env -i HOME="$work/home" PATH="$base_path" TMPDIR="$work/tmp/usr-pre-push" \
        SYNC_XSH_CACHE="$xsh_cache" GIT_TRACE=1 /bin/sh .githooks/pre-push-test.sh ) || return 1
    grep -q 'testing finished' "$log" || return 1
    grep -q 'main\.rs:' "$log" || return 1
    if grep -q 'git\.c:' "$log"; then
        return 1
    fi
    ! grep -q '^FAIL' "$log"
}

usr_owned_git_hook() {
    ( cd "$work/usr" && env -i HOME="$work/home" PATH="$base_path" TMPDIR="$work/tmp/usr-owned-git-hook" \
        SYNC_XSH_CACHE="$xsh_cache" /bin/sh dotfiles/xsh-test.sh owned-git-hook ) || return 1
    grep -q 'PASS every-owned-remote-form-is-checked' "$log" || return 1
    ! grep -q '^FAIL' "$log"
}

usr_worktree_retire() {
    ( cd "$work/usr" && env -i HOME="$work/home" PATH="$base_path" TMPDIR="$work/tmp/usr-worktree-retire" \
        SYNC_XSH_CACHE="$xsh_cache" /bin/sh dotfiles/xsh-test.sh worktree-retire ) || return 1
    grep -q '47 cases passed' "$log" || return 1
    ! grep -q '^FAIL' "$log"
}

usr_ci_campaign() {
    ( cd "$work/usr" && env -i HOME="$work/home" PATH="$base_path" TMPDIR="$work/tmp/usr-ci-campaign" \
        SYNC_XSH_CACHE="$xsh_cache" /bin/sh tools/ci-campaign/tests/test.sh ) || return 1
    grep -q 'collect: ok' "$log" || return 1
    ! grep -q 'FAIL' "$log"
}

usr_sync_ownership() {
    ( cd "$work/usr" && env -i HOME="$work/home" PATH="$base_path" TMPDIR="$work/tmp/usr-sync" \
        SYNC_XSH_CACHE="$xsh_cache" /bin/sh tools/sync/run-xsh.sh test_xsh_ownership ) || return 1
    grep -q '16 cases passed' "$log" || return 1
    ! grep -q '^FAIL' "$log"
}

usr_sync_fleet() {
    ( cd "$work/usr" && env -i HOME="$work/home" PATH="$base_path" TMPDIR="$work/tmp/usr-sync" \
        SYNC_XSH_CACHE="$xsh_cache" /bin/sh tools/sync/run-xsh.sh test_xsh_fleet ) || return 1
    ! grep -q '^FAIL' "$log"
}

usr_swarm_untrusted() {
    ( cd "$work/usr" && env -i HOME="$work/home" PATH="$base_path" TMPDIR="$work/tmp/usr-swarm" \
        /bin/sh tools/swarm/tests/test.sh untrusted ) || return 1
    grep -q 'swarm against an untrusted environment: ok' "$log" || return 1
    ! grep -q '^FAIL' "$log"
}

usr_bridge_node() {
    mkdir -p "$work/tmp/usr-bridge" "$work/bridge-home"
    ( cd "$work/usr" && env -i HOME="$work/bridge-home" PATH="$base_path" TMPDIR="$work/tmp/usr-bridge" \
        USR_ADMISSION=off node --test \
        tools/subagent-bridge/test/bridge.test.ts \
        tools/subagent-bridge/test/campaign.test.ts \
        tools/subagent-bridge/test/cli.test.ts \
        tools/subagent-bridge/test/owner.test.ts \
        tools/subagent-bridge/test/worker-env.test.ts \
        tools/subagent-bridge/test/scope.test.ts \
        tools/subagent-bridge/test/worktree-lease.test.ts ) || return 1
    grep -q '^ℹ fail 0' "$log" || return 1
}

# ---- Niceforge ---------------------------------------------------------

niceforge_patch() {
    target=$work/niceforge/apps/forge/src/hosting/trusted-git.ts
    if grep -q 'NICEFORGE_XGIT_PREFIX' "$target"; then
        return 0
    fi
    "$host_git" -C "$work/niceforge" apply "$root/scripts/niceforge-xgit.patch"
}

niceforge_bootstrap() {
    niceforge_patch || return 1
    mkdir -p "$work/tmp/niceforge"
    store=${NICEFORGE_PNPM_STORE:-$work/pnpm-store}
    ( cd "$work/niceforge" && env -i HOME="$work/home" PATH="$work/bin:/usr/bin:/bin:/usr/sbin:/sbin" \
        TMPDIR="$work/tmp/niceforge" pnpm install --frozen-lockfile --filter '!smolrunners-web' \
        --store-dir "$store" ) || return 1
    ( cd "$work/niceforge" && env -i HOME="$work/home" PATH="$work/bin:/usr/bin:/bin:/usr/sbin:/sbin" \
        TMPDIR="$work/tmp/niceforge" pnpm exec tsc -b apps/forge ) || return 1
}

niceforge_forge_git() {
    mkdir -p "$work/tmp/niceforge"
    ( cd "$work/niceforge" && env -i HOME="$work/home" PATH="$work/bin:/usr/bin:/bin:/usr/sbin:/sbin" \
        TMPDIR="$work/tmp/niceforge" NICEFORGE_XGIT_PREFIX="$run_prefix" \
        pnpm exec vitest run -c vitest.forge.config.ts \
        tests/forge/trusted-git.test.ts tests/forge/read.test.ts tests/forge/clone.test.ts \
        tests/forge/many-refs.test.ts tests/forge/push-activity.test.ts tests/forge/spool.test.ts \
        tests/forge/read-http.test.ts tests/forge/github-git.test.ts tests/forge/github-scope.test.ts \
        tests/forge/github-import.test.ts tests/forge/github-repositories.test.ts )
}

# ---- Laputa ------------------------------------------------------------

laputa_host_dir() {
    hostdir=
    for candidate in "$work/laputa/.out/host"/*; do
        if [ -x "$candidate/xsh" ] && [ -x "$candidate/xsht" ]; then
            hostdir=$candidate
            break
        fi
    done
    [ -n "$hostdir" ]
}

laputa_host_tools() {
    ( cd "$work/laputa" && env -i HOME="$work/home" PATH="$work/bin:/usr/bin:/bin:/usr/sbin:/sbin" \
        TMPDIR="$work/tmp/laputa-host-tools" /bin/sh ci/xsh-release fetch ) || return 1
    laputa_host_dir
}

laputa_xsht_test() {
    laputa_host_dir || return 1
    [ -n "$xsh_repo" ] && [ -d "$xsh_repo/core" ] || {
        printf 'laputa: set XSH_REPO (or 8th argument / LAPUTA_XSH_ROOT) to an xsh checkout with core/\n'
        return 77
    }
    file=$1
    ( cd "$work/laputa" && env -i HOME="$work/home" PATH="$base_path" TMPDIR="$work/tmp/laputa-test" \
        XSH_ROOT="$xsh_repo" XSH_HOST="$hostdir/xsh" XSH_MODULE_PATH="$work/laputa:$xsh_repo/core" \
        "$hostdir/xsht" test "$file" ) || return 1
    grep -q 'test result: ok' "$log" || return 1
    ! grep -q ' FAILED$' "$log"
}

laputa_pm_recipes() {
    laputa_xsht_test tests/pm/developer_recipes.xsh
}

laputa_host_inputs() {
    laputa_xsht_test tests/system/asterinas_host_inputs.xsh
}

laputa_proof_rootfs() {
    rootfs=$work/laputa-rootfs
    rm -rf "$rootfs"
    mkdir -p "$rootfs/usr/bin" "$rootfs/usr/libexec/git-core" "$rootfs/usr/share/git-core" \
        "$rootfs/var/lib/xsh-pm/packages/git" "$rootfs/var/tmp" "$rootfs/bin"
    cp -R "$run_prefix/bin/." "$rootfs/usr/bin/"
    cp -R "$run_prefix/libexec/git-core/." "$rootfs/usr/libexec/git-core/"
    if [ -d "$run_prefix/share/git-core" ]; then
        cp -R "$run_prefix/share/git-core/." "$rootfs/usr/share/git-core/"
    fi
    [ -e "$rootfs/usr/libexec/git-core/git-remote-http" ] || ln -s git "$rootfs/usr/libexec/git-core/git-remote-http"
    [ -e "$rootfs/usr/bin/git-shell" ] || ln -s git "$rootfs/usr/bin/git-shell"
    [ -e "$rootfs/usr/bin/scalar" ] || ln -s git "$rootfs/usr/bin/scalar"
    printf '{"name":"git","ver":"2.98.0","rel":"1"}\n' > "$rootfs/var/lib/xsh-pm/packages/git/metadata.json"
}

laputa_git_proof_strict() {
    laputa_proof_rootfs || return 1
    laputa_host_dir || return 1
    rootfs=$work/laputa-rootfs
    # packages/git/proof.xsh checks Linux target ELF headers with readelf and pins
    # `git version 2.56.0`; on macOS the ELF check cannot run against a Mach-O xgit.
    os_name=$(uname -s)
    if [ "$os_name" = Darwin ]; then
        printf 'skip: packages/git/proof.xsh checks Linux ELF headers with readelf; host is macOS\n'
        return 77
    fi
    ( cd "$work/laputa" && env -i HOME="$work/home" PATH="$rootfs/usr/bin:/usr/bin:/bin:/usr/sbin:/sbin" \
        XSH_MODULE_PATH="$work/laputa" XSH_HOST="$hostdir/xsh" XSH_PM_PROOF_ROOT="$rootfs" \
        XSH_PM_PROOF_HOST_PATH="/usr/bin:/bin" SHELL="$rootfs/bin/xshi" \
        "$hostdir/xsh" packages/git/proof.xsh -- "$rootfs" )
}

laputa_git_proof_xgit() {
    laputa_proof_rootfs || return 1
    laputa_host_dir || return 1
    rootfs=$work/laputa-rootfs
    ( cd "$work/laputa" && env -i HOME="$work/home" PATH="$rootfs/usr/bin:/usr/bin:/bin:/usr/sbin:/sbin" \
        XSH_MODULE_PATH="$work/laputa" XSH_HOST="$hostdir/xsh" XSH_PM_PROOF_ROOT="$rootfs" \
        XSH_PM_PROOF_HOST_PATH="/usr/bin:/bin" SHELL="$rootfs/bin/xshi" \
        "$hostdir/xsh" "$root/scripts/laputa-git-proof-xgit.xsh" -- "$rootfs" ) || return 1
    grep -q 'git ok: exec path, offline init, commit and clone' "$log" || return 1
    grep -q 'git-version: git version .*(xgit ' "$log"
}

laputa_ssh_fixture() {
    sshd=/usr/sbin/sshd
    keygen=/usr/bin/ssh-keygen
    if [ ! -x "$sshd" ] || [ ! -x "$keygen" ]; then
        printf 'skip: no %s or %s\n' "$sshd" "$keygen"
        return 77
    fi
    d=$work/sshd
    rm -rf "$d"
    mkdir -p "$d/home/.ssh" "$d/run" "$d/srv"
    chmod 700 "$d/home/.ssh"
    "$keygen" -q -t ed25519 -N '' -f "$d/host_key" || return 1
    "$keygen" -q -t ed25519 -N '' -f "$d/home/.ssh/id_ed25519" || return 1
    cp "$d/home/.ssh/id_ed25519.pub" "$d/authorized_keys"
    chmod 600 "$d/authorized_keys"
    port=${SSH_PORT:-2298}
    user=$(id -un)
    cat > "$d/sshd_config" <<EOF
Port $port
ListenAddress 127.0.0.1
HostKey $d/host_key
PidFile $d/run/sshd.pid
AuthorizedKeysFile $d/authorized_keys
StrictModes no
PasswordAuthentication no
KbdInteractiveAuthentication no
UsePAM no
PermitRootLogin no
AllowUsers $user
SetEnv PATH=$run_prefix/bin:/usr/bin:/bin
EOF
    "$sshd" -f "$d/sshd_config" -E "$d/sshd.log" || return 1
    sleep 1
    started=0
    [ -f "$d/run/sshd.pid" ] && started=1
    if [ "$started" -ne 1 ]; then
        return 1
    fi
    stop_sshd() {
        [ -f "$d/run/sshd.pid" ] && kill "$(cat "$d/run/sshd.pid")" 2>/dev/null || true
    }
    : > "$d/known_hosts"
    chmod 600 "$d/known_hosts"
    sshcmd="ssh -F /dev/null -i $d/home/.ssh/id_ed25519 -o IdentitiesOnly=yes -o PreferredAuthentications=publickey -o StrictHostKeyChecking=yes -o UserKnownHostsFile=$d/known_hosts -o BatchMode=yes"
    ssh_run() {
        env -i HOME="$d/home" PATH="$base_path" TMPDIR="$work/tmp/ssh" GIT_SSH_COMMAND="$sshcmd" \
            GIT_AUTHOR_NAME=Drill GIT_AUTHOR_EMAIL=drill@example.invalid \
            GIT_COMMITTER_NAME=Drill GIT_COMMITTER_EMAIL=drill@example.invalid "$@"
    }
    url="ssh://$user@127.0.0.1:$port$d/srv/app.git"
    rc=0
    mkdir -p "$work/tmp/ssh"
    ssh_run git init -q --bare -b main "$d/srv/app.git" || rc=1
    ssh_run git init -q -b main "$d/src" || rc=1
    ( cd "$d/src" && echo seed > README && ssh_run git add README && ssh_run git commit -qm seed ) || rc=1
    # An unknown host key is refused before authentication.
    if ( cd "$d/src" && ssh_run git push -q "$url" main ) > "$d/unknown.log" 2>&1; then
        printf 'unknown host key push unexpectedly succeeded\n'
        rc=1
    fi
    grep -q 'Host key verification failed' "$d/unknown.log" || {
        printf 'unknown host key refusal did not name host key verification\n'
        rc=1
    }
    host_line=$(awk '{print $1" "$2}' "$d/host_key.pub") || {
        printf 'could not read host key\n'
        rc=1
    }
    printf '[127.0.0.1]:%s %s\n' "$port" "$host_line" > "$d/known_hosts"
    ( cd "$d/src" && ssh_run git push -q "$url" main ) > "$d/seed-push.log" 2>&1 || rc=1
    ssh_run git clone -q "$url" "$d/one" > "$d/clone1.log" 2>&1 || rc=1
    [ "$(cat "$d/one/README" 2>/dev/null || true)" = seed ] || rc=1
    ( cd "$d/one" && echo file2 > file && ssh_run git add file && ssh_run git commit -qm addfile && ssh_run git push -q origin HEAD:main ) > "$d/push2.log" 2>&1 || rc=1
    ssh_run git clone -q "$url" "$d/two" > "$d/clone2.log" 2>&1 || rc=1
    [ "$(cat "$d/two/file" 2>/dev/null || true)" = file2 ] || rc=1
    user_line=$(awk '{print $1" "$2}' "$d/home/.ssh/id_ed25519.pub") || {
        printf 'could not read user key\n'
        rc=1
    }
    printf '[127.0.0.1]:%s %s\n' "$port" "$user_line" > "$d/known_hosts"
    if ssh_run git ls-remote "$url" > "$d/changed.log" 2>&1; then
        printf 'changed host key ls-remote unexpectedly succeeded\n'
        rc=1
    fi
    grep -Eq 'REMOTE HOST IDENTIFICATION HAS CHANGED|Host key verification failed' "$d/changed.log" || {
        printf 'changed host key refusal was not reported\n'
        rc=1
    }
    # The sshd-pushed helper symlink triggers xgit auto-maintenance re-dispatch;
    # record the diagnostic without turning the functional check into a crash.
    if grep -q "unknown option \`auto'" "$d/seed-push.log" "$d/push2.log"; then
        printf 'note: receive-pack auto-maintenance printed unknown option `auto (see docs/g6-consumers.md)\n'
    fi
    stop_sshd
    return "$rc"
}

# ---- run ---------------------------------------------------------------

if want_consumer usr; then
    ensure_copy usr "$usr_repo" "$usr_rev"
    run_case usr/pre-push usr_prepush
    run_case usr/owned-git-hook usr_owned_git_hook
    run_case usr/worktree-retire usr_worktree_retire
    run_case usr/ci-campaign usr_ci_campaign
    run_case usr/sync-ownership usr_sync_ownership
    run_case usr/sync-fleet usr_sync_fleet
    run_case usr/swarm-untrusted usr_swarm_untrusted
    run_case usr/bridge-node usr_bridge_node
fi
if want_consumer niceforge; then
    ensure_copy niceforge "$nf_repo" "$nf_rev"
    run_case niceforge/bootstrap niceforge_bootstrap
    run_case niceforge/forge-git niceforge_forge_git
fi
if want_consumer laputa; then
    ensure_copy laputa "$lp_repo" "$lp_rev"
    run_case laputa/host-tools laputa_host_tools
    run_case laputa/pm-recipes laputa_pm_recipes
    run_case laputa/host-inputs laputa_host_inputs
    run_case laputa/git-proof-strict laputa_git_proof_strict
    run_case laputa/git-proof-xgit laputa_git_proof_xgit
    run_case laputa/ssh-fixture laputa_ssh_fixture
fi

pass=$(awk -F '\t' '$1 == "PASS" { n++ } END { print n + 0 }' "$summary")
fail=$(awk -F '\t' '$1 == "FAIL" { n++ } END { print n + 0 }' "$summary")
skip=$(awk -F '\t' '$1 == "SKIP" { n++ } END { print n + 0 }' "$summary")
printf 'consumers: %s passed, %s failed, %s skipped; summary %s\n' "$pass" "$fail" "$skip" "$summary"
[ "$fail" -eq 0 ]
