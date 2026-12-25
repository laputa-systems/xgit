//! What is special to loose refs and `packed-refs`. `refs/oracle_tests.rs` has what holds for
//! every format.

use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};

use crate::Error;
use crate::odb::Notice;
use crate::oid::HashKind;
use crate::refs::oracle_tests::{Opened, Pair, World, delete, expecting, in_parallel, point, replacing, set};
use crate::refs::{Effort, LogPolicy, OldValue, OptimizeOptions, RefUpdate, Resolution, Target, create_storage};
use crate::repository::RefFormat;

use super::packing_limit;

const FILES: RefFormat = RefFormat::Files;

fn every(effort: Effort) -> OptimizeOptions<'static> {
    OptimizeOptions { effort, prune: true, includes: &[b"*"], excludes: &[] }
}

fn pack(pair: &Pair) {
    pair.upstream.git(&["pack-refs", "--all"]);
    let xgit = pair.xgit.open();
    xgit.refs.optimize(&every(Effort::Full), &xgit.context()).unwrap();
    assert_eq!(xgit.odb.notices().take(), []);
    pair.check("pack-refs");
}

#[test]
fn packed_refs_change_as_upstream_changes_them() {
    in_parallel(|hash| {
        let pair = Pair::new("packed", FILES, hash);
        pack(&pair);
        let [one, two] = [1, 2].map(|number| pair.commit(number));
        pair.update(&[set("refs/heads/main", one), set("refs/heads/a/b/c", one), set("refs/tags/light", two)]);
        for world in [&pair.upstream, &pair.xgit] {
            world.git(&["tag", "-a", "-m", "tag", "v1", &one.to_string()]);
            world.git(&["symbolic-ref", "refs/remotes/o/HEAD", "refs/heads/main"]);
        }
        pack(&pair);
        let main = b"refs/heads/main";
        let was = |oid| Some(OldValue::Oid(oid));
        for updates in [
            // A directory of a packed ref, a name below one, and one that differs only there.
            vec![set("refs/heads/a/b", two)],
            vec![set("refs/heads/main/below", two)],
            vec![set("refs/heads/a/b/d", two)],
            vec![RefUpdate { old: was(two), ..set("refs/heads/main", two) }],
            vec![RefUpdate { old: was(one), ..set("refs/heads/main", two) }],
            vec![expecting(set("refs/heads/a/b/c", two), OldValue::Missing)],
            // Packed only, packed and loose, loose only, neither.
            vec![delete("refs/tags/light"), delete("refs/heads/main"), delete("refs/heads/a/b/d"), delete("refs/x")],
            vec![delete("refs/tags/v1")],
            vec![delete("refs/heads/a/b/c")],
            vec![set("refs/heads/a", one)],
            vec![set("refs/heads/main", one)],
        ] {
            pair.update(&updates);
        }
        pack(&pair);
        pair.update(&[point("refs/heads/a", "refs/heads/main")]);
        pack(&pair);
        pair.update(&[replacing(delete("refs/heads/a"))]);
        assert_eq!(pair.xgit.open().refs.resolve(main), Ok(Resolution::Found { name: main.to_vec(), oid: one }));
    });
}

#[test]
fn a_badly_named_packed_ref_can_be_deleted() {
    let pair = Pair::new("bad-name", FILES, HashKind::Sha1);
    let oid = pair.commit(1);
    for world in [&pair.upstream, &pair.xgit] {
        let text = format!("{oid} refs/heads/a..b\n{oid} refs/heads/c\n");
        fs::write(world.root().join(".git/packed-refs"), text).unwrap();
        fs::write(world.root().join(".git/refs/heads/d..e"), format!("{oid}\n")).unwrap();
    }
    for name in ["refs/heads/a..b", "refs/heads/d..e"] {
        pair.upstream.git(&["update-ref", "--no-deref", "-m", "because", "-d", name]);
        pair.xgit.open().update(&[replacing(delete(name))]).unwrap();
        pair.check(name);
    }
    let refused = pair.xgit.open().update(&[set("refs/heads/f..g", oid)]);
    assert_eq!(refused, Err(Error::fatal("refusing to update ref with bad name 'refs/heads/f..g'")));
}

