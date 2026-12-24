use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;

use crate::loose::Writer;
use crate::object;
use crate::object_name::{Answer, Hint, ObjectNames, Options};
use crate::odb::tests::Fixture;
use crate::odb::{Info, Object, Odb, ReadError};
use crate::packidx::OidPrefix;
use crate::tree;

use super::*;

const HASHES: [(HashKind, HashKind); 2] = [(HashKind::Sha1, HashKind::Sha256), (HashKind::Sha256, HashKind::Sha1)];
const PERSON: &str = "A U <a@x> 1700000000 +0000";

fn fixture(name: &str, (native, compat): (HashKind, HashKind)) -> Fixture {
    let mut fixture = Fixture::new(name, native);
    fixture.repository.format.compat = Some(compat);
    fixture
}

fn map_file(fixture: &Fixture) -> PathBuf {
    fixture.objects().join("loose-object-idx")
}

fn write(fixture: &Fixture, odb: &Odb, kind: ObjectKind, data: &[u8]) -> Result<Oid> {
    let writer = Writer::open(odb, &fixture.repository.config, &fixture.environment)?;
    writer.write(kind, data, || Error::fatal("not written"))
}

fn blob(fixture: &Fixture, text: &str) -> Result<Oid> {
    write(fixture, &fixture.odb(), ObjectKind::Blob, text.as_bytes())
}

fn blob_id(hash: HashKind, text: &str) -> Oid {
    object::hash_object(hash, ObjectKind::Blob, text.as_bytes()).unwrap()
}

fn notices(odb: &Odb) -> String {
    let mut out = Vec::new();
    odb.notices().write_to(&mut out).unwrap();
    String::from_utf8(out).unwrap()
}

fn tree_entry(mode: &str, name: &str, oid: Oid) -> Vec<u8> {
    [format!("{mode} {name}\0").as_bytes(), oid.as_raw()].concat()
}

fn signature(text: &str) -> String {
    format!("-----BEGIN PGP SIGNATURE-----\n\n{text}\n=x\n-----END PGP SIGNATURE-----\n")
}

fn header(name: &str, content: &str) -> String {
    format!("{name} {}\n", content.trim_end_matches('\n').replace('\n', "\n "))
}

