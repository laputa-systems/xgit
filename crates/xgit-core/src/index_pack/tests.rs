use std::fs;
use std::os::unix::fs::PermissionsExt as _;

use crate::odb::tests::Fixture;
use crate::pack::tests::{Packed, append, body, seal};

use super::*;

const HASHES: [HashKind; 2] = [HashKind::Sha1, HashKind::Sha256];

fn id(hash: HashKind, kind: ObjectKind, data: &[u8]) -> Oid {
    crate::object::hash_object(hash, kind, data).unwrap()
}

fn blob(hash: HashKind, data: &[u8]) -> Oid {
    id(hash, ObjectKind::Blob, data)
}

fn packed(hash: HashKind, entries: &[Packed<'_>]) -> (Vec<u8>, Oid) {
    seal(body(entries).0, hash)
}

/// A pack with one entry whose bytes the test gives.
fn raw(entry: &[u8]) -> Vec<u8> {
    seal([&b"PACK\0\0\0\x02\0\0\0\x01"[..], entry].concat(), HashKind::Sha1).0
}

fn deflated(data: &[u8]) -> Vec<u8> {
    let mut writer = crate::zlib::Writer::new(Vec::new(), -1);
    writer.write_all(data).unwrap();
    writer.finish().unwrap()
}

struct Outcome {
    result: Result<u8>,
    out: String,
    stderr: String,
}

impl Outcome {
    fn fatal(&self) -> String {
        match &self.result {
            Err(Error::Fatal(text)) => String::from_utf8(text.clone()).unwrap(),
            other => panic!("{other:?}"),
        }
    }
}

fn options(fixture: &Fixture, source: Source) -> Options {
    Options {
        source,
        index: None,
        purpose: Purpose::Write,
        hash: fixture.hash(),
        format: IndexOptions::default(),
        reverse_index: true,
        checks: Checks::default(),
        keep: None,
        promisor: None,
        start: Vec::new(),
        max_input_size: None,
        display: Display::default(),
    }
}

fn launch(fixture: &Fixture, options: &Options) -> Outcome {
    let settings = Settings::from_config(&fixture.repository.config).unwrap();
    let (mut out, mut stderr) = (Vec::new(), Vec::new());
    let mut write = |bytes: &[u8]| {
        out.extend_from_slice(bytes);
        Ok(())
    };
    let repository = Some(&fixture.repository);
    let result =
        run(options, &settings, repository, &fixture.environment, fixture.root(), &mut write, &mut stderr);
    Outcome { result, out: String::from_utf8(out).unwrap(), stderr: String::from_utf8(stderr).unwrap() }
}

/// Streams a pack into the object database.
fn receive(fixture: &Fixture, pack: &[u8], adjust: impl FnOnce(&mut Options)) -> Outcome {
    let path = fixture.root().join("arriving");
    fs::write(&path, pack).unwrap();
    let input = File::open(path).unwrap();
    let mut options = options(fixture, Source::Stream { input, name: None, thin: Thin::Refuse });
    adjust(&mut options);
    launch(fixture, &options)
}

fn complete_thin(options: &mut Options) {
    if let Source::Stream { thin, .. } = &mut options.source {
        *thin = Thin::Complete;
    }
}

fn check_content(options: &mut Options) {
    options.checks.content = Some(fsck_object::Options::new(options.hash, true));
}

fn stored(fixture: &Fixture) -> Vec<String> {
    let entries = fs::read_dir(fixture.objects().join("pack")).unwrap();
    let mut names: Vec<String> =
        entries.map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
}

fn names(checksum: &str, extensions: &[&str]) -> Vec<String> {
    extensions.iter().map(|extension| format!("pack-{checksum}.{extension}")).collect()
}

fn tree(entries: &[(&str, &str, Oid)]) -> Vec<u8> {
    let entry = |(mode, name, oid): &(&str, &str, Oid)| [format!("{mode} {name}\0").as_bytes(), oid.as_raw()].concat();
    entries.iter().flat_map(entry).collect()
}

#[test]
fn a_received_pack_is_stored_and_readable() {
    for hash in HASHES {
        let fixture = Fixture::new("take-pack", hash);
        let texts = [&b"base text"[..], b"base text, more", b"base text, more, most"];
        let ids = texts.map(|text| blob(hash, text));
        let (pack, checksum) = packed(hash, &[
            Packed::Ref(ids[1], append(texts[1], b", most")),
            Packed::Plain(ObjectKind::Blob, texts[0]),
            Packed::Offset(1, append(texts[0], b", more")),
        ]);
        for _ in 0..2 {
            let taken = receive(&fixture, &pack, |_| {});
            assert_eq!((taken.result.unwrap(), taken.stderr.as_str()), (0, ""));
            assert_eq!(taken.out, format!("pack\t{checksum}\n"));
            assert_eq!(stored(&fixture), names(&checksum.to_string(), &["idx", "pack", "rev"]));
        }
        let path = fixture.objects().join(format!("pack/pack-{checksum}.pack"));
        for extension in ["pack", "idx", "rev"] {
            let mode = fs::metadata(path.with_extension(extension)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o444, "{extension}");
        }
        for (id, text) in ids.iter().zip(texts) {
            assert_eq!(fixture.odb().read_verified(id).unwrap().unwrap().data, text);
        }

        let verify = |listing| {
            let mut options = options(&fixture, Source::File(path.clone()));
            options.purpose = Purpose::Verify(listing);
            launch(&fixture, &options)
        };
        let listed = verify(Listing::Summary);
        assert_eq!(listed.result.unwrap(), 0);
        assert_eq!(listed.out, "non delta: 1 object\nchain length = 1: 1 object\nchain length = 2: 1 object\n");
        fs::remove_file(path.with_extension("rev")).unwrap();
        assert_eq!(verify(Listing::Nothing).result.unwrap(), 0);

        let index = path.with_extension("idx");
        let mut damaged = fs::read(&index).unwrap();
        let last_id = 8 + 256 * 4;
        damaged[last_id + hash.raw_len() - 1] ^= 1;
        fs::remove_file(&index).unwrap();
        fs::write(&index, damaged).unwrap();
        assert!(verify(Listing::Nothing).result.is_err());
    }
}

#[test]
fn a_small_cache_gives_the_same_result() {
    let hash = HashKind::Sha1;
    let texts = [&b"root"[..], b"root+b", b"root+b+c", b"root+b+d", b"root+e"];
    let (pack, checksum) = packed(hash, &[
        Packed::Plain(ObjectKind::Blob, texts[0]),
        Packed::Ref(blob(hash, texts[0]), append(texts[0], b"+b")),
        Packed::Ref(blob(hash, texts[1]), append(texts[1], b"+c")),
        Packed::Ref(blob(hash, texts[1]), append(texts[1], b"+d")),
        Packed::Offset(0, append(texts[0], b"+e")),
    ]);
    let indexes = ["", "[core]\n\tdeltaBaseCacheLimit = 1\n\tbigFileThreshold = 1\n"].map(|settings| {
        let mut fixture = Fixture::new("take-cache", hash);
        fixture.configure(settings);
        assert_eq!(receive(&fixture, &pack, |_| {}).result.unwrap(), 0);
        for text in texts {
            assert_eq!(fixture.odb().read_verified(&blob(hash, text)).unwrap().unwrap().data, text);
        }
        fs::read(fixture.objects().join(format!("pack/pack-{checksum}.idx"))).unwrap()
    });
    assert_eq!(indexes[0], indexes[1]);
}

#[test]
fn a_thin_pack_gets_its_bases_or_is_refused() {
    for hash in HASHES {
        let fixture = Fixture::new("take-thin", hash);
        let base = fixture.put(ObjectKind::Blob, b"local base");
        let (pack, received) = packed(hash, &[Packed::Ref(base, append(b"local base", b" grown"))]);

        let refused = receive(&fixture, &pack, |_| {});
        assert_eq!(refused.fatal(), "pack has 1 unresolved delta");
        assert!(stored(&fixture).is_empty());

        let taken = receive(&fixture, &pack, complete_thin);
        assert_eq!(taken.result.unwrap(), 0);
        let checksum = taken.out.strip_prefix("pack\t").unwrap().trim_end();
        assert_ne!(checksum, received.to_string());
        assert_eq!(stored(&fixture), names(checksum, &["idx", "pack", "rev"]));
        fs::remove_dir_all(fixture.objects().join(&base.to_string()[..2])).unwrap();
        let grown = fixture.odb().read_verified(&blob(hash, b"local base grown")).unwrap().unwrap();
        assert_eq!(grown.data, b"local base grown");

        let mut again = options(&fixture, Source::File(fixture.objects().join(format!("pack/pack-{checksum}.pack"))));
        again.purpose = Purpose::Verify(Listing::Nothing);
        assert_eq!(launch(&fixture, &again).result.unwrap(), 0);
    }
}

#[test]
fn alloc_limit_refuses_a_declared_delta_result() {
    let hash = HashKind::Sha1;
    let mut fixture = Fixture::new("index-pack-alloc-limit", hash);
    fixture.environment.set("GIT_ALLOC_LIMIT", "128m");
    let base = b"x";
    // A delta header claiming a 3 GiB result from the one-byte base.
    let delta = vec![0x01, 0x82, 0x80, 0x80, 0x80, 0x0c];
    let (pack, _) = packed(hash, &[
        Packed::Plain(ObjectKind::Blob, base),
        Packed::Ref(blob(hash, base), delta),
    ]);
    let refused = receive(&fixture, &pack, |_| {});
    assert_eq!(refused.fatal(), "attempting to allocate 3221225475 over limit 134217728");
}

#[test]
fn hostile_packs_are_refused_and_leave_nothing() {
    let hash = HashKind::Sha1;
    let (good, _) = packed(hash, &[Packed::Plain(ObjectKind::Blob, b"some content")]);
    let with = |at: usize, byte: u8| {
        let mut pack = good.clone();
        pack[at] ^= byte;
        pack
    };
    let huge = [&[0xbf_u8, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f][..], &deflated(b"x")].concat();
    let one = blob(hash, b"one");
    let two = blob(hash, b"two");
    let cycle = packed(hash, &[Packed::Ref(one, append(b"two", b"")), Packed::Ref(two, append(b"one", b""))]).0;
    let wrong_base = packed(hash, &[
        Packed::Plain(ObjectKind::Blob, b"short"),
        Packed::Offset(0, append(b"much longer", b"!")),
    ]);
    let grown = [&b"\x05\xff\xff\xff\xff\x7f\x90\x05"[..]].concat();
    let false_size = packed(hash, &[Packed::Plain(ObjectKind::Blob, b"short"), Packed::Offset(0, grown)]).0;
    let cases: Vec<(&str, Vec<u8>, &str)> = vec![
        ("empty", Vec::new(), "early EOF"),
        ("truncated header", good[..7].to_vec(), "early EOF"),
        ("truncated entry", good[..20].to_vec(), "early EOF"),
        ("truncated trailer", good[..good.len() - 1].to_vec(), "early EOF"),
        ("signature", with(0, 1), "pack signature mismatch"),
        ("version", with(7, 6), "pack version 4 unsupported"),
        ("checksum", with(good.len() - 1, 1), "pack is corrupted (SHA1 mismatch)"),
        ("junk", [&good[..], b"junk"].concat(), "pack has junk at the end"),
        ("data", with(14, 0xff), "pack has bad object at offset 12: inflate returned -3"),
        ("type 0", raw(&[0x00]), "pack has bad object at offset 12: unknown object type 0"),
        ("type 5", raw(&[0x50]), "pack has bad object at offset 12: unknown object type 5"),
        ("huge size", raw(&huge), "pack has bad object at offset 12: inflate returned 1"),
        ("size too small", raw(&[&[0x31][..], &deflated(b"xyz")].concat()), "pack has bad object at offset 12: inflate returned -5"),
        ("endless size", raw(&[0xff; 12]), "object size too large for this platform"),
        ("base before the pack", raw(&[0x60, 0x70]), "pack has bad object at offset 12: delta base offset is out of bound"),
        ("base is itself", raw(&[0x60, 0x00]), "pack has bad object at offset 12: delta base offset is out of bound"),
        ("endless base offset", raw(&[&[0x60][..], &[0xff; 12]].concat()), "pack has bad object at offset 12: offset value overflow for delta base object"),
        ("cycle", cycle, "pack has 2 unresolved deltas"),
        ("wrong base", wrong_base.0, "pack has bad object at offset 26: failed to apply delta"),
        ("false result size", false_size, "pack has bad object at offset 26: failed to apply delta"),
    ];
    for (name, pack, message) in cases {
        for adjust in [|_: &mut Options| {}, complete_thin] {
            let fixture = Fixture::new("take-hostile", hash);
            assert_eq!(receive(&fixture, &pack, adjust).fatal(), message, "{name}");
            assert!(stored(&fixture).is_empty(), "{name}");
        }
    }
}

#[test]
fn an_existing_object_must_have_the_same_content() {
    let hash = HashKind::Sha1;
    let (pack, _) = packed(hash, &[Packed::Plain(ObjectKind::Blob, b"mine")]);
    let expected = blob(hash, b"mine");
    let file = |fixture: &Fixture, oid: Oid| {
        let name = oid.to_string();
        fixture.objects().join(&name[..2]).join(&name[2..])
    };
    for other in [&b"your"[..], b"longer"] {
        for threshold in ["1k", "1"] {
            let mut fixture = Fixture::new("take-collision", hash);
            fixture.configure(&format!("[core]\n\tbigFileThreshold = {threshold}\n"));
            let forged = file(&fixture, fixture.put(ObjectKind::Blob, other));
            fs::create_dir_all(file(&fixture, expected).parent().unwrap()).unwrap();
            fs::rename(forged, file(&fixture, expected)).unwrap();
            let refused = receive(&fixture, &pack, |_| {});
            assert_eq!(refused.fatal(), format!("SHA1 COLLISION FOUND WITH {expected} !"));
            assert!(stored(&fixture).is_empty());
        }
    }
    let fixture = Fixture::new("take-same", hash);
    fixture.put(ObjectKind::Blob, b"mine");
    assert_eq!(receive(&fixture, &pack, |_| {}).result.unwrap(), 0);
}

#[test]
fn a_failed_check_publishes_nothing() {
    let hash = HashKind::Sha1;
    let missing = blob(hash, b"nowhere");

    let fixture = Fixture::new("take-checks", hash);
    let bad = tree(&[("100644", ".git", missing)]);
    let (pack, _) = packed(hash, &[Packed::Plain(ObjectKind::Tree, &bad)]);
    let refused = receive(&fixture, &pack, check_content);
    assert_eq!(refused.fatal(), "fsck error in packed object");
    let bad = id(hash, ObjectKind::Tree, &bad);
    assert_eq!(refused.stderr, format!("error: object {bad}: hasDotgit: contains '.git'\n"));
    assert!(stored(&fixture).is_empty());

    let open = tree(&[("100644", "file", missing)]);
    let (pack, _) = packed(hash, &[Packed::Plain(ObjectKind::Tree, &open)]);
    let refused = receive(&fixture, &pack, |options| options.checks.connectivity = true);
    assert_eq!(refused.fatal(), format!("did not receive expected object {missing}"));
    assert!(stored(&fixture).is_empty());

    let attributes = tree(&[("100644", ".gitattributes", missing)]);
    let (pack, _) = packed(hash, &[Packed::Plain(ObjectKind::Tree, &attributes)]);
    let refused = receive(&fixture, &pack, check_content);
    assert_eq!(refused.fatal(), "fsck error in pack objects");
    let text = format!("error: object {missing}: gitattributesMissing: unable to read .gitattributes blob\n");
    assert_eq!(refused.stderr, text);
    assert!(stored(&fixture).is_empty());
}

#[test]
fn a_missing_gitmodules_file_is_listed_for_the_caller() {
    let hash = HashKind::Sha1;
    let fixture = Fixture::new("take-modules", hash);
    let missing = blob(hash, b"nowhere");
    let modules = tree(&[("100644", ".gitmodules", missing)]);
    let (pack, checksum) = packed(hash, &[Packed::Plain(ObjectKind::Tree, &modules)]);
    let taken = receive(&fixture, &pack, check_content);
    assert_eq!(taken.result.unwrap(), 0);
    assert_eq!(taken.out, format!("pack\t{checksum}\n{missing}\n"));
}

#[test]
fn history_ends_at_shallow_commits() {
    let hash = HashKind::Sha1;
    let tree = id(hash, ObjectKind::Tree, b"");
    let commit = |parent: Oid| {
        format!("tree {tree}\nparent {parent}\nauthor A <a@x> 1 +0000\ncommitter A <a@x> 1 +0000\n\nm\n")
    };
    let absent = blob(hash, b"absent");
    let old = commit(absent);
    let cut = id(hash, ObjectKind::Commit, old.as_bytes());
    let new = commit(cut);
    let (pack, _) = packed(hash, &[
        Packed::Plain(ObjectKind::Commit, new.as_bytes()),
        Packed::Plain(ObjectKind::Commit, old.as_bytes()),
        Packed::Plain(ObjectKind::Tree, b""),
    ]);
    let strict = |options: &mut Options| options.checks.connectivity = true;
    let mut fixture = Fixture::new("take-shallow", hash);
    let whole = receive(&fixture, &pack, strict);
    assert_eq!(whole.fatal(), format!("did not receive expected object {absent}"));

    fixture.file("shallow", format!("{cut}\n"));
    assert_eq!(receive(&fixture, &pack, strict).result.unwrap(), 0);

    fixture.environment.set("GIT_SHALLOW_FILE", "");
    assert_eq!(receive(&fixture, &pack, strict).fatal(), whole.fatal());

    fixture.file("other", "nonsense\n");
    fixture.environment.set("GIT_SHALLOW_FILE", ".git/other");
    assert_eq!(receive(&fixture, &pack, strict).fatal(), "bad shallow line: nonsense\n");
}

#[test]
fn self_contained_means_that_nothing_local_was_needed() {
    let hash = HashKind::Sha1;
    let fixture = Fixture::new("take-contained", hash);
    let local = fixture.put(ObjectKind::Blob, b"local");
    let data = tree(&[("100644", "file", local)]);
    let alone = packed(hash, &[Packed::Plain(ObjectKind::Tree, &data)]).0;
    let whole = packed(hash, &[Packed::Plain(ObjectKind::Tree, &data), Packed::Plain(ObjectKind::Blob, b"local")]).0;
    for (pack, status) in [(alone, 1), (whole, 0)] {
        let taken = receive(&fixture, &pack, |options| {
            options.checks.connectivity = true;
            options.checks.self_contained = true;
        });
        assert_eq!(taken.result.unwrap(), status);
    }
}

#[test]
fn a_keep_file_is_written_once_and_only_with_its_pack() {
    let hash = HashKind::Sha1;
    let fixture = Fixture::new("take-keep", hash);
    let (pack, checksum) = packed(hash, &[Packed::Plain(ObjectKind::Blob, b"kept")]);
    let small = receive(&fixture, &pack, |options| {
        options.keep = Some(b"why".to_vec());
        options.max_input_size = Some(20);
    });
    assert_eq!(small.fatal(), "pack exceeds maximum allowed size (20 bytes)");
    assert!(stored(&fixture).is_empty());

    for (text, word) in [("first", "keep"), ("second", "pack")] {
        let taken = receive(&fixture, &pack, |options| options.keep = Some(text.into()));
        assert_eq!(taken.out, format!("{word}\t{checksum}\n"));
        let keep = fixture.objects().join(format!("pack/pack-{checksum}.keep"));
        assert_eq!(fs::read(keep).unwrap(), b"first\n");
    }
    assert_eq!(stored(&fixture), names(&checksum.to_string(), &["idx", "keep", "pack", "rev"]));
}

#[test]
fn a_blocked_name_leaves_the_file_that_blocks_it_alone() {
    let hash = HashKind::Sha1;
    let fixture = Fixture::new("take-blocked", hash);
    let (pack, checksum) = packed(hash, &[Packed::Plain(ObjectKind::Blob, b"blocked")]);
    let name = format!("pack/pack-{checksum}.idx");
    fixture.file(&format!("objects/{name}"), "other content");
    let refused = receive(&fixture, &pack, |options| options.keep = Some(Vec::new()));
    assert!(refused.fatal().starts_with("unable to rename temporary '*.idx' file to '"), "{}", refused.fatal());
    assert_eq!(fs::read(fixture.objects().join(name)).unwrap(), b"other content");
    assert!(stored(&fixture).iter().all(|name| name.starts_with("pack-")), "{:?}", stored(&fixture));
}
