//! xgit and the pinned upstream Git work on the same reftables, and on two repositories that get
//! the same updates. `make oracle` builds upstream; without it these tests fail.

use std::cell::Cell;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::rc::Rc;

use crate::environment::Environment;
use crate::object::ObjectKind;
use crate::odb::Odb;
use crate::odb::tests::{Fixture, Scratch};
use crate::oid::{HashKind, Oid};
use crate::reflog::{Reflog, ReflogEntry};
use crate::refs::{
    Effort, LogPolicy, NewValue, OldValue, RefUpdate, ReflogExpiry, Refs, Resolution, SymbolicPolicy, Target,
    UpdateContext, create_storage,
};
use crate::reftable::{BlockIter, BlockKind, LogRecord, LogValue, ObjRecord, RefRecord, Stack, Table, TableIter};
use crate::repository::{Discovery, RefFormat, Repository};
use crate::{Error, Result};

use super::is_marker;

const HASHES: [HashKind; 2] = [HashKind::Sha1, HashKind::Sha256];

/// Upstream's build tree, found from any worktree below the main checkout.
fn upstream() -> PathBuf {
    let trees = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().map(|path| path.join(".work/src/git"));
    trees.into_iter().find(|tree| tree.join("git").exists()).expect("no pinned upstream Git: run `make oracle`")
}

struct World {
    scratch: Scratch,
    hash: HashKind,
    clock: Cell<u32>,
}

/// A repository that xgit has open.
struct Opened {
    repository: Repository,
    environment: Environment,
    refs: Refs,
    odb: Odb,
}

impl Opened {
    fn context(&self) -> UpdateContext<'_> {
        UpdateContext { repository: &self.repository, environment: &self.environment, odb: &self.odb }
    }

    fn update(&self, updates: &[RefUpdate]) -> Result<()> {
        self.refs.update(updates.to_vec(), &self.context())
    }
}

impl World {
    fn new(name: &str, hash: HashKind) -> Self {
        let world = Self { scratch: Scratch::new(&format!("reftable-{name}")), hash, clock: Cell::new(1_700_000_000) };
        let format = if hash == HashKind::Sha1 { "sha1" } else { "sha256" };
        world.git(&["init", "-q", "--ref-format=reftable", "--object-format", format, "-b", "main", "."]);
        world
    }

    fn root(&self) -> &Path {
        self.scratch.path()
    }

    fn reftable(&self) -> PathBuf {
        self.root().join(".git/reftable")
    }

    fn variables(&self) -> Vec<(&'static str, String)> {
        vec![
            ("HOME", self.root().display().to_string()),
            ("XDG_CONFIG_HOME", self.root().join("xdg").display().to_string()),
            ("GIT_CONFIG_GLOBAL", self.root().join("global-config").display().to_string()),
            ("GIT_CONFIG_NOSYSTEM", "1".into()),
            ("GIT_TEMPLATE_DIR", String::new()),
            ("GIT_AUTHOR_NAME", "A U Thor".into()),
            ("GIT_AUTHOR_EMAIL", "author@example.com".into()),
            ("GIT_AUTHOR_DATE", format!("{} +0530", self.clock.get())),
            ("GIT_COMMITTER_NAME", "C O Mitter".into()),
            ("GIT_COMMITTER_EMAIL", "committer@example.com".into()),
            ("GIT_COMMITTER_DATE", format!("{} -0730", self.clock.get())),
        ]
    }

    fn command(&self, arguments: &[&str]) -> Command {
        let tree = upstream();
        let mut command = Command::new(tree.join("git"));
        let path = std::env::var_os("PATH").unwrap_or_default();
        command.env_clear().env("PATH", path).env("GIT_EXEC_PATH", tree).envs(self.variables());
        command.args(arguments).current_dir(self.root());
        command
    }

    fn git(&self, arguments: &[&str]) -> String {
        text(self.command(arguments).output().unwrap(), arguments)
    }

    /// Runs `git update-ref --stdin` and returns its complaint if it fails.
    fn update_ref(&self, updates: &[RefUpdate]) -> Result<(), String> {
        let mut command = self.command(&["update-ref", "--stdin", "-m", &message(updates)]);
        if updates.iter().any(|update| update.log == LogPolicy::Always) {
            command.arg("--create-reflog");
        }
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        child.stdin.take().unwrap().write_all(updates.iter().map(instruction).collect::<String>().as_bytes()).unwrap();
        let output = child.wait_with_output().unwrap();
        if output.status.success() { Ok(()) } else { Err(String::from_utf8(output.stderr).unwrap()) }
    }

    fn commit(&self, number: u32) -> Oid {
        let tree = self.git(&["hash-object", "-w", "-t", "tree", "/dev/null"]);
        let commit = self.git(&["commit-tree", "-m", &number.to_string(), tree.trim()]);
        Oid::from_hex(self.hash, commit.trim().as_bytes()).unwrap()
    }

    fn open(&self) -> Opened {
        self.open_at(self.root())
    }