/// The ids in both hashes come from upstream Git 2.98.0, which wrote the same objects.
#[test]
fn objects_get_the_ids_that_upstream_gives_them_and_convert_back() {
    let fixture = fixture("compat-objects", HASHES[0]);
    let odb = fixture.odb();
    let check = |kind, data: &[u8], native: &str, compat: &str| {
        let oid = write(&fixture, &odb, kind, data).unwrap();
        let other = odb.translate(&oid, HashKind::Sha256).unwrap();
        assert_eq!((oid.to_string().as_str(), other.to_string().as_str()), (native, compat));
        assert_eq!(odb.translate(&other, HashKind::Sha1), Some(oid));
        oid
    };
    let returns = |oid: Oid| {
        let original = odb.read(&oid).unwrap().unwrap();
        let other = odb.read_verified(&odb.translate(&oid, HashKind::Sha256).unwrap()).unwrap().unwrap();
        let known = |oid: &Oid| odb.translate(oid, HashKind::Sha1);
        let back = convert(other.kind, &other.data, HashKind::Sha256, HashKind::Sha1, &known).unwrap();
        assert_eq!(back, original.data);
        String::from_utf8_lossy(&other.data).into_owned()
    };

    let one = check(
        ObjectKind::Blob,
        b"one\n",
        "5626abf0f72e58d7a153368ba57db4c673c0e171",
        "a4ed1f355afb02d88cd291d0e4463910c5061ece48a49aa2b1539b9af973b286",
    );
    let two = check(
        ObjectKind::Blob,
        b"two\r\n\0x",
        "5554109e0278866dadf2370e2cc8fcdd301e13d7",
        "20089e29a511a39df243457079692d28a6d8e5ea6c9f45c0ec307f421c8489f0",
    );
    let inner = check(
        ObjectKind::Tree,
        &[tree_entry("100644", "a b", one), tree_entry("120000", "l", two)].concat(),
        "fb76a100f9456f9e7f0c6f676ae07011dc582a42",
        "12d158a021c0b5af606fe803591de2fb4df191736e788530433fca56c5f1ef26",
    );
    let outer = check(
        ObjectKind::Tree,
        &[tree_entry("40000", "d", inner), tree_entry("100755", "x", two)].concat(),
        "2fe37e1de8e8fbac11e48a25266c46a571a84b5f",
        "7760135fb97cebe0a7a5ec01ab0f06795a2835b54662121ddfffb0144225b425",
    );
    let people = "author A <a@x> 1700000000 +0000\ncommitter C <c@x> 1700000000 +0000\n";
    let first = check(
        ObjectKind::Commit,
        format!("tree {inner}\n{people}\nfirst\n").as_bytes(),
        "d33c4eb811c81310156d36a5390a8478f30d229b",
        "e2efdff32112d371592df433fb6c05493e1f7c8a22493acef3c04ab9acf17961",
    );
    let empty = object::hash_object(HashKind::Sha1, ObjectKind::Tree, b"").unwrap();
    let nothing = check(
        ObjectKind::Commit,
        format!("tree {empty}\n{people}\nempty\n").as_bytes(),
        "b88a0285d5c14727a969c5e9667a8495eba95631",
        "89670e56f983a73bf452ab3203f177a5d881edf9d321707fafcee490eb651a52",
    );
    let second = check(
        ObjectKind::Commit,
        format!("tree {outer}\nparent {first}\nparent {nothing}\n{people}\nsecond\n").as_bytes(),
        "afda75952169a9fcb7f31c8e4a6ba5458bd431e1",
        "1073ea864288d2801003c7429d262b089ccd742a2781d9c2430476a92cec7412",
    );
    let plain = check(
        ObjectKind::Tag,
        format!("object {first}\ntype commit\ntag v1\ntagger {PERSON}\n\nmsg\n").as_bytes(),
        "40a2455636b751e63ae977b0b3608dc5c9390f6f",
        "d809aaa98145aabd3411ac5823cef80e5a8985fd825f7cef0586682eadc375bc",
    );
    let trailer = check(
        ObjectKind::Tag,
        format!("object {first}\ntype commit\ntag v2\ntagger {PERSON}\n\nmsg\n{}", signature("AA")).as_bytes(),
        "6a8fd64faf9cae6493f10e38cbc7ccfc79f1fbca",
        "bf5d15e87d3f40d94ac766724b7b89cea1de2bb48b0a1ba2e7e2e5de7e1fdb28",
    );
    let other = header("gpgsig-sha256", &signature("BB"));
    let twice = check(
        ObjectKind::Tag,
        format!(
            "object {first}\ntype commit\ntag v3\ntagger {PERSON}\n{other}\nmsg\n\nmore\n{}",
            signature("AA")
        )
        .as_bytes(),
        "7bd802624ba3b34b97e943b4b5a2ff9293564f10",
        "2e72ad6b6865dcbdd0325accaa46923b6bf83b0ec0f0eee3b3122e981257a0ad",
    );
    let nested = check(
        ObjectKind::Tag,
        format!("object {twice}\ntype tag\ntag v5\ntagger {PERSON}\n{other}\nmsg\n").as_bytes(),
        "c20d83623e5b9b434e5d6e598f38924cc1715ac5",
        "3d926fbf0049e8764692554ef604c4e7fe97dc96fdb8d4d6b28aad6c9d820c01",
    );
    let own = header("gpgsig", &signature("CC"));
    check(
        ObjectKind::Tag,
        format!("object {outer}\ntype tree\ntag v4\ntagger {PERSON}\n{own}\nmsg\n").as_bytes(),
        "c369997da04f433f00dbf880819e2d720fcb228b",
        "ac72ecf2815bbec8a3955ae287421aeef4c577f967e56bd43ffb996e1c5b6640",
    );
    let both = [header("gpgsig", &signature("DD")), header("gpgsig-sha256", &signature("EE"))].concat();
    let signed = check(
        ObjectKind::Commit,
        format!(
            "tree {outer}\nparent {first}\nparent {second}\nauthor {PERSON}\ncommitter {PERSON}\n\
             encoding latin1\n{both}\nsigned\n"
        )
        .as_bytes(),
        "ff8eaa76c1ec45adf4672fa5b76c899773d866f1",
        "5e2ac5a55ef828726f19bce4de95f6c5fa4fb656cd7d9f001dab7d69497efb8d",
    );
    let merged = |tag: Oid, native, compat| {
        let tag = String::from_utf8(odb.read(&tag).unwrap().unwrap().data).unwrap();
        let headers = [header("mergetag", &tag), header("gpgsig", &signature("DD"))].concat();
        let text = format!(
            "tree {outer}\nparent {signed}\nauthor {PERSON}\ncommitter {PERSON}\n{headers}\nmerge\n"
        );
        check(ObjectKind::Commit, text.as_bytes(), native, compat)
    };
    let merges = [
        merged(
            plain,
            "ef5d5a417b7d8f297948bd1eaeeb3f05cff91dfb",
            "c29d3ed269824aa5ed612e8b81b04ede1c5a9b123180c245efb284a5f33e69db",
        ),
        merged(
            trailer,
            "fd6f3477a4644ef797f588cd461be20a44f28e90",
            "af9712fbc736a5aa3cafaa02aceca6dd3c9a026e6b568242e0716071e0800e77",
        ),
        merged(
            twice,
            "9d8cfbc1ddeb81ed87a3085db47a484d05a1a05d",
            "e6214bba2828c788c2fe6dbc889ccad24764560d2fc62c8d261c831736897800",
        ),
    ];

    for oid in [one, two, inner, outer, first, nothing, second, plain, nested, signed].into_iter().chain(merges) {
        returns(oid);
    }
    assert!(returns(trailer).contains("\ngpgsig -----BEGIN PGP SIGNATURE-----\n \n AA\n"));
    let swapped = returns(twice);
    assert!(swapped.contains("\ngpgsig -----BEGIN PGP SIGNATURE-----\n \n AA\n"), "{swapped}");
    assert!(swapped.ends_with(&format!("more\n{}", signature("BB"))), "{swapped}");
    assert_eq!(notices(&odb), "");
}

