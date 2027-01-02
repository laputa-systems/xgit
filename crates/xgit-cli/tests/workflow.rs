//! Cumulative workflows run entirely through xgit: no other Git is started or consulted.
//! Each test builds a disposable repository with the commands that have landed and checks
//! the resulting objects, refs and worktree state.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct Workspace {
    root: PathBuf,
    home: PathBuf,
}

impl Workspace {
    fn new(name: &str) -> Self {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("workflow-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join("gitconfig"), "").unwrap();
        Self { root, home }
    }

    fn repo(&self, name: &str) -> Repo {
        Repo { home: self.home.clone(), ceiling: self.root.clone(), path: self.root.join(name) }
    }

    /// Runs `xgit init <name>` from the workspace root and returns the new repository.
    fn init(&self, name: &str) -> Repo {
        let mut command = command_at(&self.home, &self.root, &self.root, &["init", name]);
        let output = command.output().unwrap();
        assert!(output.status.success(), "init failed: {}", String::from_utf8_lossy(&output.stderr));
        assert!(self.root.join(name).join(".git").is_dir());
        self.repo(name)
    }
}

fn command_at(home: &Path, ceiling: &Path, directory: &Path, arguments: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xgit"));
    command
        .args(arguments)
        .stdin(Stdio::null())
        .current_dir(directory)
        .env_clear()
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("xdg"))
        .env("GIT_CONFIG_GLOBAL", home.join("gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CEILING_DIRECTORIES", ceiling)
        .env("GIT_TEST_FSYNC", "false")
        .env("GIT_AUTHOR_NAME", "Workflow Tester")
        .env("GIT_AUTHOR_EMAIL", "workflow@example.com")
        .env("GIT_COMMITTER_NAME", "Workflow Tester")
        .env("GIT_COMMITTER_EMAIL", "workflow@example.com")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .env("TZ", "UTC");
    command
}

struct Repo {
    home: PathBuf,
    ceiling: PathBuf,
    path: PathBuf,
}

impl Repo {
    fn command_in(&self, directory: &Path, arguments: &[&str]) -> Command {
        command_at(&self.home, &self.ceiling, directory, arguments)
    }

    fn run(&self, arguments: &[&str]) -> Output {
        self.command_in(&self.path, arguments).output().unwrap()
    }

    fn run_in(&self, directory: &Path, arguments: &[&str]) -> Output {
        self.command_in(directory, arguments).output().unwrap()
    }

