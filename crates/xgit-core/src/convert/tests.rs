use std::fs;
use std::path::PathBuf;

use super::*;
use crate::index::Index;
use crate::index::tests::Builder;
use crate::object::{self, ObjectKind};
use crate::odb::Notice;
use crate::odb::tests::Fixture;
use crate::oid::Oid;
use crate::tree::Mode;

struct World {
    fixture: Fixture,
    notices: Notices,
    converter: Converter,
}

impl World {
    fn new(name: &str, config: &str, attributes: &str) -> Self {
        Self::with_hash(name, config, attributes, HashKind::Sha1)
    }

    fn with_hash(name: &str, config: &str, attributes: &str, hash: HashKind) -> Self {
        let mut fixture = Fixture::new(&format!("convert-{name}"), hash);
        fixture.configure(config);
        fixture.environment.set("PATH", std::env::var_os("PATH").unwrap());
        fixture.environment.set("GIT_ATTR_NOSYSTEM", "1");
        fs::write(fixture.root().join(".gitattributes"), attributes).unwrap();
        let notices = Notices::default();
        let repository = &fixture.repository;
        let converter = Converter::load(&fixture.environment, &repository.config, Some(repository), &notices);
        Self { converter: converter.unwrap(), fixture, notices }
    }

    fn sources(&self) -> Sources<'_> {
        Sources { repository: Some(&self.fixture.repository), ..Sources::default() }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.fixture.root().join(name)
    }

    fn clean(&self, path: &[u8], data: &[u8]) -> Result<Vec<u8>> {
        self.converter.convert_to_git(self.sources(), path, data.to_vec(), Storage::HashOnly)
    }

    fn store(&self, path: &[u8], data: &[u8]) -> Result<Vec<u8>> {
        self.converter.convert_to_git(self.sources(), path, data.to_vec(), Storage::Write)
    }

    fn smudge(&self, path: &[u8], data: &[u8]) -> Result<Vec<u8>> {
        self.converter.convert_to_worktree(self.sources(), path, data.to_vec(), &CheckoutMetadata::default())
    }

    fn notices(&self) -> String {
        let mut out = Vec::new();
        self.notices.write_to(&mut out).unwrap();
        String::from_utf8(out).unwrap()
    }
}

#[test]
fn attributes_choose_line_endings_in_both_directions() {
    let world = World::new(
        "crlf",
        "[core]\nautocrlf=true",
        "file0 -crlf\nfile1 crlf\n*.lf text eol=lf\n*.cr text eol=crlf\n*.in crlf=input\n",
    );
    let raw = b"foo\r\n";
    assert_eq!(world.clean(b"file0", raw).unwrap(), raw);
    assert_eq!(world.clean(b"subdir/../file1", raw).unwrap(), b"foo\n");
    for (path, file) in [("file1", &raw[..]), ("x.cr", raw), ("x.lf", b"foo\n"), ("x.in", b"foo\n"), ("x", raw)] {
        assert_eq!(world.clean(path.as_bytes(), raw).unwrap(), b"foo\n", "{path}");
        assert_eq!(world.smudge(path.as_bytes(), b"foo\n").unwrap(), file, "{path}");
    }
    assert_eq!(world.smudge(b"file0", b"foo\n").unwrap(), b"foo\n");
    // Guessed text is left alone if it is binary or has mixed line endings.
    assert_eq!(world.clean(b"x", b"a\0\r\n").unwrap(), b"a\0\r\n");
    assert_eq!(world.smudge(b"x", b"a\nb\r\n").unwrap(), b"a\nb\r\n");
    assert_eq!(world.smudge(b"file1", b"a\nb\r\n").unwrap(), b"a\r\nb\r\n");
}

#[test]
fn safecrlf_warns_only_when_writing_objects_and_dies_when_configured() {
    let world = World::new("safecrlf", "[core]\nautocrlf=input", "*.cr eol=crlf");
    assert_eq!(world.clean(b"plain", b"line\r\n").unwrap(), b"line\n");
    assert_eq!(world.notices(), "");
    assert_eq!(world.store(b"plain", b"line\r\n").unwrap(), b"line\n");
    assert_eq!(world.store(b"a.cr", b"line\n").unwrap(), b"line\n");
    assert_eq!(
        world.notices(),
        "warning: in the working copy of 'plain', CRLF will be replaced by LF the next time Git touches it\n\
         warning: in the working copy of 'a.cr', LF will be replaced by CRLF the next time Git touches it\n"
    );
    let strict = World::new("safecrlf-die", "[core]\nautocrlf=input\nsafecrlf=true", "");
    let refusal = Error::fatal("CRLF would be replaced by LF in plain");
    assert_eq!(strict.store(b"plain", b"line\r\n"), Err(refusal));
}

