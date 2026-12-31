//! xgit and the pinned upstream Git work on the same refs, and on two repositories that get the
//! same updates. `make oracle` builds upstream; without it these tests fail. Here is what holds for
//! every way to store refs.

use std::cell::Cell;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::rc::Rc;

use crate::environment::Environment;
use crate::odb::Odb;
use crate::odb::tests::Scratch;
use crate::oid::{HashKind, Oid};
use crate::reflog::{Reflog, ReflogEntry};
use crate::reftable::{BlockIter, BlockKind, LogRecord, LogValue, ObjRecord, RefRecord, Stack, Table, TableIter};
use crate::repository::{Discovery, RefFormat, Repository};
use crate::{Error, Result};

use super::reftable::is_marker;
use super::{
    Effort, LogPolicy, NewValue, OldValue, OptimizeOptions, RefUpdate, ReflogExpiry, Refs, Resolution,
    SymbolicPolicy, Target, UpdateContext, create_storage,
};

pub(super) const FORMATS: [RefFormat; 2] = [RefFormat::Files, RefFormat::Reftable];
pub(super) const HASHES: [HashKind; 2] = [HashKind::Sha1, HashKind::Sha256];

/// Upstream's build tree, found from any worktree below the main checkout.
pub(crate) fn upstream() -> PathBuf {
    let trees = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().map(|path| path.join(".work/src/git"));
    trees.into_iter().find(|tree| tree.join("git").exists()).expect("no pinned upstream Git: run `make oracle`")
}

pub(super) struct World {
    pub(super) scratch: Scratch,
    pub(super) format: RefFormat,
    pub(super) hash: HashKind,
    pub(super) clock: Cell<u32>,
}

/// A repository that xgit has open.
pub(super) struct Opened {
    pub(super) repository: Repository,
    pub(super) environment: Environment,
    pub(super) refs: Refs,
    pub(super) odb: Odb,
}

impl Opened {
    pub(super) fn new(variables: Vec<(&'static str, String)>, directory: &Path) -> Self {
        let variables = variables.into_iter().map(|(name, value)| (name.into(), value.into()));
        let environment = Environment::new(variables);
        let Discovery::Found(repository) = Repository::discover(&environment, directory).unwrap() else {
            panic!("no repository");
        };
        let refs = Refs::open(&repository).unwrap();
        let odb = Odb::open(&repository, &environment, directory, &refs).unwrap();
        Self { repository, environment, refs, odb }
    }

    pub(super) fn context(&self) -> UpdateContext<'_> {
        UpdateContext { repository: &self.repository, environment: &self.environment, odb: &self.odb }
    }

    pub(super) fn update(&self, updates: &[RefUpdate]) -> Result<()> {
        self.refs.update(updates.to_vec(), &self.context())
    }
}

impl World {
    pub(super) fn new(name: &str, format: RefFormat, hash: HashKind) -> Self {
        let refs = if format == RefFormat::Files { "files" } else { "reftable" };
        let scratch = Scratch::new(&format!("{refs}-{name}"));
        let world = Self { scratch, format, hash, clock: Cell::new(1_700_000_000) };
        let objects = if hash == HashKind::Sha1 { "sha1" } else { "sha256" };
        world.git(&["init", "-q", "--ref-format", refs, "--object-format", objects, "-b", "main", "."]);
        world
    }

    pub(super) fn root(&self) -> &Path {
        self.scratch.path()
    }

    pub(super) fn reftable(&self) -> PathBuf {
        self.root().join(".git/reftable")
    }

