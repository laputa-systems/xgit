#!/bin/sh
# Verifies one target's packaged release assets and the runtime contract of the extracted
# prefix. Full mode checks SHA256SUMS and the manifest, inspects the archive members,
# extracts the archive under an arbitrary temporary directory and runs the layout, identity
# and lifecycle checks with a PATH that cannot reach another Git. Prefix mode runs the same
# checks on an already extracted prefix.
# Usage: sh scripts/verify-archive.sh <out_dir> <triple>
#        sh scripts/verify-archive.sh --prefix <prefix_dir> <triple> <expected_version>
set -eu

usage() {
	echo "usage: sh scripts/verify-archive.sh <out_dir> <triple>" >&2
	echo "       sh scripts/verify-archive.sh --prefix <prefix_dir> <triple> <expected_version>" >&2
	exit 2
}

fail() {
	echo "verify: $1" >&2
	exit 1
}

verify_work=
cleanup() {
	[ -z "$verify_work" ] || rm -rf "$verify_work"
}
trap cleanup EXIT HUP INT TERM

sha256_file() {
	if command -v sha256sum >/dev/null 2>&1; then
		sha256sum "$1" | awk '{ print $1 }'
	else
		shasum -a 256 "$1" | awk '{ print $1 }'
	fi
}

check_link() {
	test -L "$1" || fail "$1 is not a symlink"
	cl_target=$(readlink "$1")
	test "$cl_target" = "$2" || fail "$1 links to $cl_target, want $2"
}

verify_members() {
	vm_archive=$1
	vm_members=$(tar -tJf "$vm_archive") || fail "cannot list $vm_archive"
	vm_top=$(printf '%s\n' "$vm_members" | cut -d/ -f1 | LC_ALL=C sort -u)
	test "$vm_top" = "$(printf 'bin\nlibexec\nshare')" || fail "$vm_archive has unexpected top-level entries: $vm_top"
	for vm_required in \
		bin/git bin/git-receive-pack bin/git-upload-archive bin/git-upload-pack bin/git-shell bin/scalar \
		libexec/git-core/git libexec/git-core/scalar \
		libexec/git-core/git-upload-pack libexec/git-core/git-receive-pack \
		libexec/git-core/git-upload-archive libexec/git-core/git-submodule--helper \
		libexec/git-core/git-sh-i18n--envsubst libexec/git-core/git-http-backend \
		libexec/git-core/git-remote-http libexec/git-core/git-remote-https \
		libexec/git-core/git-merge-octopus libexec/git-core/git-merge-resolve \
		libexec/git-core/git-merge-one-file libexec/git-core/git-shell \
		libexec/git-core/git-submodule libexec/git-core/git-sh-setup \
		libexec/git-core/git-sh-i18n libexec/git-core/git-mergetool--lib \
		share/git-core/templates/hooks share/git-core/templates/info/exclude \
		share/git-core/templates/description; do
		printf '%s\n' "$vm_members" | grep -Fx -e "$vm_required" -e "$vm_required/" >/dev/null \
			|| fail "$vm_archive is missing $vm_required"
	done
	for vm_forbidden in git-cvsserver git-lfs git-filter-repo git-remote-ftp git-remote-ftps git-http-push; do
		if printf '%s\n' "$vm_members" | grep -F "$vm_forbidden" >/dev/null; then
			fail "$vm_archive contains forbidden $vm_forbidden"
		fi
	done
}

