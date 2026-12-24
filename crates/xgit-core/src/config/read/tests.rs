use std::fs;

use super::*;
use crate::config::Config;
use crate::odb::tests::Scratch;
use crate::repository::{Discovery, Repository};

/// A repository on branch `topic` and a home directory beside it.
struct World {
    scratch: Scratch,
    environment: Environment,
}

impl World {
    fn new(name: &str) -> Self {
        let scratch = Scratch::new(name);
        for directory in ["home", "work/.git/objects", "work/.git/refs"] {
            fs::create_dir_all(scratch.path().join(directory)).unwrap();
        }
        let mut environment = Environment::default();
        environment.set("GIT_CONFIG_NOSYSTEM", "1");
        environment.set("HOME", scratch.path().join("home"));
        environment.set("XDG_CONFIG_HOME", scratch.path().join("home/xdg"));
        environment.set("GIT_CONFIG_GLOBAL", scratch.path().join("home/.gitconfig"));
        let world = Self { scratch, environment };
        world.write("work/.git/HEAD", "ref: refs/heads/topic\n");
        world.write("work/.git/config", "[core]\n\trepositoryformatversion = 0\n");
        world
    }

    fn write(&self, name: &str, text: &str) {
        fs::write(self.scratch.path().join(name), text).unwrap();
    }

    fn work(&self) -> PathBuf {
        self.scratch.path().join("work")
    }

    fn repository(&self) -> Result<Repository> {
        match Repository::discover(&self.environment, &self.work())? {
            Discovery::Found(repository) => Ok(repository),
            Discovery::NotFound(error) => Err(error),
        }
    }
}

fn seen(config: &Config) -> Vec<String> {
    let entries = config.entries().iter().filter_map(|entry| entry.key.strip_prefix(b"seen."));
    entries.map(|name| String::from_utf8(name.to_vec()).unwrap()).collect()
}

/// Includes that set `seen.<name>` when their condition holds.
fn conditions(world: &World, conditions: &[(&str, &str)]) -> String {
    let mut text = String::new();
    for (name, condition) in conditions {
        world.write(&format!("home/{name}"), &format!("[seen]\n\t{name}\n"));
        text.push_str(&format!("[includeIf \"{condition}\"]\n\tpath = ~/{name}\n"));
    }
    text
}

#[test]
fn a_repository_sees_its_conditional_includes() {
    let world = World::new("config-conditions");
    let text = conditions(&world, &[
        ("gitdir", "gitdir:work/"),
        ("othercase", "gitdir:WORK/"),
        ("nocase", "gitdir/i:WORK/"),
        ("worktree", "worktree:**/work"),
        ("branch", "onbranch:top*"),
        ("otherbranch", "onbranch:main"),
        ("remote", "hasconfig:remote.*.url:https://example.com/**"),
        ("otherremote", "hasconfig:remote.*.url:https://example.org/**"),
        ("unknown", "nosuch:x"),
    ]);
    world.write("home/.gitconfig", &text);
    world.write("work/.git/config", "[remote \"origin\"]\n\turl = https://example.com/x.git\n");
    let repository = world.repository().unwrap();
    assert_eq!(seen(&repository.config), ["gitdir", "nocase", "worktree", "branch", "remote"]);
}

#[test]
fn an_early_read_knows_where_the_repository_is_but_not_its_branch() {
    let world = World::new("config-early");
    let text = conditions(&world, &[
        ("gitdir", "gitdir:work/"),
        ("worktree", "worktree:**/work"),
        ("branch", "onbranch:topic"),
    ]);
    world.write("home/.gitconfig", &text);
    assert_eq!(seen(&Config::load_early(&world.environment, &world.work()).unwrap()), ["gitdir"]);
    let nowhere = world.scratch.path().join("home");
    let mut environment = world.environment.clone();
    environment.set("GIT_CEILING_DIRECTORIES", world.scratch.path());
    assert_eq!(seen(&Config::load_early(&environment, &nowhere).unwrap()), [""; 0]);
}