#[test]
fn guessed_text_keeps_crlf_that_its_blob_already_has() {
    let world = World::new("staged", "[core]\nautocrlf=input", "*.txt text\n");
    let hash = world.fixture.hash();
    let odb = world.fixture.odb();
    let text = world.fixture.put(ObjectKind::Blob, b"line\r\n");
    let binary = world.fixture.put(ObjectKind::Blob, b"\0\r\n");
    let missing = Oid::from_raw(hash, &vec![3; hash.raw_len()]).unwrap();
    let data = Builder::new(2, hash)
        .add("a.txt", 0, Mode::FILE, text)
        .add("binary", 0, Mode::FILE, binary)
        .add("merge", 1, Mode::FILE, binary)
        .add("merge", 2, Mode::FILE, text)
        .add("missing", 0, Mode::FILE, missing)
        .add("module", 0, Mode::GITLINK, text)
        .add("same", 0, Mode::FILE, text)
        .add("theirs", 3, Mode::FILE, text)
        .build();
    let index = Index::parse(std::path::Path::new("index"), &data, hash, &world.notices).unwrap();
    let staged = Staged { index: &index, odb: &odb };
    let sources = Sources { index: Some(&index), odb: Some(&odb), ..world.sources() };
    for (path, has_crlf) in [
        ("a.txt", true),
        ("binary", false),
        ("merge", true),
        ("missing", false),
        ("module", false),
        ("new", false),
        ("same", true),
        ("theirs", false),
    ] {
        assert_eq!(staged.has_crlf(path.as_bytes()), Ok(has_crlf), "{path}");
        let data = world.converter.convert_to_git(sources, path.as_bytes(), b"x\r\n".to_vec(), Storage::Write);
        let keeps = has_crlf && path != "a.txt";
        assert_eq!(data.unwrap(), if keeps { &b"x\r\n"[..] } else { b"x\n" }, "{path}");
        assert_eq!(world.notices().is_empty(), keeps, "{path}");
    }
}

#[test]
fn a_path_would_be_converted_if_anything_applies_to_it() {
    let world = World::new(
        "would",
        "[filter \"empty\"]\nunknown=1",
        "*.f filter=empty\n*.g filter=none\n*.i ident\n*.e working-tree-encoding=UTF-16\n\
         *.u working-tree-encoding=utf8\n*.t text\n*.b -text\n*.s working-tree-encoding\n",
    );
    let would = |path: &str| world.converter.would_convert_to_git(world.sources(), path.as_bytes());
    for path in ["a.f", "a.i", "a.e", "a.t"] {
        assert_eq!(would(path), Ok(true), "{path}");
    }
    for path in ["a", "a.g", "a.u", "a.b"] {
        assert_eq!(would(path), Ok(false), "{path}");
    }
    assert_eq!(would("a.s"), Err(Error::fatal("true/false are no valid working-tree-encodings")));
    let guessed = World::new("would-auto", "[core]\nautocrlf=true", "");
    assert_eq!(guessed.converter.would_convert_to_git(guessed.sources(), b"a"), Ok(true));
}