check_binary() {
	cb_binary=$1
	cb_triple=$2
	case "$cb_triple" in
	*-apple-darwin)
		if command -v otool >/dev/null 2>&1; then
			cb_libs=$(otool -L "$cb_binary" | sed '1d' | awk '$1 !~ /^\/(usr\/lib|System\/Library)\// { print $1 }')
			test -z "$cb_libs" || fail "$cb_binary links non-system libraries: $cb_libs"
			otool -hv "$cb_binary" | grep -q ARM64 || fail "$cb_binary is not arm64"
			otool -hv "$cb_binary" | grep -q PIE || fail "$cb_binary is not PIE"
			# Rust links arm64 macOS with a minimum of 11.0; the binary reports the actual value
			# instead of importing git-build's own 15.0 deployment target.
			cb_minos=$(otool -l "$cb_binary" | awk '/LC_BUILD_VERSION/{found=1} found && /minos/{print $2; exit}')
			test -n "$cb_minos" || fail "$cb_binary has no LC_BUILD_VERSION minos"
			cb_major=${cb_minos%%.*}
			[ "$cb_major" -ge 11 ] 2>/dev/null || fail "$cb_binary minos $cb_minos is below the 11.0 floor"
			echo "verify: Mach-O minos $cb_minos" >&2
		else
			echo "verify: skipping Mach-O audit (otool is unavailable)" >&2
		fi
		if command -v codesign >/dev/null 2>&1; then
			codesign -v "$cb_binary" 2>/dev/null || fail "$cb_binary signature is invalid"
		fi
		;;
	*-linux-musl)
		cb_elf=
		if command -v readelf >/dev/null 2>&1; then
			cb_elf=readelf
		elif command -v llvm-readelf >/dev/null 2>&1; then
			cb_elf=llvm-readelf
		fi
		if [ -n "$cb_elf" ]; then
			cb_headers=$($cb_elf -lW "$cb_binary")
			case "$cb_headers" in *INTERP*) fail "$cb_binary has PT_INTERP, want static" ;; esac
			cb_dynamic=$($cb_elf -dW "$cb_binary" 2>/dev/null || true)
			case "$cb_dynamic" in *NEEDED*) fail "$cb_binary has DT_NEEDED, want static" ;; esac
			cb_header=$($cb_elf -h "$cb_binary")
			cb_type=$(printf '%s\n' "$cb_header" | sed -n 's/^ *Type: *//p')
			case "$cb_type" in DYN*) ;; *) fail "$cb_binary has ELF type $cb_type, want DYN (static PIE)" ;; esac
			cb_machine=$(printf '%s\n' "$cb_header" | sed -n 's/^ *Machine: *//p')
			case "$cb_triple:$cb_machine" in
			x86_64-unknown-linux-musl:"Advanced Micro Devices X86-64") ;;
			aarch64-unknown-linux-musl:AArch64) ;;
			*) fail "$cb_binary has ELF machine $cb_machine, which does not match $cb_triple" ;;
			esac
			case "$cb_headers" in *GNU_RELRO*) ;; *) fail "$cb_binary has no GNU_RELRO" ;; esac
			cb_stack=$(printf '%s\n' "$cb_headers" | awk '$1 == "GNU_STACK" { print $(NF-1)$NF }')
			case "$cb_stack" in *E*) fail "$cb_binary has an executable stack ($cb_stack)" ;; esac
			if printf '%s\n' "$cb_headers" | awk '$1 == "LOAD" { flags = ""; for (i = 7; i < NF; i++) flags = flags $i; if (flags ~ /W/ && flags ~ /E/) found = 1 } END { exit !found }'; then
				fail "$cb_binary has a W+X LOAD segment"
			fi
			case "$cb_dynamic" in *TEXTREL*) fail "$cb_binary has text relocations" ;; esac
			cb_versions=$($cb_elf -VW "$cb_binary" 2>/dev/null || true)
			case "$cb_versions" in *GLIBC*) fail "$cb_binary references glibc" ;; esac
		elif command -v objdump >/dev/null 2>&1; then
			cb_headers=$(objdump -p "$cb_binary" 2>/dev/null || true)
			case "$cb_headers" in
			*INTERP*) fail "$cb_binary has PT_INTERP, want static" ;;
			*NEEDED*) fail "$cb_binary has DT_NEEDED, want static" ;;
			esac
		else
			echo "verify: skipping ELF audit (readelf, llvm-readelf and objdump are unavailable)" >&2
		fi
		;;
	esac
}

scrub_git() {
	env -i PATH="$vp_prefix/bin" HOME="$vp_home" TMPDIR="$vp_tmp" \
		GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null \
		GIT_TERMINAL_PROMPT=0 LC_ALL=C TZ=UTC \
		"$vp_bin" "$@"
}

run_in() {
	ri_dir=$1
	ri_description=$2
	shift 2
	: >"$vp_dir/step.out"
	: >"$vp_dir/step.err"
	if ! (cd "$ri_dir" && "$@") >"$vp_dir/step.out" 2>"$vp_dir/step.err"; then
		cat "$vp_dir/step.err" >&2
		fail "$ri_description"
	fi
	cat "$vp_dir/step.err" >>"$vp_stderr"
}

