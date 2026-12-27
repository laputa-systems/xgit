#!/bin/sh
# Cross-tool interoperability matrix for xgit and the pinned oracle Git.
# Alternates xgit (target/prefix/bin/git) and upstream Git (.work/src/git/git)
# across shared repositories and checks the oracle's strict fsck after each
# transition. Run manually from the repository root:
#     sh scripts/prefix.sh && sh scripts/interop.sh [repo-root]

root=${1:-$(pwd)}
if [ ! -d "$root" ]; then
	echo "interop: repository root not found: $root" >&2
	exit 1
fi

xgit="${XGIT_PREFIX:-$root/target/prefix/bin/git}"
if [ ! -x "$xgit" ]; then
	echo "interop: $xgit is missing; run 'sh scripts/prefix.sh' first" >&2
	exit 1
fi
oracle="${ORACLE_GIT:-$root/.work/src/git/git}"
if [ ! -x "$oracle" ]; then
	common=$(git -C "$root" rev-parse --path-format=absolute --git-common-dir 2>/dev/null)
	if [ -n "${common:-}" ]; then
		main_root=$(dirname "$common")
		if [ -x "$main_root/.work/src/git/git" ]; then
			oracle="$main_root/.work/src/git/git"
		fi
	fi
fi
if [ ! -x "$oracle" ]; then
	echo "interop: pinned oracle Git not found at $root/.work/src/git/git; run 'make oracle'" >&2
	exit 1
fi

oracle_exec=$(dirname "$oracle")
oracle_template="$oracle_exec/templates/blt"
work="$root/.work/tmp/interop-$$"
rm -rf "$work"
mkdir -p "$work" "$work/home-xgit" "$work/home-oracle"
: >"$work/home-xgit/gitconfig"
: >"$work/home-oracle/gitconfig"
std_path="/usr/bin:/bin:/usr/sbin:/sbin"

echo "interop: xgit=$xgit oracle=$oracle"
echo "interop: work=$work"

ok() {
	echo "ok $*"
}

fail() {
	echo "FAIL: $*" >&2
	if [ -f "$work/last.log" ]; then
		echo "--- last command output (work=$work) ---" >&2
		head -n 40 "$work/last.log" >&2
	fi
	exit 1
}

run_x() {
	rx_dir=$1
	shift
	(
		cd "$rx_dir" || exit 125
		env -i \
			PATH="$std_path" \
			HOME="$work/home-xgit" \
			XDG_CONFIG_HOME="$work/home-xgit/xdg" \
			GIT_CONFIG_GLOBAL="$work/home-xgit/gitconfig" \
			GIT_CONFIG_NOSYSTEM=1 \
			GIT_CEILING_DIRECTORIES="$work" \
			GIT_AUTHOR_NAME="Interop Tester" \
			GIT_AUTHOR_EMAIL="interop@example.com" \
			GIT_COMMITTER_NAME="Interop Tester" \
			GIT_COMMITTER_EMAIL="interop@example.com" \
			GIT_AUTHOR_DATE="1700000000 +0000" \
			GIT_COMMITTER_DATE="1700000000 +0000" \
			TZ=UTC LANG=C \
			"$xgit" "$@"
	)
}

run_o() {
	ro_dir=$1
	shift
	(
		cd "$ro_dir" || exit 125
		env -i \
			PATH="$std_path" \
			HOME="$work/home-oracle" \
			XDG_CONFIG_HOME="$work/home-oracle/xdg" \
			GIT_CONFIG_GLOBAL="$work/home-oracle/gitconfig" \
			GIT_CONFIG_NOSYSTEM=1 \
			GIT_CEILING_DIRECTORIES="$work" \
			GIT_EXEC_PATH="$oracle_exec" \
			GIT_TEMPLATE_DIR="$oracle_template" \
			GIT_AUTHOR_NAME="Interop Tester" \
			GIT_AUTHOR_EMAIL="interop@example.com" \
			GIT_COMMITTER_NAME="Interop Tester" \
			GIT_COMMITTER_EMAIL="interop@example.com" \
			GIT_AUTHOR_DATE="1700000000 +0000" \
			GIT_COMMITTER_DATE="1700000000 +0000" \
			TZ=UTC LANG=C \
			"$oracle" "$@"
	)
}

