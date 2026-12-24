#!/bin/sh
# Measures historical grit-git with the runner xgit uses, as a guide to which commands are
# worth porting. Pinned grit-git predates two lines of `version --build-options` that the
# 2.98 suite needs before it starts, so a wrapper answers that one question.
set -eu

root=$(git rev-parse --show-toplevel)
source=$root/.work/src/grit-git
bin=$root/.work/donor/bin
(cd "$source" && cargo build -q --release -p grit-git)
rm -rf "$bin"
mkdir -p "$bin"
cp "$source/target/release/grit-git" "$bin/grit"
for name in git-receive-pack git-upload-pack git-upload-archive; do
	ln -s grit "$bin/$name"
done
cat >"$bin/git" <<EOF
#!/bin/sh
case "\$*" in
"version --build-options")
	printf '%s\n' "git version 2.47.0" "cpu: $(uname -m)" "sizeof-long: 8" "sizeof-size_t: 8" \\
		"shell-path: /bin/sh" "default-ref-storage-format: files" "default-hash: sha1"
	exit
	;;
esac
exec "$bin/grit" "\$@"
EOF
chmod +x "$bin/git"
exec "$root/target/debug/conform" run --subject "$bin" "$@"