#[test]
fn ident_collapses_and_expands_in_both_directions() {
    for hash in [HashKind::Sha1, HashKind::Sha256] {
        let world = World::with_hash("ident", "", "*.i ident\n", hash);
        let id = |data: &[u8]| object::hash_object(hash, ObjectKind::Blob, data).unwrap();
        let expanded = format!("head\n$Id: {} $\ntail\n", id(b"x"));
        assert_eq!(world.clean(b"a.i", expanded.as_bytes()).unwrap(), b"head\n$Id$\ntail\n");
        for same in [&b"$Id: a\nb $"[..], b"$Id", b"$Id:", b"$Id: a", b"$ID: a $"] {
            assert_eq!(world.clean(b"a.i", same).unwrap(), same);
            assert_eq!(world.smudge(b"a.i", same).unwrap(), same);
        }
        for (before, after) in [("head\n$", "$\ntail\n"), ("$", "$$"), ("$$", "$")] {
            for keyword in ["Id", "Id:", "Id: 0123456789 ", "Id:x"] {
                let blob = format!("{before}{keyword}{after}");
                let file = format!("{before}Id: {} {after}", id(blob.as_bytes()));
                assert_eq!(world.smudge(b"a.i", blob.as_bytes()).unwrap(), file.into_bytes(), "{blob}");
            }
        }
        let foreign = b"$Id: file.c 1.2 author $\n";
        assert_eq!(world.smudge(b"a.i", foreign).unwrap(), foreign);
        assert_eq!(world.smudge(b"plain", b"$Id$\n").unwrap(), b"$Id$\n");
    }
}

#[test]
fn encodings_convert_both_ways() {
    let world = World::new(
        "encoding",
        "",
        "*.u16lebom text working-tree-encoding=UTF-16LE-BOM\n\
         *.u16be text working-tree-encoding=UTF-16BE\n\
         *.u16bebom text working-tree-encoding=UTF-16BE-BOM\n\
         *.u16bare text working-tree-encoding=UTF-16\n\
         *.u32 text working-tree-encoding=UTF-32\n\
         *.u32be text working-tree-encoding=UTF-32BE\n\
         *.latin text working-tree-encoding=ISO-8859-1\n\
         *.latin-1 text working-tree-encoding=latin-1\n\
         *.sjis text working-tree-encoding=SHIFT-JIS\n\
         *.unset -working-tree-encoding\n",
    );
    for (path, file, text) in [
        ("f.u16lebom", &b"\xff\xfeh\0i\0"[..], "hi"),
        ("f.u16be", b"\0h\0i", "hi"),
        ("f.u32be", b"\0\0\0h\0\0\0i", "hi"),
        ("f.latin", b"\xe9", "\u{e9}"),
        ("f.latin-1", b"\xe9", "\u{e9}"),
        ("f.sjis", b"\x83\x65", "\u{30c6}"),
        ("f.unset", b"hi", "hi"),
        ("f.u16be", b"", ""),
    ] {
        assert_eq!(world.store(path.as_bytes(), file).unwrap(), text.as_bytes(), "{path}");
        assert_eq!(world.smudge(path.as_bytes(), text.as_bytes()).unwrap(), file, "{path}");
    }
    assert_eq!(world.store(b"f.u16bare", b"\xff\xfeh\0i\0").unwrap(), b"hi");
    // Upstream knows this name only for the way out.
    let big_endian = b"\xfe\xff\0h\0i";
    assert_eq!(world.smudge(b"f.u16bebom", b"hi").unwrap(), big_endian);
    let refusal = Error::fatal("failed to encode 'f.u16bebom' from UTF-16BE-BOM to UTF-8");
    assert_eq!(world.store(b"f.u16bebom", big_endian), Err(refusal));
    assert_eq!(world.store(b"f.u32", b"\xff\xfe\0\0h\0\0\0i\0\0\0").unwrap(), b"hi");
    let is_big_endian = cfg!(any(target_vendor = "apple", target_env = "musl"));
    let utf16: &[u8] = if is_big_endian { b"\xfe\xff\0h\0i" } else { b"\xff\xfeh\0i\0" };
    assert_eq!(world.smudge(b"f.u16bare", b"hi").unwrap(), utf16);
    let utf32: &[u8] =
        if is_big_endian { b"\0\0\xfe\xff\0\0\0h\0\0\0i" } else { b"\xff\xfe\0\0h\0\0\0i\0\0\0" };
    assert_eq!(world.smudge(b"f.u32", b"hi").unwrap(), utf32);
    assert_eq!(world.notices(), "");
}