    fn open_at(&self, directory: &Path) -> Opened {
        let variables = self.variables().into_iter().map(|(name, value)| (name.into(), value.into()));
        let environment = Environment::new(variables);
        let Discovery::Found(repository) = Repository::discover(&environment, directory).unwrap() else {
            panic!("no repository");
        };
        assert_eq!((repository.format.refs, repository.format.hash), (RefFormat::Reftable, self.hash));
        let refs = Refs::open(&repository).unwrap();
        let odb = Odb::open(&repository, &environment, directory, &refs).unwrap();
        Opened { repository, environment, refs, odb }
    }

    /// Every ref, according to upstream.
    fn state(&self) -> String {
        let format = "--format=%(objectname) %(refname) %(symref) %(*objectname)";
        self.git(&["for-each-ref", format]) + &self.git(&["symbolic-ref", "HEAD"])
    }

    /// The blocks and records of every table. When upstream merges tables, it adds a newline to
    /// the empty message of an entry that keeps a log in existence. xgit does not.
    fn tables(&self) -> Vec<String> {
        let describe = |table: &Rc<Table>| {
            let mut text = format!("{:?}\n", (table.min_update_index(), table.max_update_index()));
            for block in table.blocks() {
                let block = block.unwrap();
                text.push_str(&format!("{:?}\n", (block.kind(), block.restart_count())));
                if block.kind() == BlockKind::Obj {
                    let mut objects = BlockIter::new(block);
                    while let Some(object) = objects.read_next::<ObjRecord>().unwrap() {
                        text.push_str(&format!("{object:?}\n"));
                    }
                }
            }
            let mut refs = TableIter::<RefRecord>::new(Rc::clone(table));
            refs.seek(b"").unwrap();
            while let Some(record) = refs.read_next().unwrap() {
                text.push_str(&format!("{record:?}\n"));
            }
            let mut logs = TableIter::<LogRecord>::new(Rc::clone(table));
            logs.seek(b"").unwrap();
            while let Some(mut record) = logs.read_next().unwrap() {
                if let LogValue::Update(update) = &mut record.value
                    && is_marker(update)
                {
                    update.message.clear();
                }
                text.push_str(&format!("{record:?}\n"));
            }
            text
        };
        Stack::open(&self.reftable(), self.hash).unwrap().tables().iter().map(describe).collect()
    }

    /// The reflogs as upstream writes them when it converts a copy of the refs to files.
    fn converted_logs(&self) -> PathBuf {
        let report = self.git(&["refs", "migrate", "--ref-format=files", "--dry-run"]);
        let path = report.trim_end().trim_end_matches('\'').rsplit('\'').next().unwrap();
        self.root().join(path)
    }

    /// Whether `git fsck` is content, and what it says.
    fn fsck(&self) -> (bool, String) {
        let output = self.command(&["fsck", "--strict"]).output().unwrap();
        (output.status.success(), String::from_utf8([output.stdout, output.stderr].concat()).unwrap())
    }

    /// Checks that xgit reads what upstream reads, and that upstream finds nothing wrong.
    fn compare(&self) {
        let opened = self.open();
        let refs = &opened.refs;
        let mut listed = String::new();
        for reference in refs.list(b"refs/").unwrap() {
            let peeled = refs.peel(&reference, &opened.odb).unwrap();
            let target = match refs.read(&reference.name).unwrap() {
                Some(Target::Symbolic(target)) => String::from_utf8(target).unwrap(),
                _ => String::new(),
            };
            let name = String::from_utf8(reference.name).unwrap();
            let peeled = peeled.map(|oid| oid.to_string()).unwrap_or_default();
            listed.push_str(&format!("{} {name} {target} {peeled}\n", reference.oid));
        }
        assert_eq!(listed, self.git(&["for-each-ref", "--format=%(objectname) %(refname) %(symref) %(*objectname)"]));

        let names = refs.reflog_names().unwrap();
        let names: Vec<_> = names.into_iter().map(|name| String::from_utf8(name).unwrap()).collect();
        assert_eq!(names, self.git(&["reflog", "list"]).lines().collect::<Vec<_>>());
        let converted = self.converted_logs();
        for name in names {
            // Upstream leaves out logs without entries.
            let entries = fs::read(converted.join("logs").join(&name)).unwrap_or_default();
            let reflog = refs.reflog(name.as_bytes()).unwrap().unwrap();
            assert_eq!(reflog, Reflog::parse(&entries, self.hash), "{name}");
        }
        fs::remove_dir_all(converted).unwrap();
        let head = fs::read(self.root().join(".git/HEAD")).unwrap();
        assert_eq!(head, b"ref: refs/heads/.invalid\n");
        self.git(&["refs", "verify", "--strict"]);
    }
}

fn text(output: Output, arguments: &[&str]) -> String {
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{arguments:?}: {errors}");
    String::from_utf8(output.stdout).unwrap()
}

fn message(updates: &[RefUpdate]) -> String {
    String::from_utf8(updates[0].message.clone()).unwrap()
}