    fn ok_in(&self, directory: &Path, arguments: &[&str]) -> String {
        let output = self.run_in(directory, arguments);
        assert!(
            output.status.success(),
            "xgit {arguments:?} failed in {}: {}\n{}",
            directory.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn ok(&self, arguments: &[&str]) -> String {
        let output = self.run(arguments);
        assert!(
            output.status.success(),
            "xgit {arguments:?} failed: {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn ok_stdin(&self, arguments: &[&str], input: &[u8]) -> String {
        let mut command = self.command_in(&self.path, arguments);
        let mut child =
            command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "xgit {arguments:?} failed: {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn write(&self, relative: &str, text: &str) {
        let path = self.path.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, text).unwrap();
    }

    fn exists(&self, relative: &str) -> bool {
        self.path.join(relative).exists()
    }

    fn head(&self) -> String {
        self.ok(&["rev-parse", "HEAD"]).trim().to_owned()
    }
}

/// Objects, commits, refs and the history inspection commands compose into one native flow:
/// init, config, update-index, write-tree, commit-tree, update-ref, rev-parse, show-ref,
/// cat-file, ls-tree, merge-base, show-branch, name-rev, describe, pack-refs, reflog.
#[test]
fn commit_graph_and_history_inspection_run_natively() {
    let workspace = Workspace::new("history");
    let repo = workspace.init("repo");
    repo.ok(&["config", "user.name", "Workflow Tester"]);
    repo.ok(&["config", "user.email", "workflow@example.com"]);
    repo.ok(&["config", "core.logAllRefUpdates", "true"]);

    repo.write("a.txt", "alpha\n");
    repo.ok(&["update-index", "--add", "a.txt"]);
    let tree1 = repo.ok(&["write-tree"]).trim().to_owned();
    let first = repo.ok(&["commit-tree", &tree1, "-m", "first commit"]).trim().to_owned();
    repo.ok(&["update-ref", "-m", "first", "refs/heads/main", &first]);

    repo.write("b.txt", "beta\n");
    repo.ok(&["update-index", "--add", "b.txt"]);
    let tree2 = repo.ok(&["write-tree"]).trim().to_owned();
    let second = repo.ok(&["commit-tree", &tree2, "-p", &first, "-m", "second commit"]).trim().to_owned();
    repo.ok(&["update-ref", "-m", "second", "refs/heads/main", &second]);
    repo.ok(&["update-ref", "refs/tags/v1", &second]);
    repo.ok(&["symbolic-ref", "HEAD", "refs/heads/main"]);

    assert_eq!(repo.head(), second, "rev-parse HEAD follows the updated branch");
    assert_eq!(repo.ok(&["cat-file", "-t", &first]).trim(), "commit");
    assert!(repo.ok(&["cat-file", "-p", &first]).contains("first commit"));
    assert_eq!(repo.ok(&["cat-file", "-t", &tree1]).trim(), "tree");
    let listing = repo.ok(&["ls-tree", "-r", &second]);
    assert!(listing.contains("a.txt") && listing.contains("b.txt"), "{listing}");
    let references = repo.ok(&["show-ref"]);
    assert!(references.contains(&format!("{second} refs/heads/main")), "{references}");
    assert!(references.contains(&format!("{second} refs/tags/v1")), "{references}");

    assert_eq!(repo.ok(&["merge-base", &first, &second]).trim(), first);
    assert!(repo.run(&["merge-base", "--is-ancestor", &first, &second]).status.success());
    assert!(!repo.run(&["merge-base", "--is-ancestor", &second, &first]).status.success());

    let branch = repo.ok(&["show-branch", "refs/heads/main"]);
    assert!(branch.contains("second commit"), "{branch}");
    let named = repo.ok(&["name-rev", &first]);
    assert!(named.contains("v1") || named.contains("main"), "{named}");
    assert!(repo.ok(&["name-rev", "--name-only", &first]).trim().starts_with("tags/"));
    assert_eq!(repo.ok(&["describe", "--tags", &second]).trim(), "v1");

    repo.ok(&["pack-refs", "--all"]);
    let packed = repo.ok(&["show-ref"]);
    assert!(packed.contains(&format!("{second} refs/heads/main")), "{packed}");
    assert!(packed.contains(&format!("{second} refs/tags/v1")), "{packed}");

    assert!(repo.run(&["reflog", "exists", "refs/heads/main"]).status.success());
    let log = repo.ok(&["reflog", "show", "refs/heads/main"]);
    assert!(log.contains("second"), "{log}");
    assert!(log.contains("first"), "{log}");
    let _ = first;
}

/// Index, worktree and diff commands compose: update-index, ls-files, read-tree,
/// checkout-index, diff-tree, clean, check-ignore, check-attr.
#[test]
fn index_worktree_and_diff_run_natively() {
    let workspace = Workspace::new("index");
    let repo = workspace.init("repo");
    repo.ok(&["config", "user.name", "Workflow Tester"]);
    repo.ok(&["config", "user.email", "workflow@example.com"]);

    repo.write("a.txt", "alpha\n");
    repo.write("dir/b.txt", "beta\n");
    repo.write(".gitignore", "ignored.txt\n");
    repo.ok(&["update-index", "--add", "a.txt", "dir/b.txt", ".gitignore"]);
    let tree = repo.ok(&["write-tree"]).trim().to_owned();
    let commit = repo.ok(&["commit-tree", &tree, "-m", "initial"]).trim().to_owned();
    repo.ok(&["update-ref", "refs/heads/main", &commit]);
    repo.ok(&["symbolic-ref", "HEAD", "refs/heads/main"]);

    let staged = repo.ok(&["ls-files", "-s"]);
    assert!(staged.contains("a.txt") && staged.contains("dir/b.txt"), "{staged}");
    let others = repo.ok(&["ls-files", "--others", "--exclude-standard"]);
    assert!(!others.contains("ignored.txt"), "{others}");

    repo.write("ignored.txt", "secret\n");
    repo.write("untracked.txt", "scratch\n");
    let ignored = repo.run(&["check-ignore", "-v", "ignored.txt"]);
    assert!(ignored.status.success());
    assert!(String::from_utf8_lossy(&ignored.stdout).contains(".gitignore"));

    let attributes = repo.ok(&["check-attr", "text", "--", "a.txt"]);
    assert!(attributes.contains("a.txt"), "{attributes}");

    fs::create_dir_all(repo.path.join("export")).unwrap();
    repo.ok(&["checkout-index", "-a", "--prefix=export/"]);
    assert_eq!(fs::read_to_string(repo.path.join("export/a.txt")).unwrap(), "alpha\n");
    assert_eq!(fs::read_to_string(repo.path.join("export/dir/b.txt")).unwrap(), "beta\n");

    repo.ok(&["update-index", "--force-remove", "a.txt"]);
    let changed = repo.ok(&["write-tree"]).trim().to_owned();
    let diff = repo.ok(&["diff-tree", "-r", &tree, &changed]);
    assert!(diff.contains("a.txt"), "{diff}");
    assert!(!diff.contains("b.txt"), "{diff}");

    let dry = repo.ok(&["clean", "-fdn"]);
    assert!(dry.contains("untracked.txt"), "{dry}");
    assert!(!dry.contains("ignored.txt"), "{dry}");
    repo.ok(&["clean", "-fd"]);
    assert!(!repo.exists("untracked.txt"), "clean removes untracked files");
    assert!(repo.exists("ignored.txt"), "clean without -x keeps ignored files");
    assert!(repo.exists("dir/b.txt"), "clean keeps tracked files");
}

/// Sparse checkout and archive run natively over the same repository.
#[test]
fn sparse_checkout_and_archive_run_natively() {
    let workspace = Workspace::new("sparse");
    let repo = workspace.init("repo");
    repo.ok(&["config", "user.name", "Workflow Tester"]);
    repo.ok(&["config", "user.email", "workflow@example.com"]);
    repo.write("keep/a.txt", "alpha\n");
    repo.write("drop/b.txt", "beta\n");
    repo.ok(&["update-index", "--add", "keep/a.txt", "drop/b.txt"]);
    let tree = repo.ok(&["write-tree"]).trim().to_owned();
    let commit = repo.ok(&["commit-tree", &tree, "-m", "initial"]).trim().to_owned();
    repo.ok(&["update-ref", "refs/heads/main", &commit]);
    repo.ok(&["symbolic-ref", "HEAD", "refs/heads/main"]);

    repo.ok(&["sparse-checkout", "init", "--cone"]);
    repo.ok(&["sparse-checkout", "set", "keep"]);
    assert!(repo.exists("keep/a.txt"));
    assert!(!repo.exists("drop/b.txt"), "sparse-checkout leaves the excluded directory out");
    let listed = repo.ok(&["sparse-checkout", "list"]);
    assert!(listed.contains("keep"), "{listed}");

    repo.ok(&["archive", "--format=tar", "-o", "snapshot.tar", "HEAD"]);
    let tar = fs::read(repo.path.join("snapshot.tar")).unwrap();
    assert!(tar.windows(5).any(|window| window == b"a.txt"), "tar has keep/a.txt");
    assert!(tar.windows(5).any(|window| window == b"b.txt"), "archive ships the whole tree");

    repo.ok(&["sparse-checkout", "disable"]);
    assert!(repo.exists("drop/b.txt"), "disable restores the full checkout");
}

/// `clone --sparse` sets up a cone sparse-checkout rooted at the top-level files.
#[test]
fn clone_sparse_starts_with_only_root_files() {
    let workspace = Workspace::new("clone-sparse");
    let source = workspace.init("source");
    source.ok(&["config", "user.name", "Workflow Tester"]);
    source.ok(&["config", "user.email", "workflow@example.com"]);
    source.write("root.txt", "root\n");
    source.write("drop/b.txt", "beta\n");
    source.ok(&["update-index", "--add", "root.txt", "drop/b.txt"]);
    let tree = source.ok(&["write-tree"]).trim().to_owned();
    let commit = source.ok(&["commit-tree", &tree, "-m", "initial"]).trim().to_owned();
    source.ok(&["update-ref", "refs/heads/main", &commit]);
    source.ok(&["symbolic-ref", "HEAD", "refs/heads/main"]);

    let destination = workspace.root.join("clone");
    let output = command_at(
        &workspace.home,
        &workspace.root,
        &workspace.root,
        &["clone", "--sparse", source.path.to_str().unwrap(), destination.to_str().unwrap()],
    )
    .output()
    .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert!(destination.join("root.txt").exists());
    assert!(!destination.join("drop/b.txt").exists(), "clone --sparse leaves out directories");
    let patterns = fs::read_to_string(destination.join(".git/info/sparse-checkout")).unwrap();
    assert_eq!(patterns, "/*\n!/*/\n");
}

/// A directory/file conflict outside the sparse cone is not checked out when switching
/// branches, so its out-of-cone replacement paths must not warn about the file on disk.
#[test]
fn sparse_checkout_dir_file_conflict_switch_does_not_warn() {
    let workspace = Workspace::new("sparse-dir-file");
    let repo = workspace.init("repo");
    repo.ok(&["config", "user.name", "Workflow Tester"]);
    repo.ok(&["config", "user.email", "workflow@example.com"]);
    repo.ok(&["config", "core.ignorecase", "false"]);

    repo.write("folder1/0/0/0", "\n");
    repo.write("folder1/0/1", "");
    repo.write("folder1/a", "a\n");
    repo.write("folder2/a", "a\n");
    repo.write("deep/a", "a\n");
    repo.ok(&[
        "update-index",
        "--add",
        "folder1/0/0/0",
        "folder1/0/1",
        "folder1/a",
        "folder2/a",
        "deep/a",
    ]);
    let base_tree = repo.ok(&["write-tree"]).trim().to_owned();
    let base = repo.ok(&["commit-tree", &base_tree, "-m", "base"]).trim().to_owned();
    repo.ok(&["update-ref", "refs/heads/main", &base]);
    repo.ok(&["symbolic-ref", "HEAD", "refs/heads/main"]);

    repo.ok(&["update-index", "--force-remove", "folder1/0/0/0", "folder1/0/1", "folder1/a"]);
    fs::remove_dir_all(repo.path.join("folder1")).unwrap();
    repo.write("folder1", "content\n");
    repo.ok(&["update-index", "--add", "folder1"]);
    let df1_tree = repo.ok(&["write-tree"]).trim().to_owned();
    let df1 = repo.ok(&["commit-tree", &df1_tree, "-p", &base, "-m", "dir to file one"]).trim().to_owned();
    repo.ok(&["update-ref", "refs/heads/df-conflict-1", &df1]);

    repo.ok(&["read-tree", &base_tree]);
    repo.ok(&["update-index", "--force-remove", "folder2/a"]);
    fs::remove_dir_all(repo.path.join("folder2")).unwrap();
    repo.write("folder2", "content\n");
    repo.ok(&["update-index", "--add", "folder2"]);
    let df2_tree = repo.ok(&["write-tree"]).trim().to_owned();
    let df2 = repo.ok(&["commit-tree", &df2_tree, "-p", &base, "-m", "dir to file two"]).trim().to_owned();
    repo.ok(&["update-ref", "refs/heads/df-conflict-2", &df2]);

    fs::remove_file(repo.path.join("folder1")).unwrap();
    fs::remove_file(repo.path.join("folder2")).unwrap();
    repo.ok(&["read-tree", "--reset", "-u", &base_tree]);
    repo.ok(&["sparse-checkout", "init", "--cone"]);
    repo.ok(&["sparse-checkout", "set", "deep"]);

    repo.ok(&["checkout", "df-conflict-1"]);
    let switched = repo.run(&["checkout", "df-conflict-2"]);
    assert!(switched.status.success(), "{}", String::from_utf8_lossy(&switched.stderr));
    assert_eq!(String::from_utf8(switched.stderr).unwrap(), "Switched to branch 'df-conflict-2'\n");
}

/// Fast-import builds history, and ls-remote and fetch-pack read it over a local transport.
#[test]
fn fast_import_and_local_transport_run_natively() {
    let workspace = Workspace::new("transport");
    let server = workspace.init("server");
    server.ok(&["config", "user.name", "Workflow Tester"]);
    server.ok(&["config", "user.email", "workflow@example.com"]);

    let stream = "blob\nmark :1\ndata 6\nhello\ncommit refs/heads/main\nmark :2\nauthor Workflow Tester <workflow@example.com> 1700000000 +0000\ncommitter Workflow Tester <workflow@example.com> 1700000000 +0000\ndata 7\ninitial\nM 100644 :1 hello.txt\n\n";
    let mut importer = server.command_in(&server.path, &["fast-import"]);
    let mut child = importer.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
    use std::io::Write as _;
    child.stdin.as_mut().unwrap().write_all(stream.as_bytes()).unwrap();
    let imported = child.wait_with_output().unwrap();
    assert!(imported.status.success(), "{}", String::from_utf8_lossy(&imported.stderr));

    server.ok(&["symbolic-ref", "HEAD", "refs/heads/main"]);
    let head = server.ok(&["rev-parse", "refs/heads/main"]).trim().to_owned();
    let listing = server.ok(&["ls-tree", "-r", &head]);
    assert!(listing.contains("hello.txt"), "{listing}");
    assert_eq!(server.ok(&["cat-file", "-p", &format!("{head}:hello.txt")]), "hello\n");

    let client = workspace.init("client");
    let advertised = client.ok(&["ls-remote", server.path.to_str().unwrap()]);
    assert!(advertised.contains(&format!("{head}\trefs/heads/main")), "{advertised}");
    let symbolic = client.ok(&["ls-remote", "--symref", server.path.to_str().unwrap()]);
    assert!(symbolic.contains("ref: refs/heads/main\tHEAD"), "{symbolic}");

    let fetched = client.ok(&["fetch-pack", server.path.to_str().unwrap(), "refs/heads/main"]);
    assert!(fetched.contains(&head), "{fetched}");
    assert!(client.exists(&format!(".git/objects/{}/{}", &head[..2], &head[2..])) || client.exists(".git/objects/pack"), "fetch-pack wrote the objects");
}

/// History listing, ref listing, index comparison, content search, patch identification and
/// three-way merge compose natively on one repository.
#[test]
fn history_listing_search_and_merge_run_natively() {
    let workspace = Workspace::new("query");
    let repo = workspace.init("repo");
    repo.ok(&["config", "user.name", "Workflow Tester"]);
    repo.ok(&["config", "user.email", "workflow@example.com"]);

    repo.write("a.txt", "alpha one\n");
    repo.write("d/b.txt", "beta two\n");
    repo.ok(&["update-index", "--add", "a.txt", "d/b.txt"]);
    let tree1 = repo.ok(&["write-tree"]).trim().to_owned();
    let first = repo.ok(&["commit-tree", &tree1, "-m", "first alpha"]).trim().to_owned();
    repo.ok(&["update-ref", "refs/heads/main", &first]);
    repo.ok(&["symbolic-ref", "HEAD", "refs/heads/main"]);
    repo.write("a.txt", "alpha two\n");
    repo.ok(&["update-index", "--add", "a.txt"]);
    let tree2 = repo.ok(&["write-tree"]).trim().to_owned();
    let second = repo.ok(&["commit-tree", &tree2, "-p", &first, "-m", "second alpha"]).trim().to_owned();
    repo.ok(&["update-ref", "refs/heads/main", &second]);

    let history = repo.ok(&["rev-list", "--all"]);
    assert_eq!(history.lines().collect::<Vec<_>>(), vec![second.as_str(), first.as_str()]);

    let refs = repo.ok(&["for-each-ref", "--format=%(refname) %(objectname:short)"]);
    assert_eq!(refs.trim(), format!("refs/heads/main {}", &second[..7]));

    assert_eq!(repo.ok(&["diff-index", "--cached", "HEAD"]), "");
    let staged = repo.run(&["diff-index", "--cached", "HEAD"]);
    assert!(staged.status.success());
    repo.write("a.txt", "alpha three\n");
    repo.ok(&["update-index", "--add", "a.txt"]);
    let changed = repo.run(&["diff-index", "--cached", "HEAD"]);
    assert!(changed.status.success());
    let raw = String::from_utf8(changed.stdout).unwrap();
    assert!(raw.contains("a.txt"), "{raw}");
    let quiet = repo.run(&["diff-index", "--cached", "--quiet", "HEAD"]);
    assert_eq!(quiet.status.code(), Some(1));

    let matches = repo.ok(&["grep", "-n", "alpha"]);
    assert_eq!(matches.lines().collect::<Vec<_>>(), vec!["a.txt:1:alpha three"]);

    let patch = repo.ok(&["diff-tree", "-p", &first, &second]);
    let id = repo.ok_stdin(&["patch-id"], patch.as_bytes());
    let fields: Vec<&str> = id.split_whitespace().collect();
    assert_eq!(fields.len(), 2, "{id}");
    assert_eq!(fields[0].len(), 40);
    assert_ne!(fields[0], "0".repeat(40));
    assert_eq!(fields[1], "0".repeat(40));

    repo.write("ours.txt", "a\nb\n");
    repo.write("base.txt", "a\nc\n");
    repo.write("theirs.txt", "a\nc\n");
    let merged = repo.ok(&["merge-file", "-p", "ours.txt", "base.txt", "theirs.txt"]);
    assert_eq!(merged, "a\nb\n");
    repo.write("theirs.txt", "a\nd\n");
    let conflict = repo.run(&["merge-file", "-p", "ours.txt", "base.txt", "theirs.txt"]);
    assert_eq!(conflict.status.code(), Some(1));
    let text = String::from_utf8(conflict.stdout).unwrap();
    assert!(text.contains("<<<<<<<") && text.contains(">>>>>>>"), "{text}");
}

/// A clean three-way merge through merge-tree --write-tree produces a mergeable tree, and a
/// conflicting one reports the conflicted path with a non-zero status, all natively.
#[test]
fn merge_tree_runs_natively() {
    let workspace = Workspace::new("merge");
    let repo = workspace.init("repo");
    repo.ok(&["config", "user.name", "Workflow Tester"]);
    repo.ok(&["config", "user.email", "workflow@example.com"]);

    repo.write("shared.txt", "one\ntwo\nthree\n");
    repo.ok(&["update-index", "--add", "shared.txt"]);
    let base_tree = repo.ok(&["write-tree"]).trim().to_owned();
    let base = repo.ok(&["commit-tree", &base_tree, "-m", "base"]).trim().to_owned();
    repo.ok(&["update-ref", "refs/heads/main", &base]);
    repo.ok(&["symbolic-ref", "HEAD", "refs/heads/main"]);

    repo.write("shared.txt", "one\ntwo\nthree\nfour\n");
    repo.ok(&["update-index", "--add", "shared.txt"]);
    let left_tree = repo.ok(&["write-tree"]).trim().to_owned();
    let left = repo.ok(&["commit-tree", &left_tree, "-p", &base, "-m", "left"]).trim().to_owned();
    repo.ok(&["update-ref", "refs/heads/left", &left]);

    repo.ok(&["read-tree", &base_tree]);
    repo.write("shared.txt", "zero\none\ntwo\nthree\n");
    repo.ok(&["update-index", "--add", "shared.txt"]);
    let right_tree = repo.ok(&["write-tree"]).trim().to_owned();
    let right = repo.ok(&["commit-tree", &right_tree, "-p", &base, "-m", "right"]).trim().to_owned();
    repo.ok(&["update-ref", "refs/heads/right", &right]);

    let merged = repo.ok(&["merge-tree", "--write-tree", "--no-messages", &left, &right]);
    let tree = merged.lines().next().unwrap().trim().to_owned();
    assert_eq!(tree.len(), 40);
    let listing = repo.ok(&["ls-tree", "-r", &tree]);
    assert!(listing.contains("shared.txt"), "{listing}");
    assert_eq!(repo.ok(&["cat-file", "-p", &format!("{tree}:shared.txt")]), "zero\none\ntwo\nthree\nfour\n");

    repo.ok(&["read-tree", &base_tree]);
    repo.write("shared.txt", "one\nTWO-LEFT\nthree\n");
    repo.ok(&["update-index", "--add", "shared.txt"]);
    let left_conflict_tree = repo.ok(&["write-tree"]).trim().to_owned();
    let left_conflict =
        repo.ok(&["commit-tree", &left_conflict_tree, "-p", &base, "-m", "left conflict"]).trim().to_owned();
    repo.ok(&["update-ref", "refs/heads/left-conflict", &left_conflict]);

    repo.ok(&["read-tree", &base_tree]);
    repo.write("shared.txt", "one\nTWO-RIGHT\nthree\n");
    repo.ok(&["update-index", "--add", "shared.txt"]);
    let other_tree = repo.ok(&["write-tree"]).trim().to_owned();
    let other = repo.ok(&["commit-tree", &other_tree, "-p", &base, "-m", "other"]).trim().to_owned();
    repo.ok(&["update-ref", "refs/heads/other", &other]);

    let conflicted = repo.run(&["merge-tree", "--write-tree", &left_conflict, &other]);
    assert_eq!(conflicted.status.code(), Some(1));
    let output = String::from_utf8(conflicted.stdout).unwrap();
    assert!(output.contains("CONFLICT"), "{output}");
    assert!(output.contains("shared.txt"), "{output}");
}

/// Branch and tag management, patch-id cherry comparison, reflog --all and the repo
/// inspection commands compose on one repository.
#[test]
fn branch_tag_cherry_and_repo_run_natively() {
    let workspace = Workspace::new("refs");
    let repo = workspace.init("repo");
    repo.ok(&["config", "user.name", "Workflow Tester"]);
    repo.ok(&["config", "user.email", "workflow@example.com"]);

    repo.write("a.txt", "alpha\n");
    repo.ok(&["update-index", "--add", "a.txt"]);
    let tree1 = repo.ok(&["write-tree"]).trim().to_owned();
    let first = repo.ok(&["commit-tree", &tree1, "-m", "first"]).trim().to_owned();
    repo.ok(&["update-ref", "refs/heads/master", &first]);
    repo.ok(&["symbolic-ref", "HEAD", "refs/heads/master"]);

    repo.ok(&["branch", "feature"]);
    let branches = repo.ok(&["branch", "--list"]);
    assert!(branches.contains("* master"), "{branches}");
    assert!(branches.contains("feature"), "{branches}");
    let deleted = repo.ok(&["branch", "-d", "feature"]);
    assert!(deleted.contains("Deleted branch feature"), "{deleted}");

    repo.ok(&["branch", "topic"]);
    repo.write("b.txt", "beta\n");
    repo.ok(&["update-index", "--add", "b.txt"]);
    let tree2 = repo.ok(&["write-tree"]).trim().to_owned();
    let second = repo.ok(&["commit-tree", &tree2, "-p", &first, "-m", "second"]).trim().to_owned();
    repo.ok(&["update-ref", "refs/heads/topic", &second]);
    let cherry = repo.ok(&["cherry", "master", "topic"]);
    assert_eq!(cherry.trim(), format!("+ {second}"));
    let verbose = repo.ok(&["cherry", "-v", "master", "topic"]);
    assert_eq!(verbose.trim(), format!("+ {second} second"));
    repo.ok(&["update-ref", "-d", "refs/heads/topic"]);
    repo.ok(&["update-index", "--force-remove", "b.txt"]);

    repo.ok(&["tag", "v1"]);
    repo.ok(&["tag", "-a", "v2", "-m", "annotated tag"]);
    let tags = repo.ok(&["tag", "--list"]);
    assert_eq!(tags.lines().collect::<Vec<_>>(), vec!["v1", "v2"]);
    let refs = repo.ok(&["show-ref"]);
    assert!(refs.contains(&format!("{first} refs/heads/master")), "{refs}");
    assert!(refs.contains(&format!("{first} refs/tags/v1")), "{refs}");
    let annotated = repo.ok(&["rev-parse", "v2"]).trim().to_owned();
    assert_ne!(annotated, first, "annotated tag points at its own object");
    assert_eq!(repo.ok(&["cat-file", "-t", &annotated]).trim(), "tag");

    let reflog = repo.ok(&["reflog", "show", "--all"]);
    assert!(reflog.contains("refs/heads/master@{"), "{reflog}");
    assert!(reflog.contains("HEAD@{"), "{reflog}");

    let keys = repo.ok(&["repo", "info", "--keys"]);
    assert!(keys.lines().any(|line| line == "layout.bare"), "{keys}");
    assert!(keys.lines().any(|line| line == "object.format"), "{keys}");
    let structure = repo.ok(&["repo", "structure"]);
    assert!(structure.contains("Repository structure"), "{structure}");
    assert!(structure.contains("Branches"), "{structure}");
}

/// Status reports tracked and untracked changes and fsck accepts a clean repository and
/// reports a corrupted loose object, both without any other Git.
#[test]
fn status_and_fsck_run_natively() {
    let workspace = Workspace::new("audit");
    let repo = workspace.init("repo");
    repo.ok(&["config", "user.name", "Workflow Tester"]);
    repo.ok(&["config", "user.email", "workflow@example.com"]);

    repo.write("a.txt", "alpha\n");
    repo.ok(&["update-index", "--add", "a.txt"]);
    let tree = repo.ok(&["write-tree"]).trim().to_owned();
    let commit = repo.ok(&["commit-tree", &tree, "-m", "first"]).trim().to_owned();
    repo.ok(&["update-ref", "refs/heads/master", &commit]);
    repo.ok(&["symbolic-ref", "HEAD", "refs/heads/master"]);

    assert_eq!(repo.ok(&["status", "--porcelain"]), "");
    repo.write("a.txt", "alpha\nbeta\n");
    repo.write("untracked.txt", "scratch\n");
    let status = repo.ok(&["status", "--porcelain"]);
    assert!(status.contains(" M a.txt"), "{status}");
    assert!(status.contains("?? untracked.txt"), "{status}");

    let clean = repo.run(&["fsck", "--no-dangling"]);
    assert!(clean.status.success(), "{}", String::from_utf8_lossy(&clean.stderr));

    fs::create_dir_all(repo.path.join(".git/objects/ab")).unwrap();
    fs::write(repo.path.join(".git/objects/ab/cdef0123456789abcdef0123456789abcdef01"), "garbage").unwrap();
    let corrupt = repo.run(&["fsck", "--no-dangling"]);
    assert_eq!(corrupt.status.code(), Some(1));
    let errors = String::from_utf8(corrupt.stderr).unwrap();
    assert!(errors.contains("abcdef0123456789abcdef0123456789abcdef01"), "{errors}");
}

/// A deprecated `.git/info/grafts` file: `status` prints upstream's advice when HEAD is a
/// commit, blank and comment lines are skipped, a malformed line is an error that is
/// skipped, and a graft with no parents cuts the history there.
#[test]
fn graft_file_advice_and_diagnostics_match_upstream() {
    let workspace = Workspace::new("grafts");
    let repo = workspace.init("repo");
    repo.ok(&["config", "user.name", "Workflow Tester"]);
    repo.ok(&["config", "user.email", "workflow@example.com"]);

    repo.write("a.txt", "alpha\n");
    repo.ok(&["update-index", "--add", "a.txt"]);
    let tree = repo.ok(&["write-tree"]).trim().to_owned();
    let root = repo.ok(&["commit-tree", &tree, "-m", "root"]).trim().to_owned();
    repo.ok(&["update-ref", "refs/heads/master", &root]);
    repo.ok(&["symbolic-ref", "HEAD", "refs/heads/master"]);
    repo.write("b.txt", "beta\n");
    repo.ok(&["update-index", "--add", "b.txt"]);
    let second_tree = repo.ok(&["write-tree"]).trim().to_owned();
    let second = repo.ok(&["commit-tree", &second_tree, "-p", &root, "-m", "second"]).trim().to_owned();
    repo.ok(&["update-ref", "refs/heads/master", &second]);

    repo.write(".git/info/grafts", &format!("# comment\n{second}\n\nnothex\n"));
    let status = repo.run(&["status"]);
    assert!(status.status.success(), "{}", String::from_utf8_lossy(&status.stderr));
    let stderr = String::from_utf8(status.stderr).unwrap();
    assert!(stderr.contains("hint: Support for <GIT_DIR>/info/grafts is deprecated"), "{stderr}");
    assert!(stderr.contains("error: bad graft data: nothex"), "{stderr}");

    let history = repo.run(&["rev-list", "HEAD"]);
    assert!(history.status.success(), "{}", String::from_utf8_lossy(&history.stderr));
    assert_eq!(String::from_utf8(history.stdout).unwrap(), format!("{second}\n"));
    let stderr = String::from_utf8(history.stderr).unwrap();
    assert!(stderr.contains("error: bad graft data: nothex"), "{stderr}");
}

/// Checkout switches branches, detaches, creates an orphan branch and restores paths, notes
/// annotate commits, and rev-list walks the history, all natively.
#[test]
fn checkout_notes_and_history_walk_run_natively() {
    let workspace = Workspace::new("checkout");
    let repo = workspace.init("repo");
    repo.ok(&["config", "user.name", "Workflow Tester"]);
    repo.ok(&["config", "user.email", "workflow@example.com"]);

    repo.write("a.txt", "alpha\n");
    repo.ok(&["update-index", "--add", "a.txt"]);
    let tree1 = repo.ok(&["write-tree"]).trim().to_owned();
    let first = repo.ok(&["commit-tree", &tree1, "-m", "first"]).trim().to_owned();
    repo.ok(&["update-ref", "refs/heads/main", &first]);
    repo.ok(&["symbolic-ref", "HEAD", "refs/heads/main"]);

    let created = repo.run(&["checkout", "-b", "feature"]);
    assert!(created.status.success(), "{}", String::from_utf8_lossy(&created.stderr));
    assert!(String::from_utf8_lossy(&created.stderr).contains("Switched to a new branch 'feature'"));
    assert_eq!(repo.ok(&["symbolic-ref", "HEAD"]).trim(), "refs/heads/feature");

    repo.write("a.txt", "alpha\nbeta\n");
    repo.write("b.txt", "beta\n");
    repo.ok(&["update-index", "--add", "a.txt", "b.txt"]);
    let tree2 = repo.ok(&["write-tree"]).trim().to_owned();
    let second = repo.ok(&["commit-tree", &tree2, "-p", &first, "-m", "second"]).trim().to_owned();
    repo.ok(&["update-ref", "refs/heads/feature", &second]);

    let switched = repo.run(&["checkout", "main"]);
    assert!(switched.status.success(), "{}", String::from_utf8_lossy(&switched.stderr));
    assert_eq!(repo.head(), first);
    assert_eq!(fs::read_to_string(repo.path.join("a.txt")).unwrap(), "alpha\n");
    assert!(!repo.exists("b.txt"));

    let walk = repo.ok(&["rev-list", "feature"]);
    assert_eq!(walk.lines().collect::<Vec<_>>(), vec![second.as_str(), first.as_str()]);
    assert_eq!(repo.ok(&["rev-list", "--count", "feature"]).trim(), "2");
    let objects = repo.ok(&["rev-list", "--objects", "feature"]);
    assert!(objects.contains(" a.txt"), "{objects}");
    assert!(objects.contains(" b.txt"), "{objects}");

    repo.ok(&["notes", "add", "-m", "reviewed", "main"]);
    assert_eq!(repo.ok(&["notes", "show", "main"]), "reviewed\n");
    let listed = repo.ok(&["notes", "list"]);
    let fields: Vec<&str> = listed.split_whitespace().collect();
    assert_eq!(fields.len(), 2, "{listed}");
    assert_eq!(fields[1], first);
    repo.ok(&["notes", "copy", "main", "feature"]);
    assert_eq!(repo.ok(&["notes", "show", "feature"]), "reviewed\n");
    repo.ok(&["notes", "remove", "main"]);
    let missing = repo.run(&["notes", "show", "main"]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("no note found"));

    repo.write("a.txt", "dirty\n");
    repo.ok(&["checkout", "--", "a.txt"]);
    assert_eq!(fs::read_to_string(repo.path.join("a.txt")).unwrap(), "alpha\n");

    let detached = repo.run(&["checkout", "--detach", "HEAD"]);
    assert!(detached.status.success(), "{}", String::from_utf8_lossy(&detached.stderr));
    assert!(String::from_utf8_lossy(&detached.stderr).contains("HEAD is now at"));
    assert!(!repo.run(&["symbolic-ref", "HEAD"]).status.success());
    assert_eq!(repo.head(), first);

    let orphan = repo.run(&["checkout", "--orphan", "fresh"]);
    assert!(orphan.status.success(), "{}", String::from_utf8_lossy(&orphan.stderr));
    assert_eq!(repo.ok(&["symbolic-ref", "HEAD"]).trim(), "refs/heads/fresh");

    repo.ok(&["checkout", "main"]);
    let reflog = repo.ok(&["reflog", "show", "HEAD"]);
    assert!(reflog.contains("checkout: moving from main to feature"), "{reflog}");
    assert!(reflog.contains("checkout: moving from fresh to main"), "{reflog}");
}

/// rev-list feeds pack-objects to write a pack, prune-packed removes the loose copies, and the
/// packed history stays readable; index-pack installs the pack into a second repository natively.
#[test]
fn packing_and_pack_transfer_run_natively() {
    let workspace = Workspace::new("pack");
    let repo = workspace.init("repo");
    repo.ok(&["config", "user.name", "Workflow Tester"]);
    repo.ok(&["config", "user.email", "workflow@example.com"]);

    repo.write("a.txt", "alpha\n");
    repo.write("d/b.txt", "beta\n");
    repo.ok(&["update-index", "--add", "a.txt", "d/b.txt"]);
    let tree1 = repo.ok(&["write-tree"]).trim().to_owned();
    let first = repo.ok(&["commit-tree", &tree1, "-m", "first"]).trim().to_owned();
    repo.ok(&["update-ref", "refs/heads/main", &first]);
    repo.ok(&["symbolic-ref", "HEAD", "refs/heads/main"]);
    repo.write("a.txt", "alpha two\n");
    repo.ok(&["update-index", "--add", "a.txt"]);
    let tree2 = repo.ok(&["write-tree"]).trim().to_owned();
    let second = repo.ok(&["commit-tree", &tree2, "-p", &first, "-m", "second"]).trim().to_owned();
    repo.ok(&["update-ref", "refs/heads/main", &second]);

    let objects = repo.ok(&["rev-list", "--objects", "main"]);
    let object_count = objects.lines().count();
    let packed = repo.ok_stdin(&["pack-objects", ".git/objects/pack/pack"], objects.as_bytes());
    let pack = packed.trim().to_owned();
    assert_eq!(pack.len(), 40, "{packed}");
    let idx = format!(".git/objects/pack/pack-{pack}.idx");
    assert!(repo.exists(&idx), "{idx}");
    assert!(repo.exists(&format!(".git/objects/pack/pack-{pack}.pack")));
    let verified = repo.ok(&["verify-pack", "-v", &idx]);
    assert!(verified.contains(&first), "{verified}");
    assert!(verified.contains(&second), "{verified}");
    assert!(verified.contains(".pack: ok"), "{verified}");

    repo.ok(&["prune-packed"]);
    let counts = repo.ok(&["count-objects", "-v"]);
    assert!(counts.lines().any(|line| line == "count: 0"), "{counts}");
    assert!(counts.lines().any(|line| line == "packs: 1"), "{counts}");
    assert!(counts.lines().any(|line| line == format!("in-pack: {object_count}")), "{counts}");
    assert_eq!(repo.ok(&["cat-file", "-p", "main:a.txt"]), "alpha two\n");
    assert_eq!(repo.ok(&["rev-list", "--count", "main"]).trim(), "2");
    let clean = repo.run(&["fsck", "--no-dangling"]);
    assert!(clean.status.success(), "{}", String::from_utf8_lossy(&clean.stderr));

    let mirror = workspace.init("mirror");
    let pack_bytes = fs::read(repo.path.join(format!(".git/objects/pack/pack-{pack}.pack"))).unwrap();
    let installed = mirror.ok_stdin(&["index-pack", "--stdin"], &pack_bytes);
    assert!(installed.contains(&pack), "{installed}");
    mirror.ok(&["update-ref", "refs/heads/main", &second]);
    assert_eq!(mirror.ok(&["cat-file", "-p", "main:a.txt"]), "alpha two\n");
    assert_eq!(mirror.ok(&["rev-list", "--count", "main"]).trim(), "2");
    let mirror_counts = mirror.ok(&["count-objects", "-v"]);
    assert!(mirror_counts.lines().any(|line| line == format!("in-pack: {object_count}")), "{mirror_counts}");
    let mirror_fsck = mirror.run(&["fsck", "--no-dangling"]);
    assert!(mirror_fsck.status.success(), "{}", String::from_utf8_lossy(&mirror_fsck.stderr));
}

/// repack -Adb writes a single-pack bitmap index whose header names the pack and whose
/// trailer checksum closes the file.
#[test]
fn repack_with_bitmaps_writes_a_single_pack_bitmap() {
    let workspace = Workspace::new("repack-bitmap");
    let repo = workspace.init("repo");
    repo.ok(&["config", "user.name", "Workflow Tester"]);
    repo.ok(&["config", "user.email", "workflow@example.com"]);
    repo.write("a.txt", "alpha\n");
    repo.ok(&["update-index", "--add", "a.txt"]);
    let tree = repo.ok(&["write-tree"]).trim().to_owned();
    let commit = repo.ok(&["commit-tree", &tree, "-m", "first"]).trim().to_owned();
    repo.ok(&["update-ref", "refs/heads/main", &commit]);
    repo.ok(&["symbolic-ref", "HEAD", "refs/heads/main"]);
    repo.ok(&["repack", "-Adb"]);
    let pack_dir = repo.path.join(".git/objects/pack");
    let pack = fs::read_dir(&pack_dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "pack"))
        .expect("a pack after repack");
    let bytes = fs::read(pack.with_extension("bitmap")).unwrap();
    assert_eq!(&bytes[..4], b"BITM");
    assert_eq!(&bytes[4..6], &[0, 1]);
    let options = u16::from_be_bytes([bytes[6], bytes[7]]);
    assert_eq!(options & 1, 1);
    assert_eq!(u32::from_be_bytes(bytes[8..12].try_into().unwrap()), 1);
    let pack_bytes = fs::read(&pack).unwrap();
    assert_eq!(&bytes[12..32], &pack_bytes[pack_bytes.len() - 20..]);
    assert!(bytes.len() >= 32 + 20);

    repo.write("b.txt", "beta\n");
    repo.ok(&["update-index", "--add", "b.txt"]);
    let second_tree = repo.ok(&["write-tree"]).trim().to_owned();
    let second = repo.ok(&["commit-tree", &second_tree, "-p", &commit, "-m", "second"]).trim().to_owned();
    repo.ok(&["update-ref", "refs/heads/other", &second]);
    let input = format!("{commit}\n");
    let only = repo.ok_stdin(&["pack-objects", "--revs", "--write-bitmap-index", "only"], input.as_bytes());
    let only = only.trim();
    assert!(!repo.exists(&format!("only-{only}.bitmap")));
}

/// A repository with compatObjectFormat maps a nested tree to the other hash in the same
/// transaction that wrote its subtrees.
#[test]
fn compat_object_format_writes_nested_trees_in_one_transaction() {
    let workspace = Workspace::new("compat-tree");
    let repo = workspace.init("repo");
    repo.ok(&["config", "core.repositoryformatversion", "1"]);
    repo.ok(&["config", "extensions.objectformat", "sha1"]);
    repo.ok(&["config", "extensions.compatobjectformat", "sha256"]);
    repo.write("dir/file.txt", "alpha\n");
    repo.ok(&["update-index", "--add", "dir/file.txt"]);
    let tree = repo.ok(&["write-tree"]).trim().to_owned();
    assert_eq!(tree.len(), 40);
    let compat = repo.ok(&["rev-parse", "--output-object-format=sha256", &tree]).trim().to_owned();
    assert_eq!(compat.len(), 64);
}

/// switch creates and moves between branches and restore rewrites the index and worktree from a
/// source tree, all natively on one repository.
#[test]
fn switch_and_restore_run_natively() {
    let workspace = Workspace::new("switch");
    let repo = workspace.init("repo");
    repo.ok(&["config", "user.name", "Workflow Tester"]);
    repo.ok(&["config", "user.email", "workflow@example.com"]);

    repo.write("a.txt", "alpha\n");
    repo.write("keep.txt", "keep\n");
    repo.ok(&["update-index", "--add", "a.txt", "keep.txt"]);
    let tree1 = repo.ok(&["write-tree"]).trim().to_owned();
    let first = repo.ok(&["commit-tree", &tree1, "-m", "first"]).trim().to_owned();
    repo.ok(&["update-ref", "refs/heads/main", &first]);
    repo.ok(&["symbolic-ref", "HEAD", "refs/heads/main"]);

    let created = repo.run(&["switch", "-c", "topic"]);
    assert!(created.status.success(), "{}", String::from_utf8_lossy(&created.stderr));
    assert!(String::from_utf8_lossy(&created.stderr).contains("Switched to a new branch 'topic'"));
    assert_eq!(repo.ok(&["symbolic-ref", "HEAD"]).trim(), "refs/heads/topic");

    repo.write("a.txt", "alpha\nbeta\n");
    repo.write("added.txt", "new\n");
    repo.ok(&["update-index", "--add", "a.txt", "added.txt"]);
    let tree2 = repo.ok(&["write-tree"]).trim().to_owned();
    let second = repo.ok(&["commit-tree", &tree2, "-p", &first, "-m", "second"]).trim().to_owned();
    repo.ok(&["update-ref", "refs/heads/topic", &second]);

    let switched = repo.run(&["switch", "main"]);
    assert!(switched.status.success(), "{}", String::from_utf8_lossy(&switched.stderr));
    assert_eq!(repo.head(), first);
    assert_eq!(fs::read_to_string(repo.path.join("a.txt")).unwrap(), "alpha\n");
    assert!(!repo.exists("added.txt"));

    repo.ok(&["restore", "--source=topic", "--", "a.txt", "added.txt"]);
    assert_eq!(fs::read_to_string(repo.path.join("a.txt")).unwrap(), "alpha\nbeta\n");
    assert_eq!(fs::read_to_string(repo.path.join("added.txt")).unwrap(), "new\n");
    let status = repo.ok(&["status", "--porcelain"]);
    assert!(status.contains(" M a.txt"), "{status}");
    assert!(status.contains("?? added.txt"), "{status}");

    repo.ok(&["restore", "--staged", "--source=topic", "--", "a.txt"]);
    let staged = repo.ok(&["diff-index", "--cached", "--name-only", "HEAD"]);
    assert_eq!(staged.lines().collect::<Vec<_>>(), vec!["a.txt"]);
    let status = repo.ok(&["status", "--porcelain"]);
    assert!(status.contains("M  a.txt"), "{status}");
    assert!(status.contains("?? added.txt"), "{status}");

    repo.ok(&["restore", "--staged", "--source=HEAD", "--", "a.txt"]);
    assert_eq!(repo.ok(&["diff-index", "--cached", "--name-only", "HEAD"]), "");
    repo.ok(&["restore", "--", "a.txt"]);
    assert_eq!(fs::read_to_string(repo.path.join("a.txt")).unwrap(), "alpha\n");

    repo.write("keep.txt", "changed\n");
    repo.ok(&["restore", "keep.txt"]);
    assert_eq!(fs::read_to_string(repo.path.join("keep.txt")).unwrap(), "keep\n");

    let branches = repo.ok(&["branch", "--list"]);
    assert!(branches.contains("* main"), "{branches}");
    assert!(branches.contains("topic"), "{branches}");
}

/// Clone, fetch and send-pack compose natively over a local transport: a bare origin is seeded
/// from a working repository, cloned into a working copy, a commit is pushed back to the
/// origin, a second clone reads it, a new branch is pushed and fetched, and a bare clone
/// mirrors the refs.
#[test]
fn clone_fetch_push_lifecycle_runs_natively() {
    let workspace = Workspace::new("clone-fetch-push");
    let bare_init = command_at(&workspace.home, &workspace.root, &workspace.root, &["init", "--bare", "origin.git"])
        .output()
        .unwrap();
    assert!(bare_init.status.success(), "bare init failed: {}", String::from_utf8_lossy(&bare_init.stderr));
    let origin = workspace.repo("origin.git");
    let origin_path = origin.path.to_str().unwrap();

    let seed = workspace.init("seed");
    seed.write("hello.txt", "hello\n");
    seed.write("dir/nested.txt", "nested\n");
    seed.ok(&["update-index", "--add", "hello.txt", "dir/nested.txt"]);
    let tree1 = seed.ok(&["write-tree"]).trim().to_owned();
    let first = seed.ok(&["commit-tree", &tree1, "-m", "first"]).trim().to_owned();
    seed.ok(&["update-ref", "refs/heads/main", &first]);
    seed.ok(&["symbolic-ref", "HEAD", "refs/heads/main"]);
    seed.ok(&["send-pack", origin_path, "main"]);
    origin.ok(&["symbolic-ref", "HEAD", "refs/heads/main"]);
    assert_eq!(origin.ok(&["rev-parse", "refs/heads/main"]).trim(), first);

    let cloned = command_at(&workspace.home, &workspace.root, &workspace.root, &["clone", origin_path, "work"])
        .output()
        .unwrap();
    assert!(cloned.status.success(), "clone failed: {}", String::from_utf8_lossy(&cloned.stderr));
    let work = workspace.repo("work");
    assert!(work.path.join(".git").is_dir());
    assert_eq!(work.head(), first);
    assert_eq!(work.ok(&["symbolic-ref", "HEAD"]).trim(), "refs/heads/main");
    assert_eq!(fs::read_to_string(work.path.join("hello.txt")).unwrap(), "hello\n");
    assert_eq!(fs::read_to_string(work.path.join("dir/nested.txt")).unwrap(), "nested\n");
    assert_eq!(work.ok(&["config", "remote.origin.url"]).trim(), origin_path);

    work.write("hello.txt", "hello\nworld\n");
    work.write("new.txt", "new\n");
    work.ok(&["update-index", "--add", "hello.txt", "new.txt"]);
    let tree2 = work.ok(&["write-tree"]).trim().to_owned();
    let second = work.ok(&["commit-tree", &tree2, "-p", &first, "-m", "second"]).trim().to_owned();
    work.ok(&["update-ref", "refs/heads/main", &second]);
    work.ok(&["send-pack", origin_path, "main"]);
    assert_eq!(origin.ok(&["rev-parse", "refs/heads/main"]).trim(), second);
    assert_eq!(origin.ok(&["cat-file", "-p", &format!("{second}:new.txt")]), "new\n");

    let cloned2 = command_at(&workspace.home, &workspace.root, &workspace.root, &["clone", origin_path, "work2"])
        .output()
        .unwrap();
    assert!(cloned2.status.success(), "second clone failed: {}", String::from_utf8_lossy(&cloned2.stderr));
    let work2 = workspace.repo("work2");
    assert_eq!(work2.head(), second);
    assert_eq!(fs::read_to_string(work2.path.join("hello.txt")).unwrap(), "hello\nworld\n");

    work2.write("topic.txt", "topic\n");
    work2.ok(&["update-index", "--add", "topic.txt"]);
    let tree3 = work2.ok(&["write-tree"]).trim().to_owned();
    let third = work2.ok(&["commit-tree", &tree3, "-p", &second, "-m", "third"]).trim().to_owned();
    work2.ok(&["update-ref", "refs/heads/topic", &third]);
    work2.ok(&["send-pack", origin_path, "topic"]);
    assert_eq!(origin.ok(&["rev-parse", "refs/heads/topic"]).trim(), third);

    work.ok(&["fetch", "origin"]);
    let listing = work.ok(&["ls-remote", origin_path]);
    assert!(listing.contains(&format!("{third}\trefs/heads/topic")), "{listing}");
    assert_eq!(work.ok(&["cat-file", "-p", &format!("{third}:topic.txt")]), "topic\n");
    assert_eq!(work.ok(&["rev-parse", "refs/remotes/origin/topic"]).trim(), third);

    let bare = command_at(&workspace.home, &workspace.root, &workspace.root, &["clone", "--bare", origin_path, "bare.git"])
        .output()
        .unwrap();
    assert!(bare.status.success(), "bare clone failed: {}", String::from_utf8_lossy(&bare.stderr));
    let bare_repo = workspace.repo("bare.git");
    assert_eq!(bare_repo.ok(&["rev-parse", "refs/heads/main"]).trim(), second);
    assert_eq!(bare_repo.ok(&["rev-parse", "refs/heads/topic"]).trim(), third);
}

/// `git push` selects the default remote and refspec, sets upstream with `-u`, reports
/// porcelain status and deletes a remote branch, all natively over a local transport.
#[test]
fn push_defaults_tracking_and_porcelain_run_natively() {
    let workspace = Workspace::new("push");
    let bare = command_at(&workspace.home, &workspace.root, &workspace.root, &["init", "--bare", "origin.git"])
        .output()
        .unwrap();
    assert!(bare.status.success(), "bare init failed: {}", String::from_utf8_lossy(&bare.stderr));
    let origin = workspace.repo("origin.git");
    let origin_path = origin.path.to_str().unwrap();

    let repo = workspace.init("repo");
    repo.write("a.txt", "alpha\n");
    repo.ok(&["update-index", "--add", "a.txt"]);
    let tree = repo.ok(&["write-tree"]).trim().to_owned();
    let first = repo.ok(&["commit-tree", &tree, "-m", "first"]).trim().to_owned();
    repo.ok(&["update-ref", "refs/heads/main", &first]);
    repo.ok(&["symbolic-ref", "HEAD", "refs/heads/main"]);
    repo.ok(&["remote", "add", "origin", origin_path]);
    repo.ok(&["push", "-u", "origin", "main"]);
    assert_eq!(origin.ok(&["rev-parse", "refs/heads/main"]).trim(), first);
    assert_eq!(repo.ok(&["config", "branch.main.remote"]).trim(), "origin");
    assert_eq!(repo.ok(&["config", "branch.main.merge"]).trim(), "refs/heads/main");
    assert_eq!(repo.ok(&["rev-parse", "refs/remotes/origin/main"]).trim(), first);

    let porcelain = repo.ok(&["push", "--porcelain", "origin", "main"]);
    assert_eq!(
        porcelain,
        format!("To {origin_path}\n=\trefs/heads/main:refs/heads/main\t[up to date]\nDone\n")
    );
    repo.ok(&["push", "origin", "--delete", "main"]);
    assert!(!origin.run(&["show-ref", "--verify", "refs/heads/main"]).status.success());
}

/// Zip archives preserve Git's headers, attributes and EXTENDED_TIMESTAMP layout through rawzip.
#[test]
fn zip_archive_serialization_matches_git_layout() {
    const MTIME: u32 = 1_700_000_000;
    let workspace = Workspace::new("archive-zip");
    let repo = workspace.init("repo");
    repo.ok(&["config", "user.name", "Workflow Tester"]);
    repo.ok(&["config", "user.email", "workflow@example.com"]);
    repo.write("dir/file.txt", &"alpha\n".repeat(64));
    fs::write(repo.path.join("data.bin"), b"binary\0content\n").unwrap();
    repo.write("caf\u{e9}.txt", "unicode\n");
    repo.write("caf\\\u{e9}.txt", "backslash unicode\n");
    repo.write("repeat.txt", &"hello world\n".repeat(64));
    repo.ok(&[
        "update-index",
        "--add",
        "dir/file.txt",
        "data.bin",
        "caf\u{e9}.txt",
        "caf\\\u{e9}.txt",
        "repeat.txt",
    ]);
    let exec_oid =
        repo.ok_stdin(&["hash-object", "-w", "--stdin"], b"#!/bin/sh\necho hi\n").trim().to_owned();
    repo.ok(&["update-index", "--add", "--cacheinfo", &format!("100755,{exec_oid},exec.sh")]);
    let link_oid = repo.ok_stdin(&["hash-object", "-w", "--stdin"], b"dir/file.txt").trim().to_owned();
    repo.ok(&["update-index", "--add", "--cacheinfo", &format!("120000,{link_oid},link")]);
    let tree = repo.ok(&["write-tree"]).trim().to_owned();
    let commit = repo.ok(&["commit-tree", &tree, "-m", "zip archive"]).trim().to_owned();
    repo.ok(&["update-ref", "refs/heads/main", &commit]);
    repo.ok(&["symbolic-ref", "HEAD", "refs/heads/main"]);

    let mtime = format!("--mtime=@{MTIME} +0000");
    repo.ok(&["archive", "--format=zip", &mtime, "-o", "archive.zip", "HEAD"]);
    let bytes = fs::read(repo.path.join("archive.zip")).unwrap();
    let parsed = parse_zip(&bytes);
    assert_eq!(parsed.comment, commit.as_bytes());
    assert_eq!(parsed.entries.len(), 8);
    assert!(parsed.entries.iter().all(|entry| entry.version_needed == 10));

    let dir = parsed.entry(b"dir/");
    assert_eq!((dir.made_by, dir.flags, dir.method), (0, 0, 0));
    assert_eq!((dir.compressed, dir.uncompressed, dir.internal), (0, 0, 0));
    assert_eq!(dir.external, 16);
    assert_eq!((dir.time, dir.date), (45482, 22382));

    let file = parsed.entry(b"dir/file.txt");
    assert_eq!((file.made_by, file.flags, file.method), (0, 0, 8));
    assert_eq!(file.internal, 1);
    assert_eq!(file.external, 0);
    assert_eq!(file.uncompressed, 384);
    assert!(file.compressed < file.uncompressed);

    let exec = parsed.entry(b"exec.sh");
    assert_eq!(exec.made_by, 0x0317);
    assert_eq!(exec.external, 0o100755 << 16);
    assert_eq!(exec.internal, 1);
    assert_eq!(exec.uncompressed, 18);

    let link = parsed.entry(b"link");
    assert_eq!(link.made_by, 0x0317);
    assert_eq!(link.method, 0);
    assert_eq!(link.external, (0o120777) << 16);
    assert_eq!(link.uncompressed, b"dir/file.txt".len() as u32);

    let binary = parsed.entry(b"data.bin");
    assert_eq!(binary.internal, 0);
    assert_eq!(binary.external, 0);
    assert_eq!(binary.flags & 0x0800, 0);

    let unicode = parsed.entry("caf\u{e9}.txt".as_bytes());
    assert_eq!(unicode.flags & 0x0800, 0x0800);
    assert_eq!(unicode.internal, 1);

    let backslash = parsed.entry(b"caf\\\xc3\xa9.txt");
    assert_eq!(backslash.flags & 0x0800, 0x0800);
    assert_eq!(backslash.internal, 1);
    assert_eq!(backslash.uncompressed, 18);

    let repeat = parsed.entry(b"repeat.txt");
    assert_eq!(repeat.method, 8);
    assert_eq!(repeat.uncompressed, 768);
    assert!(repeat.compressed < repeat.uncompressed);

    let ut = [1, MTIME.to_le_bytes()[0], MTIME.to_le_bytes()[1], MTIME.to_le_bytes()[2], MTIME.to_le_bytes()[3]];
    for entry in &parsed.entries {
        let local = parse_local(&bytes, entry);
        assert_eq!(local.name, entry.name);
        assert_eq!(
            (local.version_needed, local.flags, local.method, local.crc),
            (entry.version_needed, entry.flags, entry.method, entry.crc)
        );
        assert_eq!((local.compressed, local.uncompressed), (entry.compressed, entry.uncompressed));
        assert_eq!((local.time, local.date), (entry.time, entry.date));
        assert_eq!(local.extra, entry.extra);
        assert_eq!(extra_field(&entry.extra, 0x5455), Some(ut.as_slice()));
    }

    repo.ok(&["archive", "-0", "--format=zip", &mtime, "-o", "stored.zip", "HEAD"]);
    let stored = fs::read(repo.path.join("stored.zip")).unwrap();
    let stored = parse_zip(&stored);
    assert!(stored.entries.iter().all(|entry| entry.method == 0));
    let repeat = stored.entry(b"repeat.txt");
    assert_eq!((repeat.compressed, repeat.uncompressed), (768, 768));

    repo.ok(&[
        "archive",
        "--format=zip",
        "--mtime=@2147483648 +0000",
        "-o",
        "late.zip",
        "HEAD",
    ]);
    let late = fs::read(repo.path.join("late.zip")).unwrap();
    let late = parse_zip(&late);
    for entry in &late.entries {
        assert_eq!(extra_field(&entry.extra, 0x5455), None);
        let local = parse_local(&late.bytes, entry);
        assert_eq!(extra_field(&local.extra, 0x5455), None);
    }

    repo.ok(&["archive", "--format=zip", "--mtime=@0 +0000", "-o", "epoch.zip", "HEAD"]);
    let epoch = fs::read(repo.path.join("epoch.zip")).unwrap();
    let epoch = parse_zip(&epoch);
    for entry in &epoch.entries {
        assert_eq!((entry.time, entry.date), (0, 0xec21));
        let local = parse_local(&epoch.bytes, entry);
        let raw = &epoch.bytes[entry.offset as usize + 10..entry.offset as usize + 14];
        assert_eq!(raw, [0, 0, 0x21, 0xec]);
        assert_eq!(extra_field(&entry.extra, 0x5455), Some(&[1u8, 0, 0, 0, 0][..]));
        assert_eq!(local.extra, entry.extra);
    }
}

struct ParsedZip<'a> {
    bytes: &'a [u8],
    entries: Vec<CentralEntry>,
    comment: &'a [u8],
}

impl ParsedZip<'_> {
    fn entry(&self, name: &[u8]) -> &CentralEntry {
        self.entries
            .iter()
            .find(|entry| entry.name == name)
            .unwrap_or_else(|| panic!("missing entry {}", String::from_utf8_lossy(name)))
    }
}

