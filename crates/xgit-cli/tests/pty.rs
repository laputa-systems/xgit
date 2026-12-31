//! Kernel-PTY qualification for xgit's interactive commands.
//!
//! Every test drives the compiled xgit binary through a real terminal, sends
//! terminal keystrokes, asserts the semantic screen at stable prompts, checks
//! the exit status, and verifies the resulting index and worktree through xgit.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use ptytest::{CommandSpec, ExitStatus, Key, PtyTest, Scenario, ScreenSnapshot, Size, TestEnv};

const XGIT: &str = env!("CARGO_BIN_EXE_xgit");
const WAIT: Duration = Duration::from_secs(5);
const EXIT: Duration = Duration::from_secs(5);

const BASE_FILE: &str = "\
alpha
bravo
charlie
delta
echo
foxtrot
golf
hotel
india
juliet
kilo
lima
mike
november
oscar
papa
quebec
romeo
sierra
tango
";

const GIT_CONFIG: &str = "\
[user]
	name = PTY Tester
	email = pty@example.test
[init]
	defaultBranch = main
[core]
	autocrlf = false
[commit]
	gpgsign = false
";

fn modified_file() -> String {
    BASE_FILE.replace("bravo\n", "BRAVO-SELECTED\n").replace("sierra\n", "SIERRA-SKIPPED\n")
}

fn hunk_one_file() -> String {
    BASE_FILE.replace("bravo\n", "BRAVO-SELECTED\n")
}

fn hunk_two_file() -> String {
    BASE_FILE.replace("sierra\n", "SIERRA-SKIPPED\n")
}

#[derive(Clone)]
struct Paths {
    root: PathBuf,
    home: PathBuf,
    config: PathBuf,
    data: PathBuf,
    cache: PathBuf,
    state: PathBuf,
    temp: PathBuf,
    repo: PathBuf,
}

impl Paths {
    fn from_env(env: &TestEnv) -> Self {
        let paths = env.paths();
        let root = paths.root().to_path_buf();
        Self {
            repo: root.join("repo"),
            root,
            home: paths.home().to_path_buf(),
            config: paths.config().to_path_buf(),
            data: paths.data().to_path_buf(),
            cache: paths.cache().to_path_buf(),
            state: paths.state().to_path_buf(),
            temp: paths.temp().to_path_buf(),
        }
    }
}

/// Configure the hermetic environment so repository setup, PTY children, and
/// state assertions all read the same isolated config and identity.
fn configured_env(env: TestEnv, paths: &Paths) -> TestEnv {
    env.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CEILING_DIRECTORIES", &paths.root)
        .env("GIT_CONFIG_GLOBAL", paths.home.join(".gitconfig"))
        .env("GIT_TEST_FSYNC", "false")
        .env("GIT_AUTHOR_NAME", "PTY Tester")
        .env("GIT_AUTHOR_EMAIL", "pty@example.test")
        .env("GIT_COMMITTER_NAME", "PTY Tester")
        .env("GIT_COMMITTER_EMAIL", "pty@example.test")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
}