/// The `git update-ref --stdin` commands for an update.
fn instruction(update: &RefUpdate) -> String {
    let name = str::from_utf8(&update.name).unwrap();
    let text = |target: &[u8]| String::from_utf8(target.to_vec()).unwrap();
    let old = match &update.old {
        None => String::new(),
        Some(OldValue::Missing) => " missing".into(),
        Some(OldValue::Oid(oid)) => format!(" {oid}"),
        Some(OldValue::Symbolic(target)) => format!(" {}", text(target)),
    };
    let command = match (&update.new, &update.old) {
        (Some(NewValue::Oid(new)), Some(OldValue::Missing)) => format!("create {name} {new}"),
        (Some(NewValue::Oid(new)), _) => format!("update {name} {new}{old}"),
        (Some(NewValue::Deleted), Some(OldValue::Symbolic(_))) => format!("symref-delete {name}{old}"),
        (Some(NewValue::Deleted), _) => format!("delete {name}{old}"),
        (Some(NewValue::Symbolic(new)), Some(OldValue::Missing)) => format!("symref-create {name} {}", text(new)),
        (Some(NewValue::Symbolic(new)), None) => format!("symref-update {name} {}", text(new)),
        (Some(NewValue::Symbolic(new)), Some(OldValue::Oid(_))) => {
            format!("symref-update {name} {} oid{old}", text(new))
        }
        (Some(NewValue::Symbolic(new)), Some(OldValue::Symbolic(_))) => {
            format!("symref-update {name} {} ref{old}", text(new))
        }
        (None, Some(OldValue::Symbolic(_))) => format!("symref-verify {name}{old}"),
        (None, Some(OldValue::Missing) | None) => format!("verify {name}"),
        (None, Some(OldValue::Oid(_))) => format!("verify {name}{old}"),
    };
    let option = if update.symbolic == SymbolicPolicy::Replace { "option no-deref\n" } else { "" };
    format!("{option}{command}\n")
}

fn change(name: &str, new: NewValue) -> RefUpdate {
    RefUpdate {
        name: name.into(),
        new: Some(new),
        old: None,
        symbolic: SymbolicPolicy::Follow,
        log: LogPolicy::Configured,
        message: b"because".to_vec(),
    }
}

fn set(name: &str, oid: Oid) -> RefUpdate {
    change(name, NewValue::Oid(oid))
}

fn delete(name: &str) -> RefUpdate {
    change(name, NewValue::Deleted)
}

fn point(name: &str, target: &str) -> RefUpdate {
    RefUpdate { symbolic: SymbolicPolicy::Replace, ..change(name, NewValue::Symbolic(target.into())) }
}

fn expecting(update: RefUpdate, old: OldValue) -> RefUpdate {
    RefUpdate { old: Some(old), ..update }
}

fn replacing(update: RefUpdate) -> RefUpdate {
    RefUpdate { symbolic: SymbolicPolicy::Replace, ..update }
}

/// Every table that upstream writes is readable, with its names, values, tags and logs.
#[test]
fn xgit_reads_what_upstream_writes() {
    in_parallel(|hash| {
        for options in [&[][..], &["-c", "reftable.blockSize=512", "-c", "reftable.restartInterval=3"]] {
            let world = World::new("read", hash);
            world.compare();
            let commits: Vec<Oid> = (0..3).map(|number| world.commit(number)).collect();
            let git = |arguments: &[&str]| world.git(&[options, arguments].concat());
            git(&["update-ref", "-m", "first", "refs/heads/main", &commits[0].to_string()]);
            world.compare();
            // Those outside `refs/heads/` have no reflog.
            let name = |i| if i < 10 { format!("refs/heads/topic/{i:03}") } else { format!("refs/topic/{i:03}") };
            let updates: String =
                (0..300).map(|i| format!("create {} {}\n", name(i), commits[i % 3])).collect();
            let file = world.root().join("updates");
            fs::write(&file, updates).unwrap();
            let mut command = world.command(&[options, &["update-ref", "--stdin", "-m", "many"]].concat());
            text(command.stdin(fs::File::open(&file).unwrap()).output().unwrap(), &["update-ref"]);
            world.compare();
            git(&["tag", "-a", "-m", "tag", "v1", "main"]);
            git(&["tag", "-a", "-m", "tag of a tag", "v2", "v1"]);
            git(&["tag", "light", "main"]);
            git(&["symbolic-ref", "refs/remotes/origin/HEAD", "refs/heads/main"]);
            git(&["update-ref", "HEAD", &commits[1].to_string()]);
            git(&["branch", "-m", "topic/007", "renamed"]);
            git(&["branch", "-c", "topic/008", "copied"]);
            git(&["update-ref", "-d", "refs/heads/topic/005"]);
            git(&["update-ref", "-d", "refs/topic/100"]);
            git(&["reflog", "expire", "--expire=all", "refs/heads/topic/009"]);
            world.compare();
            git(&["pack-refs", "--all"]);
            assert_eq!(fs::read_dir(world.reftable()).unwrap().count(), 2);
            world.compare();
            let refs = world.open().refs;
            assert_eq!(refs.reflog(b"refs/heads/topic/009"), Ok(Some(Reflog::default())));
            assert_eq!(refs.reflog(b"refs/heads/topic/005"), Ok(None));
            assert_eq!(refs.read(b"refs/heads/topic/005"), Ok(None));
            assert_eq!(refs.read(b"refs/topic/100"), Ok(None));
            let head = Resolution::Found { name: b"refs/heads/main".to_vec(), oid: commits[1] };
            assert_eq!(refs.resolve(b"HEAD"), Ok(head));
        }
    });
}