verify_prefix() {
	vp_prefix=$1
	vp_triple=$2
	vp_expected=$3
	vp_bin=$vp_prefix/bin/git
	vp_dir=$verify_work/smoke
	vp_home=$vp_dir/home
	vp_tmp=$vp_dir/tmp
	vp_stderr=$vp_dir/stderr.log

	test -f "$vp_bin" || fail "$vp_bin is missing"
	test -x "$vp_bin" || fail "$vp_bin is not executable"
	test ! -L "$vp_bin" || fail "$vp_bin must be the binary, not a symlink"
	for name in git-receive-pack git-upload-archive git-upload-pack git-shell scalar; do
		check_link "$vp_prefix/bin/$name" git
	done
	check_link "$vp_prefix/libexec/git-core/git" ../../bin/git
	check_link "$vp_prefix/libexec/git-core/scalar" ../../bin/scalar
	for helper in git-receive-pack git-upload-archive git-upload-pack git-submodule--helper \
		git-sh-i18n--envsubst git-http-backend git-merge-octopus git-merge-one-file \
		git-merge-resolve git-remote-http git-remote-https git-shell git-submodule; do
		check_link "$vp_prefix/libexec/git-core/$helper" git
	done
	for library in git-sh-i18n git-sh-setup git-mergetool--lib; do
		test -s "$vp_prefix/libexec/git-core/$library" || fail "$vp_prefix/libexec/git-core/$library is missing"
		test ! -L "$vp_prefix/libexec/git-core/$library" || fail "$library must be a file"
	done
	test -d "$vp_prefix/share/git-core/templates/hooks" || fail "packaged templates have no hooks directory"
	test -s "$vp_prefix/share/git-core/templates/description" || fail "packaged templates have no description"
	test -s "$vp_prefix/share/git-core/templates/info/exclude" || fail "packaged templates have no info/exclude"
	( set -- "$vp_prefix/share/git-core/templates/hooks/"*.sample; test -f "$1" ) \
		|| fail "packaged templates have no sample hooks"
	for forbidden in git-cvsserver git-lfs git-filter-repo git-remote-ftp git-remote-ftps git-http-push; do
		test ! -e "$vp_prefix/bin/$forbidden" || fail "$vp_prefix/bin/$forbidden must be absent"
		test ! -e "$vp_prefix/libexec/git-core/$forbidden" || fail "$vp_prefix/libexec/git-core/$forbidden must be absent"
	done

	check_binary "$vp_bin" "$vp_triple"

	rm -rf "$vp_dir"
	mkdir -p "$vp_home" "$vp_tmp"
	: >"$vp_stderr"

	# Scrubbed PATH: only the packaged bin directory, and every Git executable in it is the
	# packaged binary or a symlink to it.
	vp_resolved=$(env -i PATH="$vp_prefix/bin" HOME="$vp_home" /bin/sh -c 'command -v git')
	test "$vp_resolved" = "$vp_bin" || fail "scrubbed PATH resolves git to $vp_resolved, want $vp_bin"
	for tool in git-upload-pack git-receive-pack git-upload-archive scalar; do
		vp_resolved=$(env -i PATH="$vp_prefix/bin" HOME="$vp_home" /bin/sh -c "command -v $tool")
		test "$vp_resolved" = "$vp_prefix/bin/$tool" \
			|| fail "scrubbed PATH resolves $tool to ${vp_resolved:-nothing}"
	done
	for entry in "$vp_prefix/bin"/*; do
		name=${entry##*/}
		case "$name" in
		git) test ! -L "$entry" || fail "$entry must be the binary" ;;
		git-* | scalar)
			check_link "$entry" git
			;;
		*) fail "$vp_prefix/bin contains an unexpected entry: $name" ;;
		esac
	done

	# Identity, --exec-path and --list-cmds=implemented.
	vp_output=$(scrub_git --version 2>"$vp_dir/version.err") || fail "--version failed"
	test "$vp_output" = "$vp_expected" || fail "--version reported '$vp_output', want '$vp_expected'"
	test ! -s "$vp_dir/version.err" || fail "--version wrote to stderr"
	vp_output=$(scrub_git -v 2>"$vp_dir/version.err") || fail "-v failed"
	test "$vp_output" = "$vp_expected" || fail "-v reported '$vp_output', want '$vp_expected'"
	case "$vp_output" in *'(xgit '*) ;; *) fail "version does not name xgit: $vp_output" ;; esac

	vp_exec=$(scrub_git --exec-path) || fail "--exec-path failed"
	vp_exec_phys=$(CDPATH= cd -- "$vp_exec" 2>/dev/null && pwd -P) \
		|| fail "--exec-path $vp_exec is not a directory"
	vp_want_phys=$(CDPATH= cd -- "$vp_prefix/libexec/git-core" && pwd -P)
	test "$vp_exec_phys" = "$vp_want_phys" || fail "--exec-path is $vp_exec, want $vp_prefix/libexec/git-core"

	vp_cmds=$(scrub_git --list-cmds=implemented) || fail "--list-cmds=implemented failed"
	for vp_command in init add commit log branch worktree clone fetch push upload-pack receive-pack \
		archive upload-archive upload-archive--writer scalar version http-backend remote-http \
		remote-https shell submodule submodule--helper sh-i18n--envsubst merge-octopus \
		merge-resolve merge-one-file; do
		printf '%s\n' "$vp_cmds" | grep -Fx "$vp_command" >/dev/null \
			|| fail "--list-cmds=implemented lacks $vp_command"
	done

	# Invocation through a symlink in an unrelated directory keeps the prefix layout.
	mkdir -p "$vp_dir/links"
	vp_link=$vp_dir/links/git
	ln -s "$vp_bin" "$vp_link"
	vp_output=$(env -i PATH="$vp_prefix/bin" HOME="$vp_home" TMPDIR="$vp_tmp" \
		GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null "$vp_link" --version)
	test "$vp_output" = "$vp_expected" || fail "symlinked git --version reported '$vp_output'"
	vp_exec=$(env -i PATH="$vp_prefix/bin" HOME="$vp_home" TMPDIR="$vp_tmp" \
		GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null "$vp_link" --exec-path)
	vp_exec_phys=$(CDPATH= cd -- "$vp_exec" 2>/dev/null && pwd -P) \
		|| fail "symlinked git --exec-path $vp_exec is not a directory"
	test "$vp_exec_phys" = "$vp_want_phys" || fail "symlinked git --exec-path is $vp_exec"
	mkdir -p "$vp_dir/symlink-repo"
	run_in "$vp_dir/symlink-repo" "symlinked init" \
		env -i PATH="$vp_prefix/bin" HOME="$vp_home" TMPDIR="$vp_tmp" GIT_CONFIG_NOSYSTEM=1 \
		GIT_CONFIG_GLOBAL=/dev/null LC_ALL=C TZ=UTC "$vp_link" init -q
	test -f "$vp_dir/symlink-repo/.git/hooks/pre-commit.sample" \
		|| fail "symlinked init did not populate hooks from the packaged templates"

	# Smoke lifecycle with PATH that reaches no other Git.
	mkdir -p "$vp_dir/repo" "$vp_dir/remote.git"
	run_in "$vp_dir/repo" "init" scrub_git init -q
	test -f "$vp_dir/repo/.git/hooks/pre-commit.sample" \
		|| fail "init did not copy sample hooks from the packaged templates"
	test -f "$vp_dir/repo/.git/info/exclude" || fail "init did not populate info/exclude"
	run_in "$vp_dir/repo" "config user.name" scrub_git config user.name "xgit verify"
	run_in "$vp_dir/repo" "config user.email" scrub_git config user.email "xgit@example.invalid"
	printf 'hello\n' >"$vp_dir/repo/hello.txt"
	run_in "$vp_dir/repo" "add" scrub_git add hello.txt
	run_in "$vp_dir/repo" "commit" scrub_git commit -q -m initial
	run_in "$vp_dir/repo" "log" scrub_git log --oneline
	grep -q initial "$vp_dir/step.out" || fail "log did not list the commit"
	run_in "$vp_dir/repo" "branch" scrub_git branch topic
	run_in "$vp_dir/repo" "branch list" scrub_git branch --list
	grep -q topic "$vp_dir/step.out" || fail "branch list lacks topic"
	run_in "$vp_dir/repo" "worktree add" scrub_git worktree add -q "$vp_dir/wt-topic" topic
	test -f "$vp_dir/wt-topic/hello.txt" || fail "worktree add did not check out the branch"
	run_in "$vp_dir/repo" "worktree list" scrub_git worktree list
	grep -q wt-topic "$vp_dir/step.out" || fail "worktree list lacks the added worktree"

	run_in "$vp_dir/remote.git" "init bare remote" scrub_git init -q --bare
	run_in "$vp_dir/repo" "remote add" scrub_git remote add origin "$vp_dir/remote.git"
	run_in "$vp_dir/repo" "push to bare remote" scrub_git push -q origin HEAD:refs/heads/main
	run_in "$vp_dir/remote.git" "bare remote HEAD" scrub_git symbolic-ref HEAD refs/heads/main
	run_in "$vp_dir" "clone" scrub_git clone -q "$vp_dir/remote.git" "$vp_dir/clone"
	test -f "$vp_dir/clone/hello.txt" || fail "clone did not check out hello.txt"
	run_in "$vp_dir/clone" "clone config user.name" scrub_git config user.name "xgit verify"
	run_in "$vp_dir/clone" "clone config user.email" scrub_git config user.email "xgit@example.invalid"
	printf 'second\n' >>"$vp_dir/clone/hello.txt"
	run_in "$vp_dir/clone" "clone add" scrub_git add hello.txt
	run_in "$vp_dir/clone" "clone commit" scrub_git commit -q -m second
	run_in "$vp_dir/clone" "clone rev-parse" scrub_git rev-parse HEAD
	vp_head=$(cat "$vp_dir/step.out")
	printf '%s\n' "$vp_head" | grep -Eq '^[0-9a-f]{40}$' || fail "clone rev-parse returned '$vp_head'"
	run_in "$vp_dir/clone" "push from clone" scrub_git push -q origin HEAD:refs/heads/main
	run_in "$vp_dir/repo" "fetch from bare remote" scrub_git fetch -q origin
	run_in "$vp_dir/repo" "rev-parse fetched ref" scrub_git rev-parse origin/main
	grep -Fx "$vp_head" "$vp_dir/step.out" >/dev/null || fail "fetch did not update origin/main to $vp_head"

	run_in "$vp_dir/repo" "archive" scrub_git archive --format=tar HEAD -o "$vp_dir/archive.tar"
	test -s "$vp_dir/archive.tar" || fail "git archive produced no data"
	grep -a -q hello.txt "$vp_dir/archive.tar" || fail "git archive lacks hello.txt"
	run_in "$vp_dir/repo" "archive --list" scrub_git archive --list
	grep -q tar "$vp_dir/step.out" || fail "git archive --list lacks tar"

	# Exercise the packaged upload-archive helper over an ssh-shaped transport. The fake ssh
	# runs the requested remote command with the packaged helpers first on PATH.
	cat >"$vp_dir/ssh" <<'EOF'