fn prepare() -> (TestEnv, Paths) {
    let env = TestEnv::hermetic().expect("create hermetic PTY environment");
    let paths = Paths::from_env(&env);
    fs::write(paths.home.join(".gitconfig"), GIT_CONFIG).expect("write global git config");
    let env = configured_env(env, &paths);
    fs::create_dir_all(&paths.repo).expect("create repository directory");
    let output = run_xgit(&paths, &paths.repo, &["init"]);
    assert!(
        output.status.success(),
        "xgit init failed: {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    (env, paths)
}

fn run_xgit(paths: &Paths, directory: &Path, arguments: &[&str]) -> Output {
    let mut command = Command::new(XGIT);
    command
        .args(arguments)
        .current_dir(directory)
        .stdin(Stdio::null())
        .env_clear()
        .env("HOME", &paths.home)
        .env("XDG_CONFIG_HOME", &paths.config)
        .env("XDG_DATA_HOME", &paths.data)
        .env("XDG_CACHE_HOME", &paths.cache)
        .env("XDG_STATE_HOME", &paths.state)
        .env("TMPDIR", &paths.temp)
        .env("TERM", "xterm-256color")
        .env("PATH", "/usr/bin:/bin")
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CEILING_DIRECTORIES", &paths.root)
        .env("GIT_CONFIG_GLOBAL", paths.home.join(".gitconfig"))
        .env("GIT_TEST_FSYNC", "false")
        .env("GIT_AUTHOR_NAME", "PTY Tester")
        .env("GIT_AUTHOR_EMAIL", "pty@example.test")
        .env("GIT_COMMITTER_NAME", "PTY Tester")
        .env("GIT_COMMITTER_EMAIL", "pty@example.test")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000");
    command.output().expect("run xgit")
}

fn xgit_ok(paths: &Paths, arguments: &[&str]) -> String {
    let output = run_xgit(paths, &paths.repo, arguments);
    assert!(
        output.status.success(),
        "xgit {arguments:?} failed: {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("xgit output is UTF-8")
}

fn commit_file(paths: &Paths, name: &str, contents: &str) {
    fs::write(paths.repo.join(name), contents).expect("write repository file");
    xgit_ok(paths, &["add", name]);
    xgit_ok(paths, &["commit", "-m", "initial commit"]);
}

fn write_worktree(paths: &Paths, name: &str, contents: &str) {
    fs::write(paths.repo.join(name), contents).expect("write worktree file");
}

fn worktree_file(paths: &Paths, name: &str) -> String {
    fs::read_to_string(paths.repo.join(name)).expect("read worktree file")
}

fn index_file(paths: &Paths, name: &str) -> String {
    let listing = xgit_ok(paths, &["ls-files", "-s", name]);
    let suffix = format!("\t{name}");
    let row = listing
        .lines()
        .find(|line| line.ends_with(&suffix))
        .unwrap_or_else(|| panic!("no index entry for {name}: {listing:?}"));
    let oid = row.split_whitespace().nth(1).expect("index object name");
    xgit_ok(paths, &["cat-file", "-p", oid])
}

fn head_file(paths: &Paths, name: &str) -> String {
    xgit_ok(paths, &["cat-file", "-p", &format!("HEAD:{name}")])
}

fn spawn_xgit(paths: &Paths, env: TestEnv, arguments: &[&str], label: &str) -> PtyTest {
    let command = CommandSpec::new(XGIT).args(arguments).current_dir(&paths.repo);
    let scenario = Scenario::new(label)
        .expect("valid scenario")
        .command(command)
        .size(Size::new(80, 24).expect("valid terminal size"))
        .environment(env);
    PtyTest::spawn(scenario).expect("spawn xgit on a kernel PTY")
}

fn wait_for(terminal: &mut PtyTest, needed: &[&str]) -> ScreenSnapshot {
    let deadline = terminal.deadline(WAIT);
    let description = format!("screen containing {needed:?}");
    match terminal.wait_for_screen(deadline, description.clone(), |screen| {
        needed.iter().all(|needle| screen.contains(needle))
    }) {
        Ok(screen) => screen,
        Err(error) => panic!(
            "timed out waiting for {description}: {error}\n--- current screen ---\n{}",
            terminal.screen()
        ),
    }
}

fn send_text(terminal: &mut PtyTest, text: &str) {
    let deadline = terminal.deadline(Duration::from_secs(2));
    if let Err(error) = terminal.send_text(deadline, text) {
        panic!("failed to send {text:?}: {error}\n--- current screen ---\n{}", terminal.screen());
    }
}

fn send_key(terminal: &mut PtyTest, key: Key) {
    let description = format!("{key:?}");
    let deadline = terminal.deadline(Duration::from_secs(2));
    if let Err(error) = terminal.send_key(deadline, key) {
        panic!("failed to send {description}: {error}\n--- current screen ---\n{}", terminal.screen());
    }
}

fn wait_for_clean_exit(terminal: &mut PtyTest) {
    let deadline = terminal.deadline(EXIT);
    let observed = match terminal.wait_for_exit(deadline) {
        Ok(status) => status,
        Err(error) => panic!(
            "timed out waiting for xgit exit: {error}\n--- current screen ---\n{}",
            terminal.screen()
        ),
    };
    assert_eq!(observed, ExitStatus::Code(0), "unexpected exit:\n{}", terminal.screen());
    let deadline = terminal.deadline(EXIT);
    let reaped = terminal.finish(deadline).expect("reap xgit");
    assert_eq!(reaped, ExitStatus::Code(0), "unexpected reaped status:\n{}", terminal.screen());
}

#[test]
fn add_p_stages_selected_hunk_and_skips_other() {
    let (env, paths) = prepare();
    commit_file(&paths, "file.txt", BASE_FILE);
    write_worktree(&paths, "file.txt", &modified_file());

    let mut terminal = spawn_xgit(&paths, env, &["add", "-p"], "add p two hunks");

    let first = wait_for(&mut terminal, &["(1/2) Stage this hunk"]);
    assert!(first.contains("BRAVO-SELECTED"), "first hunk not shown:\n{first}");
    assert!(!first.contains("SIERRA-SKIPPED"), "second hunk shown early:\n{first}");
    send_text(&mut terminal, "y\n");

    let second = wait_for(&mut terminal, &["(2/2) Stage this hunk"]);
    assert!(second.contains("SIERRA-SKIPPED"), "second hunk not shown:\n{second}");
    send_text(&mut terminal, "n\n");

    wait_for_clean_exit(&mut terminal);

    assert_eq!(index_file(&paths, "file.txt"), hunk_one_file());
    assert_eq!(worktree_file(&paths, "file.txt"), modified_file());
    assert_eq!(head_file(&paths, "file.txt"), BASE_FILE);
}

#[test]
fn add_i_update_stages_selected_worktree_path() {
    let (env, paths) = prepare();
    commit_file(&paths, "file.txt", BASE_FILE);
    write_worktree(&paths, "file.txt", &modified_file());

    let mut terminal = spawn_xgit(&paths, env, &["add", "-i"], "add i update flow");

    let initial = wait_for(&mut terminal, &["*** Commands ***", "What now> ", "file.txt"]);
    assert!(initial.contains("+2/-2"), "status summary missing:\n{initial}");
    send_text(&mut terminal, "u\n");

    let update = wait_for(&mut terminal, &["Update>> ", "file.txt"]);
    assert!(update.contains("staged"), "update list header missing:\n{update}");
    send_text(&mut terminal, "1\n");

    let selected = wait_for(&mut terminal, &["Update>> ", "* 1:"]);
    assert!(selected.contains("file.txt"), "selected path missing:\n{selected}");
    send_text(&mut terminal, "\n");

    let updated = wait_for(&mut terminal, &["updated 1 path", "What now> "]);
    assert!(updated.contains("*** Commands ***"), "menu did not return:\n{updated}");
    send_text(&mut terminal, "q\n");
    let bye = wait_for(&mut terminal, &["Bye."]);
    assert!(bye.contains("What now> "), "quit prompt missing:\n{bye}");

    wait_for_clean_exit(&mut terminal);

    assert_eq!(index_file(&paths, "file.txt"), modified_file());
    assert_eq!(worktree_file(&paths, "file.txt"), modified_file());
    assert_eq!(head_file(&paths, "file.txt"), BASE_FILE);
}

#[test]
fn reset_p_unstages_selected_hunk_and_keeps_other_staged() {
    let (env, paths) = prepare();
    commit_file(&paths, "file.txt", BASE_FILE);
    write_worktree(&paths, "file.txt", &modified_file());
    xgit_ok(&paths, &["add", "file.txt"]);
    assert_eq!(index_file(&paths, "file.txt"), modified_file());

    let mut terminal = spawn_xgit(&paths, env, &["reset", "-p"], "reset p unstage hunk");

    let first = wait_for(&mut terminal, &["(1/2) Unstage this hunk"]);
    assert!(first.contains("BRAVO-SELECTED") && first.contains("bravo"), "first hunk not shown:\n{first}");
    send_text(&mut terminal, "y\n");

    let second = wait_for(&mut terminal, &["(2/2) Unstage this hunk"]);
    assert!(second.contains("SIERRA-SKIPPED") && second.contains("sierra"), "second hunk not shown:\n{second}");
    send_text(&mut terminal, "n\n");

    wait_for_clean_exit(&mut terminal);

    assert_eq!(index_file(&paths, "file.txt"), hunk_two_file());
    assert_eq!(worktree_file(&paths, "file.txt"), modified_file());
    assert_eq!(head_file(&paths, "file.txt"), BASE_FILE);
}

#[test]
fn clean_i_removes_confirmed_file_and_keeps_skipped() {
    let (env, paths) = prepare();
    commit_file(&paths, "base.txt", "base\n");
    write_worktree(&paths, "drop.txt", "drop me\n");
    write_worktree(&paths, "keep.txt", "keep me\n");

    let mut terminal = spawn_xgit(&paths, env, &["clean", "-i"], "clean i ask each");

    let menu = wait_for(&mut terminal, &["Would remove the following items:", "What now> "]);
    assert!(menu.contains("drop.txt") && menu.contains("keep.txt"), "candidates missing:\n{menu}");
    send_text(&mut terminal, "a\n");

    let first = wait_for(&mut terminal, &["Remove drop.txt [y/N]? "]);
    assert!(first.contains("keep.txt"), "later prompt shown early:\n{first}");
    send_text(&mut terminal, "y\n");

    let second = wait_for(&mut terminal, &["Remove keep.txt [y/N]? "]);
    assert!(second.contains("Remove drop.txt [y/N]? y"), "first answer not echoed:\n{second}");
    send_text(&mut terminal, "n\n");

    let removed = wait_for(&mut terminal, &["Removing drop.txt"]);
    assert!(!removed.contains("Removing keep.txt"), "skipped file was removed:\n{removed}");

    wait_for_clean_exit(&mut terminal);

    assert!(!paths.repo.join("drop.txt").exists());
    assert_eq!(worktree_file(&paths, "keep.txt"), "keep me\n");
    assert_eq!(worktree_file(&paths, "base.txt"), "base\n");
    assert_eq!(head_file(&paths, "base.txt"), "base\n");
}

#[test]
fn stash_push_p_stashes_selected_hunk_and_leaves_other_change() {
    let (env, paths) = prepare();
    commit_file(&paths, "file.txt", BASE_FILE);
    write_worktree(&paths, "file.txt", &modified_file());

    let mut terminal = spawn_xgit(
        &paths,
        env,
        &["stash", "push", "-p", "-m", "selected"],
        "stash push p selected hunk",
    );

    let first = wait_for(&mut terminal, &["(1/2) Stage this hunk"]);
    assert!(first.contains("BRAVO-SELECTED"), "first hunk not shown:\n{first}");
    send_text(&mut terminal, "y\n");

    let second = wait_for(&mut terminal, &["(2/2) Stage this hunk"]);
    assert!(second.contains("SIERRA-SKIPPED"), "second hunk not shown:\n{second}");
    send_text(&mut terminal, "n\n");

    let saved = wait_for(&mut terminal, &["Saved working directory and index state On main: selected"]);
    assert!(saved.contains("Stage this hunk"), "prompt context missing:\n{saved}");

    wait_for_clean_exit(&mut terminal);

    assert_eq!(worktree_file(&paths, "file.txt"), hunk_two_file());
    assert_eq!(index_file(&paths, "file.txt"), BASE_FILE);
    assert_eq!(head_file(&paths, "file.txt"), BASE_FILE);

    let list = xgit_ok(&paths, &["stash", "list"]);
    assert!(list.contains("stash@{0}: On main: selected"), "stash list: {list}");
    let patch = xgit_ok(&paths, &["stash", "show", "-p", "stash@{0}"]);
    assert!(patch.contains("+BRAVO-SELECTED"), "selected hunk missing from stash:\n{patch}");
    assert!(!patch.contains("SIERRA-SKIPPED"), "skipped hunk leaked into stash:\n{patch}");
}

#[test]
fn add_p_ctrl_c_aborts_prompt_without_staging_and_restores_terminal() {
    let (env, paths) = prepare();
    commit_file(&paths, "file.txt", BASE_FILE);
    write_worktree(&paths, "file.txt", &modified_file());

    let mut terminal = spawn_xgit(&paths, env, &["add", "-p"], "add p ctrl c abort");
    let baseline = terminal.terminal_baseline();

    let first = wait_for(&mut terminal, &["(1/2) Stage this hunk"]);
    assert!(first.contains("BRAVO-SELECTED"), "hunk prompt not ready:\n{first}");
    send_key(&mut terminal, Key::Ctrl('c'));

    let deadline = terminal.deadline(EXIT);
    let observed = match terminal.wait_for_exit(deadline) {
        Ok(status) => status,
        Err(error) => panic!(
            "xgit did not terminate after Ctrl-C: {error}\n--- current screen ---\n{}",
            terminal.screen()
        ),
    };
    assert_eq!(observed, ExitStatus::Signal(2), "expected SIGINT termination:\n{}", terminal.screen());
    let deadline = terminal.deadline(EXIT);
    let reaped = terminal.finish(deadline).expect("reap xgit after Ctrl-C");
    assert_eq!(reaped, ExitStatus::Signal(2));
    terminal.assert_terminal_restored(&baseline).expect("terminal modes restored after Ctrl-C");

    assert_eq!(index_file(&paths, "file.txt"), BASE_FILE);
    assert_eq!(worktree_file(&paths, "file.txt"), modified_file());
    assert_eq!(head_file(&paths, "file.txt"), BASE_FILE);
    assert!(!paths.repo.join(".git/index.lock").exists(), "index lock left after abort");
}
