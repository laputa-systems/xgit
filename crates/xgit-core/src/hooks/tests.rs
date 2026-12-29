use std::fs;
use std::os::unix::fs::PermissionsExt as _;

use super::*;
use crate::config::Scope;
use crate::odb::tests::Scratch;

struct Case {
    scratch: Scratch,
    environment: Environment,
    config: Config,
    notices: Notices,
}

impl Case {
    fn new(name: &str, settings: &str) -> Self {
        let scratch = Scratch::new(name);
        let path = scratch.path().join("config");
        fs::write(&path, settings).unwrap();
        let mut environment = Environment::default();
        environment.set("PATH", std::env::var_os("PATH").unwrap());
        let config = Config::from_file(&environment, &path, Scope::Local).unwrap();
        Self { scratch, environment, config, notices: Notices::default() }
    }

    fn hooks(&self) -> Result<Hooks<'_>> {
        let place = Place { repository: None, directory: self.scratch.path(), prefix: OsString::new() };
        Hooks::load(place, &self.config, &self.environment, true, &self.notices)
    }

    fn names(&self, event: &str) -> Vec<String> {
        let hooks = self.hooks().unwrap().list(OsStr::new(event)).unwrap();
        let names = hooks.iter().filter_map(Hook::configured);
        names.map(|hook| String::from_utf8(hook.name.clone()).unwrap()).collect()
    }

    fn run(&self, event: &str, options: &RunOptions<'_>) -> Result<i32> {
        self.hooks()?.run(OsStr::new(event), options)
    }

    fn texts(&self) -> String {
        let mut out = Vec::new();
        self.notices.write_to(&mut out).unwrap();
        String::from_utf8(out).unwrap()
    }
}

