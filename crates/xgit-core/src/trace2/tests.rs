//! The expected lines are what upstream prints for the same events, from its
//! own trace2 test helper and from `git` itself, with measured times and process ids masked.

use std::io::Read as _;
use std::os::unix::net::{UnixDatagram, UnixListener};
use std::time::Duration;

use super::*;

struct Fixture {
    directory: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn id(depth: usize) -> SessionId {
    SessionId { text: b"parent/own".to_vec(), depth }
}

fn environment(pairs: &[(&str, &str)]) -> Environment {
    let fixed = [("GIT_CONFIG_NOSYSTEM", "1"), ("GIT_CONFIG_GLOBAL", "")];
    Environment::new(fixed.iter().chain(pairs).map(|&(name, value)| (name.into(), value.into())))
}

impl Fixture {
    fn new(name: &str) -> Self {
        let directory = std::env::temp_dir().join(format!("xgit-trace2-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        Self { directory }
    }

    fn path(&self, name: &str) -> String {
        self.directory.join(name).to_str().unwrap().to_owned()
    }

    fn session(&self, extra: &[(&str, &str)]) -> Session {
        let (normal, perf, event) = (self.path("normal"), self.path("perf"), self.path("event"));
        let mut pairs = vec![
            ("GIT_TRACE2", normal.as_str()),
            ("GIT_TRACE2_PERF", &perf),
            ("GIT_TRACE2_EVENT", &event),
            ("GIT_TRACE2_BRIEF", "1"),
            ("GIT_TRACE2_PERF_BRIEF", "true"),
            ("GIT_TRACE2_EVENT_BRIEF", "yes"),
        ];
        pairs.extend(extra);
        let environment = environment(&pairs);
        Session::open(&environment, &Settings::load(&environment), id(1), Instant::now()).unwrap()
    }

    fn check(&self, normal: &[&str], perf: &[&str], event: &[&str]) {
        for (name, expected) in [("normal", normal), ("perf", perf), ("event", event)] {
            let text = std::fs::read_to_string(self.path(name)).unwrap();
            let lines: Vec<String> = text.lines().map(mask).collect();
            assert_eq!(lines, expected, "{name}");
        }
    }
}

/// Replaces every number with six decimals by `T`, and leaves out what all events share.
fn mask(line: &str) -> String {
    let line = line.replace(r#""sid":"parent/own","#, "");
    let mut out = String::new();
    let mut rest = line.as_str();
    while let Some(at) = rest.find('.') {
        let decimals = rest[at + 1..].bytes().take_while(u8::is_ascii_digit).count();
        let whole = rest[..at].bytes().rev().take_while(u8::is_ascii_digit).count();
        if decimals == 6 && whole > 0 {
            out.push_str(&rest[..at - whole]);
            out.push('T');
        } else {
            out.push_str(&rest[..at + 1 + decimals]);
        }
        rest = &rest[at + 1 + decimals..];
    }
    out + rest
}

fn words(words: &[&str]) -> Vec<OsString> {
    words.iter().map(OsString::from).collect()
}

#[track_caller]
fn here() -> &'static Location<'static> {
    Location::caller()
}

#[test]
fn threads_report_their_share_and_the_process_the_sum() {
    let fixture = Fixture::new("threads");
    let session = fixture.session(&[]);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            session.thread_start(here(), "ut_101");
            session.on_thread(|thread| {
                thread.counter_add(Counter::Test2, 7);
                thread.counter_add(Counter::Test2, 13);
                for _ in 0..2 {
                    thread.timer_start(Timer::Test2);
                    thread.timer_start(Timer::Test2);
                    thread.timer_stop(Timer::Test2);
                    thread.timer_stop(Timer::Test2);
                }
            });
            session.thread_exit(here());
        });
    });
    session.on_thread(|thread| {
        thread.counter_add(Counter::FsyncHardwareFlush, 2);
        thread.timer_start(Timer::Test1);
        thread.timer_stop(Timer::Test1);
    });
    session.finish(here(), 3);
    assert!(!session.active.load(Ordering::Relaxed));
    fixture.check(
        &[
            "th_timer test/test2 intervals:2 total:T min:T max:T",
            "th_counter test/test2 value:20",
            "exit elapsed:T code:3",
            "timer test/test1 intervals:1 total:T min:T max:T",
            "timer test/test2 intervals:2 total:T min:T max:T",
            "counter test/test2 value:20",
            "counter fsync/hardware-flush value:2",
            "atexit elapsed:T code:3",
        ],
        &[
            "d1 | th01:ut_101              | thread_start |     |  T |           |              | ",
            "d1 | th01:ut_101              | th_timer     |     |           |           | test         | name:test2 intervals:2 total:T min:T max:T",
            "d1 | th01:ut_101              | th_counter   |     |           |           | test         | name:test2 value:20",
            "d1 | th01:ut_101              | thread_exit  |     |  T |  T |              | ",
            "d1 | main                     | exit         |     |  T |           |              | code:3",
            "d1 | main                     | timer        |     |           |           | test         | name:test1 intervals:1 total:T min:T max:T",
            "d1 | main                     | timer        |     |           |           | test         | name:test2 intervals:2 total:T min:T max:T",
            "d1 | main                     | counter      |     |           |           | test         | name:test2 value:20",
            "d1 | main                     | counter      |     |           |           | fsync        | name:hardware-flush value:2",
            "d1 | main                     | atexit       |     |  T |           |              | code:3",
        ],
        &[
            r#"{"event":"thread_start","thread":"th01:ut_101"}"#,
            r#"{"event":"th_timer","thread":"th01:ut_101","category":"test","name":"test2","intervals":2,"t_total":T,"t_min":T,"t_max":T}"#,
            r#"{"event":"th_counter","thread":"th01:ut_101","category":"test","name":"test2","count":20}"#,
            r#"{"event":"thread_exit","thread":"th01:ut_101","t_rel":T}"#,
            r#"{"event":"exit","thread":"main","t_abs":T,"code":3}"#,
            r#"{"event":"timer","thread":"main","category":"test","name":"test1","intervals":1,"t_total":T,"t_min":T,"t_max":T}"#,
            r#"{"event":"timer","thread":"main","category":"test","name":"test2","intervals":2,"t_total":T,"t_min":T,"t_max":T}"#,
            r#"{"event":"counter","thread":"main","category":"test","name":"test2","count":20}"#,
            r#"{"event":"counter","thread":"main","category":"fsync","name":"hardware-flush","count":2}"#,
            &format!(r#"{{"event":"atexit","thread":"main","time":"{}","t_abs":T,"code":3}}"#, last_time(&fixture)),
        ],
    );
}

/// The masked time of the last event, the only one that brief output keeps.
fn last_time(fixture: &Fixture) -> String {
    let text = std::fs::read_to_string(fixture.path("event")).unwrap();
    let (_, rest) = text.lines().last().unwrap().split_once(r#""time":""#).unwrap();
    let time = rest.split('"').next().unwrap();
    assert_eq!(time.len(), "2026-01-31T23:59:59.000000Z".len());
    mask(time)
}

#[test]
fn children_and_exec_hide_passwords() {
    let fixture = Fixture::new("children");
    let session = fixture.session(&[]);
    let url = "https://user:pwd@example.com/";
    let arguments = words(&["nosuchprog", url, "a b", ""]);
    let command = ChildCommand { arguments: &arguments, ..ChildCommand::default() };
    let child = session.child_start(here(), &command);
    let (elapsed, running) = child.times(&session);
    session.emit(here(), &Event::ChildExit { elapsed, id: child.id, pid: None, code: -1, running });
    let hook = ChildCommand {
        hook: Some("pre-commit"),
        directory: Some(Path::new("/a b")),
        git: true,
        shell: true,
        arguments: &arguments[..0],
        ..command
    };
    let child = session.child_start(here(), &hook);
    session.emit(here(), &Event::ChildReady { elapsed, id: child.id, pid: Some(7), state: "ready", running });
    let redacted = session.redacted(&arguments[1..3]);
    session.emit(here(), &Event::Exec { elapsed, id: 0, program: Some(b"git"), arguments: &redacted });
    session.emit(here(), &Event::ExecResult { elapsed, id: 0, code: 2 });
    session.parameter(here(), None, b"url", Some(url.as_bytes()));
    session.parameter(here(), Some(Scope::Command), b"a.b", None);
    session.emit(here(), &Event::Error { message: b"no 'x'", format: Some("no '%s'") });
    let plain: Words<'_> = vec![Cow::Borrowed(b"version")];
    session.emit(here(), &Event::Alias { name: b"vv", arguments: &plain });
    session.emit(here(), &Event::CommandAncestry(&[b"sh"[..].into(), b"login"[..].into()]));
    fixture.check(
        &[
            "child_start[0] nosuchprog 'https://user:<REDACTED>@example.com/' 'a b' ''",
            "child_exit[0] pid:-1 code:-1 elapsed:T",
            "child_start[1] cd '/a b'; git ",
            "child_ready[1] pid:7 ready:ready elapsed:T",
            "exec[0] git 'https://user:<REDACTED>@example.com/' 'a b'",
            "exec_result[0] code:2 err:No such file or directory",
            "def_param scope:unknown url=https://user:<REDACTED>@example.com/",
            "def_param scope:command a.b",
            "error no 'x'",
            "alias vv -> version",
            "cmd_ancestry sh <- login",
        ],
        &[
            "d1 | main                     | child_start  |     |  T |           |              | [ch0] class:? argv:[nosuchprog 'https://user:<REDACTED>@example.com/' 'a b' '']",
            "d1 | main                     | child_exit   |     |  T |  T |              | [ch0] pid:-1 code:-1",
            "d1 | main                     | child_start  |     |  T |           |              | [ch1] class:hook hook:pre-commit cd:'/a b' argv:[git]",
            "d1 | main                     | child_ready  |     |  T |  T |              | [ch1] pid:7 ready:ready",
            "d1 | main                     | exec         |     |  T |           |              | id:0 argv:[git 'https://user:<REDACTED>@example.com/' 'a b']",
            "d1 | main                     | exec_result  |     |  T |           |              | id:0 code:2 err:No such file or directory",
            "d1 | main                     | def_param    |     |           |           | scope:unknow | url:https://user:<REDACTED>@example.com/",
            "d1 | main                     | def_param    |     |           |           | scope:comman | a.b",
            "d1 | main                     | error        |     |           |           |              | no 'x'",
            "d1 | main                     | alias        |     |           |           |              | alias:vv argv:[version]",
            "d1 | main                     | cmd_ancestry |     |           |           |              | ancestry:[sh login]",
        ],
        &[
            r#"{"event":"child_start","thread":"main","child_id":0,"child_class":"?","use_shell":false,"argv":["nosuchprog","https://user:<REDACTED>@example.com/","a b",""]}"#,
            r#"{"event":"child_exit","thread":"main","child_id":0,"pid":-1,"code":-1,"t_rel":T}"#,
            r#"{"event":"child_start","thread":"main","child_id":1,"child_class":"hook","hook_name":"pre-commit","cd":"/a b","use_shell":true,"argv":["git"]}"#,
            r#"{"event":"child_ready","thread":"main","child_id":1,"pid":7,"ready":"ready","t_rel":T}"#,
            r#"{"event":"exec","thread":"main","exec_id":0,"exe":"git","argv":["https://user:<REDACTED>@example.com/","a b"]}"#,
            r#"{"event":"exec_result","thread":"main","exec_id":0,"code":2}"#,
            r#"{"event":"def_param","thread":"main","scope":"unknown","param":"url","value":"https://user:<REDACTED>@example.com/"}"#,
            r#"{"event":"def_param","thread":"main","scope":"command","param":"a.b"}"#,
            r#"{"event":"error","thread":"main","msg":"no 'x'","fmt":"no '%s'"}"#,
            r#"{"event":"alias","thread":"main","alias":"vv","argv":["version"]}"#,
            r#"{"event":"cmd_ancestry","thread":"main","ancestry":["sh","login"]}"#,
        ],
    );
}

#[test]
fn regions_nest_and_the_event_format_leaves_out_deep_ones() {
    let fixture = Fixture::new("regions");
    let session = fixture.session(&[("GIT_TRACE2_EVENT_NESTING", "2x")]);
    let root = Path::new("/work tree");
    session.define_repository(here(), root);
    session.define_repository(here(), root);
    let repository = Some(session.repository_id(root));
    assert_eq!(session.repository_id(Path::new("/bare.git")), RepositoryId(0));
    let index = Region { message: Some(b".git/index"), ..Region::new("index", "do_read_index", repository) };
    let refresh = Region::new("index", "refresh", None);
    let deep = Region::new("a_long_category", "deep", None);
    let data = |key, value| Data { category: "index", repository: None, key, value };
    session.region_enter(here(), &index);
    session.region_enter(here(), &refresh);
    session.data(here(), &data("deep", Value::Text(b"0")));
    session.region_enter(here(), &deep);
    session.region_leave(here(), &deep);
    session.region_leave(here(), &refresh);
    session.data(here(), &data("files", Value::Json(&json::Value::array([json::Value::integer(1)]))));
    session.region_leave(here(), &index);
    session.thread_start(here(), "worker");
    session.emit(here(), &Event::Printf { elapsed: 0, message: b"text\n" });
    session.thread_exit(here());
    fixture.check(
        &["worktree '/work tree'", "text"],
        &[
            "d1 | main                     | def_repo     | r1  |           |           |              | worktree:'/work tree'",
            "d1 | main                     | region_enter | r1  |  T |           | index        | label:do_read_index .git/index",
            "d1 | main                     | region_enter |     |  T |           | index        | ..label:refresh",
            "d1 | main                     | data         |     |  T |  T | index        | ....deep:0",
            "d1 | main                     | region_enter |     |  T |           | a_long_categ | ....label:deep",
            "d1 | main                     | region_leave |     |  T |  T | a_long_categ | ....label:deep",
            "d1 | main                     | region_leave |     |  T |  T | index        | ..label:refresh",
            "d1 | main                     | data_json    |     |  T |  T | index        | ..files:[1]",
            "d1 | main                     | region_leave | r1  |  T |  T | index        | label:do_read_index .git/index",
            "d1 | main                     | region_enter |     |  T |           |              |  thread-proc on main: worker",
            "d1 | main                     | printf       |     |  T |           |              | ..text",
            "d1 | main                     | region_leave |     |  T |  T |              |  thread-proc on main",
        ],
        &[
            r#"{"event":"def_repo","thread":"main","repo":1,"worktree":"/work tree"}"#,
            r#"{"event":"region_enter","thread":"main","repo":1,"nesting":1,"category":"index","label":"do_read_index","msg":".git/index"}"#,
            r#"{"event":"region_enter","thread":"main","nesting":2,"category":"index","label":"refresh"}"#,
            r#"{"event":"region_leave","thread":"main","t_rel":T,"nesting":2,"category":"index","label":"refresh"}"#,
            r#"{"event":"data_json","thread":"main","t_abs":T,"t_rel":T,"nesting":2,"category":"index","key":"files","value":[1]}"#,
            r#"{"event":"region_leave","thread":"main","repo":1,"t_rel":T,"nesting":1,"category":"index","label":"do_read_index","msg":".git/index"}"#,
            r#"{"event":"region_enter","thread":"main","nesting":1,"msg":"thread-proc on main: worker"}"#,
            r#"{"event":"printf","thread":"main","t_abs":T,"msg":"text\n"}"#,
            r#"{"event":"region_leave","thread":"main","t_rel":T,"nesting":1,"msg":"thread-proc on main"}"#,
        ],
    );
}

#[test]
fn long_lines_keep_their_columns() {
    let fixture = Fixture::new("columns");
    let off = [("GIT_TRACE2_BRIEF", "0"), ("GIT_TRACE2_PERF_BRIEF", "0"), ("GIT_TRACE2_EVENT_BRIEF", "0")];
    let session = fixture.session(&off);
    let site = here();
    let line = site.line();
    session.emit(site, &Event::CommandMode(b"path"));
    let read = |name: &str| std::fs::read_to_string(fixture.path(name)).unwrap();
    let source = format!("{}:{line}", site.file());
    let normal = read("normal");
    assert_eq!(&normal[16..], format!("{:<33} cmd_mode path\n", source));
    let perf = read("perf");
    assert_eq!(&perf[16..49], format!("...{} | d1", &source[source.len() - 25..]));
    let event = read("event");
    assert!(event.ends_with(&format!(r#"Z","file":"{}","line":{line},"name":"path"}}{}"#, site.file(), "\n")));
}

#[test]
fn passwords_are_found_only_in_http_urls() {
    let cases = [
        ("http://u:p@h/x@y", "http://u:<REDACTED>@h/x@y"),
        ("https://u:p:q@h", "https://u:<REDACTED>@h"),
        ("https://u@h/a:b@c", "https://u@h/a:b@c"),
        ("https://h:80/a@b", "https://h:80/a@b"),
        ("ssh://u:p@h/", "ssh://u:p@h/"),
        ("https://", "https://"),
    ];
    for (word, expected) in cases {
        assert_eq!(redact(word.as_bytes()), expected.as_bytes());
    }
}

#[test]
fn passwords_can_be_shown() {
    let fixture = Fixture::new("redact");
    let word = OsString::from("http://u:p@h");
    let session = fixture.session(&[("GIT_TRACE2_REDACT", "0")]);
    assert_eq!(session.redacted(std::slice::from_ref(&word)), [word.as_bytes()]);
}

fn open(value: &str, extra: &[(&str, &str)]) -> Option<Destination> {
    let environment = environment(&[&[("GIT_TRACE2", value)], extra].concat());
    Destination::open(Setting::Normal, &Settings::load(&environment), &id(1))
}

#[test]
fn a_directory_gets_one_file_per_process_until_it_is_full() {
    let fixture = Fixture::new("directory");
    let directory = fixture.path("");
    let names = || {
        let mut names: Vec<String> = std::fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    };
    assert!(open(&directory, &[]).is_some_and(|open| !open.discarding));
    assert!(open(&directory, &[]).is_some());
    assert_eq!(names(), ["own", "own.1"]);
    let full = [("GIT_TRACE2_MAX_FILES", "4")];
    assert!(open(&directory, &[("GIT_TRACE2_MAX_FILES", "5")]).is_some_and(|open| !open.discarding));
    assert!(open(&directory, &full).is_some_and(|open| open.discarding));
    assert!(open(&directory, &full).is_none());
    assert_eq!(names(), ["git-trace2-discard", "own", "own.1", "own.2"]);
}

#[test]
fn sockets_of_both_types_receive_lines() {
    let fixture = Fixture::new("sockets");
    // Socket paths are limited to about a hundred bytes, so this one has a short name.
    let sockets = Fixture { directory: std::env::temp_dir().join(format!("x{}", std::process::id())) };
    std::fs::create_dir_all(&sockets.directory).unwrap();
    let stream = UnixListener::bind(sockets.path("s")).unwrap();
    let datagram = UnixDatagram::bind(sockets.path("d")).unwrap();
    datagram.set_read_timeout(Some(Duration::from_secs(10))).unwrap();

    for prefix in ["af_unix:", "af_unix:stream:"] {
        let mut writer = open(&format!("{prefix}{}", sockets.path("s")), &[]).unwrap();
        writer.write_line(b"line".to_vec()).unwrap();
        drop(writer);
        let mut text = String::new();
        stream.accept().unwrap().0.read_to_string(&mut text).unwrap();
        assert_eq!(text, "line\n");
    }
    for prefix in ["af_unix:", "af_unix:dgram:"] {
        let mut writer = open(&format!("{prefix}{}", sockets.path("d")), &[]).unwrap();
        writer.write_line(b"line".to_vec()).unwrap();
        let mut buffer = [0; 16];
        let length = datagram.recv(&mut buffer).unwrap();
        assert_eq!(&buffer[..length], b"line\n");
    }
    assert!(open(&format!("af_unix:stream:{}", sockets.path("d")), &[]).is_none());
    assert!(open("af_unix:", &[]).is_none());
    assert!(open("af_unix:relative", &[]).is_none());
    assert!(open(&format!("af_unix:{}", fixture.path(&"x".repeat(120))), &[]).is_none());
}

#[test]
fn targets_are_off_unless_the_value_means_something() {
    for value in ["", "0", "false", "FALSE", "relative/path", "10"] {
        assert!(open(value, &[]).is_none(), "{value}");
    }
    for value in ["1", "true", "2"] {
        assert!(open(value, &[]).is_some(), "{value}");
    }
}

#[test]
fn a_target_that_fails_is_dropped_and_the_others_hear_why() {
    let fixture = Fixture::new("failing");
    let session = fixture.session(&[("GIT_TRACE2_DST_DEBUG", "1")]);
    let read_only = std::fs::File::open(fixture.path("perf")).unwrap();
    *lock(&session.targets[1].destination) = Some(Destination::for_test(read_only));
    session.emit(here(), &Event::CommandMode(b"path"));
    assert!(lock(&session.targets[1].destination).is_none());
    let normal = std::fs::read_to_string(fixture.path("normal")).unwrap();
    assert_eq!(normal, "cmd_mode path\nerror unable to write trace to 'GIT_TRACE2_PERF': Bad file descriptor\n");
}

#[test]
fn only_wanted_settings_and_set_variables_are_listed_once() {
    let fixture = Fixture::new("parameters");
    let session = fixture.session(&[("GIT_TRACE2_CONFIG_PARAMS", "X.*, core.B?re"), ("GIT_TRACE2_ENV_VARS", "ONE, TWO,NO")]);
    let mut environment = environment(&[("ONE", "1"), ("TWO", "2"), ("NO", ""), (PARENT_NAME, "outer")]);
    for (name, value) in [("core.bare", "false"), ("x.Sub.y", "1"), ("user.name", "me")] {
        environment.push_config(name.as_bytes(), Some(value.as_bytes()));
    }
    session.command_name(here(), &mut environment, b"add");
    for _ in 0..2 {
        session.parameters(here(), &environment, || Config::load(&environment, None).ok());
    }
    assert_eq!(environment.get(PARENT_NAME), Some(OsStr::new("outer/add")));
    let normal = std::fs::read_to_string(fixture.path("normal")).unwrap();
    let expected = "cmd_name add (outer/add)\ndef_param scope:command core.bare=false\n\
        def_param scope:command x.Sub.y=1\ndef_param scope:command ONE=1\ndef_param scope:command TWO=2\n";
    assert_eq!(normal, expected);
}

#[test]
fn session_ids_extend_the_parent() {
    let own = SessionId::new(None);
    let text = String::from_utf8(own.text.clone()).unwrap();
    let pid = format!("-P{:08x}", std::process::id());
    assert_eq!((own.depth, text.len()), (0, "20260131T235959.000000Z-H01234567-P01234567".len()));
    assert!(text.ends_with(&pid));
    let nested = SessionId::new(Some(OsStr::new("a/b")));
    assert_eq!(nested.depth, 2);
    assert!(nested.text.starts_with(b"a/b/"));
    assert!(!nested.own().contains(&b'/'));
}