#[test]
fn a_failed_update_leaves_no_trace() {
    let pair = Pair::new("locked", FILES, HashKind::Sha1);
    let [one, two] = [1, 2].map(|number| pair.commit(number));
    pair.update(&[set("refs/heads/main", one), set("refs/heads/z", one)]);
    let everywhere = |name: &str, text: Option<&str>| {
        for world in [&pair.upstream, &pair.xgit] {
            let path = world.root().join(".git").join(name);
            match text {
                Some(text) => fs::write(path, text).unwrap(),
                None => fs::remove_file(path).unwrap(),
            }
        }
    };
    let refused = |updates: &[RefUpdate], lock: &str| {
        let before = pair.xgit.stored();
        let Err(Error::Fatal(text)) = pair.xgit.open().update(updates) else { panic!("{lock} did not count") };
        let text = String::from_utf8(text).unwrap();
        assert!(text.contains(&format!("{lock}.lock': File exists.\n\nAnother git process")), "{text}");
        assert_eq!(pair.xgit.stored(), before);
        assert!(pair.upstream.update_ref(updates).unwrap_err().contains("File exists"));
        pair.check(lock);
    };
    everywhere("refs/heads/z.lock", Some(""));
    refused(&[set("refs/heads/main", two), set("refs/heads/z", two)], "refs/heads/z");
    everywhere("refs/heads/z.lock", None);

    for world in [&pair.upstream, &pair.xgit] {
        world.git(&["pack-refs", "--all"]);
        world.git(&["config", "core.packedRefsTimeout", "10"]);
    }
    everywhere("packed-refs.lock", Some(""));
    refused(&[set("refs/heads/main", two), delete("refs/heads/z")], "packed-refs");
    pair.update(&[set("refs/heads/main", two)]);
    everywhere("packed-refs.lock", None);

    everywhere("packed-refs.new", Some(""));
    let before = pair.xgit.stored();
    let failed = pair.xgit.open().update(&[delete("refs/heads/z")]);
    assert!(matches!(failed, Err(Error::Fatal(text)) if text.starts_with(b"unable to create file ")));
    assert_eq!(pair.xgit.stored(), before);
    everywhere("packed-refs.new", None);

    // Files that are no refs stand where a directory or a ref has to go.
    everywhere("refs/heads/junk", Some("junk\n"));
    pair.update(&[set("refs/heads/junk", one)]);
    pair.update(&[delete("refs/heads/junk")]);
    everywhere("refs/heads/junk", None);
    for world in [&pair.upstream, &pair.xgit] {
        fs::create_dir_all(world.root().join(".git/refs/heads/empty/below")).unwrap();
        fs::create_dir_all(world.root().join(".git/refs/heads/full")).unwrap();
    }
    everywhere("refs/heads/full/x.lock", Some(""));
    pair.update(&[set("refs/heads/empty", one)]);
    pair.xgit.open().update(&[set("refs/heads/full", one)]).unwrap_err();
    pair.upstream.update_ref(&[set("refs/heads/full", one)]).unwrap_err();
    pair.check("a directory in the way");
}

#[test]
fn settings_shape_what_is_written() {
    let pair = Pair::new("settings", FILES, HashKind::Sha1);
    let [one, two] = [1, 2].map(|number| pair.commit(number));
    let configure = |key: &str, value: &str| {
        for world in [&pair.upstream, &pair.xgit] {
            world.git(&["config", key, value]);
        }
    };
    for sharing in ["group", "0640", "all"] {
        configure("core.sharedRepository", sharing);
        pair.update(&[set(&format!("refs/heads/{sharing}/a"), one), set("refs/heads/main", one)]);
        pack(&pair);
        pair.update(&[set("refs/heads/main", two)]);
    }
    configure("core.logAllRefUpdates", "false");
    pair.update(&[set("refs/heads/quiet", one), set("refs/heads/main", one)]);
    configure("core.logAllRefUpdates", "always");
    pair.update(&[set("refs/any/thing", one), set("refs/heads/main", two)]);
    configure("core.fsync", "reference");
    pair.update(&[set("refs/heads/synced", one)]);
    pack(&pair);
    pair.update(&[delete("refs/heads/synced")]);

    let silent = RefUpdate { log: LogPolicy::Never, ..set("refs/heads/main", one) };
    let before = pair.xgit.open().refs.reflog(b"HEAD");
    pair.xgit.open().update(&[silent]).unwrap();
    assert_eq!(pair.xgit.open().refs.reflog(b"HEAD"), before);
}