#[test]
fn a_reference_without_a_known_id_stops_the_write_before_it_starts() {
    for hashes @ (native, compat) in HASHES {
        let fixture = fixture("compat-unknown", hashes);
        let stray = fixture.put(ObjectKind::Blob, b"stray");
        let tree = fixture.tree(&[]);
        let files = || fs::read_dir(fixture.objects()).unwrap().count();
        let before = files();
        let commit = |headers: &str| format!("{headers}\nauthor {PERSON}\ncommitter {PERSON}\n\nx\n").into_bytes();
        let cases = [
            (ObjectKind::Tree, tree_entry("100644", "f", stray), format!("failed to map tree entry for {stray}")),
            (ObjectKind::Tree, b"100644 f\0short".to_vec(), "failed to decode tree entry".into()),
            (ObjectKind::Commit, commit(&format!("tree {stray}")), format!("unable to map tree {stray} in commit object")),
            (
                ObjectKind::Commit,
                commit(&format!("tree {tree}\nparent {stray}")),
                format!("unable to map parent {stray} in commit object"),
            ),
            (ObjectKind::Commit, commit("tree junk"), "bad tree in commit".into()),
            (ObjectKind::Commit, b"tree".to_vec(), "bad line in commit".into()),
            (
                ObjectKind::Commit,
                commit(&format!("tree {tree}\nnovel {stray}")),
                "unknown header 'novel' in commit may hold an object ID".into(),
            ),
            (
                ObjectKind::Commit,
                commit(&format!("tree {tree}\nmergetag object {stray}\n type blob")),
                format!("unable to map tree {stray} in tag object"),
            ),
            (
                ObjectKind::Tag,
                format!("object {stray}\ntype blob\n").into_bytes(),
                format!("unable to map tree {stray} in tag object"),
            ),
            (ObjectKind::Tag, b"object x\n".to_vec(), "bogus tag object".into()),
            (ObjectKind::Tag, format!("object {}\n", "g".repeat(native.hex_len())).into_bytes(), "bad tag object ID".into()),
        ];
        for (kind, data, reason) in cases {
            let odb = fixture.odb();
            let error = write(&fixture, &odb, kind, &data).unwrap_err();
            assert_eq!(error, Error::Fatal(failure(native, compat)), "{reason}");
            assert_eq!(notices(&odb), format!("error: {reason}\n"));
        }
        assert_eq!(files(), before);
        assert!(!map_file(&fixture).exists());
    }
}