xok() {
	xok_desc=$1
	xok_dir=$2
	shift 2
	if run_x "$xok_dir" "$@" >"$work/last.log" 2>&1; then
		ok "$xok_desc"
	else
		xok_status=$?
		fail "$xok_desc: xgit $* exited $xok_status"
	fi
}

ook() {
	ook_desc=$1
	ook_dir=$2
	shift 2
	if run_o "$ook_dir" "$@" >"$work/last.log" 2>&1; then
		ok "$ook_desc"
	else
		ook_status=$?
		fail "$ook_desc: oracle git $* exited $ook_status"
	fi
}

capture_x() {
	cx_dir=$1
	shift
	if run_x "$cx_dir" "$@" >"$work/capture.out" 2>"$work/last.log"; then
		captured=$(cat "$work/capture.out")
	else
		cx_status=$?
		fail "xgit $* failed (exit $cx_status)"
	fi
}

capture_o() {
	co_dir=$1
	shift
	if run_o "$co_dir" "$@" >"$work/capture.out" 2>"$work/last.log"; then
		captured=$(cat "$work/capture.out")
	else
		co_status=$?
		fail "oracle git $* failed (exit $co_status)"
	fi
}

expect_eq() {
	ee_got=$1
	ee_want=$2
	ee_label=$3
	if [ "$ee_got" = "$ee_want" ]; then
		ok "$ee_label"
	else
		fail "$ee_label: got [$ee_got], want [$ee_want]"
	fi
}

expect_has() {
	eh_text=$1
	eh_needle=$2
	eh_label=$3
	case "$eh_text" in
	*"$eh_needle"*) ok "$eh_label" ;;
	*) fail "$eh_label: missing [$eh_needle] in: $eh_text" ;;
	esac
}

check_oracle_strict() {
	cs_dir=$1
	cs_label=$2
	if run_o "$cs_dir" fsck --strict >"$work/last.log" 2>&1; then
		ok "$cs_label: oracle fsck --strict"
	else
		cs_status=$?
		fail "$cs_label: oracle fsck --strict failed (exit $cs_status)"
	fi
}

check_xgit_fsck() {
	cx_label_dir=$1
	cx_label=$2
	if run_x "$cx_label_dir" fsck --no-dangling >"$work/last.log" 2>&1; then
		ok "$cx_label: xgit fsck"
	else
		cx_label_status=$?
		fail "$cx_label: xgit fsck failed (exit $cx_label_status)"
	fi
}

compare_refs() {
	cr_label=$1
	cr_repo=$2
	if run_x "$cr_repo" show-ref >"$work/refs.x" 2>"$work/last.log"; then :; else fail "$cr_label: xgit show-ref failed"; fi
	if run_o "$cr_repo" show-ref >"$work/refs.o" 2>"$work/last.log"; then :; else fail "$cr_label: oracle show-ref failed"; fi
	sort "$work/refs.x" >"$work/refs.x.sorted"
	sort "$work/refs.o" >"$work/refs.o.sorted"
	if cmp -s "$work/refs.x.sorted" "$work/refs.o.sorted"; then
		ok "$cr_label: xgit and oracle refs agree"
	else
		diff "$work/refs.x.sorted" "$work/refs.o.sorted" >&2
		fail "$cr_label: refs differ between xgit and oracle"
	fi
}