#[test]
fn symbolic_refs_can_be_symbolic_links() {
    let pair = Pair::new("links", FILES, HashKind::Sha1);
    let one = pair.commit(1);
    pair.update(&[set("refs/heads/main", one)]);
    pair.xgit.git(&["config", "core.preferSymlinkRefs", "true"]);
    let xgit = pair.xgit.open();
    xgit.update(&[point("refs/heads/alias", "refs/heads/main")]).unwrap();
    let path = pair.xgit.root().join(".git/refs/heads/alias");
    assert_eq!(xgit.refs.read(b"refs/heads/alias"), Ok(Some(Target::Symbolic(b"refs/heads/main".to_vec()))));
    if crate::BREAKING_CHANGES {
        assert!(!path.is_symlink());
        return;
    }
    assert_eq!(fs::read_link(&path).unwrap().to_str(), Some("refs/heads/main"));
    assert!(matches!(&xgit.odb.notices().take()[..], [Notice::Warning(_)]));
    assert_eq!(pair.xgit.git(&["symbolic-ref", "refs/heads/alias"]), "refs/heads/main\n");
    assert!(!path.with_extension("lock").exists());
}

#[test]
fn a_rename_that_cannot_be_done_changes_nothing() {
    let world = World::new("rename", FILES, HashKind::Sha1);
    let one = world.commit(1);
    world.open().update(&[set("refs/heads/a", one), set("refs/heads/b", one)]).unwrap();
    let xgit = world.open();
    let git_dir = world.root().join(".git");
    // The value cannot be stored, after the old name and its reflog are gone already.
    fs::write(git_dir.join("refs/heads/b.lock"), "").unwrap();
    let before = world.stored();
    let failed = xgit.refs.copy(b"refs/heads/a", b"refs/heads/b", b"x", &xgit.context());
    assert!(matches!(failed, Err(Error::Failed { .. })));
    let state = world.stored();
    let refs = |stored: &[String]| stored.iter().filter(|file| !file.contains("/logs/")).cloned().collect::<Vec<_>>();
    assert_eq!(refs(&state), refs(&before));
    fs::write(git_dir.join("refs/heads/c.lock"), "").unwrap();
    let failed = xgit.refs.rename(b"refs/heads/a", b"refs/heads/c", b"x", &xgit.context());
    assert!(matches!(failed, Err(Error::Failed { .. })));
    assert_eq!(xgit.refs.read(b"refs/heads/a"), Ok(Some(Target::Oid(one))));
    assert_eq!(xgit.refs.reflog(b"refs/heads/a").unwrap().unwrap().entries.len(), 1);
    assert!(!git_dir.join("logs/refs/.tmp-renamed-log").exists());

    fs::remove_file(git_dir.join("logs/refs/heads/a")).unwrap();
    symlink("b", git_dir.join("logs/refs/heads/a")).unwrap();
    let failed = xgit.refs.rename(b"refs/heads/a", b"refs/heads/d", b"x", &xgit.context());
    assert_eq!(failed, Err(Error::failed("reflog for refs/heads/a is a symlink")));
}

#[test]
fn a_linked_worktree_has_refs_of_its_own() {
    in_parallel(|hash| {
        let pair = Pair::new("worktree", FILES, hash);
        let [one, two] = [1, 2].map(|number| pair.commit(number));
        pair.update(&[set("refs/heads/main", one), set("refs/heads/side", one)]);
        let update = [set("HEAD", two), set("refs/bisect/bad", two), set("refs/heads/more", one)];
        for world in [&pair.upstream, &pair.xgit] {
            world.git(&["worktree", "add", "-q", "linked", "side"]);
        }
        let text = format!("update HEAD {two}\nupdate refs/bisect/bad {two}\nupdate refs/heads/more {one}\n");
        fs::write(pair.upstream.root().join("updates"), text).unwrap();
        let input = fs::File::open(pair.upstream.root().join("updates")).unwrap();
        let mut command = pair.upstream.command(&["-C", "linked", "update-ref", "--stdin", "-m", "because"]);
        assert!(command.stdin(input).status().unwrap().success());
        let linked = pair.xgit.open_at(&pair.xgit.root().join("linked"));
        linked.update(&update).unwrap();
        let state = |world: &World| {
            let root = world.root().display().to_string();
            world.stored().into_iter().map(|file| file.replace(&root, "")).collect::<Vec<_>>()
        };
        assert_eq!(state(&pair.xgit), state(&pair.upstream));

        assert_eq!(linked.refs.read(b"refs/bisect/bad"), Ok(Some(Target::Oid(two))));
        let main = pair.xgit.open();
        assert_eq!(main.refs.read(b"refs/bisect/bad"), Ok(None));
        main.update(&[set("worktrees/linked/refs/bisect/good", one)]).unwrap();
        assert_eq!(pair.xgit.git(&["-C", "linked", "rev-parse", "refs/bisect/good"]), format!("{one}\n"));
        let names = linked.refs.reflog_names().unwrap();
        let names: Vec<_> = names.into_iter().map(|name| String::from_utf8(name).unwrap() + "\n").collect();
        assert_eq!(names.concat(), pair.xgit.git(&["-C", "linked", "reflog", "list"]));
        linked.refs.optimize(&every(Effort::Full), &linked.context()).unwrap();
        assert_eq!(linked.refs.read(b"refs/bisect/bad"), Ok(Some(Target::Oid(two))));
        assert!(pair.xgit.root().join(".git/worktrees/linked/refs/bisect/bad").exists());
        pair.xgit.git(&["refs", "verify", "--strict"]);
    });
}