#[test]
fn the_map_keeps_one_line_for_each_object() {
    let hashes @ (native, compat) = HASHES[1];
    let mut fixture = fixture("compat-lines", hashes);
    fixture.configure("[core]\n\tfsync = all\n\tsharedRepository = 0660\n\tlockfilePid = true\n");
    let odb = fixture.odb();
    let other = fixture.odb();
    let line = |text| format!("{} {}\n", blob_id(native, text), blob_id(compat, text));
    for (odb, text) in [(&odb, "a"), (&other, "b"), (&odb, "a"), (&other, "a"), (&odb, ""), (&odb, "c")] {
        write(&fixture, odb, ObjectKind::Blob, text.as_bytes()).unwrap();
    }
    write(&fixture, &odb, ObjectKind::Tree, b"").unwrap();
    let expected = ["# loose-object-idx\n".to_owned(), line("a"), line("b"), line("c")].concat();
    assert_eq!(fs::read_to_string(map_file(&fixture)).unwrap(), expected);
    assert_eq!(fs::metadata(map_file(&fixture)).unwrap().permissions().mode() & 0o777, 0o660);
    assert_eq!(other.translate(&blob_id(compat, "c"), native), Some(blob_id(native, "c")));
    let left: Vec<_> = fs::read_dir(fixture.objects()).unwrap().map(|entry| entry.unwrap().file_name()).collect();
    assert!(left.iter().all(|name| !name.to_string_lossy().ends_with(".lock")), "{left:?}");
}

#[test]
fn an_interrupted_line_is_replaced_and_a_missing_one_is_added_later() {
    let hashes @ (native, compat) = HASHES[0];
    let line = |text| format!("{} {}\n", blob_id(native, text), blob_id(compat, text));
    let start = "# loose-object-idx\n";
    let whole = [start, &line("a"), &line("b")].concat();
    for end in 0..=whole.len() {
        let fixture = fixture("compat-torn", hashes);
        for text in ["a", "b"] {
            fixture.put(ObjectKind::Blob, text.as_bytes());
        }
        fs::write(map_file(&fixture), &whole[..end]).unwrap();
        for text in ["new", "a", "b"] {
            blob(&fixture, text).unwrap();
        }
        let text = fs::read_to_string(map_file(&fixture)).unwrap();
        let mut lines: Vec<&str> = text.split_inclusive('\n').skip(1).collect();
        lines.sort_unstable();
        let mut expected = [line("a"), line("b"), line("new")];
        expected.sort_unstable();
        assert!(text.starts_with(start), "{end}");
        assert_eq!(lines, expected, "{end}");
    }
}