check_format() {
	cf_label=$1
	cf_repo=$2
	cf_gitdir=$3
	cf_hash=$4
	cf_refs=$5
	capture_o "$cf_repo" rev-parse --show-object-format
	expect_eq "$captured" "$cf_hash" "$cf_label: oracle object format"
	capture_x "$cf_repo" rev-parse --show-object-format
	expect_eq "$captured" "$cf_hash" "$cf_label: xgit object format"
	if [ "$cf_refs" = reftable ]; then
		if [ ! -d "$cf_gitdir/reftable" ]; then
			fail "$cf_label: reftable directory missing"
		fi
		capture_o "$cf_repo" rev-parse --show-ref-format
		expect_eq "$captured" "reftable" "$cf_label: oracle ref format"
		ok "$cf_label: reftable backend preserved"
	else
		if [ -d "$cf_gitdir/reftable" ]; then
			fail "$cf_label: files repository gained a reftable directory"
		fi
	fi
}

init_repo() {
	ir_label=$1
	ir_dir=$2
	ir_desc=$3
	ir_hash=$4
	ir_refs=$5
	shift 5
	case "$ir_hash/$ir_refs" in
	sha256/reftable)
		xok "$ir_label: $ir_desc" "$ir_dir" init -q "$@" --object-format=sha256 --ref-format=reftable .
		;;
	sha256/files)
		xok "$ir_label: $ir_desc" "$ir_dir" init -q "$@" --object-format=sha256 .
		;;
	sha1/reftable)
		xok "$ir_label: $ir_desc" "$ir_dir" init -q "$@" --ref-format=reftable .
		;;
	*)
		xok "$ir_label: $ir_desc" "$ir_dir" init -q "$@" .
		;;
	esac
}

