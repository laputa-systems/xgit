//! xgit and the pinned upstream Git each create the same repositories. Every file must be the same.

use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::environment::Environment;
use crate::odb::Notices;
use crate::odb::tests::Scratch;
use crate::oid::HashKind;
use crate::permissions::Sharing;
use crate::refs::oracle_tests::upstream;
use crate::{Error, Result};

use super::{Request, create};

/// One directory in which upstream works and one for xgit.
struct Pair {
    scratch: Scratch,
    variables: Vec<(&'static str, String)>,
}

const SIDES: [&str; 2] = ["upstream", "xgit"];

impl Pair {
    fn new(name: &str) -> Self {
        let scratch = Scratch::new(name);
        for side in SIDES {
            fs::create_dir_all(scratch.path().join(side).join("work")).unwrap();
        }
        Self { scratch, variables: Vec::new() }
    }

    fn side(&self, side: &str) -> PathBuf {
        fs::canonicalize(self.scratch.path()).unwrap().join(side)
    }

    /// The variables for one side. `%` stands for its directory.
    fn variables(&self, side: &str) -> Vec<(&'static str, String)> {
        let directory = self.side(side).display().to_string();
        let fixed = [
            ("HOME", "%"),
            ("XDG_CONFIG_HOME", "%/xdg"),
            ("GIT_CONFIG_GLOBAL", "%/global"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_TEMPLATE_DIR", ""),
            ("GIT_ADVICE", "0"),
        ];
        let given = self.variables.iter().map(|(name, value)| (*name, value.as_str()));
        let all = fixed.into_iter().chain(given);
        all.map(|(name, value)| (name, value.replace('%', &directory))).collect()
    }

    fn git(&self, side: &str, arguments: &[&str]) -> String {
        let directory = self.side(side);
        let arguments = arguments.iter().map(|word| word.replace('%', &directory.display().to_string()));
        let mut command = Command::new(upstream().join("git"));
        command.env_clear().env("PATH", std::env::var_os("PATH").unwrap_or_default());
        command.envs(self.variables(side)).args(arguments).current_dir(directory.join("work"));
        let output = command.output().unwrap();
        String::from_utf8([output.stdout, output.stderr].concat()).unwrap()
    }

    fn xgit(&self, change: impl FnOnce(&mut Request<'_>)) -> (Result<()>, String) {
        let variables = self.variables("xgit").into_iter().map(|(name, value)| (name.into(), value.into()));
        let environment = Environment::new(variables);
        let directory = self.side("xgit").join("work");
        let mut request = Request {
            directory: &directory,
            git_dir: Path::new(".git"),
            separate_git_dir: None,
            work_tree: Some(&directory),
            template: None,
            hash: None,
            refs: None,
            objects: None,
            sharing: None,
            initial_branch: None,
            quiet: false,
        };
        change(&mut request);
        let notices = Notices::default();
        let created = create(&request, &environment, &notices).map(|_| ());
        let mut said = Vec::new();
        notices.write_to(&mut said).unwrap();
        (created, String::from_utf8(said).unwrap())
    }

    /// Every file of one side with its mode and content. Tables have random names, and only their
    /// number counts.
    fn files(&self, side: &str) -> Vec<String> {
        let root = self.side(side);
        let mut found = Vec::new();
        let mut waiting = vec![root.clone()];
        while let Some(path) = waiting.pop() {
            let mut name = path.strip_prefix(&root).unwrap().display().to_string();
            let metadata = fs::symlink_metadata(&path).unwrap();
            let content = if metadata.is_dir() {
                waiting.extend(fs::read_dir(&path).unwrap().map(|entry| entry.unwrap().path()));
                String::new()
            } else if metadata.is_symlink() {
                fs::read_link(&path).unwrap().display().to_string()
            } else {
                let content = fs::read(&path).unwrap();
                String::from_utf8_lossy(&content).replace(&root.display().to_string(), "%")
            };
            let content = if path.ends_with("reftable/tables.list") {
                content.lines().count().to_string()
            } else if path.extension().is_some_and(|extension| extension == "ref") {
                name = "table".into();
                String::new()
            } else {
                content
            };
            found.push(format!("{name} {:o}\n{content}", metadata.permissions().mode()));
        }
        found.sort();
        found
    }

    /// Runs `git init` with the arguments on one side and the request on the other.
    fn check(&self, arguments: &[&str], change: impl FnOnce(&mut Request<'_>)) {
        let expected = self.git("upstream", &[&["init", "-q"], arguments].concat());
        let (result, mut said) = self.xgit(change);
        if let Err(Error::Fatal(text)) = &result {
            said.push_str(&format!("fatal: {}\n", String::from_utf8(text.clone()).unwrap()));
        } else {
            result.unwrap();
        }
        let here = |text: String, side| text.replace(&self.side(side).display().to_string(), "%");
        assert_eq!(here(said, "xgit"), here(expected, "upstream"), "{arguments:?}");
        assert_eq!(self.files("xgit"), self.files("upstream"), "{arguments:?}");
    }

    fn on_both(&self, act: impl Fn(PathBuf)) {
        for side in SIDES {
            act(self.side(side));
        }
    }

    fn git_on_both(&self, arguments: &[&str]) {
        for side in SIDES {
            self.git(side, arguments);
        }
    }
}

#[test]
fn new_repositories_are_those_of_upstream() {
    Pair::new("init-plain").check(&[], |_| {});
    Pair::new("init-bare").check(&["--bare"], |request| {
        request.git_dir = request.directory;
        request.work_tree = None;
    });
    Pair::new("init-branch").check(&["-b", "topic"], |request| request.initial_branch = Some("topic".as_ref()));
    Pair::new("init-bad-branch").check(&["-b", "a..b"], |request| request.initial_branch = Some("a..b".as_ref()));
    Pair::new("init-sha256").check(&["--object-format=sha256"], |request| request.hash = Some(HashKind::Sha256));
    for (option, sharing) in [("group", 0o660), ("all", 0o664)] {
        let argument = format!("--shared={option}");
        Pair::new("init-shared").check(&[&argument], |request| request.sharing = Some(Sharing::Widen(sharing)));
    }
    Pair::new("init-mode").check(&["--shared=0640"], |request| request.sharing = Some(Sharing::Exact(0o640)));
}

#[test]
fn storage_goes_where_upstream_puts_it() {
    for value in ["files", "reftable", "files://refdir", "reftable://refdir", "nonsense", "nonsense://refdir"] {
        let argument = format!("--ref-storage-format={value}");
        Pair::new("init-refs").check(&[&argument], |request| request.refs = Some(value.as_ref()));
    }
    for value in ["files", "files://", "files://objs", "files://deep/objs", "nonsense"] {
        let argument = format!("--object-storage-format={value}");
        Pair::new("init-objects").check(&[&argument], |request| request.objects = Some(value.as_ref()));
    }
    for (name, value) in [
        ("GIT_DEFAULT_REF_STORAGE_FORMAT", "reftable"),
        ("GIT_DEFAULT_REF_FORMAT", "nonsense"),
        ("GIT_REF_STORAGE_FORMAT", "files://%/refdir"),
        ("GIT_DEFAULT_OBJECT_STORAGE_FORMAT", "files://%/objs"),
        ("GIT_OBJECT_DIRECTORY", "%/objs"),
        ("GIT_DEFAULT_HASH", "sha256"),
        ("GIT_DEFAULT_HASH", "md5"),
    ] {
        let mut pair = Pair::new("init-variable");
        pair.variables.push((name, value.into()));
        pair.check(&[], |_| {});
    }
}

#[test]
fn settings_choose_as_with_upstream() {
    for settings in [
        "[init]\ndefaultObjectFormat = sha256\ndefaultRefStorageFormat = reftable\ndefaultBranch = topic\n",
        "[init]\ndefaultObjectFormat = md5\ndefaultRefFormat = x\ndefaultObjectStorageFormat = y\n",
        "[feature]\nexperimental = true\n",
        "[feature]\nexperimental = true\n[init]\ndefaultRefFormat = files\n",
        "[core]\nsharedRepository = 0660\nlogAllRefUpdates = always\nprecomposeUnicode = true\n",
    ] {
        let pair = Pair::new("init-settings");
        pair.on_both(|root| fs::write(root.join("global"), settings).unwrap());
        pair.check(&[], |_| {});
    }
}

#[test]
fn repositories_that_exist_stay_as_upstream_leaves_them() {
    for arguments in [&["init", "-q"][..], &["init", "-q", "--object-format=sha256", "--ref-storage-format=reftable"]] {
        let pair = Pair::new("init-again");
        pair.git_on_both(arguments);
        pair.check(&[], |_| {});
        pair.check(&["-b", "other"], |request| request.initial_branch = Some("other".as_ref()));
        pair.check(&["--shared"], |request| request.sharing = Some(Sharing::Widen(0o660)));
        pair.check(&["--object-format=sha256"], |request| request.hash = Some(HashKind::Sha256));
        pair.check(&["--ref-storage-format=files"], |request| request.refs = Some("files".as_ref()));
        pair.check(&["--object-storage-format=files://o"], |request| request.objects = Some("files://o".as_ref()));
        for (key, value) in [("noop-v1", "true"), ("objectStorage", "files"), ("relativeWorktrees", "true")] {
            let key = format!("extensions.{key}");
            pair.git_on_both(&["config", "core.repositoryFormatVersion", "1"]);
            pair.git_on_both(&["config", &key, value]);
            pair.check(&[], |_| {});
        }
        pair.on_both(|root| fs::write(root.join("work/.git/config"), "[core]\nrepositoryformatversion = 5\n").unwrap());
        pair.check(&[], |_| {});
    }
}

#[test]
fn a_repository_can_be_apart_from_its_worktree() {
    let pair = Pair::new("init-separate");
    for place in ["../one", "../two"] {
        pair.check(&["--separate-git-dir", place], |request| request.separate_git_dir = Some(Path::new(place)));
    }
    pair.check(&[], |_| {});

    pair.git_on_both(&["-c", "user.name=a", "-c", "user.email=a", "commit", "-q", "--allow-empty", "-m", "x"]);
    pair.git_on_both(&["worktree", "add", "-q", "--detach", "../linked"]);
    let before = pair.files("xgit");
    let (refused, _) = pair.xgit(|request| request.separate_git_dir = Some(Path::new("../three")));
    assert!(matches!(refused, Err(Error::Unsupported(_))), "{refused:?}");
    assert_eq!(pair.files("xgit"), before);
}

#[test]
fn templates_are_copied_as_upstream_does() {
    let mut pair = Pair::new("init-template");
    pair.on_both(|root| {
        let template = root.join("template");
        fs::create_dir_all(template.join("hooks/deep")).unwrap();
        fs::write(template.join("hooks/run"), "x").unwrap();
        fs::set_permissions(template.join("hooks/run"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(template.join("hooks/deep/plain"), "y").unwrap();
        fs::set_permissions(template.join("hooks/deep/plain"), fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(template.join(".hidden"), "z").unwrap();
        fs::write(template.join("config"), "[core]\nlogAllRefUpdates = false\nsharedRepository = group\n[a]\nb = c\n").unwrap();
        symlink("no/where", template.join("link")).unwrap();
    });
    pair.variables.push(("GIT_TEMPLATE_DIR", "%/template".into()));
    pair.check(&[], |_| {});
    pair.on_both(|root| {
        fs::write(root.join("template/hooks/run"), "changed").unwrap();
        fs::write(root.join("template/new"), "new").unwrap();
    });
    pair.check(&[], |_| {});

    pair.on_both(|root| {
        fs::write(root.join("template/config"), "[core]\nrepositoryformatversion = 9\n").unwrap();
        fs::write(root.join("template/newer"), "newer").unwrap();
    });
    pair.check(&[], |_| {});
    pair.variables.push(("GIT_TEMPLATE_DIR", "%/missing".into()));
    pair.check(&[], |_| {});
}

#[test]
fn a_default_that_xgit_cannot_follow_is_refused_before_anything_is_made() {
    let pair = Pair::new("init-refused");
    pair.on_both(|root| fs::write(root.join("global"), "[init]\ndefaultSubmodulePathConfig = true\n").unwrap());
    let before = pair.files("xgit");
    assert_eq!(pair.xgit(|_| {}).0, Err(Error::unsupported("init.defaultSubmodulePathConfig")));
    assert_eq!(pair.files("xgit"), before);
}