/// Two repositories with the same objects, one for each implementation.
struct Pair {
    upstream: World,
    xgit: World,
    checks: Cell<u32>,
}

impl Pair {
    fn new(name: &str, hash: HashKind) -> Self {
        let world = |side: &str| World::new(&format!("{name}-{side}"), hash);
        Self { upstream: world("upstream"), xgit: world("xgit"), checks: Cell::new(0) }
    }

    fn commit(&self, number: u32) -> Oid {
        self.upstream.commit(number);
        self.xgit.commit(number)
    }

    fn tick(&self) {
        for world in [&self.upstream, &self.xgit] {
            world.clock.set(world.clock.get() + 60);
        }
    }

    fn check(&self, what: &str) {
        let (found, expected) = (self.xgit.tables(), self.upstream.tables());
        assert!(found == expected, "{what}\nxgit: {}\nupstream: {}", found.concat(), expected.concat());
        self.checks.set(self.checks.get() + 1);
        if self.checks.get() % 8 == 0 {
            self.xgit.compare();
            assert_eq!(self.xgit.fsck(), self.upstream.fsck(), "{what}");
        }
        self.tick();
    }

    fn update(&self, updates: &[RefUpdate]) {
        let what: String = updates.iter().map(instruction).collect();
        let found = self.xgit.open().update(updates);
        match (self.upstream.update_ref(updates), found) {
            (Ok(()), Ok(())) => {}
            (Err(expected), Err(Error::Fatal(text))) => {
                assert_eq!(format!("fatal: {}\n", String::from_utf8(text).unwrap()), expected, "{what}");
            }
            (expected, found) => panic!("{what}: upstream {expected:?}, xgit {found:?}"),
        }
        self.check(&what);
    }
}

fn in_parallel(check: impl Fn(HashKind) + Sync) {
    std::thread::scope(|scope| {
        for hash in HASHES {
            let check = &check;
            scope.spawn(move || check(hash));
        }
    });
}

#[test]
fn updates_do_what_upstream_does() {
    in_parallel(|hash| {
        let pair = Pair::new("same", hash);
        let [one, two, three] = [1, 2, 3].map(|number| pair.commit(number));
        for world in [&pair.upstream, &pair.xgit] {
            world.git(&["tag", "-a", "-m", "tag", "v1", &one.to_string()]);
        }
        let tag = pair.xgit.git(&["rev-parse", "v1"]);
        let tag = Oid::from_hex(hash, tag.trim().as_bytes()).unwrap();
        let blob = Oid::from_hex(hash, "12".repeat(hash.raw_len()).as_bytes()).unwrap();
        let was = OldValue::Oid;
        let leads_to = |target: &str| OldValue::Symbolic(target.into());
        let check = |name: &str, old| RefUpdate { new: None, ..expecting(delete(name), old) };

        pair.check("start");
        for updates in [
            vec![set("refs/heads/main", one)],
            vec![set("refs/heads/main", one)],
            vec![set("HEAD", two)],
            vec![expecting(set("refs/heads/main", three), was(one))],
            vec![expecting(set("refs/heads/main", three), was(two))],
            vec![expecting(set("refs/heads/main", one), OldValue::Missing)],
            vec![expecting(set("refs/heads/new", one), was(two))],
            vec![expecting(set("refs/heads/new", one), OldValue::Missing), set("refs/heads/other", two)],
            vec![set("refs/tags/copy", tag), set("refs/other/unlogged", one)],
            vec![RefUpdate { log: LogPolicy::Always, ..set("refs/other/logged", one) }],
            vec![set("refs/other/logged", two)],
            vec![set("refs/heads/main/below", one)],
            vec![set("refs/heads", one)],
            vec![set("refs/x/a", one), set("refs/x/a/b", one)],
            vec![set("refs/x/a", one), set("refs/x/a", two)],
            vec![set("refs/heads/tag", tag)],
            vec![set("refs/heads/missing", blob)],
            vec![set("refs/heads/a", one), expecting(set("refs/heads/b", one), was(one))],
            vec![check("refs/heads/main", was(three)), check("refs/heads/none", OldValue::Missing)],
            vec![check("refs/heads/main", was(one))],
            vec![delete("refs/heads/none")],
            vec![expecting(delete("refs/heads/none"), was(one))],
            vec![point("refs/heads/alias", "refs/heads/new")],
            vec![point("refs/heads/loose-end", "refs/heads/nowhere")],
            vec![set("refs/heads/alias", three)],
            vec![set("refs/heads/loose-end", three)],
            vec![point("refs/heads/loose-end", "refs/heads/nowhere-else")],
            vec![replacing(expecting(set("refs/heads/loose-end", one), OldValue::Missing))],
            vec![set("refs/heads/alias", one), set("refs/heads/new", one)],
            vec![set("HEAD", one), set("refs/heads/main", one)],
            vec![expecting(point("refs/heads/alias", "refs/heads/other"), leads_to("refs/heads/main"))],
            vec![expecting(point("refs/heads/alias", "refs/heads/other"), leads_to("refs/heads/new"))],
            vec![expecting(point("refs/heads/other", "refs/heads/main"), leads_to("refs/heads/new"))],
            vec![expecting(point("refs/heads/made", "refs/heads/main"), OldValue::Missing)],
            vec![replacing(check("refs/heads/made", leads_to("refs/heads/main")))],
            vec![replacing(expecting(delete("refs/heads/made"), leads_to("refs/heads/main")))],
            vec![point("refs/heads/self", "refs/heads/self")],
            vec![replacing(set("refs/heads/alias", two))],
            vec![delete("refs/heads/new"), delete("refs/heads/other")],
            vec![point("HEAD", "refs/heads/alias")],
            vec![set("refs/heads/alias", three)],
            vec![point("refs/heads/alias", "refs/heads/main")],
            vec![delete("HEAD")],
            vec![replacing(set("HEAD", one))],
            vec![set("HEAD", two)],
            vec![set("FETCH_HEAD", two)],
            vec![set("ORIG_HEAD", two)],
            vec![delete("refs/heads/main")],
        ] {
            pair.update(&updates);
        }
    });
}