#!/bin/sh
eval "exec $2"
EOF
	chmod 755 "$vp_dir/ssh"
	if ! env -i PATH="$vp_prefix/bin" HOME="$vp_home" TMPDIR="$vp_tmp" \
		GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_TERMINAL_PROMPT=0 LC_ALL=C TZ=UTC \
		GIT_SSH_COMMAND="$vp_dir/ssh" GIT_SSH_VARIANT=simple \
		"$vp_bin" archive --remote="ssh://fixture$vp_dir/remote.git" --format=tar HEAD \
		>"$vp_dir/remote-archive.tar" 2>"$vp_dir/remote-archive.err"; then
		cat "$vp_dir/remote-archive.err" >&2
		fail "archive --remote through the packaged upload-archive helper failed"
	fi
	cat "$vp_dir/remote-archive.err" >>"$vp_stderr"
	test -s "$vp_dir/remote-archive.tar" || fail "remote archive produced no data"
	grep -a -q hello.txt "$vp_dir/remote-archive.tar" || fail "remote archive lacks hello.txt"

	if grep -Eq -e 'cannot handle .* as a builtin' -e 'remote helper' -e 'failed to run command' \
		-e 'No such file or directory' -e 'templates not found' -e 'is not a git command' \
		-e 'Exec format error' "$vp_stderr"; then
		cat "$vp_stderr" >&2
		fail "smoke run reported a missing helper or template error"
	fi
}

