use std::fs;
use std::io::Write as _;
use std::rc::Rc;

use crate::object::hash_object;
use crate::odb::tests::Scratch;
use crate::odb::{Notice, ReadResult};
use crate::packidx;

use super::*;

/// How a test stores one object in a pack.
pub(crate) enum Packed<'a> {
    Plain(ObjectKind, &'a [u8]),
    /// A delta against the entry with this number in the same pack.
    Offset(usize, Vec<u8>),
    Ref(Oid, Vec<u8>),
}

/// A delta that copies all of a base below 128 bytes and then adds `more`.
pub(crate) fn append(base: &[u8], more: &[u8]) -> Vec<u8> {
    let small = |length: usize| u8::try_from(length).ok().filter(|length| *length < 128).unwrap();
    let mut delta = vec![small(base.len()), small(base.len() + more.len()), 0x90, small(base.len())];
    if !more.is_empty() {
        delta.push(small(more.len()));
    }
    delta.extend_from_slice(more);
    delta
}

pub(crate) fn seal(mut body: Vec<u8>, hash: HashKind) -> (Vec<u8>, Oid) {
    let mut hasher = hash.hasher();
    hasher.update(&body);
    let checksum = hasher.finish().unwrap();
    body.extend_from_slice(checksum.as_raw());
    (body, checksum)
}