lifecycle() {
	lc_hash=$1
	lc_refs=$2
	lc_label="$lc_hash-$lc_refs"
	lc_dir="$work/lifecycle-$lc_label"
	lc_repo="$lc_dir/repo"
	lc_linked="$lc_dir/linked"
	mkdir -p "$lc_repo"
	init_repo "$lc_label" "$lc_repo" "xgit init" "$lc_hash" "$lc_refs" -b main
	check_format "$lc_label after init" "$lc_repo" "$lc_repo/.git" "$lc_hash" "$lc_refs"
	check_oracle_strict "$lc_repo" "$lc_label after init"
	check_xgit_fsck "$lc_repo" "$lc_label after init"

	mkdir -p "$lc_repo/src"
	printf 'oracle one\n' >"$lc_repo/a.txt"
	printf 'nested\n' >"$lc_repo/src/b.txt"
	ook "$lc_label: oracle add" "$lc_repo" add a.txt src/b.txt
	ook "$lc_label: oracle commit" "$lc_repo" commit -q -m "oracle first"
	check_oracle_strict "$lc_repo" "$lc_label after oracle commit"

	printf 'xgit two\n' >>"$lc_repo/a.txt"
	printf 'xgit\n' >"$lc_repo/x.txt"
	xok "$lc_label: xgit add" "$lc_repo" add a.txt x.txt
	xok "$lc_label: xgit commit" "$lc_repo" commit -q -m "xgit second"
	check_oracle_strict "$lc_repo" "$lc_label after xgit commit"
	capture_o "$lc_repo" log --oneline --all
	expect_has "$captured" "xgit second" "$lc_label: oracle log sees xgit commit"
	capture_o "$lc_repo" cat-file -p main:x.txt
	expect_eq "$captured" "xgit" "$lc_label: oracle reads xgit blob"
	capture_x "$lc_repo" log --oneline --all
	expect_has "$captured" "oracle first" "$lc_label: xgit log sees oracle commit"

	xok "$lc_label: xgit gc" "$lc_repo" gc -q
	check_oracle_strict "$lc_repo" "$lc_label after xgit gc"
	ook "$lc_label: oracle repack -ad" "$lc_repo" repack -ad -q
	check_oracle_strict "$lc_repo" "$lc_label after oracle repack"
	check_xgit_fsck "$lc_repo" "$lc_label after oracle repack"

	xok "$lc_label: xgit commit-graph write" "$lc_repo" commit-graph write --reachable
	ook "$lc_label: oracle commit-graph verify" "$lc_repo" commit-graph verify
	check_oracle_strict "$lc_repo" "$lc_label after commit-graph"
	xok "$lc_label: xgit multi-pack-index write" "$lc_repo" multi-pack-index write
	ook "$lc_label: oracle multi-pack-index verify" "$lc_repo" multi-pack-index verify
	check_oracle_strict "$lc_repo" "$lc_label after multi-pack-index"

	xok "$lc_label: xgit worktree add" "$lc_repo" worktree add -q ../linked -b linked
	check_oracle_strict "$lc_linked" "$lc_label linked after xgit worktree add"
	check_xgit_fsck "$lc_linked" "$lc_label linked after xgit worktree add"
	printf 'linked\n' >"$lc_linked/linked.txt"
	ook "$lc_label: oracle add in linked worktree" "$lc_linked" add linked.txt
	ook "$lc_label: oracle commit in linked worktree" "$lc_linked" commit -q -m "oracle linked commit"
	check_oracle_strict "$lc_linked" "$lc_label linked after oracle commit"
	check_xgit_fsck "$lc_repo" "$lc_label main after linked commit"
	capture_x "$lc_repo" log --all --oneline
	expect_has "$captured" "oracle linked commit" "$lc_label: xgit log --all sees linked commit"

	ook "$lc_label: oracle branch" "$lc_repo" branch feature
	xok "$lc_label: xgit tag" "$lc_repo" tag light
	ook "$lc_label: oracle annotated tag" "$lc_repo" tag -a v1 -m "oracle tag"
	xok "$lc_label: xgit notes add" "$lc_repo" notes add -m "xgit note" HEAD
	capture_o "$lc_repo" notes show HEAD
	expect_eq "$captured" "xgit note" "$lc_label: oracle reads xgit note"
	capture_x "$lc_repo" cat-file -t v1
	expect_eq "$captured" "tag" "$lc_label: xgit reads oracle annotated tag"
	check_oracle_strict "$lc_repo" "$lc_label after branch tag notes"

	ook "$lc_label: oracle topic branch" "$lc_repo" checkout -q -b topic
	printf 'topic\n' >"$lc_repo/topic.txt"
	ook "$lc_label: oracle topic add" "$lc_repo" add topic.txt
	ook "$lc_label: oracle topic commit" "$lc_repo" commit -q -m "oracle topic commit"
	xok "$lc_label: xgit checkout main" "$lc_repo" checkout -q main
	printf 'main\n' >"$lc_repo/main.txt"
	xok "$lc_label: xgit main add" "$lc_repo" add main.txt
	xok "$lc_label: xgit main commit" "$lc_repo" commit -q -m "xgit main commit"
	xok "$lc_label: xgit checkout topic" "$lc_repo" checkout -q topic
	xok "$lc_label: xgit rebase" "$lc_repo" rebase main
	check_oracle_strict "$lc_repo" "$lc_label after xgit rebase"
	capture_o "$lc_repo" log --oneline -2
	expect_has "$captured" "oracle topic commit" "$lc_label: xgit rebase kept subject"
	expect_has "$captured" "xgit main commit" "$lc_label: xgit rebase onto xgit commit"

	ook "$lc_label: oracle replay branch" "$lc_repo" checkout -q -b replay main
	printf 'replay\n' >"$lc_repo/replay.txt"
	xok "$lc_label: xgit replay add" "$lc_repo" add replay.txt
	xok "$lc_label: xgit replay commit" "$lc_repo" commit -q -m "xgit replay commit"
	ook "$lc_label: oracle checkout main" "$lc_repo" checkout -q main
	printf 'main2\n' >"$lc_repo/main2.txt"
	ook "$lc_label: oracle main2 add" "$lc_repo" add main2.txt
	ook "$lc_label: oracle main2 commit" "$lc_repo" commit -q -m "oracle main2 commit"
	ook "$lc_label: oracle checkout replay" "$lc_repo" checkout -q replay
	ook "$lc_label: oracle rebase" "$lc_repo" rebase main
	check_oracle_strict "$lc_repo" "$lc_label after oracle rebase"
	capture_x "$lc_repo" log --oneline -2
	expect_has "$captured" "xgit replay commit" "$lc_label: oracle rebase kept xgit subject"
	expect_has "$captured" "oracle main2 commit" "$lc_label: oracle rebase onto oracle commit"

	ook "$lc_label: oracle checkout main final" "$lc_repo" checkout -q main
	xok "$lc_label: xgit gc --prune=now" "$lc_repo" gc --prune=now -q
	check_oracle_strict "$lc_repo" "$lc_label after prune"
	check_oracle_strict "$lc_linked" "$lc_label linked after prune"
	check_xgit_fsck "$lc_repo" "$lc_label final"
	check_xgit_fsck "$lc_linked" "$lc_label linked final"
	check_format "$lc_label final" "$lc_repo" "$lc_repo/.git" "$lc_hash" "$lc_refs"
	compare_refs "$lc_label final" "$lc_repo"

	capture_o "$lc_repo" log --all --oneline
	expect_has "$captured" "xgit second" "$lc_label: oracle log --all sees xgit second"
	expect_has "$captured" "xgit replay commit" "$lc_label: oracle log --all sees xgit replay"
	capture_x "$lc_repo" log --all --oneline
	expect_has "$captured" "oracle first" "$lc_label: xgit log --all sees oracle first"
	expect_has "$captured" "oracle linked commit" "$lc_label: xgit log --all sees linked commit"
	capture_o "$lc_repo" rev-parse HEAD
	lc_oracle_head=$captured
	capture_x "$lc_repo" rev-parse HEAD
	expect_eq "$captured" "$lc_oracle_head" "$lc_label: HEAD agrees"
	capture_o "$lc_repo" rev-parse refs/tags/v1
	lc_tag=$captured
	capture_o "$lc_repo" cat-file --batch-check --batch-all-objects
	lc_objects=$captured
	lc_count=$(printf '%s\n' "$lc_objects" | wc -l | tr -d ' ')
	expect_has "$lc_objects" "$lc_oracle_head commit" "$lc_label: oracle batch-all-objects sees HEAD"
	expect_has "$lc_objects" "$lc_tag tag" "$lc_label: oracle batch-all-objects sees tag"
	if [ "$lc_count" -lt 12 ]; then
		fail "$lc_label: too few objects enumerated: $lc_count"
	fi
	ok "$lc_label: oracle enumerated $lc_count objects"
	capture_o "$lc_linked" log --oneline
	expect_has "$captured" "oracle linked commit" "$lc_label: oracle linked worktree log"
	capture_x "$lc_linked" log --oneline
	expect_has "$captured" "oracle linked commit" "$lc_label: xgit linked worktree log"
	ok "PASS lifecycle $lc_label"
}