if [ "${1-}" = --prefix ]; then
	[ "$#" -eq 4 ] || usage
	prefix_arg=$(CDPATH= cd -- "$2" 2>/dev/null && pwd -P) || fail "$2 is missing"
	verify_work=$(CDPATH= cd -- "$(mktemp -d "${TMPDIR:-/tmp}/xgit-verify.XXXXXX")" && pwd -P)
	verify_prefix "$prefix_arg" "$3" "$4"
	printf 'Verified prefix %s for %s\n' "$prefix_arg" "$3"
	exit 0
fi

[ "$#" -eq 2 ] || usage
out_dir=$1
triple=$2
case "$triple" in
	aarch64-apple-darwin | aarch64-unknown-linux-musl | x86_64-unknown-linux-musl) ;;
	*) fail "unknown triple $triple" ;;
esac
out_dir=$(CDPATH= cd -- "$out_dir" 2>/dev/null && pwd -P) || fail "$out_dir is missing"
script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
repo_root=$(CDPATH= cd -- "$script_dir/.." && pwd -P)

version=$(awk -F'"' '/^\[workspace\.package\]$/ { package = 1 } package && /^version = "/ { print $2; exit }' "$repo_root/Cargo.toml")
compat=$(sed -n 's/^pub const COMPATIBLE_WITH: &str = "\(.*\)";$/\1/p' "$repo_root/crates/xgit-core/src/lib.rs")
[ -n "$version" ] || fail "cannot read the workspace version from Cargo.toml"
[ -n "$compat" ] || fail "cannot read COMPATIBLE_WITH from crates/xgit-core/src/lib.rs"
expected="git version $compat (xgit $version)"