#[test]
fn packing_starts_when_there_are_enough_loose_refs() {
    for (size, limit) in [(0, 16), (100, 16), (1000, 16), (10_000, 30), (1_000_000, 65)] {
        assert_eq!(packing_limit(size), limit, "{size}");
    }
    let pair = Pair::new("auto", FILES, HashKind::Sha1);
    let one = pair.commit(1);
    for count in [15, 1] {
        let updates: Vec<_> = (0..count).map(|i| set(&format!("refs/heads/{count}-{i}"), one)).collect();
        pair.update(&updates);
        pair.upstream.git(&["pack-refs", "--auto", "--all"]);
        let xgit = pair.xgit.open();
        assert_eq!(xgit.refs.needs_optimizing(&every(Effort::Auto), &xgit.context()), Ok(count == 1));
        xgit.refs.optimize(&every(Effort::Auto), &xgit.context()).unwrap();
        pair.check("pack-refs --auto");
    }
}

#[test]
fn storage_that_xgit_creates_is_upstreams() {
    for sharing in ["umask", "group"] {
        let world = World::new("create", FILES, HashKind::Sha1);
        world.git(&["config", "core.sharedRepository", sharing]);
        world.git(&["init", "-q"]);
        let refs = world.root().join(".git/refs");
        let modes = || ["", "heads", "tags"].map(|name| fs::metadata(refs.join(name)).unwrap().permissions().mode());
        let xgit = world.open();
        fs::remove_dir_all(&refs).unwrap();
        create_storage(&xgit.repository, xgit.refs.notices()).unwrap();
        let expected = if sharing == "group" { 0o42775 } else { 0o40755 };
        assert_eq!(modes(), [expected; 3]);
        world.compare();
    }
}

/// Writers create and delete refs in directories that come and go, while others pack them.
#[test]
fn writers_and_packers_do_not_disturb_each_other() {
    const EACH: usize = 40;
    let world = World::new("busy", FILES, HashKind::Sha1);
    let oid = world.commit(1);
    for key in ["core.filesRefLockTimeout", "core.packedRefsTimeout"] {
        world.git(&["config", key, "-1"]);
    }
    std::thread::scope(|scope| {
        let writers = [0, 1, 2].map(|writer| {
            let (root, variables) = (world.root().to_owned(), world.variables());
            scope.spawn(move || {
                let xgit = Opened::new(variables, &root);
                for i in 0..EACH {
                    let name = format!("refs/heads/dir{}/w{writer}-{i}", i % 3);
                    xgit.update(&[set(&name, oid)]).unwrap();
                    if i % 2 == 0 {
                        xgit.update(&[expecting(delete(&name), OldValue::Oid(oid))]).unwrap();
                    }
                }
            })
        });
        while !writers.iter().all(|writer| writer.is_finished()) {
            let xgit = world.open();
            // A ref that goes away in between is reported, as upstream does, and stays away.
            xgit.refs.optimize(&every(Effort::Full), &xgit.context()).unwrap();
            world.git(&["pack-refs", "--all"]);
        }
    });
    assert_eq!(world.open().refs.list(b"refs/heads/").unwrap().len(), 3 * EACH / 2);
    world.compare();
}