bare_lifecycle() {
	bl_hash=$1
	bl_refs=$2
	bl_label="bare-$bl_hash-$bl_refs"
	bl_dir="$work/bare-$bl_label"
	bl_repo="$bl_dir/bare.git"
	bl_seed="$bl_dir/seed"
	mkdir -p "$bl_repo" "$bl_seed"
	init_repo "$bl_label" "$bl_repo" "xgit bare init" "$bl_hash" "$bl_refs" --bare
	init_repo "$bl_label" "$bl_seed" "xgit seed init" "$bl_hash" "$bl_refs" -b main
	printf 'oracle one\n' >"$bl_seed/a.txt"
	ook "$bl_label: oracle seed add" "$bl_seed" add a.txt
	ook "$bl_label: oracle seed commit" "$bl_seed" commit -q -m "oracle first"
	printf 'xgit two\n' >"$bl_seed/b.txt"
	xok "$bl_label: xgit seed add" "$bl_seed" add b.txt
	xok "$bl_label: xgit seed commit" "$bl_seed" commit -q -m "xgit second"
	xok "$bl_label: xgit push to bare" "$bl_seed" push -q "$bl_repo" main:refs/heads/main
	xok "$bl_label: xgit bare HEAD" "$bl_repo" symbolic-ref HEAD refs/heads/main
	check_oracle_strict "$bl_repo" "$bl_label after push"
	check_xgit_fsck "$bl_repo" "$bl_label after push"
	check_format "$bl_label after push" "$bl_repo" "$bl_repo" "$bl_hash" "$bl_refs"

	xok "$bl_label: xgit gc in bare" "$bl_repo" gc -q
	check_oracle_strict "$bl_repo" "$bl_label after xgit gc"
	ook "$bl_label: oracle repack -ad in bare" "$bl_repo" repack -ad -q
	check_oracle_strict "$bl_repo" "$bl_label after oracle repack"
	check_xgit_fsck "$bl_repo" "$bl_label after oracle repack"
	xok "$bl_label: xgit commit-graph write in bare" "$bl_repo" commit-graph write --reachable
	ook "$bl_label: oracle commit-graph verify in bare" "$bl_repo" commit-graph verify
	ook "$bl_label: oracle multi-pack-index write in bare" "$bl_repo" multi-pack-index write
	xok "$bl_label: xgit multi-pack-index verify in bare" "$bl_repo" multi-pack-index verify
	check_oracle_strict "$bl_repo" "$bl_label after multi-pack-index"

	ook "$bl_label: oracle branch in bare" "$bl_repo" branch feature
	xok "$bl_label: xgit tag in bare" "$bl_repo" tag light
	ook "$bl_label: oracle notes in bare" "$bl_repo" notes --ref=refs/notes/commits add -m "bare note" main
	capture_x "$bl_repo" notes show main
	expect_eq "$captured" "bare note" "$bl_label: xgit reads oracle bare note"
	capture_o "$bl_repo" log --all --oneline
	expect_has "$captured" "xgit second" "$bl_label: oracle bare log sees xgit commit"
	capture_x "$bl_repo" log --all --oneline
	expect_has "$captured" "oracle first" "$bl_label: xgit bare log sees oracle commit"
	xok "$bl_label: xgit gc --prune=now in bare" "$bl_repo" gc --prune=now -q
	check_oracle_strict "$bl_repo" "$bl_label final"
	check_xgit_fsck "$bl_repo" "$bl_label final"
	check_format "$bl_label final" "$bl_repo" "$bl_repo" "$bl_hash" "$bl_refs"
	compare_refs "$bl_label final" "$bl_repo"
	ok "PASS bare $bl_label"
}