#[test]
fn a_damaged_map_is_reported_once_and_stops_writes_but_not_reads() {
    let hashes @ (native, compat) = HASHES[0];
    let fixture = fixture("compat-damaged", hashes);
    let known = blob(&fixture, "known").unwrap();
    let lost = blob(&fixture, "lost").unwrap();
    let good = fs::read_to_string(map_file(&fixture)).unwrap();
    let after = good.split_inclusive('\n').take(2).map(str::len).sum();
    fs::write(map_file(&fixture), [&good[..after], "junk\n", &good[after..]].concat()).unwrap();
    let odb = fixture.odb();
    let content = |text: &str| Ok(Some(Object { kind: ObjectKind::Blob, data: text.into() }));
    assert_eq!(odb.read(&blob_id(compat, "known")), content("known"));
    assert_eq!(odb.read(&blob_id(compat, "lost")), Ok(None));
    assert_eq!(odb.read(&lost), content("lost"));
    let error = write(&fixture, &odb, ObjectKind::Blob, b"new").unwrap_err();
    assert_eq!(error, Error::fatal("not written"));
    assert_eq!(odb.exists(&blob_id(native, "new")), Ok(false));
    let problem = "loose object index .git/objects/loose-object-idx is damaged at line 3\n";
    assert_eq!(notices(&odb), format!("warning: {problem}error: {problem}"));
    assert_eq!(write(&fixture, &odb, ObjectKind::Blob, b"known"), Ok(known));
}

#[test]
fn a_held_lock_fails_after_the_object_is_stored_and_the_next_write_recovers() {
    let hashes @ (native, compat) = HASHES[0];
    let fixture = fixture("compat-locked", hashes);
    let lock = fixture.objects().join("loose-object-idx.lock");
    fs::write(&lock, "").unwrap();
    assert!(matches!(blob(&fixture, "x"), Err(Error::Fatal(text)) if text.starts_with(b"Unable to create '")));
    let odb = fixture.odb();
    assert_eq!(odb.exists(&blob_id(native, "x")), Ok(true));
    assert_eq!(odb.exists(&blob_id(compat, "x")), Ok(false));
    fs::remove_file(lock).unwrap();
    blob(&fixture, "x").unwrap();
    assert_eq!(odb.exists(&blob_id(compat, "x")), Ok(true));
}

#[test]
fn an_existing_object_that_cannot_be_converted_is_accepted() {
    let fixture = fixture("compat-existing", HASHES[0]);
    let stray = fixture.put(ObjectKind::Blob, b"stray");
    let data = tree_entry("100644", "f", stray);
    let tree = fixture.put(ObjectKind::Tree, &data);
    let odb = fixture.odb();
    assert_eq!(write(&fixture, &odb, ObjectKind::Tree, &data), Ok(tree));
    assert_eq!(notices(&odb), "");
    assert!(!map_file(&fixture).exists());
}

#[test]
fn an_alternate_brings_its_map() {
    for hashes @ (native, compat) in HASHES {
        let shared = fixture("compat-shared", hashes);
        let file = blob(&shared, "file").unwrap();
        let fixture = fixture("compat-borrower", hashes);
        fixture.file("objects/info/alternates", shared.objects().as_os_str().as_encoded_bytes());
        let odb = fixture.odb();
        assert_eq!(odb.exists(&blob_id(compat, "file")), Ok(true));
        blob(&fixture, "file").unwrap();
        assert!(!map_file(&fixture).exists());
        let tree = write(&fixture, &odb, ObjectKind::Tree, &tree_entry("100644", "f", file)).unwrap();
        assert!(odb.translate(&tree, compat).is_some());
        assert_eq!(fs::read_to_string(map_file(&fixture)).unwrap().lines().count(), 2);
        assert_eq!(odb.translate(&blob_id(native, "none"), compat), None);
    }
}

