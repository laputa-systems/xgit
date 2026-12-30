//! Traces of whole commands. The expected lines are what upstream Git 2.98.0 prints for the same
//! command, without `cmd_ancestry`, with times, process ids and the program name masked.

use std::io::Write as _;
use std::os::unix::process::ExitStatusExt as _;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use xgit_core::oid::HashKind;
use xgit_core::zlib;

const PROGRAM: &str = env!("CARGO_BIN_EXE_xgit");

/// `cmd_ancestry` names the process that started the command, which differs between runners.
fn is_ancestry(line: &str) -> bool {
    line.starts_with("cmd_ancestry ") || line.contains("| cmd_ancestry ") || line.contains("\"cmd_ancestry\"")
}

struct Fixture {
    root: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Fixture {
    /// A directory with an empty repository in `work` and a home beside it.
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("xgit-cli-trace2-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let git = root.join("work/.git");
        std::fs::create_dir_all(git.join("objects")).unwrap();
        std::fs::create_dir_all(git.join("refs")).unwrap();
        std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(git.join("config"), "[core]\n\tbare = false\n").unwrap();
        std::fs::create_dir(root.join("home")).unwrap();
        Self { root: std::fs::canonicalize(root).unwrap() }
    }

    fn command(&self, words: &[&str]) -> Command {
        let mut command = Command::new(PROGRAM);
        command.args(words).current_dir(self.root.join("work")).stdin(Stdio::null()).env_clear();
        command.env("HOME", self.root.join("home")).env("GIT_CONFIG_NOSYSTEM", "1");
        command
    }

    fn global(&self, text: &str) {
        std::fs::write(self.root.join("home/.gitconfig"), text).unwrap();
    }

    fn trace(&self) -> String {
        let path = self.root.join("trace");
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(path);
        text
    }

    /// Runs the command without a trace and then with each format, checks that the trace makes
    /// no difference, and returns the masked traces.
    fn traces(&self, words: &[&str], environment: &[(&str, &str)]) -> [Vec<String>; 3] {
        let quiet = self.command(words).output().unwrap();
        ["GIT_TRACE2", "GIT_TRACE2_PERF", "GIT_TRACE2_EVENT"].map(|target| {
            let mut command = self.command(words);
            command.env(target, self.root.join("trace")).env(format!("{target}_BRIEF"), "1");
            assert_eq!(command.envs(environment.iter().copied()).output().unwrap(), quiet);
            self.trace().lines().filter(|line| !is_ancestry(line)).map(|line| self.mask(line)).collect()
        })
    }

    fn mask(&self, line: &str) -> String {
        let mut line = line.replace(PROGRAM, "EXE").replace(self.root.to_str().unwrap(), "ROOT");
        for (start, end) in [(r#""sid":""#, r#"","#), (r#""time":""#, r#"","#), ("(xgit ", ")")] {
            while let Some(at) = line.find(start) {
                let length = line[at + start.len()..].find(end).unwrap() + start.len() + end.len();
                line.replace_range(at..at + length, "");
            }
        }
        let mut words = Vec::new();
        for word in line.split(' ') {
            let number = word.rsplit(':').next().unwrap();
            let is_time = number.contains('.') && number.len() == 8 && number.parse::<f64>().is_ok();
            words.push(if is_time { word.replace(number, "T") } else { word.to_owned() });
        }
        let line = words.join(" ");
        match line.split_once(r#""t_abs":"#) {
            Some((before, after)) => format!("{before}{}", after.split_once(',').unwrap().1),
            None => line,
        }
    }
}

fn perf(lines: &[(&str, &str, &str, &str)]) -> Vec<String> {
    let line = |&(event, repository, time, text): &(&str, &str, &str, &str)| {
        let time = if time.is_empty() { "         ".to_owned() } else { format!(" {time}") };
        format!("d0 | main                     | {event:12} | {repository:3} | {time} |           |              | {text}")
    };
    lines.iter().map(line).collect()
}

const VERSION_EVENT: &str = r#"{"event":"version","thread":"main","evt":"4","exe":"2.98.0 "}"#;

#[test]
fn a_command_that_dies_in_a_repository() {
    let fixture = Fixture::new("dies");
    let [normal, table, event] = fixture.traces(&["cat-file", "-p", "HEAD"], &[]);
    assert_eq!(
        normal,
        [
            "version 2.98.0 ",
            "start EXE cat-file -p HEAD",
            "worktree ROOT/work",
            "cmd_name cat-file (cat-file)",
            "error Not a valid object name HEAD",
            "exit elapsed:T code:128",
            "atexit elapsed:T code:128",
        ]
    );
    assert_eq!(
        table,
        perf(&[
            ("version", "", "", "2.98.0 "),
            ("start", "", "T", "EXE cat-file -p HEAD"),
            ("def_repo", "r1", "", "worktree:ROOT/work"),
            ("cmd_name", "", "", "cat-file (cat-file)"),
            ("error", "", "", "Not a valid object name HEAD"),
            ("exit", "", "T", "code:128"),
            ("atexit", "", "T", "code:128"),
        ])
    );
    // Upstream adds the format string to the error. xgit has none to report.
    assert_eq!(
        event,
        [
            VERSION_EVENT,
            r#"{"event":"start","thread":"main","argv":["EXE","cat-file","-p","HEAD"]}"#,
            r#"{"event":"def_repo","thread":"main","repo":1,"worktree":"ROOT/work"}"#,
            r#"{"event":"cmd_name","thread":"main","name":"cat-file","hierarchy":"cat-file"}"#,
            r#"{"event":"error","thread":"main","msg":"Not a valid object name HEAD"}"#,
            r#"{"event":"exit","thread":"main","code":128}"#,
            r#"{"event":"atexit","thread":"main","code":128}"#,
        ]
    );
}

#[test]
fn parameters_come_from_every_configuration_and_the_environment() {
    let fixture = Fixture::new("parameters");
    fixture.global("[cfg \"prop\"]\n\tfoo = red\n");
    let environment =
        [("GIT_TRACE2_CONFIG_PARAMS", "cfg.prop.*,core.bare,a.*"), ("GIT_TRACE2_ENV_VARS", "PROP,NONE"), ("PROP", "blue")];
    let [normal, table, event] = fixture.traces(&["-c", "a.b", "version"], &environment);
    assert_eq!(
        normal,
        [
            "version 2.98.0 ",
            "start EXE -c a.b version",
            "cmd_name version (version)",
            "def_param scope:global cfg.prop.foo=red",
            "def_param scope:local core.bare=false",
            "def_param scope:command a.b",
            "def_param scope:command PROP=blue",
            "exit elapsed:T code:0",
            "atexit elapsed:T code:0",
        ]
    );
    assert_eq!(
        table[4],
        "d0 | main                     | def_param    |     |           |           | scope:local  | core.bare:false"
    );
    assert_eq!(event[5], r#"{"event":"def_param","thread":"main","scope":"command","param":"a.b"}"#);
}

#[test]
fn usage_errors_and_queries() {
    let fixture = Fixture::new("usage");
    let events = |words: &[&str]| {
        let [normal, ..] = fixture.traces(words, &[]);
        normal[2..normal.len() - 2].join("; ") + &normal[normal.len() - 1].replace("atexit elapsed:T code", "; ")
    };
    let cases: [(&[&str], &str); 15] = [
        (&["check-ref-format"], "cmd_name check-ref-format (check-ref-format); cmd_name _usage_ (check-ref-format/_usage_); :129"),
        (&["check-ref-format", "a..b"], "cmd_name check-ref-format (check-ref-format); :1"),
        (&["check-ref-format", "-h"], "cmd_name check-ref-format (check-ref-format); :0"),
        (&["--nosuch"], "cmd_name _usage_ (_usage_); :129"),
        (&["--git-dir"], "cmd_name _usage_ (_usage_); :129"),
        (&["version", "--bogus"], "cmd_name version (version); error unknown option `bogus'; :129"),
        (&["version", "--build-options=1"], "cmd_name version (version); error option `build-options' takes no value; :129"),
        (&["version", "-h"], "cmd_name version (version); :0"),
        (&["--exec-path"], "cmd_name _query_ (_query_); :0"),
        (&["--html-path"], "cmd_name _query_ (_query_); :0"),
        (&["--man-path"], "cmd_name _query_ (_query_); :0"),
        (&["--info-path"], "cmd_name _query_ (_query_); :0"),
        (&["--list-cmds=builtins"], "cmd_name _query_ (_query_); :0"),
        (
            &["hash-object", "nofile"],
            "cmd_name hash-object (hash-object); worktree ROOT/work; \
             error could not open 'nofile' for reading: No such file or directory; :128",
        ),
        (&["-C", "nosuch", "version"], "error cannot change to 'nosuch': No such file or directory; :128"),
    ];
    for (words, expected) in cases {
        assert_eq!(events(words), expected, "{words:?}");
    }
    let [normal, _, event] = fixture.traces(&["cat-file", "--path=x", "a"], &[]);
    assert_eq!(normal[4..6], ["error '--path=<path|tree-ish>' needs '--filters' or '--textconv'", "exit elapsed:T code:129"]);
    // The newline is upstream's: `usage_msg_opt` puts it into the message.
    assert!(event[4].ends_with(r#""msg":"'--path=<path|tree-ish>' needs '--filters' or '--textconv'\n"}"#), "{}", event[4]);
    std::fs::remove_dir_all(fixture.root.join("work/.git")).unwrap();
    let ceiling = fixture.root.to_str().unwrap();
    let [normal, ..] = fixture.traces(&["--git-dir=none", "cat-file", "-p", "HEAD"], &[("GIT_CEILING_DIRECTORIES", ceiling)]);
    assert_eq!(normal[2..4], ["error not a git repository: 'none'", "exit elapsed:T code:128"]);
}

#[test]
fn a_child_extends_the_names_and_the_session_of_its_parent() {
    let fixture = Fixture::new("nested");
    let mut command = fixture.command(&["version"]);
    command.env("GIT_TRACE2_PARENT_SID", "one/two").env("GIT_TRACE2_PARENT_NAME", "outer");
    command.env("GIT_TRACE2_PERF_BRIEF", "1").env("GIT_TRACE2_PERF", fixture.root.join("trace"));
    assert!(command.status().unwrap().success());
    let trace = fixture.trace();
    assert!(trace.lines().all(|line| line.starts_with("d2 | main ")), "{trace}");
    assert!(trace.contains("| version (outer/version)\n"), "{trace}");
}

#[test]
fn only_system_and_global_configuration_choose_targets() {
    let fixture = Fixture::new("config");
    let trace = fixture.root.join("trace");
    let setting = format!("[trace2]\n\tnormalTarget = {}\n\tnormalBrief = 1\n", trace.display());
    std::fs::write(fixture.root.join("work/.git/config"), &setting).unwrap();
    let option = format!("trace2.normalTarget={}", trace.display());
    assert!(fixture.command(&["-c", &option, "version"]).status().unwrap().success());
    assert_eq!(fixture.trace(), "");

    std::fs::write(fixture.root.join("home/included"), &setting).unwrap();
    fixture.global("[include]\n\tpath = included\n");
    assert!(fixture.command(&["version"]).status().unwrap().success());
    assert!(fixture.trace().starts_with("version 2.98.0 "));

    fixture.global("");
    std::fs::write(fixture.root.join("system"), &setting).unwrap();
    let mut command = fixture.command(&["version"]);
    command.env("GIT_CONFIG_SYSTEM", fixture.root.join("system")).env("GIT_CONFIG_NOSYSTEM", "0");
    assert!(command.status().unwrap().success());
    assert!(fixture.trace().starts_with("version 2.98.0 "));
}

#[test]
fn a_dashed_helper_reports_its_own_command_name_and_parameters() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new("dashed");
    fixture.global("[cfg \"prop\"]\n\tfoo = red\n");
    let exec = fixture.root.join("exec");
    std::fs::create_dir_all(&exec).unwrap();
    symlink(PROGRAM, exec.join("git-remote-http")).unwrap();
    let mut command = fixture.command(&["remote-http", "x", "y"]);
    command
        .env("GIT_EXEC_PATH", &exec)
        .env("GIT_TRACE2_PERF", fixture.root.join("trace"))
        .env("GIT_TRACE2_PERF_BRIEF", "1")
        .env("GIT_TRACE2_CONFIG_PARAMS", "cfg.prop.*")
        .env("GIT_TRACE2_ENV_VARS", "ENV_PROP")
        .env("ENV_PROP", "blue")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    assert!(!command.status().unwrap().success());
    let trace = fixture.trace();
    let lines: Vec<&str> = trace.lines().collect();
    let named = |suffix: &str| {
        lines.iter().any(|line| line.contains(r#"| cmd_name"#) && line.ends_with(suffix))
    };
    assert!(named("_run_dashed_ (_run_dashed_)"), "{trace}");
    assert!(named("remote-curl (_run_dashed_/remote-curl)"), "{trace}");
    let reported = |param: &str| {
        lines.iter().filter(|line| line.contains(r#"| def_param"#) && line.ends_with(param)).count()
    };
    assert_eq!(reported("cfg.prop.foo:red"), 2, "{trace}");
    assert_eq!(reported("ENV_PROP:blue"), 2, "{trace}");
}

fn shell(fixture: &Fixture, script: &str, value: &str) -> Output {
    let mut command = Command::new("/bin/sh");
    command.args(["-c", script, "sh", PROGRAM]).current_dir(&fixture.root).env_clear();
    command.env("GIT_TRACE2", value).env("GIT_TRACE2_BRIEF", "1").env("GIT_CONFIG_NOSYSTEM", "1");
    command.output().unwrap()
}

#[test]
fn descriptors_are_targets() {
    let fixture = Fixture::new("descriptors");
    for value in ["1", "2", "true"] {
        let output = shell(&fixture, r#"exec "$1" version"#, value);
        assert!(output.stdout.starts_with(b"git version "));
        assert!(output.stderr.starts_with(b"version 2.98.0 "), "{value}");
    }
    let output = shell(&fixture, r#"exec "$1" version 5>trace"#, "5");
    assert!(output.status.success() && output.stderr.is_empty());
    assert_eq!(fixture.trace().lines().count(), 6);
    let output = shell(&fixture, r#""$1" version 6>&1 >/dev/null | cat"#, "6");
    assert!(output.stdout.starts_with(b"version 2.98.0 "));

    let output = shell(&fixture, r#"exec "$1" version 3>&- 4>&- 5>&-"#, "3");
    assert!(output.status.success() && output.stderr.is_empty());
}

#[test]
fn a_target_that_cannot_be_used_changes_nothing_but_a_malformed_one_is_reported() {
    let fixture = Fixture::new("unusable");
    let run = |value: &str, debug: &str| {
        let mut command = fixture.command(&["version"]);
        let output = command.env("GIT_TRACE2", value).env("GIT_TRACE2_DST_DEBUG", debug).output().unwrap();
        assert!(output.status.success() && output.stdout.starts_with(b"git version "));
        String::from_utf8(output.stderr).unwrap()
    };
    assert_eq!(run("/nonexistent/trace", ""), "");
    let reason = "warning: trace2: could not open '/nonexistent/trace' for 'GIT_TRACE2' tracing: No such file or directory\n";
    assert_eq!(run("/nonexistent/trace", "1"), reason);
    assert_eq!(run("trace", ""), "warning: trace2: unknown value for 'GIT_TRACE2': 'trace'\n");
}

fn one_blob_pack() -> Vec<u8> {
    let data = b"hi";
    let mut z = zlib::Writer::new(Vec::new(), -1);
    z.write_all(data).unwrap();
    let mut pack = b"PACK".to_vec();
    pack.extend_from_slice(&2_u32.to_be_bytes());
    pack.extend_from_slice(&1_u32.to_be_bytes());
    pack.push(0x30 | data.len() as u8);
    pack.extend(z.finish().unwrap());
    let mut hasher = HashKind::Sha1.hasher();
    hasher.update(&pack);
    pack.extend_from_slice(hasher.finish().unwrap().as_raw());
    pack
}

#[test]
fn the_parent_process_is_traced_as_cmd_ancestry() {
    let fixture = Fixture::new("ancestry");
    let mut command = fixture.command(&["version"]);
    command.env("GIT_TRACE2_EVENT", fixture.root.join("trace"));
    let output = command.output().unwrap();
    assert!(output.status.success());
    let trace = fixture.trace();
    let line = trace
        .lines()
        .find(|line| line.contains(r#""event":"cmd_ancestry""#))
        .unwrap_or_else(|| panic!("no cmd_ancestry event in {trace}"));
    let list = line.split_once(r#""ancestry":["#).unwrap().1;
    let first = list.split('"').nth(1).unwrap();
    let exe = std::env::current_exe().unwrap();
    let name = exe.file_name().unwrap().to_string_lossy().into_owned();
    assert!(!first.is_empty(), "{line}");
    assert!(first.len() <= 16, "a command name is truncated to MAXCOMLEN: {first}");
    assert!(name.starts_with(first) || first == name, "{first} is not a prefix of {name}");
}

#[test]
fn verbose_index_pack_traces_each_progress_line_as_a_region() {
    let fixture = Fixture::new("progress");
    let mut command = fixture.command(&["index-pack", "-v", "--stdin"]);
    command.env("GIT_TRACE2_EVENT", fixture.root.join("trace")).stdin(Stdio::piped());
    let mut child = command.spawn().unwrap();
    child.stdin.take().unwrap().write_all(&one_blob_pack()).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let trace = fixture.trace();
    let lines: Vec<&str> = trace.lines().collect();
    let count = |event: &str| {
        lines
            .iter()
            .filter(|line| line.contains(event) && line.contains(r#""category":"progress""#))
            .count()
    };
    let enters = count(r#""event":"region_enter""#);
    assert!(enters > 0, "{trace}");
    assert_eq!(enters, count(r#""event":"region_leave""#), "{trace}");
    assert!(trace.contains(r#""event":"data""#) && trace.contains(r#""key":"total_objects""#), "{trace}");
}

#[test]
fn a_closed_reader_is_traced_as_a_signal() {
    let fixture = Fixture::new("signal");
    let mut command = fixture.command(&["version"]);
    command.env("GIT_TRACE2", fixture.root.join("trace")).env("GIT_TRACE2_BRIEF", "1");
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let status = command.stdout(writer).status().unwrap();
    assert_eq!(status.signal(), Some(13));
    let trace = fixture.trace();
    assert!(trace.lines().last().unwrap().ends_with(" code:13"), "{trace}");
    assert!(trace.contains("\nsignal elapsed:") && !trace.contains("exit "), "{trace}");
}

#[test]
fn receive_pack_started_from_a_dashed_symlink_runs_auto_maintenance_as_git() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new("receive-automaintenance");
    fixture.global("[user]\n\tname = Trace Tester\n\temail = trace@example.com\n");
    std::fs::write(
        fixture.root.join("work/.git/config"),
        "[core]\n\tbare = false\n[maintenance \"commit-graph\"]\n\tauto = -1\n",
    )
    .unwrap();
    let run = |words: &[&str]| {
        let output = fixture.command(words).output().unwrap();
        assert!(output.status.success(), "{words:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap()
    };
    let tree = run(&["mktree"]).trim().to_owned();
    let commit = run(&["commit-tree", &tree, "-m", "initial"]).trim().to_owned();
    run(&["update-ref", "refs/heads/main", &commit]);
    run(&["symbolic-ref", "HEAD", "refs/heads/main"]);
    run(&["update-ref", "refs/heads/topic", &commit]);

    let exec = fixture.root.join("exec");
    std::fs::create_dir_all(&exec).unwrap();
    let receive_pack = exec.join("git-receive-pack");
    symlink(PROGRAM, &receive_pack).unwrap();
    let line = format!("{commit} {} refs/heads/topic\0report-status\n", "0".repeat(40));
    let mut command = Command::new(&receive_pack);
    command
        .arg(fixture.root.join("work/.git"))
        .current_dir(fixture.root.join("work"))
        .env_clear()
        .env("HOME", fixture.root.join("home"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TEST_MAINT_AUTO_DETACH", "false")
        .env("GIT_TRACE2_EVENT", fixture.root.join("trace"))
        .env("GIT_TRACE2_EVENT_BRIEF", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{:04x}{line}0000", line.len() + 4).as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("unknown option"), "{stderr}");
    let trace = fixture.trace();
    assert!(trace.contains(r#""argv":["git","maintenance","run","--auto","--quiet","--no-detach"]"#), "{trace}");
    assert!(trace.contains(r#""name":"maintenance""#), "{trace}");
    assert!(fixture.root.join("work/.git/objects/info/commit-graphs/commit-graph-chain").is_file());
    assert!(!fixture.command(&["show-ref", "--verify", "refs/heads/topic"]).output().unwrap().status.success());
}