struct CentralEntry {
    name: Vec<u8>,
    extra: Vec<u8>,
    made_by: u16,
    version_needed: u16,
    flags: u16,
    method: u16,
    time: u16,
    date: u16,
    crc: u32,
    compressed: u32,
    uncompressed: u32,
    internal: u16,
    external: u32,
    offset: u32,
}

struct LocalEntry {
    name: Vec<u8>,
    extra: Vec<u8>,
    version_needed: u16,
    flags: u16,
    method: u16,
    time: u16,
    date: u16,
    crc: u32,
    compressed: u32,
    uncompressed: u32,
}

fn le16(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap())
}

fn le32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

fn extra_field(extra: &[u8], wanted: u16) -> Option<&[u8]> {
    let mut at = 0;
    while at + 4 <= extra.len() {
        let id = le16(extra, at);
        let size = le16(extra, at + 2) as usize;
        let body = &extra[at + 4..at + 4 + size];
        if id == wanted {
            return Some(body);
        }
        at += 4 + size;
    }
    None
}

fn parse_zip(bytes: &[u8]) -> ParsedZip<'_> {
    let eocd = (0..=bytes.len() - 22).rev().find(|&at| le32(bytes, at) == 0x0605_4b50).unwrap();
    let comment_len = le16(bytes, eocd + 20) as usize;
    assert_eq!(eocd + 22 + comment_len, bytes.len());
    assert_ne!(le32(bytes, eocd - 20), 0x0706_4b50);
    let count = le16(bytes, eocd + 10);
    let cd_size = le32(bytes, eocd + 12) as usize;
    let cd_offset = le32(bytes, eocd + 16) as usize;
    assert_eq!(eocd, cd_offset + cd_size);
    let mut entries = Vec::new();
    let mut at = cd_offset;
    for _ in 0..count {
        assert_eq!(le32(bytes, at), 0x0201_4b50);
        let name_len = le16(bytes, at + 28) as usize;
        let extra_len = le16(bytes, at + 30) as usize;
        let comment_len = le16(bytes, at + 32) as usize;
        let name = bytes[at + 46..at + 46 + name_len].to_vec();
        let extra = bytes[at + 46 + name_len..at + 46 + name_len + extra_len].to_vec();
        entries.push(CentralEntry {
            name,
            extra,
            made_by: le16(bytes, at + 4),
            version_needed: le16(bytes, at + 6),
            flags: le16(bytes, at + 8),
            method: le16(bytes, at + 10),
            time: le16(bytes, at + 12),
            date: le16(bytes, at + 14),
            crc: le32(bytes, at + 16),
            compressed: le32(bytes, at + 20),
            uncompressed: le32(bytes, at + 24),
            internal: le16(bytes, at + 36),
            external: le32(bytes, at + 38),
            offset: le32(bytes, at + 42),
        });
        at += 46 + name_len + extra_len + comment_len;
    }
    assert_eq!(at, eocd);
    ParsedZip { bytes, entries, comment: &bytes[eocd + 22..] }
}