#[test]
fn renames_and_reflog_changes_do_what_upstream_does() {
    in_parallel(|hash| {
        let pair = Pair::new("logs", hash);
        let commits = [1, 2, 3, 4].map(|number| pair.commit(number));
        for oid in commits {
            pair.update(&[set("refs/heads/main", oid), set("refs/heads/side", oid)]);
        }
        let main = b"refs/heads/main";
        // Upstream points `HEAD` to the new name in an update of its own.
        for (from, to) in [("main", "moved"), ("moved", "moved/below"), ("moved/below", "main")] {
            pair.upstream.git(&["branch", "-m", from, to]);
            let (from, to) = (format!("refs/heads/{from}"), format!("refs/heads/{to}"));
            let message = format!("Branch: renamed {from} to {to}").into_bytes();
            let xgit = pair.xgit.open();
            xgit.refs.rename(from.as_bytes(), to.as_bytes(), &message, &xgit.context()).unwrap();
            xgit.update(&[RefUpdate { message, ..point("HEAD", &to) }]).unwrap();
            pair.check(&format!("{from} to {to}"));
        }
        pair.upstream.git(&["branch", "-c", "main", "copy"]);
        let xgit = pair.xgit.open();
        let message = b"Branch:  copied refs/heads/main to\nrefs/heads/copy\n";
        xgit.refs.copy(main, b"refs/heads/copy", message, &xgit.context()).unwrap();
        pair.check("copy");
        pair.upstream.git(&["reflog", "drop", "refs/heads/copy"]);
        xgit.refs.delete_reflog(b"refs/heads/copy", &xgit.context()).unwrap();
        pair.check("a dropped log");

        let expire = |drops: &mut dyn FnMut(&ReflogEntry) -> bool, name: &[u8]| {
            let xgit = pair.xgit.open();
            let expiry = ReflogExpiry { drops, rewrite: true, update_ref: true, dry_run: false };
            xgit.refs.expire_reflog(name, expiry, &xgit.context()).unwrap();
        };
        let delete = |name: &str| pair.upstream.git(&["reflog", "delete", "--rewrite", "--updateref", name]);
        delete("side@{0}");
        expire(&mut |entry| entry.new == commits[3], b"refs/heads/side");
        pair.check("the newest entry");
        delete("side@{1}");
        expire(&mut |entry| entry.new == commits[1], b"refs/heads/side");
        pair.check("an entry in the middle");
        pair.upstream.git(&["reflog", "expire", "--expire=all", "--rewrite", "--updateref", "refs/heads/side"]);
        expire(&mut |_| true, b"refs/heads/side");
        pair.check("all entries");

        let before = pair.xgit.tables();
        let xgit = pair.xgit.open();
        let expiry = ReflogExpiry { drops: &mut |_| true, rewrite: true, update_ref: true, dry_run: true };
        xgit.refs.expire_reflog(main, expiry, &xgit.context()).unwrap();
        assert_eq!(pair.xgit.tables(), before);

        for (from, problem) in [
            ("refs/heads/none", "refname refs/heads/none not found"),
            ("HEAD", "refname HEAD is a symbolic ref, copying it is not supported"),
        ] {
            let copied = xgit.refs.copy(from.as_bytes(), b"refs/heads/x", b"", &xgit.context());
            assert_eq!(copied, Err(Error::failed(problem)));
        }
        assert!(xgit.refs.copy(main, b"refs/heads/side/x", b"", &xgit.context()).is_err());
        pair.check("refused copies");

        let before = pair.xgit.tables();
        xgit.refs.create_reflog(main, &xgit.context()).unwrap();
        assert_eq!(pair.xgit.tables(), before);
        xgit.refs.create_reflog(b"refs/odd/log", &xgit.context()).unwrap();
        pair.xgit.git(&["reflog", "exists", "refs/odd/log"]);
        assert_eq!(xgit.refs.reflog(b"refs/odd/log"), Ok(Some(Reflog::default())));
        pair.xgit.compare();
    });
}