    pub(super) fn variables(&self) -> Vec<(&'static str, String)> {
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

    pub(super) fn command(&self, arguments: &[&str]) -> Command {
        let tree = upstream();
        let mut command = Command::new(tree.join("git"));
        let path = std::env::var_os("PATH").unwrap_or_default();
        command.env_clear().env("PATH", path).env("GIT_EXEC_PATH", tree).envs(self.variables());
        command.args(arguments).current_dir(self.root());
        command
    }

    pub(super) fn git(&self, arguments: &[&str]) -> String {
        text(self.command(arguments).output().unwrap(), arguments)
    }

    /// Runs `git update-ref --stdin` and returns its complaint if it fails.
    pub(super) fn update_ref(&self, updates: &[RefUpdate]) -> Result<(), String> {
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

    pub(super) fn commit(&self, number: u32) -> Oid {
        let tree = self.git(&["hash-object", "-w", "-t", "tree", "/dev/null"]);
        let commit = self.git(&["commit-tree", "-m", &number.to_string(), tree.trim()]);
        Oid::from_hex(self.hash, commit.trim().as_bytes()).unwrap()
    }

    pub(super) fn open(&self) -> Opened {
        self.open_at(self.root())
    }

    pub(super) fn open_at(&self, directory: &Path) -> Opened {
        let opened = Opened::new(self.variables(), directory);
        let format = &opened.repository.format;
        assert_eq!((format.refs, format.hash), (self.format, self.hash));
        opened
    }

    /// Every ref, according to upstream.
    pub(super) fn state(&self) -> String {
        let format = "--format=%(objectname) %(refname) %(symref) %(*objectname)";
        self.git(&["for-each-ref", format]) + &self.git(&["symbolic-ref", "HEAD"])
    }

    /// All that is stored about refs, readable.
    pub(super) fn stored(&self) -> Vec<String> {
        match self.format {
            RefFormat::Reftable => self.tables(),
            RefFormat::Files => self.files(),
        }
    }

    /// Every file and directory that can belong to a ref, a reflog or a lock.
    pub(super) fn files(&self) -> Vec<String> {
        let mut found = Vec::new();
        let mut waiting = vec![self.root().join(".git")];
        while let Some(path) = waiting.pop() {
            let name = path.strip_prefix(self.root()).unwrap().display().to_string();
            if name.ends_with("/index") {
                continue;
            }
            let metadata = fs::symlink_metadata(&path).unwrap();
            let mode = metadata.permissions().mode();
            if metadata.is_dir() {
                found.push(format!("{name}/ {mode:o}\n"));
                if name != ".git/objects" {
                    waiting.extend(fs::read_dir(&path).unwrap().map(|entry| entry.unwrap().path()));
                }
            } else {
                found.push(format!("{name} {mode:o}\n{}", String::from_utf8(fs::read(&path).unwrap()).unwrap()));
            }
        }
        found.sort();
        found
    }

    /// The blocks and records of every table. When upstream merges tables, it adds a newline to
    /// the empty message of an entry that keeps a log in existence. xgit does not.
    pub(super) fn tables(&self) -> Vec<String> {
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
    pub(super) fn converted_logs(&self) -> PathBuf {
        let report = self.git(&["refs", "migrate", "--ref-format=files", "--dry-run"]);
        let path = report.trim_end().trim_end_matches('\'').rsplit('\'').next().unwrap();
        self.root().join(path)
    }

    /// Whether `git fsck` is content, and what it says.
    pub(super) fn fsck(&self) -> (bool, String) {
        let output = self.command(&["fsck", "--strict"]).output().unwrap();
        (output.status.success(), String::from_utf8([output.stdout, output.stderr].concat()).unwrap())
    }

    /// Checks that xgit reads what upstream reads, and that upstream finds nothing wrong.
    pub(super) fn compare(&self) {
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
        let logs = match self.format {
            RefFormat::Reftable => self.converted_logs(),
            RefFormat::Files => self.root().join(".git"),
        };
        for name in names {
            // Upstream leaves out logs without entries when it converts.
            let entries = fs::read(logs.join("logs").join(&name)).unwrap_or_default();
            let reflog = refs.reflog(name.as_bytes()).unwrap().unwrap();
            assert_eq!(reflog, Reflog::parse(&entries, self.hash), "{name}");
        }
        if self.format == RefFormat::Reftable {
            fs::remove_dir_all(logs).unwrap();
            let head = fs::read(self.root().join(".git/HEAD")).unwrap();
            assert_eq!(head, b"ref: refs/heads/.invalid\n");
        }
        self.git(&["refs", "verify", "--strict"]);
    }
}

pub(super) fn text(output: Output, arguments: &[&str]) -> String {
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{arguments:?}: {errors}");
    String::from_utf8(output.stdout).unwrap()
}

pub(super) fn message(updates: &[RefUpdate]) -> String {
    String::from_utf8(updates[0].message.clone()).unwrap()
}

/// The `git update-ref --stdin` commands for an update.
pub(super) fn instruction(update: &RefUpdate) -> String {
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

pub(super) fn change(name: &str, new: NewValue) -> RefUpdate {
    RefUpdate {
        name: name.into(),
        new: Some(new),
        old: None,
        symbolic: SymbolicPolicy::Follow,
        log: LogPolicy::Configured,
        message: b"because".to_vec(),
    }
}

pub(super) fn set(name: &str, oid: Oid) -> RefUpdate {
    change(name, NewValue::Oid(oid))
}

pub(super) fn delete(name: &str) -> RefUpdate {
    change(name, NewValue::Deleted)
}

pub(super) fn point(name: &str, target: &str) -> RefUpdate {
    RefUpdate { symbolic: SymbolicPolicy::Replace, ..change(name, NewValue::Symbolic(target.into())) }
}

pub(super) fn expecting(update: RefUpdate, old: OldValue) -> RefUpdate {
    RefUpdate { old: Some(old), ..update }
}

pub(super) fn replacing(update: RefUpdate) -> RefUpdate {
    RefUpdate { symbolic: SymbolicPolicy::Replace, ..update }
}

/// Two repositories with the same objects, one for each implementation.
pub(super) struct Pair {
    pub(super) upstream: World,
    pub(super) xgit: World,
    pub(super) checks: Cell<u32>,
}

impl Pair {
    pub(super) fn new(name: &str, format: RefFormat, hash: HashKind) -> Self {
        let world = |side: &str| World::new(&format!("{name}-{side}"), format, hash);
        Self { upstream: world("upstream"), xgit: world("xgit"), checks: Cell::new(0) }
    }

    pub(super) fn commit(&self, number: u32) -> Oid {
        self.upstream.commit(number);
        self.xgit.commit(number)
    }

    pub(super) fn tick(&self) {
        for world in [&self.upstream, &self.xgit] {
            world.clock.set(world.clock.get() + 60);
        }
    }

    pub(super) fn check(&self, what: &str) {
        let (found, expected) = (self.xgit.stored(), self.upstream.stored());
        let only = |some: &[String], others: &[String]| {
            some.iter().filter(|item| !others.contains(item)).cloned().collect::<String>()
        };
        let (more, less) = (only(&found, &expected), only(&expected, &found));
        assert!(found == expected, "{what}\nxgit: {more}\nupstream: {less}");
        self.checks.set(self.checks.get() + 1);
        if self.checks.get() % 8 == 0 {
            self.xgit.compare();
            assert_eq!(self.xgit.fsck(), self.upstream.fsck(), "{what}");
        }
        self.tick();
    }

    pub(super) fn update(&self, updates: &[RefUpdate]) {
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

pub(super) fn in_parallel(check: impl Fn(HashKind) + Sync) {
    std::thread::scope(|scope| {
        for hash in HASHES {
            let check = &check;
            scope.spawn(move || check(hash));
        }
    });
}

/// Runs `check` for every way to store refs and ids.
pub(super) fn in_every_format(check: impl Fn(RefFormat, HashKind) + Sync) {
    in_parallel(|hash| {
        for format in FORMATS {
            check(format, hash);
        }
    });
}

#[test]
fn updates_do_what_upstream_does() {
    in_every_format(|format, hash| {
        let pair = Pair::new("same", format, hash);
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
    in_every_format(|format, hash| {
        let pair = Pair::new("logs", format, hash);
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

        let before = pair.xgit.stored();
        let xgit = pair.xgit.open();
        let expiry = ReflogExpiry { drops: &mut |_| true, rewrite: true, update_ref: true, dry_run: true };
        xgit.refs.expire_reflog(main, expiry, &xgit.context()).unwrap();
        assert_eq!(pair.xgit.stored(), before);

        for (from, problem) in [
            ("refs/heads/none", "refname refs/heads/none not found"),
            ("HEAD", "refname HEAD is a symbolic ref, copying it is not supported"),
        ] {
            let copied = xgit.refs.copy(from.as_bytes(), b"refs/heads/x", b"", &xgit.context());
            assert_eq!(copied, Err(Error::failed(problem)));
        }
        assert!(xgit.refs.copy(main, b"refs/heads/side/x", b"", &xgit.context()).is_err());
        pair.check("refused copies");

        let before = pair.xgit.stored();
        xgit.refs.create_reflog(main, &xgit.context()).unwrap();
        assert_eq!(pair.xgit.stored(), before);
        xgit.refs.create_reflog(b"refs/odd/log", &xgit.context()).unwrap();
        pair.xgit.git(&["reflog", "exists", "refs/odd/log"]);
        assert_eq!(xgit.refs.reflog(b"refs/odd/log"), Ok(Some(Reflog::default())));
        pair.xgit.compare();
    });
}

#[test]
fn reflog_writes_do_what_upstream_does() {
    in_every_format(|format, hash| {
        let pair = Pair::new("write-log", format, hash);
        let [one, two, three] = [1, 2, 3].map(|number| pair.commit(number));
        for world in [&pair.upstream, &pair.xgit] {
            world.git(&["config", "reftable.blockSize", "512"]);
        }
        let null = Oid::null(hash);
        let writes = [
            ("refs/heads/something", null, one, "first".to_owned()),
            ("refs/heads/something", one, two, "second\nwith\ttabs and  spaces".to_owned()),
            ("refs/heads/something", two, three, String::new()),
            ("HEAD", one, one, "a long message ".repeat(60)),
            ("ROOT_REF_HEAD", null, two, "root".to_owned()),
            ("refs/heads/something", three, null, "a null new id".to_owned()),
        ];
        for (name, old, new, message) in writes {
            pair.upstream.git(&["reflog", "write", name, &old.to_string(), &new.to_string(), &message]);
            let xgit = pair.xgit.open();
            xgit.refs
                .append_reflog(name.as_bytes(), old, new, message.as_bytes(), &xgit.context())
                .unwrap();
            pair.check(&format!("{name} {old} {new}"));
        }
        let xgit = pair.xgit.open();
        let context = xgit.context();
        let pseudo = xgit.refs.append_reflog(b"FETCH_HEAD", null, one, b"x", &context);
        assert_eq!(pseudo, Err(Error::fatal("refusing to update reflog for pseudoref 'FETCH_HEAD'")));
        let bad = xgit.refs.append_reflog(b"refs/heads/a b", null, one, b"x", &context);
        assert_eq!(bad, Err(Error::fatal("refusing to update reflog with bad name 'refs/heads/a b'")));
        let bad = xgit.refs.append_reflog(b"refs/../outside", null, null, b"x", &context);
        assert_eq!(bad, Err(Error::fatal("refusing to update reflog with bad name 'refs/../outside'")));
        pair.xgit.compare();
    });
}

/// Both write to one repository in turn.
/// The refs of a repository can be in a directory of their own, which each worktree has a part of.
#[test]
fn refs_in_another_place_are_shared_with_upstream() {
    in_every_format(|format, hash| {
        for is_relative in [true, false] {
            check_other_place(format, hash, is_relative);
        }
    });
}

fn check_other_place(format: RefFormat, hash: HashKind, is_relative: bool) {
    let world = World::new("elsewhere", format, hash);
    let (sub, linked) = (world.root().join("sub"), world.root().join("linked"));
    let place = if is_relative { sub.join(".git/refdir") } else { world.root().join("refdir") };
    let location = if is_relative { Path::new("refdir") } else { &place };
    let storage = format!("--ref-storage-format={}://{}", format.name(), location.display());
    world.git(&["init", "-q", &storage, "--object-format", hash.name(), "-b", "main", "sub"]);
    let snapshot = || {
        let files = ["sub/.git/HEAD", "sub/.git/refs/heads"];
        let files = files.map(|name| fs::read_to_string(world.root().join(name)).unwrap());
        let mut names: Vec<_> = fs::read_dir(&place).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        names.sort();
        (files, names)
    };
    let expected = snapshot();
    let xgit = world.open_at(&sub);
    fs::remove_dir_all(&place).unwrap();
    fs::remove_dir_all(sub.join(".git/refs")).unwrap();
    create_storage(&xgit.repository, xgit.refs.notices()).unwrap();
    let xgit = world.open_at(&sub);
    xgit.update(&[point("HEAD", "refs/heads/main")]).unwrap();
    assert_eq!(snapshot(), expected);

    let git = |directory: &str, arguments: &[&str]| world.git(&[&["-C", directory], arguments].concat());
    let tree = git("sub", &["hash-object", "-w", "-t", "tree", "/dev/null"]);
    let ids = ["one", "two"].map(|text| git("sub", &["commit-tree", "-m", text, tree.trim()]));
    let [one, two] = ids.map(|id| Oid::from_hex(hash, id.trim().as_bytes()).unwrap());
    let xgit = world.open_at(&sub);
    xgit.update(&[set("refs/heads/main", one)]).unwrap();
    git("sub", &["worktree", "add", "-q", "--detach", "../linked"]);
    let xgit = world.open_at(&linked);
    xgit.update(&[set("HEAD", two), set("refs/bisect/bad", one), set("refs/heads/new", two)]).unwrap();
    assert_eq!(git("linked", &["rev-parse", "HEAD", "refs/bisect/bad"]), format!("{two}\n{one}\n"));
    assert_eq!(git("sub", &["rev-parse", "HEAD", "refs/heads/new"]), format!("{one}\n{two}\n"));
    git("linked", &["update-ref", "HEAD", &one.to_string()]);
    git("sub", &["pack-refs", "--all"]);
    let found = |opened: &Opened, name: &str| match opened.refs.resolve(name.as_bytes()).unwrap() {
        Resolution::Found { oid, .. } => Some(oid),
        _ => None,
    };
    let (xgit, main) = (world.open_at(&linked), world.open_at(&sub));
    assert_eq!(["HEAD", "refs/bisect/bad", "refs/heads/new"].map(|name| found(&xgit, name)), [one, one, two].map(Some));
    assert_eq!(found(&main, "refs/bisect/bad"), None);
    assert_eq!(found(&main, "worktrees/linked/refs/bisect/bad"), Some(one));
    git("sub", &["refs", "verify", "--strict"]);
}

#[test]
fn both_can_write_to_one_repository() {
    in_every_format(|format, hash| {
        let world = World::new("turns", format, hash);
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
        let options = OptimizeOptions { effort: Effort::Full, prune: true, includes: &[b"*"], excludes: &[] };
        xgit.refs.optimize(&options, &xgit.context()).unwrap();
        assert_eq!(xgit.refs.reflog(b"HEAD"), head);
        // Packing loose refs is always possible, even when there are none.
        let is_files = format == RefFormat::Files;
        assert_eq!(xgit.refs.needs_optimizing(&options, &xgit.context()), Ok(is_files));
        assert_eq!(world.state(), state);
        if is_files {
            assert_eq!(fs::read_dir(world.root().join(".git/refs/heads")).unwrap().count(), 0);
        } else {
            assert_eq!(fs::read_dir(world.reftable()).unwrap().count(), 2);
        }
        world.compare();
        world.git(&["pack-refs"]);
        world.open().update(&[set("refs/heads/last", commits[0])]).unwrap();
        world.compare();
        assert!(world.fsck().0, "{}", world.fsck().1);
    });
}

#[test]
fn concurrent_writers_lose_nothing() {
    FORMATS.into_iter().for_each(check_concurrent_writers);
}

fn check_concurrent_writers(format: RefFormat) {
    const EACH: usize = 12;
    let world = World::new("concurrent", format, HashKind::Sha1);
    let oid = world.commit(1);
    for key in ["reftable.lockTimeout", "core.filesRefLockTimeout", "core.packedRefsTimeout"] {
        world.git(&["config", key, "-1"]);
    }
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
                let xgit = Opened::new(variables, &root);
                for i in 0..EACH {
                    xgit.update(&[set(&format!("refs/heads/x{writer}-{i}"), oid)]).unwrap();
                    assert!(!xgit.refs.list(b"refs/heads/").unwrap().is_empty());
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
    FORMATS.into_iter().for_each(check_competing_updates);
}

fn check_competing_updates(format: RefFormat) {
    const EACH: usize = 30;
    let world = World::new("compete", format, HashKind::Sha1);
    let first = world.commit(0);
    for key in ["reftable.lockTimeout", "core.filesRefLockTimeout", "core.packedRefsTimeout"] {
        world.git(&["config", key, "-1"]);
    }
    world.open().update(&[set("refs/heads/main", first), set("refs/heads/side", first)]).unwrap();
    world.git(&["worktree", "add", "-q", "linked", "side"]);
    let commits: Vec<Oid> = (1..=2 * EACH).map(|number| world.commit(u32::try_from(number).unwrap())).collect();
    let (through_head, directly) = commits.split_at(EACH);
    std::thread::scope(|scope| {
        for (place, name, commits) in [("linked", "HEAD", through_head), ("", "refs/heads/side", directly)] {
            let (directory, variables) = (world.root().join(place), world.variables());
            scope.spawn(move || {
                let xgit = Opened::new(variables, &directory);
                for &commit in commits {
                    loop {
                        let Resolution::Found { oid, .. } = xgit.refs.resolve(name.as_bytes()).unwrap() else {
                            panic!("{name} is gone");
                        };
                        let update = expecting(set(name, commit), OldValue::Oid(oid));
                        match xgit.update(&[update]) {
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
fn a_reference_transaction_hook_decides_whether_an_update_goes_through() {
    FORMATS.into_iter().for_each(check_hooks);
}

fn check_hooks(format: RefFormat) {
    let world = World::new("hook", format, HashKind::Sha1);
    let oid = world.commit(1);
    let hook = world.root().join(".git/hooks/reference-transaction");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    let update = [set("refs/heads/a", oid)];
    let fails = |world: &World| match world.open().update(&update) {
        Ok(()) => None,
        Err(Error::Fatal(text)) => Some(String::from_utf8(text).unwrap()),
        Err(other) => panic!("unexpected {other:?}"),
    };
    assert_eq!(fails(&world), None);
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        fails(&world)
            .unwrap()
            .contains("in 'preparing' phase, update aborted by the reference-transaction hook")
    );
    world.git(&["config", "core.hooksPath", "elsewhere"]);
    assert_eq!(fails(&world), None);
    world.git(&["config", "hook.mine.event", "reference-transaction"]);
    assert!(fails(&world).unwrap().contains("'hook.mine.command' must be configured"));
    world.git(&["config", "hook.mine.command", ": true"]);
    assert_eq!(fails(&world), None);
}

#[test]
fn deleting_refs_runs_the_packed_transaction_hook() {
    let pair = Pair::new("packed-hook", RefFormat::Files, HashKind::Sha1);
    let zero = Oid::null(HashKind::Sha1).to_string();
    let [one, two] = [1, 2].map(|number| pair.commit(number));
    pair.update(&[set("refs/heads/packed", one)]);
    for world in [&pair.upstream, &pair.xgit] {
        world.git(&["pack-refs", "--all"]);
    }
    pair.update(&[set("refs/heads/fresh", two)]);
    for world in [&pair.upstream, &pair.xgit] {
        let hook = world.root().join(".git/hooks/reference-transaction");
        fs::create_dir_all(hook.parent().unwrap()).unwrap();
        fs::write(
            &hook,
            "#!/bin/sh\necho \"$*\" >>actual\nwhile read -r line; do printf \"%s\\n\" \"$line\"; done >>actual\n",
        )
        .unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let recorded = |world: &World| fs::read_to_string(world.root().join("actual")).unwrap();
    let line = |name: &str| format!("{zero} {zero} {name}\n");
    let packed_line = line("refs/heads/packed");
    pair.update(&[delete("refs/heads/packed")]);
    let packed = format!(
        "preparing\n{packed_line}preparing\n{packed_line}prepared\n{packed_line}prepared\n\
         {packed_line}committed\n{packed_line}committed\n{packed_line}"
    );
    assert_eq!(recorded(&pair.upstream), packed, "upstream runtime");
    assert_eq!(recorded(&pair.xgit), packed);
    for world in [&pair.upstream, &pair.xgit] {
        fs::remove_file(world.root().join("actual")).unwrap();
    }
    let fresh_line = line("refs/heads/fresh");
    pair.update(&[delete("refs/heads/fresh")]);
    let fresh = format!(
        "preparing\n{fresh_line}aborted\n{fresh_line}prepared\n{fresh_line}committed\n{fresh_line}"
    );
    assert_eq!(recorded(&pair.upstream), fresh, "upstream runtime");
    assert_eq!(recorded(&pair.xgit), fresh);
}