fn parse_local(bytes: &[u8], entry: &CentralEntry) -> LocalEntry {
    let at = entry.offset as usize;
    assert_eq!(le32(bytes, at), 0x0403_4b50);
    let name_len = le16(bytes, at + 26) as usize;
    let extra_len = le16(bytes, at + 28) as usize;
    LocalEntry {
        name: bytes[at + 30..at + 30 + name_len].to_vec(),
        extra: bytes[at + 30 + name_len..at + 30 + name_len + extra_len].to_vec(),
        version_needed: le16(bytes, at + 4),
        flags: le16(bytes, at + 6),
        method: le16(bytes, at + 8),
        time: le16(bytes, at + 10),
        date: le16(bytes, at + 12),
        crc: le32(bytes, at + 14),
        compressed: le32(bytes, at + 18),
        uncompressed: le32(bytes, at + 22),
    }
}

/// A submodule initialized in a linked worktree lives under that worktree's own git directory,
/// and switching the superproject with --recurse-submodules clears only the linked core.worktree.
#[test]
fn linked_worktree_submodule_uses_its_own_git_dir() {
    let workspace = Workspace::new("linked-submodule");
    fs::write(workspace.home.join("gitconfig"), "[protocol \"file\"]\n\tallow = always\n").unwrap();
    fs::create_dir_all(workspace.root.join("origin")).unwrap();
    let sub = workspace.init("origin/sub");
    sub.write("file1", "base\n");
    sub.ok(&["add", "file1"]);
    sub.ok(&["commit", "-m", "file1"]);
    let origin_main = workspace.init("origin/main");
    origin_main.write("first", "first\n");
    origin_main.ok(&["add", "first"]);
    origin_main.ok(&["commit", "-m", "first"]);
    let first = origin_main.head();
    origin_main.ok(&["submodule", "add", "../sub"]);
    origin_main.ok(&["commit", "-m", "add sub"]);

    let root = workspace.repo("");
    root.ok(&["clone", "--recursive", "origin/main", "main"]);
    let main = workspace.repo("main");
    let linked_path = workspace.root.join("linked");
    main.ok(&["worktree", "add", "--detach", linked_path.to_str().unwrap(), "HEAD"]);
    let linked = workspace.repo("linked");
    linked.ok(&["submodule", "update", "--init"]);

    let linked_sub_gitdir = main.path.join(".git/worktrees/linked/modules/sub");
    assert_eq!(
        fs::read_to_string(linked.path.join("sub/.git")).unwrap(),
        "gitdir: ../../main/.git/worktrees/linked/modules/sub\n"
    );
    assert_eq!(
        linked.ok_in(&linked.path.join("sub"), &["config", "--get", "core.worktree"]).trim(),
        "../../../../../../linked/sub"
    );
    assert_eq!(
        main.ok_in(&main.path.join("sub"), &["config", "--get", "core.worktree"]).trim(),
        "../../../sub"
    );

    linked.ok(&["checkout", "--recurse-submodules", &first]);
    let unset = main.run_in(&linked_sub_gitdir, &["config", "--get", "core.worktree"]);
    assert_eq!(unset.status.code(), Some(1));
    assert!(unset.stdout.is_empty());
    assert_eq!(
        main.ok_in(&main.path.join("sub"), &["config", "--get", "core.worktree"]).trim(),
        "../../../sub"
    );
    assert!(main.ok_in(&linked_sub_gitdir, &["log", "--format=%s"]).contains("file1"));
}