shallow_lifecycle() {
	sh_hash=$1
	sh_refs=${2:-files}
	sh_label="shallow-$sh_hash-$sh_refs"
	sh_dir="$work/shallow-$sh_label"
	sh_origin="$sh_dir/origin"
	sh_o="$sh_dir/oracle-clone"
	sh_x="$sh_dir/xgit-clone"
	mkdir -p "$sh_origin" "$sh_dir"
	init_repo "$sh_label" "$sh_origin" "xgit init origin" "$sh_hash" "$sh_refs" -b main
	printf 'one\n' >"$sh_origin/f.txt"
	ook "$sh_label: oracle origin add" "$sh_origin" add f.txt
	ook "$sh_label: oracle origin commit" "$sh_origin" commit -q -m "oracle one"
	printf 'two\n' >>"$sh_origin/f.txt"
	xok "$sh_label: xgit origin add" "$sh_origin" add f.txt
	xok "$sh_label: xgit origin commit" "$sh_origin" commit -q -m "xgit two"
	printf 'three\n' >>"$sh_origin/f.txt"
	ook "$sh_label: oracle origin add 2" "$sh_origin" add f.txt
	ook "$sh_label: oracle origin commit 2" "$sh_origin" commit -q -m "oracle three"
	check_oracle_strict "$sh_origin" "$sh_label origin"

	ook "$sh_label: oracle clone --depth=1" "$sh_dir" clone -q --depth=1 "file://$sh_origin" "$sh_o"
	if [ ! -f "$sh_o/.git/shallow" ]; then fail "$sh_label: oracle shallow clone has no .git/shallow"; fi
	ok "$sh_label: oracle shallow clone has .git/shallow"
	capture_o "$sh_o" log --oneline
	sh_lines=$(printf '%s\n' "$captured" | wc -l | tr -d ' ')
	expect_eq "$sh_lines" "1" "$sh_label: oracle shallow log has one commit"
	xok "$sh_label: xgit fetch --unshallow" "$sh_o" fetch --unshallow -q origin
	if [ -f "$sh_o/.git/shallow" ]; then fail "$sh_label: xgit unshallow left .git/shallow"; fi
	ok "$sh_label: xgit unshallow removed .git/shallow"
	capture_o "$sh_o" log --oneline
	sh_lines=$(printf '%s\n' "$captured" | wc -l | tr -d ' ')
	expect_eq "$sh_lines" "3" "$sh_label: oracle sees three commits after xgit unshallow"
	check_oracle_strict "$sh_o" "$sh_label after xgit unshallow"
	check_xgit_fsck "$sh_o" "$sh_label after xgit unshallow"

	xok "$sh_label: xgit clone --depth=1" "$sh_dir" clone -q --depth=1 "file://$sh_origin" "$sh_x"
	if [ ! -f "$sh_x/.git/shallow" ]; then fail "$sh_label: xgit shallow clone has no .git/shallow"; fi
	ok "$sh_label: xgit shallow clone has .git/shallow"
	capture_x "$sh_x" log --oneline
	sh_lines=$(printf '%s\n' "$captured" | wc -l | tr -d ' ')
	expect_eq "$sh_lines" "1" "$sh_label: xgit shallow log has one commit"
	ook "$sh_label: oracle fetch --unshallow" "$sh_x" fetch --unshallow -q origin
	if [ -f "$sh_x/.git/shallow" ]; then fail "$sh_label: oracle unshallow left .git/shallow"; fi
	ok "$sh_label: oracle unshallow removed .git/shallow"
	capture_x "$sh_x" log --oneline
	sh_lines=$(printf '%s\n' "$captured" | wc -l | tr -d ' ')
	expect_eq "$sh_lines" "3" "$sh_label: xgit sees three commits after oracle unshallow"
	check_oracle_strict "$sh_x" "$sh_label after oracle unshallow"
	check_xgit_fsck "$sh_x" "$sh_label after oracle unshallow"
	check_format "$sh_label final" "$sh_origin" "$sh_origin/.git" "$sh_hash" "$sh_refs"
	ok "PASS shallow $sh_label"
}

reftable_ok=yes
mkdir -p "$work/capabilities/reftable-x" "$work/capabilities/reftable-o"
if ! run_x "$work/capabilities/reftable-x" init -q --ref-format=reftable . >"$work/last.log" 2>&1; then
	echo "skip: xgit does not support --ref-format=reftable"
	reftable_ok=no
fi
if ! run_o "$work/capabilities/reftable-o" init -q --ref-format=reftable . >"$work/last.log" 2>&1; then
	echo "skip: oracle does not support --ref-format=reftable"
	reftable_ok=no
fi

lifecycle sha1 files
lifecycle sha256 files
if [ "$reftable_ok" = yes ]; then
	lifecycle sha1 reftable
	lifecycle sha256 reftable
fi
bare_lifecycle sha1 files
bare_lifecycle sha256 files
if [ "$reftable_ok" = yes ]; then
	bare_lifecycle sha1 reftable
	bare_lifecycle sha256 reftable
fi
shallow_lifecycle sha1 files
shallow_lifecycle sha256 files
if [ "$reftable_ok" = yes ]; then
	shallow_lifecycle sha1 reftable
	shallow_lifecycle sha256 reftable
fi

echo "interop: all scenarios passed"