#[test]
fn encoding_errors_are_fatal_only_when_writing_objects() {
    let world = World::new(
        "encoding-errors",
        "",
        "*.u16be working-tree-encoding=UTF-16BE\n*.u16 working-tree-encoding=utf16\n\
         *.latin working-tree-encoding=ISO-8859-1\n*.garbage working-tree-encoding=garbage\n\
         *.set working-tree-encoding\n",
    );
    let prohibited = b"\xfe\xff\0h\0i";
    let hint = "hint: The file 'f.u16be' contains a byte order mark (BOM). Please use UTF-16 as working-tree-encoding.\n";
    let refusal = Error::fatal("BOM is prohibited in 'f.u16be' if encoded as UTF-16BE");
    assert_eq!(world.store(b"f.u16be", prohibited), Err(refusal));
    assert_eq!(world.notices(), hint);
    assert_eq!(world.clean(b"f.u16be", prohibited).unwrap(), prohibited);
    let error = "error: BOM is prohibited in 'f.u16be' if encoded as UTF-16BE\n";
    assert_eq!(world.notices(), format!("{hint}{error}"));

    let refusal = Error::fatal("BOM is required in 'f.u16' if encoded as utf16");
    assert_eq!(world.store(b"f.u16", b"\0h\0i"), Err(refusal));
    assert_eq!(
        world.notices(),
        "hint: The file 'f.u16' is missing a byte order mark (BOM). Please use UTF-16BE or UTF-16LE \
         (depending on the byte order) as working-tree-encoding.\n"
    );

    let refusal = Error::fatal("failed to encode 'f.garbage' from garbage to UTF-8");
    assert_eq!(world.store(b"f.garbage", b"x"), Err(refusal));
    assert_eq!(world.notices(), "");
    assert_eq!(world.clean(b"f.garbage", b"x").unwrap(), b"x");
    assert_eq!(world.notices(), "error: failed to encode 'f.garbage' from garbage to UTF-8\n");
    assert_eq!(world.smudge(b"f.latin", b"\xff").unwrap(), b"\xff");
    assert_eq!(world.notices(), "error: failed to encode 'f.latin' from UTF-8 to ISO-8859-1\n");
    let refusal = Error::fatal("true/false are no valid working-tree-encodings");
    assert_eq!(world.store(b"f.set", b"x"), Err(refusal));
}

#[test]
fn filters_run_in_the_worktree_with_the_quoted_path() {
    let world = World::new(
        "filter",
        "[filter \"rot13\"]\nclean = tr a-z n-za-m\nsmudge = tr a-z n-za-m\n\
         [filter \"argc\"]\nsmudge = sh ./argc.sh %f 100%% %d\n",
        "*.t filter=rot13\n*.argc filter=argc\n",
    );
    assert_eq!(world.clean(b"a.t", b"hello").unwrap(), b"uryyb");
    assert_eq!(world.smudge(b"a.t", b"uryyb").unwrap(), b"hello");
    fs::write(world.path("argc.sh"), "printf '%s' \"$#\"\nprintf ' [%s]' \"$@\"\n").unwrap();
    let path = "name  with 'sq' and $x.argc";
    assert_eq!(world.smudge(path.as_bytes(), b"").unwrap(), format!("3 [{path}] [100%] [%d]").into_bytes());
    assert_eq!(world.notices(), "");
}

#[test]
fn a_required_filter_must_exist_and_succeed() {
    let world = World::new(
        "required",
        "[filter \"smudge\"]\nsmudge = cat\nrequired\n[filter \"clean\"]\nclean = cat\nrequired = true\n\
         [filter \"fail\"]\nclean = false\nsmudge = exit 3\nrequired = true\n",
        "*.s filter=smudge\n*.c filter=clean\n*.f filter=fail\n",
    );
    assert_eq!(world.store(b"a.s", b"test"), Err(Error::fatal("a.s: clean filter 'smudge' failed")));
    assert_eq!(world.smudge(b"a.c", b"test"), Err(Error::fatal("a.c: smudge filter clean failed")));
    assert_eq!(world.notices(), "");
    assert_eq!(world.store(b"a.f", b"test"), Err(Error::fatal("a.f: clean filter 'fail' failed")));
    assert_eq!(world.notices(), "error: external filter 'false' failed 1\nerror: external filter 'false' failed\n");
    assert_eq!(world.smudge(b"a.f", b"test"), Err(Error::fatal("a.f: smudge filter fail failed")));
    assert_eq!(world.notices(), "error: external filter 'exit 3' failed 3\nerror: external filter 'exit 3' failed\n");
}