/// `--end-of-options` stops option parsing for diff-tree, diff-index, diff-files and rev-list,
/// while `--` still separates paths and dashed ref names remain revisions.
#[test]
fn end_of_options_stops_diff_option_parsing() {
    let workspace = Workspace::new("end-of-options");
    let repo = workspace.init("repo");
    repo.ok(&["config", "user.name", "Workflow Tester"]);
    repo.ok(&["config", "user.email", "workflow@example.com"]);

    repo.write("a.txt", "alpha\n");
    repo.write("b.txt", "beta\n");
    repo.ok(&["update-index", "--add", "a.txt", "b.txt"]);
    let tree1 = repo.ok(&["write-tree"]).trim().to_owned();
    let first = repo.ok(&["commit-tree", &tree1, "-m", "first"]).trim().to_owned();
    repo.ok(&["update-ref", "refs/heads/main", &first]);
    repo.ok(&["symbolic-ref", "HEAD", "refs/heads/main"]);
    repo.write("a.txt", "alpha two\n");
    repo.ok(&["update-index", "--add", "a.txt"]);
    let tree2 = repo.ok(&["write-tree"]).trim().to_owned();
    let second = repo.ok(&["commit-tree", &tree2, "-p", &first, "-m", "second"]).trim().to_owned();
    repo.ok(&["update-ref", "refs/heads/main", &second]);
    repo.ok(&["update-ref", "refs/heads/--source", &second]);

    let tree_diff = repo.ok(&["diff-tree", "HEAD"]);
    assert!(tree_diff.contains("a.txt"), "{tree_diff}");
    assert_eq!(repo.ok(&["diff-tree", "--end-of-options", "HEAD"]), tree_diff);
    assert_eq!(repo.ok(&["diff-tree", "--end-of-options", "HEAD", "--", "a.txt"]), tree_diff);
    assert_eq!(repo.ok(&["diff-tree", "HEAD", "--end-of-options"]), tree_diff);
    assert_eq!(repo.ok(&["diff-tree", "--end-of-options", "--source"]), tree_diff);

    repo.write("a.txt", "alpha three\n");
    let index_diff = repo.ok(&["diff-index", "HEAD"]);
    assert!(index_diff.contains("a.txt"), "{index_diff}");
    assert_eq!(repo.ok(&["diff-index", "--end-of-options", "HEAD"]), index_diff);
    assert_eq!(repo.ok(&["diff-index", "--end-of-options", "HEAD", "--", "a.txt"]), index_diff);
    assert_eq!(repo.ok(&["diff-index", "HEAD", "--end-of-options"]), index_diff);

    let files_diff = repo.ok(&["diff-files"]);
    assert!(files_diff.contains("a.txt"), "{files_diff}");
    assert_eq!(repo.ok(&["diff-files", "--end-of-options"]), files_diff);
    assert_eq!(repo.ok(&["diff-files", "--end-of-options", "--", "a.txt"]), files_diff);

    let range_diff = repo.ok(&["range-diff", "--end-of-options", "HEAD~1..HEAD", "HEAD~1..HEAD"]);
    assert!(range_diff.contains("="), "{range_diff}");

    let log_path = repo.ok(&["log", "--format=%s", "HEAD", "--", "a.txt"]);
    assert!(log_path.contains("second") && log_path.contains("first"), "{log_path}");
    assert_eq!(repo.ok(&["log", "--format=%s", "--end-of-options", "HEAD", "--", "a.txt"]), log_path);
    assert_eq!(repo.ok(&["log", "--format=%s", "HEAD", "--end-of-options", "--", "a.txt"]), log_path);
    let show_path = repo.ok(&["show", "--format=%s", "HEAD", "--", "a.txt"]);
    assert!(show_path.contains("alpha two"), "{show_path}");
    assert_eq!(repo.ok(&["show", "--format=%s", "--end-of-options", "HEAD", "--", "a.txt"]), show_path);

    for (arguments, option) in [
        (["diff-tree", "--end-of-options", "-x"].as_slice(), "-x"),
        (["diff-index", "--end-of-options", "--cached", "HEAD"].as_slice(), "--cached"),
        (["diff-index", "--end-of-options", "-x"].as_slice(), "-x"),
        (["diff-files", "--end-of-options", "-x"].as_slice(), "-x"),
        (["rev-list", "--end-of-options", "-x"].as_slice(), "-x"),
    ] {
        let failed = repo.run(arguments);
        assert_eq!(failed.status.code(), Some(128), "{arguments:?}");
        assert_eq!(
            String::from_utf8_lossy(&failed.stderr),
            format!("fatal: option '{option}' must come before non-option arguments\n"),
            "{arguments:?}"
        );
    }
}