#[test]
fn settings_shape_what_is_written() {
    let pair = Pair::new("settings", HashKind::Sha1);
    let oid = pair.commit(1);
    let configure = |key: &str, value: &str| {
        for world in [&pair.upstream, &pair.xgit] {
            world.git(&["config", key, value]);
        }
    };
    configure("reftable.blockSize", "300");
    configure("reftable.restartInterval", "4");
    configure("reftable.geometricFactor", "3");
    configure("core.sharedRepository", "group");
    let long = "message ".repeat(60);
    let many: Vec<_> = (0..40)
        .map(|i| RefUpdate { message: long.clone().into(), ..set(&format!("refs/heads/b{i:02}"), oid) }).collect();
    pair.update(&many);
    let list = Stack::open(&pair.xgit.reftable(), HashKind::Sha1).unwrap();
    assert!(list.tables()[0].blocks().count() > 5);
    for entry in fs::read_dir(pair.xgit.reftable()).unwrap() {
        assert_eq!(entry.unwrap().metadata().unwrap().permissions().mode() & 0o060, 0o060);
    }
    configure("reftable.indexObjects", "false");
    configure("core.logAllRefUpdates", "false");
    pair.update(&[set("refs/heads/c", oid)]);
    configure("core.logAllRefUpdates", "always");
    pair.update(&[set("refs/any/thing", oid)]);
    for i in 0..20 {
        pair.update(&[set(&format!("refs/heads/d{i:02}"), oid)]);
    }

    let refused = |key: &str, value: &str, problem: &str| {
        pair.xgit.git(&["config", key, value]);
        let before = pair.xgit.tables();
        assert_eq!(pair.xgit.open().update(&[set("refs/heads/e", oid)]), Err(Error::fatal(problem)));
        assert_eq!(pair.xgit.tables(), before);
        pair.xgit.git(&["config", "unset", key]);
    };
    refused("reftable.blockSize", "16777216", "reftable block size cannot exceed 16MB");
    refused("reftable.restartInterval", "65536", "reftable block size cannot exceed 65535");
    refused("reftable.geometricFactor", "256", "reftable geometric factor cannot exceed 255");
    let problem = "reftable lock timeout does not support negative values other than -1";
    refused("reftable.lockTimeout", "-2", problem);
}

/// Both write to one repository in turn.
#[test]
fn both_can_write_to_one_repository() {
    in_parallel(|hash| {
        let world = World::new("turns", hash);
        let commits = [1, 2, 3].map(|number| world.commit(number));
        for turn in 0..30_usize {
            world.clock.set(world.clock.get() + 1);
            let updates = [set("refs/heads/main", commits[turn % 3]), set(&format!("refs/heads/t{turn}"), commits[0])];
            if turn % 2 == 0 {
                world.open().update(&updates).unwrap();
            } else {
                world.update_ref(&updates).unwrap();
            }
            if turn % 7 == 3 {
                world.open().update(&[delete(&format!("refs/heads/t{}", turn - 1))]).unwrap();
                world.git(&["branch", "-q", "-D", &format!("t{}", turn - 2)]);
            }
            if turn % 7 == 3 {
                world.compare();
            }
        }
        let xgit = world.open();
        assert_eq!(xgit.refs.reflog(b"HEAD").unwrap().unwrap().entries.len(), 30);
        let state = world.state();
        let head = xgit.refs.reflog(b"HEAD");
        xgit.refs.optimize(Effort::Full, &xgit.context()).unwrap();
        assert_eq!(xgit.refs.reflog(b"HEAD"), head);
        assert_eq!(xgit.refs.needs_optimizing(Effort::Full, &xgit.context()), Ok(false));
        assert_eq!(world.state(), state);
        assert_eq!(fs::read_dir(world.reftable()).unwrap().count(), 2);
        world.compare();
        world.git(&["pack-refs"]);
        world.open().update(&[set("refs/heads/last", commits[0])]).unwrap();
        world.compare();
        assert!(world.fsck().0, "{}", world.fsck().1);
    });
}