#[test]
fn an_optional_filter_may_fail_ignore_its_input_or_be_empty() {
    let world = World::new(
        "optional",
        "[filter \"epipe\"]\nclean = echo xyzzy\n\
         [filter \"disable\"]\nclean = false\nsmudge = false\nclean =\nsmudge =\n\
         [filter \"missing\"]\nclean = no-such-program-xgit\n",
        "big filter=epipe\n*.disable filter=disable\n*.m filter=missing\n",
    );
    assert_eq!(world.clean(b"big", &vec![b'a'; 128 * 1024 + 1]).unwrap(), b"xyzzy\n");
    assert_eq!(world.store(b"x.disable", b"test").unwrap(), b"test");
    assert_eq!(world.smudge(b"x.disable", b"test").unwrap(), b"test");
    assert_eq!(world.notices(), "");
    assert_eq!(world.clean(b"a.m", b"test").unwrap(), b"test");
    assert_eq!(
        world.notices(),
        "error: cannot run no-such-program-xgit: No such file or directory\n\
         error: cannot fork to run external filter 'no-such-program-xgit'\n\
         error: external filter 'no-such-program-xgit' failed\n"
    );
}

#[test]
fn a_malformed_driver_fails_any_conversion() {
    let world = World::new("malformed", "[filter \"a\"]\nclean", "");
    let refusal = world.clean(b"unrelated", b"x").unwrap_err();
    let config = world.path(".git/config");
    let message = format!(
        "missing value for 'filter.a.clean'\n\
         fatal: bad config variable 'filter.a.clean' in file '{}' at line 2",
        config.display()
    );
    assert_eq!(refusal, Error::Failed { message: message.into_bytes(), status: 128 });
}