archive="$out_dir/xgit-$version-$triple.tar.xz"
manifest="$out_dir/xgit-$version-$triple.manifest.json"
test -f "$archive" || fail "$archive is missing"
test -f "$manifest" || fail "$manifest is missing"
test -f "$out_dir/SHA256SUMS" || fail "$out_dir/SHA256SUMS is missing"

if command -v sha256sum >/dev/null 2>&1; then
	(cd "$out_dir" && sha256sum -c SHA256SUMS >/dev/null) || fail "SHA256SUMS does not match the assets"
else
	(cd "$out_dir" && shasum -a 256 -c SHA256SUMS >/dev/null) || fail "SHA256SUMS does not match the assets"
fi

compacted=$(tr -d ' \t\n' <"$manifest")
case "$compacted" in *'"schema_version":1'*) ;; *) fail "manifest schema_version is not 1" ;; esac
case "$compacted" in *'"product":"xgit"'*) ;; *) fail "manifest product is not xgit" ;; esac
case "$compacted" in *"\"version\":\"$version\""*) ;; *) fail "manifest version is not $version" ;; esac
case "$compacted" in *"\"target\":\"$triple\""*) ;; *) fail "manifest target is not $triple" ;; esac
printf '%s\n' "$compacted" | grep -Eq '"source_revision":"[0-9a-f]{40}"' \
	|| fail "manifest source_revision is not a full commit SHA"
expected_lock=$(sha256_file "$repo_root/sources.lock.json")
case "$compacted" in *"\"sources_lock_sha256\":\"$expected_lock\""*) ;; *) fail "manifest sources_lock_sha256 does not match sources.lock.json" ;; esac
expected_cargo_lock=$(sha256_file "$repo_root/Cargo.lock")
case "$compacted" in *"\"cargo_lock_sha256\":\"$expected_cargo_lock\""*) ;; *) fail "manifest cargo_lock_sha256 does not match Cargo.lock" ;; esac
case "$compacted" in *"\"compatible_with\":\"$compat\""*) ;; *) fail "manifest compatible_with is not $compat" ;; esac
compact_expected=$(printf '%s' "$expected" | tr -d ' \t\n')
case "$compacted" in *"\"version_string\":\"$compact_expected\""*) ;; *) fail "manifest version_string is not '$expected'" ;; esac

verify_members "$archive"

verify_work=$(CDPATH= cd -- "$(mktemp -d "${TMPDIR:-/tmp}/xgit-verify.XXXXXX")" && pwd -P)
mkdir -p "$verify_work/tree"
tar -xJf "$archive" -C "$verify_work/tree"
verify_prefix "$verify_work/tree" "$triple" "$expected"
printf 'Verified %s for %s\n' "$archive" "$triple"