#[test]
fn an_id_in_the_other_hash_names_an_object_with_content_in_that_hash() {
    for hashes @ (native, compat) in HASHES {
        let fixture = fixture("compat-names", hashes);
        let refs = fixture.refs();
        let odb = fixture.open(&refs).unwrap();
        let put = |kind, data: &[u8]| write(&fixture, &odb, kind, data).unwrap();
        let other = |oid: Oid| odb.translate(&oid, compat).unwrap();
        let file = put(ObjectKind::Blob, b"file");
        let directory = put(ObjectKind::Tree, &tree_entry("100644", "g", file));
        let link = put(ObjectKind::Blob, b"d/g");
        let root = put(
            ObjectKind::Tree,
            &[tree_entry("40000", "d", directory), tree_entry("120000", "l", link)].concat(),
        );
        let commit = |parent: &str| {
            let text = format!("tree {root}\n{parent}author {PERSON}\ncommitter {PERSON}\n\nx\n");
            put(ObjectKind::Commit, text.as_bytes())
        };
        let base = commit("");
        let top = commit(&format!("parent {base}\n"));
        let tag = put(ObjectKind::Tag, format!("object {top}\ntype commit\ntag v\ntagger {PERSON}\n\nm\n").as_bytes());

        let names = ObjectNames::new(&fixture.repository, &fixture.environment, fixture.root(), &refs, &odb);
        let ask = |name: &str, options| match names.resolve(name.as_bytes(), &options).unwrap() {
            Answer::Found(named) => Some(named.oid),
            Answer::Missing => None,
            answer => panic!("{name}: {answer:?}"),
        };
        let any = Options { any_hash: true, ..Options::default() };
        let (top_hex, tag_hex, root_hex) = (other(top).to_string(), other(tag).to_string(), other(root).to_string());
        for (name, expected) in [
            (top_hex.clone(), other(top)),
            (top_hex.to_ascii_uppercase(), other(top)),
            (top_hex[..12].to_owned(), other(top)),
            (top.to_string(), top),
            (top.to_string()[..12].to_owned(), top),
            (format!("{top_hex}^"), other(base)),
            (format!("{top_hex}~1"), other(base)),
            (format!("{top_hex}^{{tree}}"), other(root)),
            (format!("{tag_hex}^{{}}"), other(top)),
            (format!("{tag_hex}:d/g"), other(file)),
            (format!("{root_hex}:d"), other(directory)),
        ] {
            assert_eq!(ask(&name, any), Some(expected), "{name}");
        }
        let follow = Options { follow_symlinks: true, ..any };
        assert_eq!(ask(&format!("{root_hex}:l"), follow), Some(other(file)));
        assert_eq!(ask(&top_hex, Options::default()), None);
        assert_eq!(ask(&top_hex[..12], Options { hint: Hint::Commit, ..Options::default() }), None);
        assert_eq!(ask(&"1".repeat(compat.hex_len()), any), None);

        let object = odb.read_verified(&other(root)).unwrap().unwrap();
        let ids: Vec<Oid> = tree::entries(&object.data, compat).map(|entry| entry.unwrap().oid).collect();
        assert_eq!(ids, [other(directory), other(link)]);
        let info = Info { kind: ObjectKind::Tree, size: object.data.len() as u64 };
        assert_eq!(odb.info(&other(root)), Ok(Some(info)));
        assert_eq!(odb.storage(&other(root)), odb.storage(&root));
        assert_eq!(odb.with_prefix(&OidPrefix::of(&other(root), 12)), Ok(vec![other(root)]));
        assert_eq!(odb.unique_digits(&other(root), compat.hex_len()), Ok(compat.hex_len()));
        assert_eq!(odb.read(&Oid::null(compat)), Ok(None));
        assert_eq!(odb.translate(&Oid::null(compat), native), Some(Oid::null(native)));

        let plain = Fixture::new("compat-none", native);
        assert!(matches!(plain.odb().read(&other(root)), Err(ReadError::Failed(Error::Fatal(_)))));
    }
}

#[test]
fn a_replacement_is_read_through_either_id() {
    let hashes @ (_, compat) = HASHES[0];
    let fixture = fixture("compat-replace", hashes);
    let (old, new) = (blob(&fixture, "old").unwrap(), blob(&fixture, "new").unwrap());
    fixture.file(&format!("refs/replace/{old}"), format!("{new}\n"));
    let odb = fixture.odb();
    let expected = Object { kind: ObjectKind::Blob, data: b"new".to_vec() };
    assert_eq!(odb.read_verified(&blob_id(compat, "old")), Ok(Some(expected)));
    assert_eq!(odb.replacement(&blob_id(compat, "old")), Ok(blob_id(compat, "new")));
}