#[test]
fn concurrent_writers_lose_nothing() {
    const EACH: usize = 12;
    let world = World::new("concurrent", HashKind::Sha1);
    let oid = world.commit(1);
    world.git(&["config", "reftable.lockTimeout", "-1"]);
    let mut upstream = Vec::new();
    for writer in 0..2 {
        let script = format!(
            "i=0
            while [ $i -lt {EACH} ]; do
                \"$0\" update-ref -m u refs/heads/u{writer}-$i {oid} || exit 1
                i=$((i+1))
            done"
        );
        let mut command = world.command(&[]);
        let git = command.get_program().to_owned();
        let mut shell = Command::new("/bin/sh");
        shell.env_clear().envs(command.get_envs().filter_map(|(name, value)| Some((name, value?))));
        command = shell;
        upstream.push(command.arg("-c").arg(script).arg(git).current_dir(world.root()).spawn().unwrap());
    }
    std::thread::scope(|scope| {
        for writer in 0..2 {
            let (root, variables) = (world.root().to_owned(), world.variables());
            scope.spawn(move || {
                let variables = variables.into_iter().map(|(name, value)| (name.into(), value.into()));
                let environment = Environment::new(variables);
                let Discovery::Found(repository) = Repository::discover(&environment, &root).unwrap() else {
                    panic!("no repository");
                };
                let refs = Refs::open(&repository).unwrap();
                let odb = Odb::open(&repository, &environment, &root, &refs).unwrap();
                let context = UpdateContext { repository: &repository, environment: &environment, odb: &odb };
                for i in 0..EACH {
                    refs.update(vec![set(&format!("refs/heads/x{writer}-{i}"), oid)], &context).unwrap();
                    assert!(!refs.list(b"refs/heads/").unwrap().is_empty());
                }
            });
        }
    });
    for mut child in upstream {
        assert!(child.wait().unwrap().success());
    }
    let refs = world.open().refs;
    assert_eq!(refs.list(b"refs/heads/").unwrap().len(), 4 * EACH);
    assert_eq!(refs.reflog_names().unwrap().len(), 4 * EACH);
    world.compare();
}

#[test]
fn an_update_through_a_worktrees_head_competes_with_one_of_its_branch() {
    const EACH: usize = 30;
    let world = World::new("compete", HashKind::Sha1);
    let first = world.commit(0);
    world.git(&["config", "reftable.lockTimeout", "-1"]);
    world.open().update(&[set("refs/heads/main", first), set("refs/heads/side", first)]).unwrap();
    world.git(&["worktree", "add", "-q", "linked", "side"]);
    let commits: Vec<Oid> = (1..=2 * EACH).map(|number| world.commit(u32::try_from(number).unwrap())).collect();
    let (through_head, directly) = commits.split_at(EACH);
    std::thread::scope(|scope| {
        for (place, name, commits) in [("linked", "HEAD", through_head), ("", "refs/heads/side", directly)] {
            let (root, directory, variables) = (world.root(), world.root().join(place), world.variables());
            scope.spawn(move || {
                let variables = variables.into_iter().map(|(name, value)| (name.into(), value.into()));
                let environment = Environment::new(variables);
                let Discovery::Found(repository) = Repository::discover(&environment, &directory).unwrap() else {
                    panic!("no repository in {}", root.display());
                };
                let refs = Refs::open(&repository).unwrap();
                let odb = Odb::open(&repository, &environment, &directory, &refs).unwrap();
                let context = UpdateContext { repository: &repository, environment: &environment, odb: &odb };
                for &commit in commits {
                    loop {
                        let Resolution::Found { oid, .. } = refs.resolve(name.as_bytes()).unwrap() else {
                            panic!("{name} is gone");
                        };
                        let update = expecting(set(name, commit), OldValue::Oid(oid));
                        match refs.update(vec![update], &context) {
                            Ok(()) => break,
                            Err(Error::Fatal(text)) if text.windows(8).any(|part| part == b"expected") => {}
                            Err(error) => panic!("{error:?}"),
                        }
                    }
                }
            });
        }
    });
    let log = world.open().refs.reflog(b"refs/heads/side").unwrap().unwrap().entries;
    assert_eq!(log.len(), 1 + 2 * EACH);
    for pair in log.windows(2) {
        assert_eq!(pair[1].old, pair[0].new, "an update was lost");
    }
}

#[test]
fn a_locked_stack_is_an_error() {
    let world = World::new("locked", HashKind::Sha1);
    let oid = world.commit(1);
    fs::write(world.reftable().join("tables.list.lock"), "").unwrap();
    assert_eq!(world.open().update(&[set("refs/heads/a", oid)]), Err(Error::fatal("cannot lock references")));
}

