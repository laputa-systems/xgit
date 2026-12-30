//! What is special to reftables. `refs/oracle_tests.rs` has what holds for every format.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;

use crate::Error;
use crate::object::ObjectKind;
use crate::odb::tests::Fixture;
use crate::oid::{HashKind, Oid};
use crate::reflog::Reflog;
use crate::refs::oracle_tests::{HASHES, Opened, Pair, World, in_parallel, point, set, text};
use crate::refs::{Effort, OptimizeOptions, RefUpdate, Resolution, Target, create_storage};
use crate::reftable::{RefRecord, RefValue, Stack, WriteOptions};
use crate::repository::RefFormat;

/// Every table that upstream writes is readable, with its names, values, tags and logs.
#[test]
fn xgit_reads_what_upstream_writes() {
    in_parallel(|hash| {
        for options in [&[][..], &["-c", "reftable.blockSize=512", "-c", "reftable.restartInterval=3"]] {
            let world = World::new("read", RefFormat::Reftable, hash);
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

#[test]
fn settings_shape_what_is_written() {
    let pair = Pair::new("settings", RefFormat::Reftable, HashKind::Sha1);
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

#[test]
fn a_locked_stack_is_an_error() {
    let world = World::new("locked", RefFormat::Reftable, HashKind::Sha1);
    let oid = world.commit(1);
    fs::write(world.reftable().join("tables.list.lock"), "").unwrap();
    assert_eq!(world.open().update(&[set("refs/heads/a", oid)]), Err(Error::fatal("cannot lock references")));
}

#[test]
fn a_linked_worktree_has_a_stack_of_its_own() {
    for hash in HASHES {
        let world = World::new("worktree", RefFormat::Reftable, hash);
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
        let options = OptimizeOptions { effort: Effort::Full, prune: true, includes: &[b"*"], excludes: &[] };
        xgit.refs.optimize(&options, &xgit.context()).unwrap();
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
    let world = World::new("create", RefFormat::Reftable, HashKind::Sha1);
    let expected = files(&world);
    let git_dir = world.root().join(".git");
    let xgit = world.open();
    for name in ["reftable", "refs"] {
        fs::remove_dir_all(git_dir.join(name)).unwrap();
    }
    fs::remove_file(git_dir.join("HEAD")).unwrap();
    create_storage(&xgit.repository, xgit.refs.notices()).unwrap();
    assert_eq!(files(&world), expected);
    let oid = world.commit(1);
    let xgit = world.open();
    xgit.update(&[point("HEAD", "refs/heads/trunk")]).unwrap();
    xgit.update(&[set("HEAD", oid)]).unwrap();
    assert_eq!(world.git(&["rev-parse", "refs/heads/trunk"]), format!("{oid}\n"));
    world.compare();
}

#[test]
fn badly_named_refs_are_read_only_when_allowed() {
    let mut fixture = Fixture::new("reftable-bad-names", HashKind::Sha1);
    let oid = fixture.put(ObjectKind::Blob, b"x");
    fixture.repository.format.refs = RefFormat::Reftable;
    let directory = fixture.root().join(".git/reftable");
    fs::create_dir_all(&directory).unwrap();
    let mut stack = Stack::open(&directory, HashKind::Sha1).unwrap();
    stack
        .add(WriteOptions::default(), |_, writer| {
            writer.set_limits(1, 1)?;
            writer.add_ref(&RefRecord {
                name: b"refs/heads/broken...ref".to_vec(),
                update_index: 1,
                value: RefValue::Oid(oid),
            })?;
            writer.add_ref(&RefRecord {
                name: b"refs/heads/broken...symref".to_vec(),
                update_index: 1,
                value: RefValue::Symbolic(b"refs/heads/main".to_vec()),
            })
        })
        .unwrap();
    let refs = fixture.refs();
    assert_eq!(refs.read(b"refs/heads/broken...ref"), Ok(None));
    assert_eq!(refs.read(b"refs/heads/broken...symref"), Ok(None));
    assert_eq!(refs.read_allow_bad_name(b"refs/heads/broken...ref"), Ok(Some(Target::Broken)));
    assert_eq!(
        refs.read_allow_bad_name(b"refs/heads/broken...symref"),
        Ok(Some(Target::Symbolic(b"refs/heads/main".to_vec())))
    );
    assert_eq!(refs.read_allow_bad_name(b"refs/../../outside"), Ok(None));
    assert_eq!(refs.read_allow_bad_name(b"refs/heads/missing"), Ok(None));
}

#[test]
fn reftables_tell_of_damage() {
    let mut fixture = Fixture::new("reftable-damage", HashKind::Sha1);
    let oid = fixture.put(ObjectKind::Blob, b"x");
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
