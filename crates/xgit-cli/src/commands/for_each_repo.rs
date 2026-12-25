//! `git for-each-repo`: run a Git command in each repository a config key lists.
//! Ported from upstream Git `builtin/for-each-repo.c`.

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;

use xgit_core::config::canonical_key;
use xgit_core::environment::Environment;
use xgit_core::error::message;
use xgit_core::odb::Notices;
use xgit_core::run_command::ChildProcess;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Id {
    Config,
    KeepGoing,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git for-each-repo --config=<config> [--] <arguments>"],
    options: &[
        Opt::new(Id::Config, "", "config", "config key storing a list of repository paths").takes("config"),
        Opt::new(Id::KeepGoing, "", "keep-going", "keep going even if command fails in a repository"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: true, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let (mut config_key, mut keep_going) = (None, false);
    for event in parsed.events {
        match event.id {
            Id::Config => config_key = if event.negated { None } else { event.value },
            Id::KeepGoing => keep_going = !event.negated,
        }
    }
    let Some(config_key) = config_key else { return Err(Error::fatal("missing --config=<config>")) };
    let key = match canonical_key(config_key.as_bytes()) {
        Ok(key) => key,
        Err(Error::Failed { message, .. }) => return Err(bad_config(Some(message), &config_key)),
        Err(error) => return Err(error),
    };
    let config = context.config()?;
    let mut values = Vec::new();
    for entry in config.entries().iter().filter(|entry| entry.key == key) {
        if entry.value.is_none() {
            let missing = message([&"missing value for '" as _, &config_key.as_os_str() as _, &"'" as _]);
            return Err(bad_config(Some(missing), &config_key));
        }
        values.push(entry);
    }
    let mut result = 0u8;
    let notices = Notices::default();
    for entry in values {
        let Some(path) = entry.path(&context.environment)? else { continue };
        let status = run_on_repo(&context.environment, path, &parsed.arguments, &notices);
        let _ = notices.write_to(&mut io::stderr().lock());
        if status != 0 {
            if !keep_going {
                return Ok(status as u8);
            }
            result = 1;
        }
    }
    Ok(result)
}

fn bad_config(reason: Option<Vec<u8>>, key: &OsStr) -> Error {
    let usage = match SYNTAX.misuse(None) {
        Error::Usage { text, .. } => text,
        error => return error,
    };
    let mut text = Vec::new();
    if let Some(reason) = reason {
        text.extend_from_slice(b"error: ");
        text.extend_from_slice(&reason);
        text.push(b'\n');
    }
    text.extend_from_slice(b"fatal: got bad config --config=");
    text.extend_from_slice(key.as_bytes());
    text.extend_from_slice(b"\n\n");
    text.extend_from_slice(&usage);
    Error::Usage { text, requested: false }
}

/// Upstream `sanitize_repo_env`: a child looks for the repository its `-C` names, not the
/// one this process found. Command-line configuration is kept for the child.
fn sanitized(environment: &Environment) -> Environment {
    let mut environment = environment.clone();
    for name in [
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CONFIG",
        "GIT_OBJECT_DIRECTORY",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_GRAFT_FILE",
        "GIT_INDEX_FILE",
        "GIT_NO_REPLACE_OBJECTS",
        "GIT_REPLACE_REF_BASE",
        "GIT_PREFIX",
        "GIT_SHALLOW_FILE",
        "GIT_COMMON_DIR",
    ] {
        environment.remove(name);
    }
    environment
}

fn run_on_repo(environment: &Environment, path: PathBuf, arguments: &[OsString], notices: &Notices) -> i32 {
    let mut words = vec![OsString::from("git"), OsString::from("-C"), path.into_os_string()];
    words.extend_from_slice(arguments);
    ChildProcess { environment: Cow::Owned(sanitized(environment)), ..ChildProcess::new(environment, words) }.run(notices)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;

    fn scratch(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("xgit-for-each-repo-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn fake_git(root: &Path) -> (PathBuf, PathBuf) {
        let (bin, log) = (root.join("bin"), root.join("log"));
        fs::create_dir_all(&bin).unwrap();
        let script = bin.join("git");
        fs::write(
            &script,
            "#!/bin/sh\n\
             printf 'args=%s\\n' \"$*\" >> \"$FAKE_LOG\"\n\
             printf 'GIT_DIR=%s\\n' \"${GIT_DIR-unset}\" >> \"$FAKE_LOG\"\n\
             printf 'GIT_CONFIG_PARAMETERS=%s\\n' \"${GIT_CONFIG_PARAMETERS-unset}\" >> \"$FAKE_LOG\"\n\
             printf 'GIT_CONFIG_COUNT=%s\\n' \"${GIT_CONFIG_COUNT-unset}\" >> \"$FAKE_LOG\"\n\
             printf 'GIT_INDEX_FILE=%s\\n' \"${GIT_INDEX_FILE-unset}\" >> \"$FAKE_LOG\"\n\
             case \"$2\" in *missing*) exit 3;; esac\n\
             exit 0\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        (bin, log)
    }

    fn settings(root: &Path, bin: &Path, log: &Path, text: &str) -> Environment {
        fs::write(root.join("config"), text).unwrap();
        let mut environment = Environment::default();
        environment.set("PATH", bin.as_os_str());
        environment.set("HOME", root.as_os_str());
        environment.set("GIT_CONFIG_NOSYSTEM", "1");
        environment.set("GIT_CONFIG_GLOBAL", root.join("config").into_os_string());
        environment.set("XDG_CONFIG_HOME", root.join("xdg").into_os_string());
        environment.set("FAKE_LOG", log.as_os_str());
        environment.set("GIT_DIR", "/elsewhere");
        environment.set("GIT_INDEX_FILE", "elsewhere-index");
        environment.set("GIT_CONFIG_PARAMETERS", "'a.b=c'");
        environment.set("GIT_CONFIG_COUNT", "0");
        environment
    }

    fn run_with(environment: Environment, arguments: &[&str]) -> Result<u8> {
        let mut out = Vec::new();
        let mut context = Context::new(environment, &mut out);
        let words: Vec<OsString> = arguments.iter().map(OsString::from).collect();
        run(&mut context, &words)
    }

    #[test]
    fn runs_the_command_in_each_repo_with_a_clean_environment() {
        let root = scratch("runs");
        let (bin, log) = fake_git(&root);
        for name in ["one", "two", "tilde"] {
            fs::create_dir_all(root.join(name)).unwrap();
        }
        let config = format!(
            "[for-each-repo-test]\n\tpaths = {}/one\n\tpaths = ~/tilde\n\tpaths = {}/two\n",
            root.display(),
            root.display()
        );
        let environment = settings(&root, &bin, &log, &config);
        let arguments = ["--config=for-each-repo-test.paths", "--", "status", "--short"];
        assert_eq!(run_with(environment, &arguments).unwrap(), 0);
        let mut expected = String::new();
        for path in [root.join("one"), root.join("tilde"), root.join("two")] {
            expected.push_str(&format!("args=-C {} status --short\n", path.display()));
            expected.push_str("GIT_DIR=unset\nGIT_CONFIG_PARAMETERS='a.b=c'\nGIT_CONFIG_COUNT=0\nGIT_INDEX_FILE=unset\n");
        }
        assert_eq!(fs::read_to_string(&log).unwrap(), expected);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn keep_going_returns_one_and_stops_otherwise() {
        let root = scratch("keep-going");
        let (bin, log) = fake_git(&root);
        fs::create_dir_all(root.join("present")).unwrap();
        let config = "[for-each-repo-test]\n\tpaths = missing\n\tpaths = present\n";
        let arguments = ["--config=for-each-repo-test.paths", "--", "branch"];
        let environment = settings(&root, &bin, &log, config);
        assert_eq!(run_with(environment, &arguments).unwrap(), 3);
        let first = fs::read_to_string(&log).unwrap();
        assert!(first.contains("args=-C missing branch\n"), "{first}");
        assert!(!first.contains("present"), "{first}");
        fs::remove_file(&log).unwrap();
        let mut keep = vec!["--keep-going"];
        keep.extend_from_slice(&arguments);
        let environment = settings(&root, &bin, &log, config);
        assert_eq!(run_with(environment, &keep).unwrap(), 1);
        let both = fs::read_to_string(&log).unwrap();
        assert!(both.contains("args=-C missing branch\n"), "{both}");
        assert!(both.contains("args=-C present branch\n"), "{both}");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_empty_list_runs_nothing() {
        let root = scratch("empty");
        let (bin, log) = fake_git(&root);
        let environment = settings(&root, &bin, &log, "[other]\n\tkey = value\n");
        let arguments = ["--config=for-each-repo-test.paths", "--", "help", "--no-such-option"];
        assert_eq!(run_with(environment, &arguments).unwrap(), 0);
        assert!(!log.exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn bad_keys_and_missing_values_are_config_usage_errors() {
        let root = scratch("config");
        let (bin, log) = fake_git(&root);
        let environment = settings(&root, &bin, &log, "[empty]\n\tkey\n");
        let error = run_with(environment, &["--config=a"]).unwrap_err();
        assert_eq!(error.status(), 129);
        let text = match error {
            Error::Usage { text, requested: false } => String::from_utf8(text).unwrap(),
            other => panic!("expected usage, got {other:?}"),
        };
        assert!(text.starts_with(
            "error: key does not contain a section: a\nfatal: got bad config --config=a\n\nusage: git for-each-repo --config=<config> [--] <arguments>\n"
        ), "{text}");
        let environment = settings(&root, &bin, &log, "[empty]\n\tkey\n");
        let error = run_with(environment, &["--config=empty.key", "--", "branch"]).unwrap_err();
        assert_eq!(error.status(), 129);
        let text = match error {
            Error::Usage { text, requested: false } => String::from_utf8(text).unwrap(),
            other => panic!("expected usage, got {other:?}"),
        };
        assert!(text.starts_with(
            "error: missing value for 'empty.key'\nfatal: got bad config --config=empty.key\n\nusage: git for-each-repo --config=<config> [--] <arguments>\n"
        ), "{text}");
        let environment = settings(&root, &bin, &log, "[empty]\n\tkey\n");
        let error = run_with(environment, &["--keep-going"]).unwrap_err();
        assert_eq!(error, Error::Fatal(b"missing --config=<config>".to_vec()));
        assert!(!log.exists());
        fs::remove_dir_all(&root).unwrap();
    }
}