#[test]
fn a_linked_worktree_has_a_stack_of_its_own() {
    for hash in HASHES {
        let world = World::new("worktree", hash);
        let [one, two] = [1, 2].map(|number| world.commit(number));
        world.open().update(&[set("refs/heads/main", one), set("refs/heads/side", one)]).unwrap();
        world.git(&["worktree", "add", "-q", "linked", "side"]);
        let linked = world.root().join("linked");
        let git = |arguments: &[&str]| world.git(&[&["-C", "linked"], arguments].concat());

        let xgit = world.open_at(&linked);
        xgit.update(&[set("HEAD", two), set("refs/bisect/bad", two), set("refs/heads/more", one)]).unwrap();
        assert_eq!(git(&["rev-parse", "HEAD", "refs/bisect/bad", "side"]), format!("{two}\n{two}\n{two}\n"));
        assert_eq!(git(&["log", "-g", "--format=%gd %gs", "HEAD", "-1"]), "HEAD@{0} because\n");
        assert_eq!(xgit.refs.read(b"HEAD"), Ok(Some(Target::Symbolic(b"refs/heads/side".to_vec()))));
        let names = |opened: &Opened| {
            let refs = opened.refs.list(b"").unwrap();
            refs.into_iter().map(|found| String::from_utf8(found.name).unwrap() + "\n").collect::<String>()
        };
        assert_eq!(names(&xgit), git(&["for-each-ref", "--format=%(refname)"]));

        let main = world.open();
        assert_eq!(names(&main), world.git(&["for-each-ref", "--format=%(refname)"]));
        assert_eq!(main.refs.read(b"refs/bisect/bad"), Ok(None));
        let bad = Resolution::Found { name: b"worktrees/linked/refs/bisect/bad".to_vec(), oid: two };
        assert_eq!(main.refs.resolve(b"worktrees/linked/refs/bisect/bad"), Ok(bad));
        let head = Resolution::Found { name: b"refs/heads/main".to_vec(), oid: one };
        assert_eq!(xgit.refs.resolve(b"main-worktree/HEAD"), Ok(head));

        // Upstream stores this one under the long name, where nobody finds it.
        main.update(&[set("worktrees/linked/refs/bisect/good", one)]).unwrap();
        assert_eq!(git(&["rev-parse", "refs/bisect/good"]), format!("{one}\n"));
        let logs = xgit.refs.reflog_names().unwrap();
        assert_eq!(logs, [&b"HEAD"[..], b"refs/heads/main", b"refs/heads/more", b"refs/heads/side"]);
        xgit.refs.optimize(Effort::Full, &xgit.context()).unwrap();
        assert_eq!(names(&xgit), git(&["for-each-ref", "--format=%(refname)"]));
        world.git(&["refs", "verify", "--strict"]);
        world.git(&["fsck", "--strict"]);
    }
}

#[test]
fn storage_that_xgit_creates_is_upstreams() {
    let files = |world: &World| {
        ["HEAD", "refs/heads"].map(|name| fs::read_to_string(world.root().join(".git").join(name)).unwrap())
    };
    let world = World::new("create", HashKind::Sha1);
    let expected = files(&world);
    let git_dir = world.root().join(".git");
    let xgit = world.open();
    for name in ["reftable", "refs"] {
        fs::remove_dir_all(git_dir.join(name)).unwrap();
    }
    fs::remove_file(git_dir.join("HEAD")).unwrap();
    create_storage(&xgit.repository).unwrap();
    assert_eq!(files(&world), expected);
    let oid = world.commit(1);
    let xgit = world.open();
    xgit.update(&[point("HEAD", "refs/heads/trunk")]).unwrap();
    xgit.update(&[set("HEAD", oid)]).unwrap();
    assert_eq!(world.git(&["rev-parse", "refs/heads/trunk"]), format!("{oid}\n"));
    world.compare();
}

#[test]
fn an_update_that_a_hook_could_forbid_is_refused() {
    let world = World::new("hook", HashKind::Sha1);
    let oid = world.commit(1);
    let hook = world.root().join(".git/hooks/reference-transaction");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    let update = [set("refs/heads/a", oid)];
    let is_refused = |world: &World| matches!(world.open().update(&update), Err(Error::Unsupported(_)));
    assert!(!is_refused(&world));
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(is_refused(&world));
    world.git(&["config", "core.hooksPath", "elsewhere"]);
    assert!(!is_refused(&world));
    world.git(&["config", "hook.mine.event", "reference-transaction"]);
    assert!(is_refused(&world));
}

#[test]
fn files_repositories_refuse_changes_and_reftables_tell_of_damage() {
    let mut fixture = Fixture::new("reftable-damage", HashKind::Sha1);
    let oid = fixture.put(ObjectKind::Blob, b"x");
    let odb = fixture.odb();
    let context = UpdateContext { repository: &fixture.repository, environment: &fixture.environment, odb: &odb };
    let refused = fixture.refs().update(vec![set("refs/x/y", oid)], &context);
    assert!(matches!(refused, Err(Error::Unsupported(_))));

    fixture.repository.format.refs = RefFormat::Reftable;
    let refs = fixture.refs();
    assert_eq!(refs.list(b"refs/").unwrap(), []);
    assert_eq!(refs.resolve(b"HEAD"), Ok(Resolution::Missing));
    fixture.file("FETCH_HEAD", format!("{oid}\t\tbranch 'x' of y\n"));
    assert_eq!(refs.read(b"FETCH_HEAD"), Ok(Some(Target::Oid(oid))));
    fixture.file("reftable/tables.list", "none.ref\n");
    assert!(matches!(refs.read(b"HEAD"), Err(Error::Fatal(_))));
    fixture.file("reftable/none.ref", "REFT");
    assert!(matches!(refs.list(b"refs/"), Err(Error::Fatal(_))));
}