const PROCESS_FILTER: &str = r#"#!/bin/sh
pkt_header() {
  h=$(dd bs=1 count=4 2>/dev/null)
  if [ ${#h} -lt 4 ]; then return 1; fi
  if [ "$h" = "0000" ]; then return 2; fi
  LEN=$(printf '%d' "0x$h")
  LEN=$((LEN - 4))
  return 0
}
pkt_line() {
  s=$1
  n=$((${#s} + 5))
  printf '%04x%s\n' "$n" "$s"
}
pkt_flush() { printf '0000'; }
read_line() {
  pkt_header
  rc=$?
  if [ $rc -ne 0 ]; then return $rc; fi
  LINE=$(dd bs=1 count=$LEN 2>/dev/null | tr -d '\n')
  return 0
}
printf 'START\n' >> starts.log
pkt_line 'git-filter-server'
pkt_line 'version=2'
pkt_flush
while :; do
  read_line
  rc=$?
  if [ $rc -eq 2 ]; then break; fi
  if [ $rc -eq 1 ]; then exit 0; fi
done
pkt_line 'capability=clean'
pkt_line 'capability=smudge'
pkt_line 'capability=delay'
pkt_flush
while :; do
  read_line
  rc=$?
  if [ $rc -eq 1 ]; then exit 0; fi
  if [ $rc -eq 2 ]; then continue; fi
  case "$LINE" in
    command=*) cmd=${LINE#command=} ;;
    *) continue ;;
  esac
  if [ "$cmd" = "list_available_blobs" ]; then
    pkt_header
    if [ -f .delay.out ] && [ -f .delay.path ]; then
      p=$(cat .delay.path)
      pkt_line "pathname=$p"
    fi
    pkt_flush
    pkt_line 'status=success'
    pkt_flush
    continue
  fi
  pathname=""; ref=""; treeish=""; blob=""; can=""
  while :; do
    read_line
    rc=$?
    if [ $rc -eq 2 ]; then break; fi
    if [ $rc -eq 1 ]; then exit 0; fi
    case "$LINE" in
      pathname=*) pathname=${LINE#pathname=} ;;
      ref=*) ref=${LINE#ref=} ;;
      treeish=*) treeish=${LINE#treeish=} ;;
      blob=*) blob=${LINE#blob=} ;;
      can-delay=*) can=${LINE#can-delay=} ;;
    esac
  done
  printf '%s %s ref=%s treeish=%s blob=%s can=%s\n' "$cmd" "$pathname" "$ref" "$treeish" "$blob" "$can" >> headers.log
  : > .filter.in
  while pkt_header; do
    dd bs=1 count=$LEN >> .filter.in 2>/dev/null
  done
  case "$pathname" in
    *-crash.txt) exit 1 ;;
    *-err.txt)
      pkt_line 'status=error'
      pkt_flush
      continue
      ;;
    *-abort.txt)
      pkt_line 'status=abort'
      pkt_flush
      continue
      ;;
  esac
  if [ "$cmd" = "smudge" ] && [ "$can" = "1" ] && [ ! -f .delay.out ]; then
    tr 'abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ' 'nopqrstuvwxyzabcdefghijklmNOPQRSTUVWXYZABCDEFGHIJKLM' < .filter.in > .delay.out
    printf '%s' "$pathname" > .delay.path
    pkt_line 'status=delayed'
    pkt_flush
    continue
  fi
  if [ "$cmd" = "smudge" ] && [ -f .delay.out ] && [ -f .delay.path ] && [ "$pathname" = "$(cat .delay.path)" ]; then
    cp .delay.out .filter.out
    rm -f .delay.out .delay.path
  else
    tr 'abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ' 'nopqrstuvwxyzabcdefghijklmNOPQRSTUVWXYZABCDEFGHIJKLM' < .filter.in > .filter.out
  fi
  pkt_line 'status=success'
  pkt_flush
  size=$(wc -c < .filter.out | tr -d ' ')
  offset=0
  while [ "$offset" -lt "$size" ]; do
    rem=$((size - offset))
    chunk=$rem
    if [ "$chunk" -gt 60000 ]; then chunk=60000; fi
    printf '%04x' $((chunk + 4))
    dd if=.filter.out bs=1 skip=$offset count=$chunk 2>/dev/null
    offset=$((offset + chunk))
  done
  pkt_flush
  pkt_flush
done
"#;

const PROCESS_COMMAND: &str = "sh ./filter.sh";

fn process_world(name: &str, settings: &str) -> World {
    let config = format!("[filter \"protocol\"]\nprocess = {PROCESS_COMMAND}\n{settings}");
    let world = World::new(name, &config, "*.txt filter=protocol\n");
    fs::write(world.path("filter.sh"), PROCESS_FILTER).unwrap();
    world
}

impl World {
    fn last_request(&self) -> String {
        let log = fs::read_to_string(self.path("headers.log")).unwrap();
        log.lines().last().unwrap().to_owned()
    }

    fn starts(&self) -> usize {
        fs::read_to_string(self.path("starts.log")).unwrap().lines().count()
    }
}

#[test]
fn a_process_converts_many_files_and_is_told_about_them() {
    let world = process_world("process", "required = true");
    assert_eq!(world.clean(b"hello.txt", b"hello").unwrap(), b"uryyb");
    assert_eq!(world.last_request(), "clean hello.txt ref= treeish= blob= can=");
    let oid = |data: &[u8]| object::hash_object(HashKind::Sha1, ObjectKind::Blob, data).unwrap();
    let (treeish, blob) = (oid(b"tree"), oid(b"uryyb"));
    let metadata = CheckoutMetadata {
        ref_name: Some(b"refs/heads/main".to_vec()),
        treeish: Some(treeish),
        blob: Some(blob),
    };
    let smudged = world.converter.convert_to_worktree(world.sources(), b"hello.txt", b"uryyb".to_vec(), &metadata);
    assert_eq!(smudged.unwrap(), b"hello");
    let request = format!("smudge hello.txt ref=refs/heads/main treeish={treeish} blob={blob} can=");
    assert_eq!(world.last_request(), request);
    let null = CheckoutMetadata { blob: Some(Oid::null(HashKind::Sha1)), ..CheckoutMetadata::default() };
    world.converter.convert_to_worktree(world.sources(), b"hello.txt", b"uryyb".to_vec(), &null).unwrap();
    assert_eq!(world.last_request(), "smudge hello.txt ref= treeish= blob= can=");
    assert_eq!(world.clean(b"big.txt", &vec![b'a'; 70000]).unwrap(), vec![b'n'; 70000]);
    assert_eq!(world.starts(), 1);
    assert_eq!(world.notices(), "");
}

#[test]
fn a_process_may_reject_a_file_give_up_or_crash() {
    let world = process_world("process-errors", "");
    assert_eq!(world.smudge(b"bad-err.txt", b"abc").unwrap(), b"abc");
    assert_eq!(world.notices(), "");
    assert_eq!(world.smudge(b"bad-crash.txt", b"abc").unwrap(), b"abc");
    assert_eq!(world.notices(), format!("error: external filter '{PROCESS_COMMAND}' failed\n"));
    assert_eq!(world.smudge(b"after.txt", b"abc").unwrap(), b"nop");
    assert_eq!(world.starts(), 2);
    assert_eq!(world.smudge(b"bad-abort.txt", b"abc").unwrap(), b"abc");
    assert_eq!(world.smudge(b"after.txt", b"abc").unwrap(), b"abc");
    assert_eq!(world.clean(b"after.txt", b"abc").unwrap(), b"nop");
    assert_eq!(world.starts(), 2);
    assert_eq!(world.notices(), "");
    let long = [vec![b'x'; crate::pktline::MAX_DATA], b".txt".to_vec()].concat();
    assert_eq!(world.clean(&long, b"abc").unwrap(), b"abc");
    assert!(world.notices().starts_with("error: path name too long for external filter\nerror: external filter "));

    let required = process_world("process-required", "required = true");
    let refusal = Error::fatal("bad-err.txt: clean filter 'protocol' failed");
    assert_eq!(required.store(b"bad-err.txt", b"abc"), Err(refusal));
}

#[test]
fn a_process_delivers_delayed_files_later() {
    let world = process_world("process-delay", "required = true");
    let metadata = CheckoutMetadata::default();
    let mut delayed = DelayedCheckout::default();
    let convert = |data: &[u8], delayed: &mut DelayedCheckout| {
        world.converter.convert_to_worktree_or_delay(world.sources(), b"slow.txt", data.to_vec(), &metadata, delayed)
    };
    assert_eq!(convert(b"hello", &mut delayed), Ok(Smudged::Delayed));
    assert_eq!(world.last_request(), "smudge slow.txt ref= treeish= blob= can=1");
    let paths = BTreeSet::from([b"slow.txt".to_vec()]);
    assert_eq!(delayed.paths(), &paths);
    assert_eq!(delayed.filters(), &BTreeSet::from([PROCESS_COMMAND.as_bytes().to_vec()]));

    delayed.finish_first_round();
    assert_eq!(world.converter.available_blobs(PROCESS_COMMAND.as_bytes()), Ok(Some(paths)));
    assert_eq!(convert(b"", &mut delayed), Ok(Smudged::Content(b"uryyb".to_vec())));
    assert_eq!(world.last_request(), "smudge slow.txt ref= treeish= blob= can=");
    assert!(delayed.remove(b"slow.txt") && !delayed.remove(b"slow.txt"));
    assert_eq!(world.converter.available_blobs(PROCESS_COMMAND.as_bytes()), Ok(Some(BTreeSet::new())));
    assert_eq!(world.notices(), "");

    assert_eq!(world.converter.available_blobs(b"other"), Ok(None));
    assert_eq!(
        world.notices(),
        "error: external filter 'other' is not available anymore although not all paths have been filtered\n"
    );
}

#[test]
fn a_program_without_the_protocol_is_stopped() {
    let world = World::new(
        "process-invalid",
        "[filter \"echo\"]\nprocess = cat\n[filter \"text\"]\nprocess = echo hello; cat\n\
         [filter \"greedy\"]\nprocess = sh ./greedy.sh\n",
        "*.e filter=echo\n*.t filter=text\n*.g filter=greedy\n",
    );
    assert_eq!(world.clean(b"a.e", b"x").unwrap(), b"x");
    let notices = world.notices();
    let start = "error: Unexpected line 'git-filter-client', expected git-filter-server\n\
                 error: initialization for subprocess 'cat' failed\n";
    assert_eq!(notices, format!("{start}error: cat died of signal 15\n"));
    let refusal = Error::fatal("protocol error: bad line length character: hell");
    assert_eq!(world.clean(b"a.t", b"x"), Err(refusal));
    world.notices.take();

    let greedy = "printf '0016git-filter-server\\n000eversion=2\\n0000000fcapability=x\\n0000'; cat >/dev/null";
    fs::write(world.path("greedy.sh"), greedy.replace("000f", "0011")).unwrap();
    let refusal = Error::fatal("subprocess 'sh ./greedy.sh' requested unsupported capability 'x'");
    assert_eq!(world.clean(b"a.g", b"x"), Err(refusal));
}

#[test]
fn an_attributes_file_that_is_a_symlink_is_reported_once() {
    let world = World::new("symlink-attributes", "", "");
    fs::remove_file(world.path(".gitattributes")).unwrap();
    fs::write(world.path("rules"), "*.txt text\n").unwrap();
    std::os::unix::fs::symlink("rules", world.path(".gitattributes")).unwrap();
    assert_eq!(world.clean(b"a.txt", b"x\r\n").unwrap(), b"x\r\n");
    assert_eq!(world.clean(b"b.txt", b"x\r\n").unwrap(), b"x\r\n");
    let notices = world.notices.take();
    assert!(matches!(&notices[..], [Notice::Warning(text)] if text.starts_with(b"unable to access '.gitattributes': ")));
}

#[test]
fn convert_stats_name_line_endings_and_binary_content() {
    assert_eq!(convert_stats_ascii(b""), "none");
    assert_eq!(convert_stats_ascii(b"no newline"), "none");
    assert_eq!(convert_stats_ascii(b"a\nb\n"), "lf");
    assert_eq!(convert_stats_ascii(b"a\r\nb\r\n"), "crlf");
    assert_eq!(convert_stats_ascii(b"a\r\nb\n"), "mixed");
    assert_eq!(convert_stats_ascii(b"a\0\r\n"), "-text");
    assert_eq!(convert_stats_ascii(b"a\rb\r\n"), "-text");
    assert_eq!(convert_stats_ascii(b"\x01\x02\x03\x04\x05\x06\x07\x08\n"), "-text");
}

#[test]
fn convert_attr_ascii_reports_the_line_ending_attributes() {
    let world = World::new(
        "eol-attr",
        "[core]\nautocrlf=true",
        "a text\nb -text\nc text eol=lf\nd text eol=crlf\ne text=auto\nf text=auto eol=lf\ng text=auto eol=crlf\nh crlf\n",
    );
    for (path, expected) in [
        ("plain", ""),
        ("a", "text"),
        ("b", "-text"),
        ("c", "text eol=lf"),
        ("d", "text eol=crlf"),
        ("e", "text=auto"),
        ("f", "text=auto eol=lf"),
        ("g", "text=auto eol=crlf"),
        ("h", "text"),
    ] {
        let attr = world.converter.convert_attr_ascii(world.sources(), path.as_bytes()).unwrap();
        assert_eq!(attr, expected, "{path}");
    }
}

#[test]
fn cached_and_worktree_stats_look_at_the_right_content() {
    let world = World::new("stats", "", "");
    let hash = world.fixture.hash();
    let crlf = world.fixture.put(ObjectKind::Blob, b"a\r\n");
    let lf = world.fixture.put(ObjectKind::Blob, b"a\n");
    let tree = world.fixture.put(ObjectKind::Tree, b"");
    let data = Builder::new(2, hash)
        .add("merged", 0, Mode::FILE, crlf)
        .add("module", 0, Mode::GITLINK, tree)
        .add("ours", 1, Mode::FILE, lf)
        .add("ours", 2, Mode::FILE, crlf)
        .build();
    let index = Index::parse(std::path::Path::new("index"), &data, hash, &world.notices).unwrap();
    let odb = world.fixture.odb();
    assert_eq!(cached_convert_stats_ascii(&index, &odb, b"merged"), "crlf");
    assert_eq!(cached_convert_stats_ascii(&index, &odb, b"ours"), "crlf");
    assert_eq!(cached_convert_stats_ascii(&index, &odb, b"module"), "none");
    assert_eq!(cached_convert_stats_ascii(&index, &odb, b"missing"), "none");

    let path = world.path("file");
    std::fs::write(&path, b"a\r\nb\n").unwrap();
    assert_eq!(worktree_convert_stats_ascii(&path), "mixed");
    std::fs::remove_file(&path).unwrap();
    assert_eq!(worktree_convert_stats_ascii(&path), "");
}

#[test]
fn invalid_attribute_names_print_without_a_prefix() {
    let world = World::new("invalid-attr", "", "foo* builtin_foo\n");
    assert_eq!(world.clean(b"foo", b"x").unwrap(), b"x");
    assert_eq!(
        world.notices(),
        "builtin_foo is not a valid attribute name: .gitattributes:1\n"
    );
}