pub(crate) fn body(entries: &[Packed<'_>]) -> (Vec<u8>, Vec<u64>) {
    let mut out = b"PACK\0\0\0\x02".to_vec();
    out.extend_from_slice(&u32::try_from(entries.len()).unwrap().to_be_bytes());
    let mut offsets: Vec<u64> = Vec::new();
    for entry in entries {
        let start = out.len() as u64;
        let (code, data) = match entry {
            Packed::Plain(ObjectKind::Commit, data) => (1, *data),
            Packed::Plain(ObjectKind::Tree, data) => (2, *data),
            Packed::Plain(ObjectKind::Blob, data) => (3, *data),
            Packed::Plain(ObjectKind::Tag, data) => (4, *data),
            Packed::Offset(_, delta) => (6, &delta[..]),
            Packed::Ref(_, delta) => (7, &delta[..]),
        };
        let mut size = data.len() >> 4;
        let mut byte = code << 4 | u8::try_from(data.len() & 15).unwrap();
        while size > 0 {
            out.push(byte | 0x80);
            byte = u8::try_from(size & 0x7f).unwrap();
            size >>= 7;
        }
        out.push(byte);
        match entry {
            Packed::Plain(..) => {}
            Packed::Offset(base, _) => {
                let distance = start - offsets[*base];
                assert!(distance < 128, "the helper writes one-byte distances");
                out.push(u8::try_from(distance).unwrap());
            }
            Packed::Ref(base, _) => out.extend_from_slice(base.as_raw()),
        }
        let mut writer = zlib::Writer::new(&mut out, -1);
        writer.write_all(data).unwrap();
        writer.finish().unwrap();
        offsets.push(start);
    }
    (out, offsets)
}

/// Writes `pack-<name>.pack` and its index into `directory` and returns the pack's path.
pub(crate) fn write(directory: &Path, name: &str, hash: HashKind, entries: &[(Oid, Packed<'_>)]) -> PathBuf {
    let ids: Vec<Oid> = entries.iter().map(|(oid, _)| *oid).collect();
    let entries: Vec<Packed<'_>> = entries
        .iter()
        .map(|(_, entry)| match entry {
            Packed::Plain(kind, data) => Packed::Plain(*kind, data),
            Packed::Offset(base, delta) => Packed::Offset(*base, delta.clone()),
            Packed::Ref(base, delta) => Packed::Ref(*base, delta.clone()),
        })
        .collect();
    let (body, offsets) = body(&entries);
    let located: Vec<(Oid, u64)> = ids.into_iter().zip(offsets).collect();
    write_raw(directory, name, hash, body, &located)
}

fn write_raw(directory: &Path, name: &str, hash: HashKind, body: Vec<u8>, located: &[(Oid, u64)]) -> PathBuf {
    let (data, checksum) = seal(body, hash);
    let path = directory.join(format!("pack-{name}.pack"));
    fs::write(&path, data).unwrap();
    fs::write(path.with_extension("idx"), packidx::tests::build(hash, 2, located, &checksum)).unwrap();
    path
}

fn open(path: &Path, hash: HashKind) -> Pack {
    let index = PackIndex::open(&path.with_extension("idx"), hash).unwrap();
    Pack::new(path.to_owned(), index, Notices::default())
}

fn blob(hash: HashKind, data: &[u8]) -> Oid {
    hash_object(hash, ObjectKind::Blob, data).unwrap()
}

fn nowhere(_: &Oid) -> ReadResult<Option<Object>> {
    Ok(None)
}

fn read(pack: &Pack, oid: &Oid) -> ReadResult<Object> {
    pack.read(pack.index().find(oid).unwrap(), &nowhere)
}

fn errors(pack: &Pack) -> String {
    let texts = pack.notices.take().into_iter().map(|notice| match notice {
        Notice::Error(text) => String::from_utf8(text).unwrap(),
        other => panic!("{other:?}"),
    });
    texts.collect::<Vec<_>>().join("\n")
}

#[test]
fn plain_entries_and_both_delta_kinds_read_back() {
    for hash in [HashKind::Sha1, HashKind::Sha256] {
        let scratch = Scratch::new("pack-read");
        let texts = [&b"base text"[..], b"base text, more", b"base text, more, most"];
        let ids = texts.map(|text| blob(hash, text));
        let tree = hash_object(hash, ObjectKind::Tree, b"").unwrap();
        let path = write(scratch.path(), "a", hash, &[
            (ids[0], Packed::Plain(ObjectKind::Blob, texts[0])),
            (ids[1], Packed::Offset(0, append(texts[0], b", more"))),
            (tree, Packed::Plain(ObjectKind::Tree, b"")),
            (ids[2], Packed::Ref(ids[1], append(texts[1], b", most"))),
        ]);
        let pack = open(&path, hash);
        let at = |oid: &Oid| pack.index().find(oid).unwrap();
        for (oid, text) in ids.iter().zip(texts) {
            assert_eq!(read(&pack, oid), Ok(Object { kind: ObjectKind::Blob, data: text.to_vec() }));
            let info = Info { kind: ObjectKind::Blob, size: text.len() as u64 };
            assert_eq!(pack.info(at(oid), &nowhere), Ok(info));
        }
        assert_eq!(read(&pack, &tree), Ok(Object { kind: ObjectKind::Tree, data: Vec::new() }));
        let bases = [ids[0], ids[1], ids[2], tree].map(|oid| pack.storage(at(&oid)).unwrap().delta_base);
        assert_eq!(bases, [None, Some(ids[0]), Some(ids[1]), None]);
        let stored: u64 = [ids[0], ids[1], ids[2], tree].iter().map(|oid| pack.storage(at(oid)).unwrap().size).sum();
        let length = fs::metadata(&path).unwrap().len();
        assert_eq!(stored, length - (HEADER + hash.raw_len()) as u64);
        assert!(pack.read(4, &nowhere).is_err());
        assert_eq!(errors(&pack), "");
    }
}

#[test]
fn a_pack_cut_at_any_length_never_gives_wrong_content() {
    let hash = HashKind::Sha1;
    let scratch = Scratch::new("pack-cut");
    let (base, text) = (&b"base text"[..], &b"base text, more"[..]);
    let (first, second) = (blob(hash, base), blob(hash, text));
    let (whole, offsets) =
        body(&[Packed::Plain(ObjectKind::Blob, base), Packed::Offset(0, append(base, b", more"))]);
    let located = [(first, offsets[0]), (second, offsets[1])];
    for length in HEADER..whole.len() {
        let pack = open(&write_raw(scratch.path(), "cut", hash, whole[..length].to_vec(), &located), hash);
        let reported = |oid: &Oid| match read(&pack, oid) {
            Err(ReadError::Corrupt(_)) => !errors(&pack).is_empty(),
            Err(ReadError::Failed(Error::Fatal(_))) => true,
            _ => false,
        };
        assert!(reported(&second), "{length}");
        if length < usize::try_from(offsets[1]).unwrap() {
            assert!(reported(&first), "{length}");
        }
    }
}

#[test]
fn crc_verification_rejects_an_entry_whose_recorded_crc_differs() {
    let hash = HashKind::Sha1;
    let scratch = Scratch::new("pack-crc");
    let oid = blob(hash, b"base text");
    let path = write(scratch.path(), "crc", hash, &[(oid, Packed::Plain(ObjectKind::Blob, b"base text"))]);
    let mut index = fs::read(path.with_extension("idx")).unwrap();
    let crc_at = 8 + 256 * 4 + hash.raw_len();
    index[crc_at] ^= 0xff;
    fs::write(path.with_extension("idx"), index).unwrap();
    let pack = open(&path, hash);
    let position = pack.index().find(&oid).unwrap();
    assert!(pack.info(position, &nowhere).is_ok());
    assert!(pack.read(position, &nowhere).is_ok());
    pack.check_packed_crc();
    assert!(matches!(pack.read(position, &nowhere), Err(ReadError::Corrupt(_))));
    assert_eq!(errors(&pack), format!("bad packed object CRC for {oid}"));
}

#[test]
fn offsets_outside_the_pack_are_errors() {
    let hash = HashKind::Sha1;
    let scratch = Scratch::new("pack-offsets");
    let (oid, other) = (blob(hash, b"x"), blob(hash, b"y"));
    for offset in [0, 11, 5000, 1 << 40, u64::MAX] {
        let (body, offsets) =
            body(&[Packed::Plain(ObjectKind::Blob, b"y"), Packed::Plain(ObjectKind::Blob, b"x")]);
        let located = [(other, offsets[0]), (oid, offset)];
        let pack = open(&write_raw(scratch.path(), "off", hash, body, &located), hash);
        let position = pack.index().find(&oid).unwrap();
        let problems = [
            read(&pack, &oid).unwrap_err(),
            pack.info(position, &nowhere).unwrap_err(),
            pack.storage(position).unwrap_err(),
        ];
        if offset < HEADER as u64 {
            assert!(problems.iter().all(|problem| matches!(problem, ReadError::Corrupt(_))), "{offset}");
            assert!(errors(&pack).starts_with("bad object header"), "{offset}");
        } else {
            let beyond = Error::fatal("offset beyond end of packfile (truncated pack?)");
            assert_eq!(problems, [(); 3].map(|()| ReadError::Failed(beyond.clone())), "{offset}");
            assert_eq!(errors(&pack), "", "{offset}");
        }
    }
}

#[test]
fn delta_cycles_end_with_an_error() {
    for hash in [HashKind::Sha1, HashKind::Sha256] {
        let scratch = Scratch::new("pack-cycle");
        let [a, b, c] = [&b"a"[..], b"b", b"c"].map(|text| blob(hash, text));
        let path = write(scratch.path(), "loop", hash, &[
            (a, Packed::Ref(b, append(b"x", b""))),
            (b, Packed::Ref(a, append(b"x", b""))),
            (c, Packed::Ref(a, append(b"x", b""))),
        ]);
        for oid in [a, b, c] {
            let pack = open(&path, hash);
            assert!(matches!(read(&pack, &oid), Err(ReadError::Corrupt(_))));
            assert!(errors(&pack).contains("loops in"));
            let pack = open(&path, hash);
            assert!(matches!(pack.info(pack.index().find(&oid).unwrap(), &nowhere), Err(ReadError::Corrupt(_))));
        }
    }
}

#[test]
fn a_missing_or_damaged_base_is_taken_from_elsewhere() {
    let hash = HashKind::Sha1;
    let scratch = Scratch::new("pack-recover");
    let (base, text) = (&b"base text"[..], &b"base text, more"[..]);
    let (first, second) = (blob(hash, base), blob(hash, text));
    let (mut damaged, offsets) =
        body(&[Packed::Plain(ObjectKind::Blob, base), Packed::Offset(0, append(base, b", more"))]);
    damaged[usize::try_from(offsets[0]).unwrap() + 3] ^= 0xff;
    let located = [(first, offsets[0]), (second, offsets[1])];
    let path = write_raw(scratch.path(), "bad", hash, damaged, &located);
    let asked = Rc::new(RefCell::new(Vec::new()));
    let elsewhere = |oid: &Oid| {
        asked.borrow_mut().push(*oid);
        Ok(Some(Object { kind: ObjectKind::Blob, data: base.to_vec() }))
    };
    let pack = open(&path, hash);
    let found = pack.read(pack.index().find(&second).unwrap(), &elsewhere);
    assert_eq!(found, Ok(Object { kind: ObjectKind::Blob, data: text.to_vec() }));
    assert_eq!(*asked.borrow(), [first]);
    assert!(errors(&pack).contains(&format!("failed to read delta base object {first}")));

    let pack = open(&path, hash);
    assert!(matches!(read(&pack, &second), Err(ReadError::Corrupt(_))));
    assert!(errors(&pack).contains(&format!("failed to read delta base object {first}")));
    assert!(matches!(read(&pack, &first), Err(ReadError::Corrupt(_))));
    assert_eq!(errors(&pack), "", "a known problem is not reported again");

    let refusal = ReadError::Failed(Error::unsupported("another place"));
    let refuse = |_: &Oid| Err(refusal.clone());
    let pack = open(&path, hash);
    assert_eq!(pack.read(pack.index().find(&second).unwrap(), &refuse), Err(refusal.clone()));
}

#[test]
fn the_nearest_copy_on_a_damaged_chain_is_used() {
    let hash = HashKind::Sha1;
    let scratch = Scratch::new("pack-climb");
    let texts = [&b"base text"[..], b"base text, more", b"base text, more, most"];
    let ids = texts.map(|text| blob(hash, text));
    let (whole, offsets) = body(&[
        Packed::Plain(ObjectKind::Blob, texts[0]),
        Packed::Offset(0, append(texts[0], b", more")),
        Packed::Offset(1, append(texts[1], b", most")),
    ]);
    let located: Vec<_> = ids.into_iter().zip(offsets.iter().copied()).collect();
    let middle = |oid: &Oid| {
        Ok((*oid == ids[1]).then(|| Object { kind: ObjectKind::Blob, data: texts[1].to_vec() }))
    };
    for damaged in [0, 1] {
        let mut data = whole.clone();
        let at = usize::try_from(offsets[damaged]).unwrap();
        data[at] &= 0x8f;
        let path = write_raw(scratch.path(), "climb", hash, data, &located);
        let pack = open(&path, hash);
        let top = pack.index().find(&ids[2]).unwrap();
        let info = Info { kind: ObjectKind::Blob, size: texts[2].len() as u64 };
        assert_eq!(pack.info(top, &middle), Ok(info), "{damaged}");
        let pack = open(&path, hash);
        let object = Object { kind: ObjectKind::Blob, data: texts[2].to_vec() };
        assert_eq!(pack.read(top, &middle), Ok(object), "{damaged}");
        assert!(matches!(open(&path, hash).read(top, &nowhere), Err(ReadError::Corrupt(_))), "{damaged}");
    }
}

#[test]
fn a_pack_that_does_not_belong_to_its_index_is_not_read() {
    let hash = HashKind::Sha1;
    let scratch = Scratch::new("pack-header");
    let oid = blob(hash, b"x");
    let (good, offsets) = body(&[Packed::Plain(ObjectKind::Blob, b"x")]);
    let changed = |at: usize, byte: u8| {
        let mut body = good.clone();
        body[at] = byte;
        body
    };
    for (body, expected) in [
        (changed(0, b'Q'), "is not a GIT packfile"),
        (changed(7, 4), "is version 4 and not supported"),
        (changed(11, 2), "claims to have 2 objects while index indicates 1 objects"),
    ] {
        let pack = open(&write_raw(scratch.path(), "bad", hash, body, &[(oid, offsets[0])]), hash);
        assert!(pack.check().is_err());
        assert!(matches!(read(&pack, &oid), Err(ReadError::Corrupt(_))));
        assert!(errors(&pack).contains(expected), "{expected}");
    }
    let path = write_raw(scratch.path(), "bad", hash, good, &[(oid, offsets[0])]);
    let mut data = fs::read(&path).unwrap();
    *data.last_mut().unwrap() ^= 1;
    fs::write(&path, data).unwrap();
    let pack = open(&path, hash);
    assert!(read(&pack, &oid).is_err());
    assert!(errors(&pack).ends_with("does not match index"));
    fs::write(&path, b"PACK").unwrap();
    let pack = open(&path, hash);
    assert!(read(&pack, &oid).is_err());
    assert!(errors(&pack).ends_with("is far too short to be a packfile"));
}

#[test]
fn entry_headers_are_decoded_or_refused() {
    let hash = HashKind::Sha1;
    let entry = parse_entry(&[0xb5, 0x02], 12, hash).unwrap();
    assert_eq!(entry, Entry { kind: EntryKind::Object(ObjectKind::Blob), size: 0x25, data: 14 });
    let entry = parse_entry(&[0x61, 0x80, 0x00], 1000, hash).unwrap();
    assert_eq!(entry, Entry { kind: EntryKind::OffsetDelta { base: 872 }, size: 1, data: 1003 });
    let bad: [&[u8]; 9] = [
        b"",
        &[0x80],
        &[0xff; 40],
        &[0x01],
        &[0x51],
        &[0x61],
        &[0x61, 0],
        &[0x61, 100],
        &[0x71, 1, 2, 3],
    ];
    for bytes in bad {
        assert!(parse_entry(bytes, 100, hash).is_err(), "{bytes:?}");
    }
}

#[test]
fn inflate_problems_read_like_upstream() {
    let failure = |stream: &[u8]| {
        let mut out = Vec::new();
        inflate_error(&zlib::Reader::new(stream).read_to_end(&mut out).unwrap_err())
    };
    let needs_dictionary = failure(&[0x78, 0xbb, 0, 0, 0, 1, 0]);
    assert_eq!(needs_dictionary, Error::failed("inflate: needs dictionary (need dictionary)"));
    let Error::Failed { message, .. } = failure(b"not zlib") else { panic!("a stream error is not fatal") };
    assert!(message.starts_with(b"inflate: data stream error ("));
    assert_eq!(failure(&[0x78]), Error::failed("inflate: stream ends too early"));
}

#[test]
fn a_header_from_an_option_needs_two_numbers() {
    assert_eq!(header_from_option(b"2,3").unwrap(), b"PACK\0\0\0\x02\0\0\0\x03");
    for bad in ["2", "2,3x", "x,3", ""] {
        assert_eq!(header_from_option(bad.as_bytes()), None, "{bad}");
    }
}