#[test]
fn protected_configuration_has_no_repository_scopes() {
    let mut world = World::new("config-protected");
    world.write("home/.gitconfig", "[seen]\n\tglobal\n[include]\n\tpath = more\n");
    world.write("home/more", "[seen]\n\tincluded\n");
    world.write("work/.git/config", "[seen]\n\tlocal\n");
    world.environment.push_config(b"seen.command", None);
    let config = Config::load_protected(&world.environment).unwrap();
    assert_eq!(seen(&config), ["global", "included", "command"]);
    assert!(config.entries().iter().all(|entry| entry.scope.is_protected()));
    assert_eq!(seen(&Config::load_very_early(&world.environment)), ["global", "included"]);
    world.write("home/more", "[seen]\n\tincluded\n[broken\n");
    assert_eq!(seen(&Config::load_very_early(&world.environment)), ["global", "included"]);
}

#[test]
fn the_repository_format_ignores_includes() {
    let world = World::new("config-format");
    world.write("work/.git/more", "[core]\n\trepositoryformatversion = 99\n\tbare = true\n[seen]\n\tmore\n");
    world.write("work/.git/config", "[core]\n\trepositoryformatversion = 0\n[include]\n\tpath = more\n");
    let repository = world.repository().unwrap();
    assert_eq!(repository.format.version, 0);
    assert_eq!(repository.work_tree, Some(world.work()));
    assert_eq!(seen(&repository.config), ["more"]);
}

#[test]
fn worktree_settings_need_the_extension_and_come_after_local_ones() {
    let world = World::new("config-worktree");
    world.write("work/.git/config.worktree", "[a]\n\tb = worktree\n");
    world.write("work/.git/config", "[a]\n\tb = local\n");
    let scope = |repository: Repository| repository.config.get("a.b").unwrap().scope;
    assert_eq!(scope(world.repository().unwrap()), Scope::Local);
    let format = "[core]\n\trepositoryformatversion = 1\n[extensions]\n\tworktreeConfig = true\n";
    world.write("work/.git/config", &format!("{format}[a]\n\tb = local\n"));
    assert_eq!(scope(world.repository().unwrap()), Scope::Worktree);
}

#[test]
fn circular_and_misplaced_includes_fail() {
    let mut world = World::new("config-cycle");
    world.write("home/.gitconfig", "[include]\n\tpath = .gitconfig\n");
    let Err(Error::Fatal(message)) = Config::load(&world.environment, None) else { panic!("a cycle was accepted") };
    assert!(message.starts_with(b"exceeded maximum include depth (10) while including\n\t"));
    world.write("home/.gitconfig", "");
    world.environment.push_config(b"include.path", Some(b"relative"));
    let error = Config::load(&world.environment, None).unwrap_err();
    assert_eq!(error, Error::fatal("unable to parse command-line config"));
}

#[test]
fn included_files_may_not_set_remote_urls_for_a_condition_on_them() {
    let world = World::new("config-remote");
    let text = conditions(&world, &[("remote", "hasconfig:remote.*.url:x")]);
    world.write("home/remote", "[remote \"o\"]\n\turl = x\n");
    world.write("home/.gitconfig", &text);
    let Err(Error::Fatal(message)) = Config::load(&world.environment, None) else { panic!("the URL was accepted") };
    assert!(message.starts_with(b"remote URLs cannot be configured in file directly or indirectly included by"));
}

#[test]
fn a_visitor_sees_what_comes_before_an_error() {
    let world = World::new("config-visit");
    world.write("home/f", "[seen]\n\tone\n\ttwo\n[broken\n");
    let path = world.scratch.path().join("home/f");
    let mut reader = Reader::new(&world.environment, None);
    reader.source = Source::File { name: &path, scope: Scope::Command };
    let mut count = 0;
    let result = reader.read(&Notices::default(), &mut |_| {
        count += 1;
        Ok(())
    });
    assert_eq!(count, 2);
    let expected = message([&"bad config line 4 in file " as _, &path.as_path() as _]);
    assert_eq!(result.unwrap_err(), Error::Fatal(expected));
    let missing = world.scratch.path().join("home/missing");
    reader.source = Source::File { name: &missing, scope: Scope::Command };
    let outcome = reader.read(&Notices::default(), &mut |_| Ok(())).unwrap();
    assert!(matches!(outcome, Outcome::Failed(Some(error)) if error.kind() == io::ErrorKind::NotFound));
}