const FOUR: &str = "\
[hook \"a\"]\n command = true\n event = e\n[hook \"b\"]\n command = true\n event = e\n
[hook \"c\"]\n command = true\n event = e\n[hook \"d\"]\n command = true\n event = e\n";

#[test]
fn a_repeated_event_leaves_its_place_to_the_last_hook() {
    assert_eq!(Case::new("hooks-order", FOUR).names("e"), ["a", "b", "c", "d"]);
    let again = format!("{FOUR}[hook \"a\"]\n event = e\n");
    assert_eq!(Case::new("hooks-again", &again).names("e"), ["d", "b", "c", "a"]);
    let reset = format!("{FOUR}[hook \"b\"]\n event =\n");
    assert_eq!(Case::new("hooks-reset", &reset).names("e"), ["a", "d", "c"]);
}

#[test]
fn an_event_and_a_hook_are_disabled_separately() {
    let disabled = format!("{FOUR}[hook \"a\"]\n enabled = no\n[hook \"e\"]\n enabled = false\n");
    let case = Case::new("hooks-disabled", &disabled);
    let hooks = case.hooks().unwrap();
    let list = hooks.list(OsStr::new("e")).unwrap();
    assert!(list.iter().all(|hook| hook.is_event_disabled && !hook.is_enabled()));
    assert_eq!(list.iter().filter(|hook| hook.configured().unwrap().is_disabled).count(), 1);
    assert!(!hooks.exist(OsStr::new("e")).unwrap());
    assert_eq!(hooks.run(OsStr::new("e"), &RunOptions { is_required: true, ..RunOptions::default() }), Ok(0));
}

#[test]
fn mistakes_in_settings_are_reported() {
    let missing = Case::new("hooks-missing", "[hook \"x\"]\n event = e\n");
    let text = "'hook.x.command' must be configured or 'hook.x.event' must be removed; aborting.";
    assert_eq!(missing.hooks().unwrap_err(), Error::fatal(text));
    let known = Case::new("hooks-known", "[hook \"update\"]\n event = e\n");
    assert!(matches!(known.hooks(), Err(Error::Fatal(_))));
    let settings = "[hook]\n jobs = x\n jobs = 0\n[hook \"e\"]\n jobs = -2\n[hook \"x\"]\n parallel = 2x\n";
    let warned = Case::new("hooks-warned", settings);
    warned.hooks().unwrap();
    assert_eq!(
        warned.texts(),
        "warning: hook.jobs must be an integer, ignoring: 'x'\n\
         warning: hook.jobs must be a positive integer or -1, ignoring: '0'\n\
         warning: hook.e.jobs must be a positive integer or -1, ignoring: '-2'\n\
         warning: hook.x.parallel must be a boolean, ignoring: '2x'\n"
    );
}

/// Each hook waits for the other one, so they only end if both run at the same time.
#[test]
fn parallel_hooks_run_at_the_same_time() {
    let hook = |own: &str, other: &str, code: i32| {
        let wait = format!("touch {own}; while ! test -f {other}; do sleep 0.01; done; exit {code}");
        format!("[hook \"{own}\"]\n event = e\n parallel\n command = \"{wait}\"\n")
    };
    let settings = format!("[hook]\n jobs = 2\n{}{}", hook("one", "two", 1), hook("two", "one", 2));
    let case = Case::new("hooks-parallel", &settings);
    assert_eq!(case.run("e", &RunOptions::default()), Ok(3));
}

#[test]
fn hooks_run_in_turn_and_each_reads_the_whole_file() {
    let hook = |name: &str| format!("[hook \"{name}\"]\n event = e\n command = \"cat - >>out; echo $1 >>out #\"\n");
    let case = Case::new("hooks-serial", &format!("[hook]\n jobs = 4\n{}{}", hook("one"), hook("two")));
    fs::write(case.scratch.path().join("in"), "input\n").unwrap();
    let arguments = [OsString::from("x")];
    let options = RunOptions { arguments: &arguments, stdin: Some(Path::new("in")), ..RunOptions::default() };
    assert_eq!(case.run("e", &options), Ok(0));
    assert_eq!(fs::read_to_string(case.scratch.path().join("out")).unwrap(), "input\nx\ninput\nx\n");
    let lost = RunOptions { stdin: Some(Path::new("lost")), ..options };
    assert_eq!(
        case.run("e", &lost),
        Err(Error::fatal("could not open 'lost' for reading: No such file or directory"))
    );
}

#[test]
fn a_hook_that_cannot_start_stops_the_others() {
    for jobs in 1..=2 {
        let settings = "[hook \"lost\"]\n event = e\n command = ./lost\n[hook \"next\"]\n event = e\n command = touch ran\n";
        let case = Case::new("hooks-lost", settings);
        let options = RunOptions { jobs: NonZeroU32::new(jobs), ..RunOptions::default() };
        assert_eq!(case.run("e", &options), Ok(1));
        assert!(!case.scratch.path().join("ran").exists());
    }
}

#[test]
fn force_serial_ignores_configured_jobs() {
    // "one" waits for "two" to start before it finishes, so a parallel run never
    // depends on when the scheduler starts "two": "two" records whether "done" exists
    // when it starts (serial) or not (parallel), then announces itself.
    let settings = "[hook]\n jobs = 2\n\
[hook \"one\"]\n event = e\n parallel\n command = \"touch started; i=0; while ! test -f two-started && [ $i -lt 200 ]; do sleep 0.01; i=$((i+1)); done; touch done\"\n\
[hook \"two\"]\n event = e\n parallel\n command = \"if test -f done; then echo serial > order; else echo parallel > order; fi; touch two-started\"\n";
    let case = Case::new("hooks-force-serial", settings);
    assert_eq!(case.run("e", &RunOptions::default()), Ok(0));
    assert_eq!(fs::read_to_string(case.scratch.path().join("order")).unwrap(), "parallel\n");
    for name in ["started", "two-started", "done", "order"] {
        let _ = fs::remove_file(case.scratch.path().join(name));
    }
    let options = RunOptions { jobs: FORCE_SERIAL, ..RunOptions::default() };
    assert_eq!(case.run("e", &options), Ok(0));
    assert_eq!(fs::read_to_string(case.scratch.path().join("order")).unwrap(), "serial\n");
}

#[test]
fn hook_input_can_be_bytes_and_is_removed_afterwards() {
    let settings = "[hook \"one\"]\n event = e\n command = \"cat > out #\"\n";
    let case = Case::new("hooks-stdin-content", settings);
    let hooks = case.hooks().unwrap();
    assert_eq!(
        hooks.run_with_input(OsStr::new("e"), &RunOptions::default(), Some(b"one\ntwo\n")),
        Ok(0)
    );
    assert_eq!(fs::read_to_string(case.scratch.path().join("out")).unwrap(), "one\ntwo\n");
    let leftovers: Vec<_> = fs::read_dir(case.scratch.path())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().as_encoded_bytes().starts_with(b".hook-stdin-"))
        .collect();
    assert!(leftovers.is_empty());
}

#[test]
fn what_would_run_is_refused() {
    let scratch = Scratch::new("hooks-refuse");
    let git_dir = scratch.path().join(".git");
    for directory in ["objects", "refs", "hooks"] {
        fs::create_dir_all(git_dir.join(directory)).unwrap();
    }
    fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let mut environment = Environment::default();
    for name in ["GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM"] {
        environment.set(name, "/dev/null");
    }
    environment.set("GIT_DIR", &git_dir);
    let refusal = |settings: &str| {
        fs::write(git_dir.join("config"), settings).unwrap();
        let found = Repository::discover(&environment, scratch.path()).unwrap();
        let crate::repository::Discovery::Found(repository) = found else { panic!("no repository") };
        refuse(&repository, &environment, "update").map_err(|error| match error {
            Error::Unsupported(what) => String::from_utf8(what).unwrap(),
            other => panic!("unexpected {other:?}"),
        })
    };
    assert_eq!(refusal(""), Ok(()));
    let program = git_dir.join("hooks/update");
    fs::write(&program, "").unwrap();
    assert_eq!(refusal(""), Ok(()));
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(refusal(""), Err("running the hook update".to_owned()));
    assert_eq!(refusal("[hook \"update\"]\n enabled = false\n"), Ok(()));
    assert_eq!(refusal("[core]\n hooksPath = elsewhere\n"), Ok(()));
    let configured = "[hook \"x\"]\n event = update\n command = true\n";
    assert_eq!(refusal(configured), Err("running the hook update".to_owned()));
    assert!(refusal("[hook \"x\"]\n event = other\n").unwrap_err().starts_with("wrong settings of hooks: "));
}
