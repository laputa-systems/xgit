//! Native worktree copy-on-write lifecycle through xgit alone: no other Git is consulted.
//! On APFS and XFS this proves extent sharing, isolation, verification and fallback.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Seek as _, SeekFrom, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct Workspace {
    root: PathBuf,
    home: PathBuf,
}

impl Workspace {
    fn new(name: &str) -> Self {
        let base = std::env::var_os("XGIT_COW_TEST_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_TARGET_TMPDIR")));
        fs::create_dir_all(&base).unwrap();
        let root = base.join(format!("cow-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join("gitconfig"), "").unwrap();
        Self { root: fs::canonicalize(&root).unwrap(), home }
    }

    fn repo(&self, name: &str) -> Repo {
        Repo { home: self.home.clone(), ceiling: self.root.clone(), path: self.root.join(name) }
    }

    fn init(&self, name: &str) -> Repo {
        let mut command = command_at(&self.home, &self.root, &self.root, &["init", name]);
        let output = command.output().unwrap();
        assert!(output.status.success(), "init failed: {}", String::from_utf8_lossy(&output.stderr));
        let repo = self.repo(name);
        repo.ok(&["config", "user.name", "CoW Tester"]);
        repo.ok(&["config", "user.email", "cow@example.test"]);
        repo.ok(&["config", "core.autocrlf", "false"]);
        repo.ok(&["config", "core.filemode", "true"]);
        repo
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn command_at(home: &Path, ceiling: &Path, directory: &Path, arguments: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xgit"));
    command
        .args(arguments)
        .stdin(Stdio::null())
        .current_dir(directory)
        .env_clear()
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("xdg"))
        .env("GIT_CONFIG_GLOBAL", home.join("gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CEILING_DIRECTORIES", ceiling)
        .env("GIT_TEST_FSYNC", "false")
        .env("GIT_AUTHOR_NAME", "CoW Tester")
        .env("GIT_AUTHOR_EMAIL", "cow@example.test")
        .env("GIT_COMMITTER_NAME", "CoW Tester")
        .env("GIT_COMMITTER_EMAIL", "cow@example.test")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .env("TZ", "UTC")
        .env("LC_ALL", "C");
    command
}

struct Repo {
    home: PathBuf,
    ceiling: PathBuf,
    path: PathBuf,
}

impl Repo {
    fn command_in(&self, directory: &Path, arguments: &[&str], trace: Option<&Path>) -> Command {
        let mut command = command_at(&self.home, &self.ceiling, directory, arguments);
        if let Some(trace) = trace {
            command.env("GIT_TRACE2_EVENT", trace);
        }
        command
    }

    fn run_in(&self, directory: &Path, arguments: &[&str]) -> Output {
        self.command_in(directory, arguments, None).output().unwrap()
    }

    fn run_traced(&self, directory: &Path, arguments: &[&str], trace: &Path) -> Output {
        let _ = fs::remove_file(trace);
        self.command_in(directory, arguments, Some(trace)).output().unwrap()
    }

    fn ok_in(&self, directory: &Path, arguments: &[&str]) -> String {
        let output = self.run_in(directory, arguments);
        assert!(
            output.status.success(),
            "xgit {arguments:?} failed in {}: {}\n{}",
            directory.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn ok_traced_in(&self, directory: &Path, arguments: &[&str], trace: &Path) -> String {
        let output = self.run_traced(directory, arguments, trace);
        assert!(
            output.status.success(),
            "xgit {arguments:?} failed: {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn ok(&self, arguments: &[&str]) -> String {
        self.ok_in(&self.path, arguments)
    }

    fn ok_stdin(&self, arguments: &[&str], input: &[u8]) -> String {
        let mut command = self.command_in(&self.path, arguments, None);
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "xgit {arguments:?} failed: {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn ok_traced(&self, arguments: &[&str], trace: &Path) -> String {
        self.ok_traced_in(&self.path, arguments, trace)
    }

    fn write(&self, relative: &str, contents: &[u8]) {
        let path = self.path.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    fn file(&self, relative: &str) -> PathBuf {
        self.path.join(relative)
    }
}

fn inventory(root: &Path) -> BTreeMap<Vec<u8>, (u32, Vec<u8>)> {
    let mut found = BTreeMap::new();
    collect_inventory(root, root, &mut found);
    found
}

fn collect_inventory(root: &Path, directory: &Path, found: &mut BTreeMap<Vec<u8>, (u32, Vec<u8>)>) {
    for entry in fs::read_dir(directory).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let relative = path.strip_prefix(root).unwrap();
        if relative == Path::new(".git") {
            continue;
        }
        let meta = fs::symlink_metadata(&path).unwrap();
        let mode = meta.mode();
        let value = if meta.file_type().is_symlink() {
            fs::read_link(&path).unwrap().as_os_str().as_bytes().to_vec()
        } else if meta.is_dir() {
            collect_inventory(root, &path, found);
            b"dir".to_vec()
        } else {
            fs::read(&path).unwrap()
        };
        found.insert(relative.as_os_str().as_bytes().to_vec(), (mode, value));
    }
}

fn trace_counts(trace: &Path) -> BTreeMap<String, i64> {
    let text = fs::read_to_string(trace).unwrap_or_default();
    let mut counts = BTreeMap::new();
    for line in text.lines() {
        if !line.contains("\"category\":\"worktree-cow\"") {
            continue;
        }
        let Some(key) = json_text(line, "key") else { continue };
        let Some(value) = json_text(line, "value") else { continue };
        let Ok(value) = value.parse::<i64>() else { continue };
        counts.insert(key, value);
    }
    counts
}

fn json_text(line: &str, field: &str) -> Option<String> {
    let prefix = format!("\"{field}\":\"");
    let start = line.find(&prefix)? + prefix.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

fn filesystem(path: &Path) -> String {
    #[cfg(target_os = "macos")]
    {
        let df = Command::new("df").arg("-P").arg(path).output().unwrap();
        let df = String::from_utf8_lossy(&df.stdout);
        let device = df.lines().nth(1).and_then(|line| line.split_whitespace().next()).unwrap_or("");
        let mounts = Command::new("mount").output().unwrap();
        let mounts = String::from_utf8_lossy(&mounts.stdout);
        for line in mounts.lines() {
            if let Some(rest) = line.strip_prefix(&format!("{device} on ")) {
                if let Some(open) = rest.find('(') {
                    return rest[open + 1..].split([',', ')']).next().unwrap_or("").to_owned();
                }
            }
        }
        String::new()
    }
    #[cfg(target_os = "linux")]
    {
        let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let mounts = fs::read_to_string("/proc/mounts").unwrap_or_default();
        let mut best: Option<(usize, String)> = None;
        for line in mounts.lines() {
            let mut fields = line.split_whitespace();
            let Some(mount_point) = fields.nth(1) else { continue };
            let Some(filesystem) = fields.next() else { continue };
            if canonical.starts_with(Path::new(mount_point))
                && best.as_ref().is_none_or(|(length, _)| mount_point.len() >= *length)
            {
                best = Some((mount_point.len(), filesystem.to_owned()));
            }
        }
        best.map(|(_, filesystem)| filesystem).unwrap_or_default()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = path;
        String::new()
    }
}

fn supported_filesystem(path: &Path) -> bool {
    matches!(filesystem(path).as_str(), "apfs" | "xfs")
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
const EXTENT_PROBE: &str = r#"
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
#if defined(__APPLE__)
#include <sys/fcntl.h>
#elif defined(__linux__)
#include <linux/fiemap.h>
#include <linux/fs.h>
#include <sys/ioctl.h>
#endif
int main(int argc, char **argv) {
    if (argc != 3) return 2;
    int fd = open(argv[1], O_RDONLY | O_NOFOLLOW);
    if (fd < 0) return 1;
    unsigned long long offset = strtoull(argv[2], 0, 10);
#if defined(__APPLE__)
    struct log2phys query = { .l2p_contigbytes = 1, .l2p_devoffset = (off_t)offset };
    if (fcntl(fd, F_LOG2PHYS_EXT, &query)) return 1;
    printf("%llu 0\n", (unsigned long long)query.l2p_devoffset);
#elif defined(__linux__)
    struct fiemap *map = calloc(1, sizeof(*map) + sizeof(map->fm_extents[0]));
    map->fm_start = offset;
    map->fm_length = 1;
    map->fm_extent_count = 1;
    map->fm_flags = FIEMAP_FLAG_SYNC;
    if (ioctl(fd, FS_IOC_FIEMAP, map) || !map->fm_mapped_extents) return 1;
    printf("%llu %u\n", (unsigned long long)map->fm_extents[0].fe_physical, map->fm_extents[0].fe_flags);
#endif
    return 0;
}
"#;

fn extent(probe: &Path, path: &Path, offset: u64) -> (u64, u32) {
    let output = Command::new(probe).arg(path).arg(offset.to_string()).output().unwrap();
    assert!(output.status.success(), "extent probe failed for {}", path.display());
    let text = String::from_utf8_lossy(&output.stdout);
    let mut parts = text.split_whitespace();
    let physical = parts.next().unwrap().parse().unwrap();
    let flags = parts.next().unwrap().parse().unwrap();
    (physical, flags)
}

#[cfg(target_os = "linux")]
const FIEMAP_EXTENT_SHARED: u32 = 0x2000;

fn c_compiler() -> PathBuf {
    let mut candidates = Vec::new();
    if let Some(cc) = std::env::var_os("CC")
        && !cc.is_empty()
    {
        candidates.push(PathBuf::from(cc));
    }
    candidates.extend([PathBuf::from("cc"), PathBuf::from("clang")]);
    for candidate in candidates {
        let usable = Command::new(&candidate)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if usable {
            return candidate;
        }
    }
    panic!("no C compiler for the extent probe; tried $CC, cc and clang");
}

fn compile_extent_probe(root: &Path) -> PathBuf {
    let source = root.join("extent-probe.c");
    fs::write(&source, EXTENT_PROBE).unwrap();
    let probe = root.join("extent-probe");
    let compiler = c_compiler();
    let compiled = Command::new(&compiler).arg(&source).arg("-o").arg(&probe).status().unwrap();
    assert!(compiled.success(), "could not compile the extent probe with {}", compiler.display());
    probe
}

fn write_at(path: &Path, offset: u64, byte: u8) {
    let mut file = fs::OpenOptions::new().read(true).write(true).open(path).unwrap();
    file.seek(SeekFrom::Start(offset)).unwrap();
    file.write_all(&[byte]).unwrap();
    // XFS reports buffered writes only after writeback, so flush before probing extents.
    file.sync_all().unwrap();
}

fn assert_shared_extent(probe: &Path, donor: &Path, clone: &Path, name: &str, offset: u64) {
    let donor_extent = extent(probe, donor, offset);
    let clone_extent = extent(probe, clone, offset);
    eprintln!("shared {name}@{offset}: donor={donor_extent:?} clone={clone_extent:?}");
    assert_eq!(
        donor_extent.0, clone_extent.0,
        "{name}@{offset}: clone does not share donor extent: donor={donor_extent:?} clone={clone_extent:?}"
    );
    #[cfg(target_os = "linux")]
    assert_ne!(
        clone_extent.1 & FIEMAP_EXTENT_SHARED,
        0,
        "{name}@{offset}: FIEMAP_EXTENT_SHARED missing: {clone_extent:?}"
    );
}

fn assert_diverged_extent(probe: &Path, donor: &Path, clone: &Path, name: &str, offset: u64) {
    let donor_extent = extent(probe, donor, offset);
    let clone_extent = extent(probe, clone, offset);
    eprintln!("diverged {name}@{offset}: donor={donor_extent:?} clone={clone_extent:?}");
    assert_ne!(
        donor_extent.0, clone_extent.0,
        "{name}@{offset}: clone block did not diverge: donor={donor_extent:?} clone={clone_extent:?}"
    );
    #[cfg(target_os = "linux")]
    assert_eq!(
        clone_extent.1 & FIEMAP_EXTENT_SHARED,
        0,
        "{name}@{offset}: diverged extent still marked shared: {clone_extent:?}"
    );
}

fn assert_unshared_extent(probe: &Path, donor: &Path, clone: &Path, name: &str, offset: u64) {
    let donor_extent = extent(probe, donor, offset);
    let clone_extent = extent(probe, clone, offset);
    eprintln!("unshared {name}@{offset}: donor={donor_extent:?} clone={clone_extent:?}");
    assert_ne!(
        donor_extent.0, clone_extent.0,
        "{name}@{offset}: non-CoW fallback shares a physical extent: donor={donor_extent:?} clone={clone_extent:?}"
    );
    #[cfg(target_os = "linux")]
    assert_eq!(
        clone_extent.1 & FIEMAP_EXTENT_SHARED,
        0,
        "{name}@{offset}: non-CoW fallback claims shared extent: {clone_extent:?}"
    );
}

fn snapshot_files(root: &Path) -> BTreeMap<Vec<u8>, Vec<u8>> {
    let mut found = BTreeMap::new();
    collect_snapshot_files(root, root, &mut found);
    found
}

fn collect_snapshot_files(root: &Path, directory: &Path, found: &mut BTreeMap<Vec<u8>, Vec<u8>>) {
    for entry in fs::read_dir(directory).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).unwrap();
        if meta.is_dir() {
            collect_snapshot_files(root, &path, found);
        } else if meta.is_file() {
            let relative = path.strip_prefix(root).unwrap().as_os_str().as_bytes().to_vec();
            found.insert(relative, fs::read(&path).unwrap());
        } else {
            panic!("unexpected non-regular file in snapshot: {}", path.display());
        }
    }
}

fn object_snapshot(repo: &Repo) -> BTreeMap<Vec<u8>, Vec<u8>> {
    snapshot_files(&repo.path.join(".git/objects"))
}

fn assert_object_snapshots_equal(
    expected: &BTreeMap<Vec<u8>, Vec<u8>>,
    actual: &BTreeMap<Vec<u8>, Vec<u8>>,
    context: &str,
) {
    assert!(
        expected == actual,
        "{context}: object store changed ({} files before, {} after)",
        expected.len(),
        actual.len()
    );
}

fn assert_objects_preserved(
    before: &BTreeMap<Vec<u8>, Vec<u8>>,
    after: &BTreeMap<Vec<u8>, Vec<u8>>,
    context: &str,
) {
    for (path, bytes) in before {
        let current = after
            .get(path)
            .unwrap_or_else(|| panic!("{context}: object disappeared: {}", String::from_utf8_lossy(path)));
        assert!(current == bytes, "{context}: object bytes changed: {}", String::from_utf8_lossy(path));
    }
}

fn assert_inventory_equal(
    expected: &BTreeMap<Vec<u8>, (u32, Vec<u8>)>,
    actual: &BTreeMap<Vec<u8>, (u32, Vec<u8>)>,
    context: &str,
) {
    let missing: Vec<String> = expected
        .keys()
        .filter(|path| !actual.contains_key(*path))
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect();
    let changed: Vec<String> = expected
        .iter()
        .filter(|(path, value)| actual.get(*path) != Some(*value))
        .map(|(path, _)| String::from_utf8_lossy(path).into_owned())
        .collect();
    assert!(
        missing.is_empty() && changed.is_empty() && expected.len() == actual.len(),
        "{context}: missing={missing:?} changed={changed:?}"
    );
}

fn assert_fsck_clean(repo: &Repo, worktree: &Path, context: &str) {
    let output = repo.ok_in(worktree, &["fsck", "--no-dangling"]);
    assert!(
        !output.contains("error:") && !output.contains("fatal:"),
        "{context}: fsck reported problems:\n{output}"
    );
}

fn incompressible(length: usize, seed: u64) -> Vec<u8> {
    let mut state = seed;
    (0..length)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

fn gitdir(worktree: &Path) -> PathBuf {
    let text = fs::read_to_string(worktree.join(".git")).unwrap();
    let gitdir = text.trim().strip_prefix("gitdir: ").unwrap();
    if Path::new(gitdir).is_absolute() { PathBuf::from(gitdir) } else { worktree.join(gitdir) }
}

fn index_version(worktree: &Path) -> u32 {
    let header = fs::read(gitdir(worktree).join("index")).unwrap();
    assert_eq!(&header[..4], b"DIRC");
    u32::from_be_bytes([header[4], header[5], header[6], header[7]])
}

const EXECUTABLE: &str = "nested/deep/executable";
const DATA_A: &str = "nested/deep/data-a";
const DATA_B: &str = "nested/deep/data-b";
const PLAIN: &str = "plain";
const SMALL: &str = "small";

fn seed_extent_fixture(repo: &Repo) -> usize {
    repo.write(EXECUTABLE, b"#!/bin/sh\nexit 0\n");
    repo.write(DATA_A, &incompressible(4 * 1024 * 1024, 0x1020_3040));
    repo.write(DATA_B, &incompressible(3 * 1024 * 1024, 0x5060_7080));
    repo.write(PLAIN, &incompressible(2 * 1024 * 1024, 0x90a0_b0c0));
    repo.write(SMALL, b"small tracked file\n");
    fs::set_permissions(repo.file(EXECUTABLE), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("plain", repo.file("link")).unwrap();
    repo.ok(&["add", "."]);
    repo.ok(&["commit", "-m", "extent fixture"]);
    5
}

fn seed_fixture(repo: &Repo) -> usize {
    repo.write(
        ".gitattributes",
        b"auto text=auto\ncrlf text eol=crlf\nident ident\nwide working-tree-encoding=UTF-16LE\n",
    );
    repo.write(".gitignore", b"ignored\n");
    repo.write("clean/nested/executable", b"#!/bin/sh\nexit 0\n");
    fs::set_permissions(repo.file("clean/nested/executable"), fs::Permissions::from_mode(0o755)).unwrap();
    repo.write("clean/plain", &incompressible(16_417, 0x1234_5678));
    repo.write("mixed/shared", &incompressible(17_003, 0x9abc_def0));
    repo.write("large", &incompressible(4 * 1024 * 1024, 0x1111_2222));
    repo.write("mixed/line\nbreak", b"newline in path\n");
    repo.write("dirty", b"committed\n");
    repo.write("staged", b"index must not win\n");
    repo.write("deleted", b"object must be restored\n");
    repo.write("auto", b"automatic\ntext\n");
    repo.write("crlf", b"DOS\r\nlines\r\n");
    repo.write("ident", b"$Id$\n");
    repo.write("wide", &"snowman ☃\n".encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>());
    for number in 0..160 {
        repo.write(&format!("batch/{number:03}.txt"), format!("committed batch entry {number}\n").as_bytes());
    }
    symlink("clean/plain", repo.file("link")).unwrap();
    symlink("plain", repo.file("clean/relative-link")).unwrap();
    repo.ok(&["add", "."]);
    repo.ok(&["commit", "-m", "fixture"]);
    let head = repo.ok(&["rev-parse", "HEAD"]).trim().to_owned();
    repo.ok(&["update-index", "--add", "--cacheinfo", &format!("160000,{head},submodule")]);
    repo.ok(&["commit", "-m", "add gitlink"]);
    let root = repo.path.parent().unwrap();
    let stock = root.join("seed-stock");
    repo.ok(&["worktree", "add", "--detach", stock.to_str().unwrap(), "HEAD"]);
    for name in ["auto", "crlf", "ident", "wide"] {
        fs::copy(stock.join(name), repo.file(name)).unwrap();
    }
    repo.ok(&["worktree", "remove", "--force", stock.to_str().unwrap()]);
    let regular = [
        ".gitattributes",
        ".gitignore",
        "clean/nested/executable",
        "clean/plain",
        "mixed/shared",
        "large",
        "mixed/line\nbreak",
        "dirty",
        "staged",
        "deleted",
        "auto",
        "crlf",
        "ident",
        "wide",
    ];
    regular.len() + 160
}

#[test]
fn cow_worktree_lifecycle_is_native_and_verified() {
    let workspace = Workspace::new("lifecycle");
    let repo = workspace.init("repo");
    let regular_files = seed_fixture(&repo);
    let head = repo.ok(&["rev-parse", "HEAD"]).trim().to_owned();
    let supported = supported_filesystem(&workspace.root);
    let original = inventory(&repo.path);
    let original_index = fs::read(repo.file(".git/index")).unwrap();

    let stock = workspace.root.join("stock");
    repo.ok(&["worktree", "add", "--detach", stock.to_str().unwrap(), "HEAD"]);
    let expected = inventory(&stock);
    repo.ok(&["worktree", "remove", "--force", stock.to_str().unwrap()]);

    let wt1 = workspace.root.join("wt1");
    let trace = workspace.root.join("wt1.trace");
    repo.ok_traced(&["worktree", "add", "--cow", "--detach", wt1.to_str().unwrap(), "HEAD"], &trace);
    let counts = trace_counts(&trace);
    if supported {
        assert!(
            counts.get("verified").copied().unwrap_or(0) >= regular_files as i64,
            "verified count too low: {counts:?}"
        );
        assert!(!counts.contains_key("unsupported_filesystem"), "{counts:?}");
        #[cfg(target_os = "macos")]
        assert!(counts.get("directories").copied().unwrap_or(0) >= 1, "{counts:?}");
    } else {
        assert_eq!(counts.get("unsupported_filesystem"), Some(&1), "{counts:?}");
        assert_eq!(counts.get("verified").copied().unwrap_or(0), 0, "{counts:?}");
    }
    assert_eq!(inventory(&wt1), expected, "CoW worktree differs from ordinary checkout");
    assert_eq!(inventory(&repo.path), original, "CoW creation changed the source worktree");
    assert_eq!(fs::read(repo.file(".git/index")).unwrap(), original_index, "source index changed");
    if supported {
        assert_eq!(index_version(&wt1), 4);
    }
    let index_before_status = fs::read(gitdir(&wt1).join("index")).unwrap();
    assert_eq!(repo.ok_in(&wt1, &["status", "--porcelain"]), "");
    assert_eq!(
        fs::read(gitdir(&wt1).join("index")).unwrap(),
        index_before_status,
        "clean status rewrote the CoW stat cache"
    );

    for name in ["clean/plain", "mixed/shared", "large", "crlf"] {
        let source = fs::symlink_metadata(repo.file(name)).unwrap();
        let clone = fs::symlink_metadata(wt1.join(name)).unwrap();
        assert_ne!(source.ino(), clone.ino(), "{name} shares an inode");
        assert_eq!(clone.nlink(), 1, "{name} is hardlinked");
    }

    if supported {
        let probe = compile_extent_probe(&workspace.root);
        for offset in [1 << 20, 3 << 20] {
            let donor_extent = extent(&probe, &repo.file("large"), offset);
            let clone_extent = extent(&probe, &wt1.join("large"), offset);
            eprintln!("extent {offset}: donor={donor_extent:?} clone={clone_extent:?}");
            assert_eq!(
                donor_extent.0, clone_extent.0,
                "extent not shared at {offset}: donor {donor_extent:?}, clone {clone_extent:?}"
            );
            #[cfg(target_os = "linux")]
            assert_ne!(clone_extent.1 & 0x2000, 0, "FIEMAP_EXTENT_SHARED missing at {offset}: {clone_extent:?}");
        }
    }

    let large = fs::read(repo.file("large")).unwrap();
    let offset = 2 << 20;
    let clone_byte = large[offset] ^ 0x5a;
    let donor_byte = large[offset] ^ 0xa5;
    let mut clone_file = fs::OpenOptions::new().read(true).write(true).open(wt1.join("large")).unwrap();
    clone_file.seek(SeekFrom::Start(offset as u64)).unwrap();
    clone_file.write_all(&[clone_byte]).unwrap();
    drop(clone_file);
    assert_eq!(fs::read(repo.file("large")).unwrap(), large, "clone write changed donor");
    let mut donor_file = fs::OpenOptions::new().read(true).write(true).open(repo.file("large")).unwrap();
    donor_file.seek(SeekFrom::Start(offset as u64)).unwrap();
    donor_file.write_all(&[donor_byte]).unwrap();
    drop(donor_file);
    let cloned = fs::read(wt1.join("large")).unwrap();
    eprintln!("isolation: orig={} clone_byte={clone_byte} donor_byte={donor_byte} clone_after_donor_write={}", large[offset], cloned[offset]);
    assert_eq!(cloned[offset], clone_byte, "donor write changed clone");
    fs::write(repo.file("large"), &large).unwrap();
    assert_eq!(fs::read(wt1.join("large")).unwrap()[offset], clone_byte);

    fs::write(wt1.join("clean/plain"), b"private write\n").unwrap();
    assert_eq!(inventory(&repo.path), original, "clone write changed the donor");

    let listing = repo.ok(&["worktree", "list", "--porcelain"]);
    assert!(listing.contains(&format!("worktree {}\n", wt1.display())), "{listing}");
    assert!(listing.contains(&format!("HEAD {head}\n")), "{listing}");
    assert!(listing.contains("detached\n"), "{listing}");

    let existing = workspace.root.join("existing");
    fs::create_dir_all(existing.join("directory")).unwrap();
    fs::write(existing.join("directory/sentinel"), b"keep\n").unwrap();
    fs::write(existing.join("file"), b"keep\n").unwrap();
    let existing_before = inventory(&existing);
    let registered = repo.ok(&["worktree", "list", "--porcelain"]);
    for path in [existing.join("directory"), existing.join("file"), existing.clone()] {
        let output = repo.run_in(
            &repo.path,
            &["worktree", "add", "--cow", "--detach", "--force", path.to_str().unwrap(), "HEAD"],
        );
        assert!(!output.status.success(), "existing destination accepted: {}", path.display());
        assert_eq!(inventory(&existing), existing_before, "existing destination changed");
        assert_eq!(repo.ok(&["worktree", "list", "--porcelain"]), registered);
    }
    let empty = workspace.root.join("existing-empty");
    fs::create_dir(&empty).unwrap();
    let output = repo.run_in(
        &repo.path,
        &["worktree", "add", "--cow", "--detach", empty.to_str().unwrap(), "HEAD"],
    );
    assert!(!output.status.success(), "existing empty destination accepted");
    assert!(fs::read_dir(&empty).unwrap().next().is_none());
    assert_eq!(repo.ok(&["worktree", "list", "--porcelain"]), registered);

    repo.ok(&["config", "worktree.cow", "true"]);
    let configured = workspace.root.join("configured");
    let trace = workspace.root.join("configured.trace");
    repo.ok_traced(&["worktree", "add", "--detach", configured.to_str().unwrap(), "HEAD"], &trace);
    let counts = trace_counts(&trace);
    if supported {
        assert!(counts.get("verified").copied().unwrap_or(0) >= regular_files as i64, "{counts:?}");
    } else {
        assert_eq!(counts.get("unsupported_filesystem"), Some(&1), "{counts:?}");
    }
    let disabled = workspace.root.join("disabled");
    let trace = workspace.root.join("disabled.trace");
    repo.ok_traced(&["worktree", "add", "--no-cow", "--detach", disabled.to_str().unwrap(), "HEAD"], &trace);
    assert!(trace_counts(&trace).is_empty(), "--no-cow traced {}", fs::read_to_string(&trace).unwrap());
    if supported {
        let configured_v2 = workspace.root.join("configured-v2");
        let trace = workspace.root.join("configured-v2.trace");
        repo.ok_traced(
            &["-c", "index.version=2", "worktree", "add", "--detach", configured_v2.to_str().unwrap(), "HEAD"],
            &trace,
        );
        assert!(trace_counts(&trace).get("verified").copied().unwrap_or(0) >= regular_files as i64);
        assert_eq!(index_version(&configured_v2), 2);
    }
    repo.ok(&["config", "--unset", "worktree.cow"]);

    repo.write("dirty", b"modified!\n");
    repo.write("staged", b"staged dirty bytes\n");
    repo.ok(&["add", "staged"]);
    fs::remove_file(repo.file("deleted")).unwrap();
    let dirty_original = inventory(&repo.path);
    let dirty_wt = workspace.root.join("dirty-wt");
    let trace = workspace.root.join("dirty.trace");
    repo.ok_traced(&["worktree", "add", "--cow", "--detach", dirty_wt.to_str().unwrap(), "HEAD"], &trace);
    let counts = trace_counts(&trace);
    if supported {
        assert!(counts.get("verification_rejected").copied().unwrap_or(0) >= 2, "{counts:?}");
        assert!(counts.get("clone_rejected").copied().unwrap_or(0) >= 1, "{counts:?}");
    } else {
        assert_eq!(counts.get("unsupported_filesystem"), Some(&1), "{counts:?}");
    }
    assert_eq!(inventory(&dirty_wt), expected, "dirty donor fallback did not restore committed bytes");
    assert_eq!(inventory(&repo.path), dirty_original, "dirty donor was modified");

    let unique_source = workspace.root.join("unique-src");
    fs::write(&unique_source, b"foreign\n").unwrap();
    let blob = repo.ok(&["hash-object", "-w", unique_source.to_str().unwrap()]).trim().to_owned();
    let tree = repo.ok_stdin(&["mktree"], format!("100644 blob {blob}\tunique\n").as_bytes()).trim().to_owned();
    let unique_commit = repo.ok(&["commit-tree", &tree, "-m", "no matching donor"]).trim().to_owned();
    let no_donor = workspace.root.join("no-donor");
    let trace = workspace.root.join("no-donor.trace");
    repo.ok_traced(
        &["worktree", "add", "--cow", "--detach", no_donor.to_str().unwrap(), &unique_commit],
        &trace,
    );
    let counts = trace_counts(&trace);
    if supported {
        assert_eq!(counts.get("no_usable_donor"), Some(&1), "{counts:?}");
        assert_eq!(counts.len(), 1, "{counts:?}");
    } else {
        assert_eq!(counts.get("unsupported_filesystem"), Some(&1), "{counts:?}");
    }
    assert_eq!(fs::read(no_donor.join("unique")).unwrap(), b"foreign\n");
    repo.ok(&["worktree", "remove", "--force", no_donor.to_str().unwrap()]);
    repo.write("dirty", b"committed\n");
    repo.write("staged", b"index must not win\n");
    repo.write("deleted", b"object must be restored\n");
    repo.ok(&["add", "staged", "deleted"]);

    repo.ok(&["worktree", "lock", "--reason", "held", wt1.to_str().unwrap()]);
    let listing = repo.ok(&["worktree", "list", "--porcelain"]);
    assert!(listing.contains("locked held"), "{listing}");
    repo.ok(&["worktree", "unlock", wt1.to_str().unwrap()]);
    assert!(!repo.ok(&["worktree", "list", "--porcelain"]).contains("locked held"));

    let prune_wt = workspace.root.join("prune-wt");
    repo.ok(&["worktree", "add", "--detach", prune_wt.to_str().unwrap(), "HEAD"]);
    repo.ok(&["worktree", "lock", prune_wt.to_str().unwrap()]);
    fs::remove_dir_all(&prune_wt).unwrap();
    repo.ok(&["worktree", "prune"]);
    assert!(repo.ok(&["worktree", "list", "--porcelain"]).contains(&format!("worktree {}\n", prune_wt.display())));
    repo.ok(&["worktree", "unlock", prune_wt.to_str().unwrap()]);
    repo.ok(&["worktree", "prune", "-v"]);
    assert!(!repo.ok(&["worktree", "list", "--porcelain"]).contains(&format!("worktree {}\n", prune_wt.display())));

    let moved = workspace.root.join("wt1-moved");
    repo.ok(&["worktree", "move", wt1.to_str().unwrap(), moved.to_str().unwrap()]);
    assert!(!wt1.exists());
    assert_eq!(fs::read(moved.join("clean/plain")).unwrap(), b"private write\n");
    let listing = repo.ok(&["worktree", "list", "--porcelain"]);
    assert!(listing.contains(&format!("worktree {}\n", moved.display())), "{listing}");
    repo.ok(&["worktree", "remove", "--force", moved.to_str().unwrap()]);
    assert!(!moved.exists());
    let listing = repo.ok(&["worktree", "list", "--porcelain"]);
    assert!(!listing.contains(&format!("worktree {}\n", moved.display())), "{listing}");
    assert_eq!(inventory(&repo.path), original);
}

#[test]
fn cow_filter_fallback_smudges_once() {
    let workspace = Workspace::new("filter");
    let repo = workspace.init("repo");
    repo.write(".gitattributes", b"tree/tracked filter=required\n");
    repo.write("tree/tracked", b"committed donor\n");
    repo.ok(&["add", "."]);
    repo.ok(&["commit", "-m", "filter"]);
    let log = workspace.root.join("smudge.log");
    let smudge = format!("printf x >> '{}'; printf 'smudged:'; cat", log.display());
    repo.ok(&["config", "filter.required.required", "true"]);
    repo.ok(&["config", "filter.required.clean", "sed s/^smudged://"]);
    repo.ok(&["config", "filter.required.smudge", &smudge]);
    let supported = supported_filesystem(&workspace.root);
    let cow = workspace.root.join("cow");
    let trace = workspace.root.join("filter.trace");
    repo.ok_traced(&["worktree", "add", "--cow", "--detach", cow.to_str().unwrap(), "HEAD"], &trace);
    let counts = trace_counts(&trace);
    if supported {
        assert_eq!(counts.get("filter_fallback"), Some(&1), "{counts:?}");
        assert!(counts.get("verified").copied().unwrap_or(0) >= 1, "{counts:?}");
    } else {
        assert_eq!(counts.get("unsupported_filesystem"), Some(&1), "{counts:?}");
    }
    assert_eq!(fs::read(cow.join("tree/tracked")).unwrap(), b"smudged:committed donor\n");
    assert_eq!(fs::read(&log).unwrap(), b"x");
    assert_eq!(fs::read(repo.file("tree/tracked")).unwrap(), b"committed donor\n");

    repo.ok(&["config", "filter.required.smudge", "false"]);
    let registered = repo.ok(&["worktree", "list", "--porcelain"]);
    for option in ["--no-cow", "--cow"] {
        let failed = workspace.root.join(format!("failed{option}"));
        let output = repo.run_in(
            &repo.path,
            &["worktree", "add", option, "--detach", failed.to_str().unwrap(), "HEAD"],
        );
        assert!(!output.status.success(), "{option} accepted a failing smudge filter");
        assert!(!failed.exists());
        assert_eq!(repo.ok(&["worktree", "list", "--porcelain"]), registered);
    }
}

#[test]
fn cow_rejects_corrupt_and_failed_clones_and_compatibility_fallbacks() {
    let workspace = Workspace::new("negative");
    let repo = workspace.init("repo");
    repo.write("tree/alpha", b"committed alpha\n");
    repo.write("tree/beta", b"committed beta\n");
    repo.write("tree/gamma", b"committed gamma\n");
    repo.ok(&["add", "."]);
    repo.ok(&["commit", "-m", "negative fixture"]);
    let supported = supported_filesystem(&workspace.root);

    let stock = workspace.root.join("stock");
    repo.ok(&["worktree", "add", "--detach", stock.to_str().unwrap(), "HEAD"]);
    let expected = inventory(&stock);
    repo.ok(&["worktree", "remove", "--force", stock.to_str().unwrap()]);

    fs::write(repo.file("tree/alpha"), b"corrupted donor bytes\n").unwrap();
    fs::remove_file(repo.file("tree/beta")).unwrap();
    let corrupt = fs::read(repo.file("tree/alpha")).unwrap();

    let cow = workspace.root.join("cow");
    let trace = workspace.root.join("negative.trace");
    repo.ok_traced(&["worktree", "add", "--cow", "--detach", cow.to_str().unwrap(), "HEAD"], &trace);
    let counts = trace_counts(&trace);
    if supported {
        assert!(counts.get("verification_rejected").copied().unwrap_or(0) >= 1, "{counts:?}");
        assert!(counts.get("clone_rejected").copied().unwrap_or(0) >= 1, "{counts:?}");
        assert!(counts.get("verified").copied().unwrap_or(0) >= 1, "{counts:?}");
    } else {
        assert_eq!(counts.get("unsupported_filesystem"), Some(&1), "{counts:?}");
    }
    assert_eq!(inventory(&cow), expected, "rejected clones did not fall back to verified checkout");
    assert_eq!(fs::read(repo.file("tree/alpha")).unwrap(), corrupt);
    assert!(fs::symlink_metadata(repo.file("tree/beta")).is_err());

    repo.ok(&["config", "core.sparseCheckout", "true"]);
    let sparse = workspace.root.join("sparse");
    let trace = workspace.root.join("sparse.trace");
    repo.ok_traced(&["worktree", "add", "--cow", "--detach", sparse.to_str().unwrap(), "HEAD"], &trace);
    let counts = trace_counts(&trace);
    if supported {
        assert_eq!(counts.get("compatibility_fallback"), Some(&1), "{counts:?}");
        assert_eq!(counts.len(), 1, "{counts:?}");
    }
    assert_eq!(inventory(&sparse), expected);
    repo.ok(&["config", "--unset", "core.sparseCheckout"]);

    let grafts = repo.path.join(".git/info/grafts");
    fs::create_dir_all(grafts.parent().unwrap()).unwrap();
    fs::write(&grafts, b"# graft marker\n").unwrap();
    let grafted = workspace.root.join("grafted");
    let trace = workspace.root.join("graft.trace");
    repo.ok_traced(&["worktree", "add", "--cow", "--detach", grafted.to_str().unwrap(), "HEAD"], &trace);
    let counts = trace_counts(&trace);
    if supported {
        assert_eq!(counts.get("compatibility_fallback"), Some(&1), "{counts:?}");
    }
    assert_eq!(inventory(&grafted), expected);
    fs::remove_file(&grafts).unwrap();
}

#[cfg(target_os = "macos")]
fn mac_output(program: &str, arguments: &[&str]) -> String {
    let output = Command::new(program).args(arguments).output().unwrap();
    assert!(output.status.success(), "{program} {arguments:?}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[cfg(target_os = "macos")]
fn mac_acl(path: &Path) -> Vec<String> {
    let text = mac_output("ls", &["-lde", path.to_str().unwrap()]);
    text.lines().skip(1).map(str::to_owned).collect()
}

#[cfg(target_os = "macos")]
fn mac_flags(path: &Path) -> String {
    mac_output("stat", &["-f", "%Xf", path.to_str().unwrap()]).trim().to_owned()
}

#[cfg(target_os = "macos")]
#[test]
fn cow_apfs_matches_metadata_and_inherited_acls() {
    let workspace = Workspace::new("apfs-meta");
    if filesystem(&workspace.root) != "apfs" {
        return;
    }
    let repo = workspace.init("repo");
    repo.write("clean/nested/executable", b"#!/bin/sh\nexit 0\n");
    repo.write("clean/plain", b"donor\n");
    repo.write("retain", b"tracked sibling\n");
    fs::set_permissions(repo.file("clean/nested/executable"), fs::Permissions::from_mode(0o755)).unwrap();
    repo.ok(&["add", "."]);
    repo.ok(&["commit", "-m", "meta"]);
    let plain = repo.file("clean/plain");
    mac_output("xattr", &["-w", "com.example.cow", "donor only", plain.to_str().unwrap()]);
    mac_output("chflags", &["hidden", plain.to_str().unwrap()]);
    mac_output("chmod", &["+a", "everyone allow read", plain.to_str().unwrap()]);
    let nested = repo.file("clean/nested");
    mac_output("xattr", &["-w", "com.example.cow", "donor directory", nested.to_str().unwrap()]);

    let stock = workspace.root.join("stock");
    repo.ok(&["worktree", "add", "--detach", stock.to_str().unwrap(), "HEAD"]);
    let cow = workspace.root.join("cow");
    let trace = workspace.root.join("meta.trace");
    repo.ok_traced(&["worktree", "add", "--cow", "--detach", cow.to_str().unwrap(), "HEAD"], &trace);
    let counts = trace_counts(&trace);
    assert!(counts.get("verified").copied().unwrap_or(0) >= 3, "{counts:?}");
    assert!(counts.get("directories").copied().unwrap_or(0) >= 1, "{counts:?}");
    assert_eq!(inventory(&cow), inventory(&stock));
    for name in ["clean", "clean/nested", "clean/plain"] {
        let cow_path = cow.join(name);
        let stock_path = stock.join(name);
        assert_eq!(
            mac_output("xattr", &[cow_path.to_str().unwrap()]),
            mac_output("xattr", &[stock_path.to_str().unwrap()]),
            "xattr differs for {name}"
        );
        assert_eq!(mac_flags(&cow_path), mac_flags(&stock_path), "flags differ for {name}");
        assert_eq!(mac_acl(&cow_path), mac_acl(&stock_path), "ACL differs for {name}");
    }

    let inherited = workspace.root.join("inherited");
    fs::create_dir(&inherited).unwrap();
    mac_output(
        "chmod",
        &["+a", "everyone allow read,list,search,file_inherit,directory_inherit", inherited.to_str().unwrap()],
    );
    let inherited_stock = inherited.join("stock");
    let inherited_cow = inherited.join("cow");
    repo.ok(&["worktree", "add", "--detach", inherited_stock.to_str().unwrap(), "HEAD"]);
    let trace = workspace.root.join("inherited.trace");
    repo.ok_traced(&["worktree", "add", "--cow", "--detach", inherited_cow.to_str().unwrap(), "HEAD"], &trace);
    assert_eq!(inventory(&inherited_stock), inventory(&inherited_cow));
    assert!(!mac_acl(&inherited_stock.join("clean/plain")).is_empty());
    assert_eq!(mac_acl(&inherited_stock.join("clean/plain")), mac_acl(&inherited_cow.join("clean/plain")));
    assert!(trace_counts(&trace).get("verified").copied().unwrap_or(0) >= 3);
}

#[test]
fn cow_shares_extents_diverges_only_written_blocks_and_isolates_donor_removal() {
    let workspace = Workspace::new("sharing");
    if !supported_filesystem(&workspace.root) {
        return;
    }
    let repo = workspace.init("repo");
    let regular_files = seed_extent_fixture(&repo);
    let head = repo.ok(&["rev-parse", "HEAD"]).trim().to_owned();

    let stock = workspace.root.join("stock");
    repo.ok(&["worktree", "add", "--detach", stock.to_str().unwrap(), &head]);
    let expected = inventory(&stock);
    repo.ok(&["worktree", "remove", "--force", stock.to_str().unwrap()]);

    let original = inventory(&repo.path);
    let original_objects = object_snapshot(&repo);
    let original_index = fs::read(repo.file(".git/index")).unwrap();
    let original_head = repo.ok(&["rev-parse", "HEAD"]).trim().to_owned();

    let clone = workspace.root.join("clone");
    let trace = workspace.root.join("clone.trace");
    repo.ok_traced(&["worktree", "add", "--cow", "--detach", clone.to_str().unwrap(), &head], &trace);
    let counts = trace_counts(&trace);
    assert!(
        counts.get("verified").copied().unwrap_or(0) >= regular_files as i64,
        "verified count too low: {counts:?}"
    );
    assert!(!counts.contains_key("unsupported_filesystem"), "{counts:?}");
    // A root symlink is not cloned individually on APFS; the ordinary checkout restores it.
    assert!(counts.get("clone_rejected").copied().unwrap_or(0) <= 1, "{counts:?}");
    assert_eq!(counts.get("verification_rejected").copied().unwrap_or(0), 0, "{counts:?}");
    assert_eq!(counts.get("filter_fallback").copied().unwrap_or(0), 0, "{counts:?}");

    assert_eq!(inventory(&clone), expected, "CoW clone differs from ordinary checkout");
    assert_inventory_equal(&original, &inventory(&repo.path), "clone creation changed donor worktree");
    assert_object_snapshots_equal(&original_objects, &object_snapshot(&repo), "clone creation changed donor objects");
    assert_eq!(fs::read(repo.file(".git/index")).unwrap(), original_index, "clone creation changed donor index");
    assert_eq!(repo.ok(&["rev-parse", "HEAD"]).trim(), original_head, "clone creation changed donor HEAD");

    let executable = fs::symlink_metadata(clone.join(EXECUTABLE)).unwrap();
    assert!(executable.is_file(), "executable is not a regular file in clone");
    assert_ne!(executable.mode() & 0o111, 0, "executable bit lost in clone");
    let plain = fs::symlink_metadata(clone.join(PLAIN)).unwrap();
    assert_eq!(plain.mode() & 0o111, 0, "plain file gained executable bits in clone");
    let link = fs::symlink_metadata(clone.join("link")).unwrap();
    assert!(link.file_type().is_symlink(), "symlink lost in clone");
    assert_eq!(fs::read_link(clone.join("link")).unwrap(), Path::new("plain"), "symlink target changed");
    for name in [EXECUTABLE, DATA_A, DATA_B, PLAIN, SMALL] {
        let donor_meta = fs::symlink_metadata(repo.file(name)).unwrap();
        let clone_meta = fs::symlink_metadata(clone.join(name)).unwrap();
        assert_ne!(donor_meta.ino(), clone_meta.ino(), "{name} shares an inode");
        assert_eq!(clone_meta.nlink(), 1, "{name} is hardlinked");
    }

    let probe = compile_extent_probe(&workspace.root);
    for offset in [1u64 << 20, 3 << 20] {
        assert_shared_extent(&probe, &repo.file(DATA_A), &clone.join(DATA_A), DATA_A, offset);
    }
    for offset in [1u64 << 20, 2 << 20] {
        assert_shared_extent(&probe, &repo.file(DATA_B), &clone.join(DATA_B), DATA_B, offset);
    }
    assert_shared_extent(&probe, &repo.file(PLAIN), &clone.join(PLAIN), PLAIN, 1 << 20);

    let data_a = fs::read(repo.file(DATA_A)).unwrap();
    let data_b = fs::read(repo.file(DATA_B)).unwrap();
    let plain_bytes = fs::read(repo.file(PLAIN)).unwrap();
    let write_offset = 3u64 << 20;
    let donor_extent_before = extent(&probe, &repo.file(DATA_A), write_offset);
    let clone_byte = data_a[write_offset as usize] ^ 0x5a;
    write_at(&clone.join(DATA_A), write_offset, clone_byte);
    let mut expected_a = data_a.clone();
    expected_a[write_offset as usize] = clone_byte;
    assert_eq!(fs::read(repo.file(DATA_A)).unwrap(), data_a, "clone write changed donor bytes");
    assert_eq!(fs::read(clone.join(DATA_A)).unwrap(), expected_a, "clone write was not local");
    assert_diverged_extent(&probe, &repo.file(DATA_A), &clone.join(DATA_A), DATA_A, write_offset);
    assert_eq!(
        extent(&probe, &repo.file(DATA_A), write_offset).0,
        donor_extent_before.0,
        "clone write moved the donor extent"
    );
    for offset in [1u64 << 20, 2 << 20] {
        assert_shared_extent(&probe, &repo.file(DATA_A), &clone.join(DATA_A), DATA_A, offset);
    }
    for offset in [1u64 << 20, 2 << 20] {
        assert_shared_extent(&probe, &repo.file(DATA_B), &clone.join(DATA_B), DATA_B, offset);
    }
    assert_shared_extent(&probe, &repo.file(PLAIN), &clone.join(PLAIN), PLAIN, 1 << 20);
    assert_eq!(fs::read(clone.join(DATA_B)).unwrap(), data_b, "untouched clone file changed");
    assert_eq!(fs::read(clone.join(PLAIN)).unwrap(), plain_bytes, "untouched clone file changed");
    assert_inventory_equal(&original, &inventory(&repo.path), "clone write changed donor worktree");
    assert_object_snapshots_equal(&original_objects, &object_snapshot(&repo), "clone write changed donor objects");
    assert_eq!(fs::read(repo.file(".git/index")).unwrap(), original_index, "clone write changed donor index");

    let clone_b_before = fs::read(clone.join(DATA_B)).unwrap();
    let mut donor_b_mutated = data_b.clone();
    donor_b_mutated[1 << 20] ^= 0xa5;
    fs::write(repo.file(DATA_B), &donor_b_mutated).unwrap();
    assert_eq!(fs::read(clone.join(DATA_B)).unwrap(), clone_b_before, "donor write changed clone bytes");
    fs::write(repo.file(DATA_B), &data_b).unwrap();

    let clone_snapshot = inventory(&clone);
    fs::remove_file(repo.file(PLAIN)).unwrap();
    fs::remove_file(repo.file(DATA_B)).unwrap();
    assert!(!repo.file(PLAIN).exists());
    assert!(!repo.file(DATA_B).exists());
    assert_inventory_equal(&clone_snapshot, &inventory(&clone), "donor deletion changed clone worktree");
    let status = repo.ok_in(&clone, &["status", "--porcelain"]);
    assert!(status.contains(DATA_A), "clone status lost its private change: {status:?}");
    assert!(!status.contains(PLAIN) && !status.contains(DATA_B), "donor deletion leaked into clone: {status:?}");
    assert_fsck_clean(&repo, &clone, "clone after donor deletion");
    fs::write(repo.file(PLAIN), &plain_bytes).unwrap();
    fs::write(repo.file(DATA_B), &data_b).unwrap();
    assert_inventory_equal(&original, &inventory(&repo.path), "restored donor worktree");

    assert_fsck_clean(&repo, &clone, "clone before commit");
    repo.ok_in(&clone, &["add", DATA_A]);
    repo.ok_in(&clone, &["commit", "-m", "clone private commit"]);
    let clone_head = repo.ok_in(&clone, &["rev-parse", "HEAD"]).trim().to_owned();
    assert_ne!(clone_head, head);
    assert_eq!(repo.ok(&["rev-parse", "HEAD"]).trim(), original_head, "clone commit moved donor HEAD");
    assert_eq!(repo.ok_in(&clone, &["status", "--porcelain"]), "", "clone not clean after its commit");
    assert_objects_preserved(&original_objects, &object_snapshot(&repo), "clone commit");
    assert_eq!(fs::read(repo.file(".git/index")).unwrap(), original_index, "clone commit changed donor index");
    let small = fs::read(clone.join(SMALL)).unwrap();
    fs::write(clone.join(SMALL), b"uncommitted clone change\n").unwrap();
    repo.ok_in(&clone, &["checkout", "--", SMALL]);
    assert_eq!(fs::read(clone.join(SMALL)).unwrap(), small, "clone checkout did not restore file");
    assert_eq!(repo.ok_in(&clone, &["status", "--porcelain"]), "", "clone not clean after checkout restore");
    assert_fsck_clean(&repo, &clone, "clone after commit and checkout");
    assert_inventory_equal(&original, &inventory(&repo.path), "clone operations changed donor worktree");

    repo.write(DATA_A, b"replacement data a\n");
    repo.write(DATA_B, b"replacement data b\n");
    repo.write(PLAIN, b"replacement plain\n");
    repo.write(SMALL, b"replacement small\n");
    repo.write(EXECUTABLE, b"#!/bin/sh\nexit 1\n");
    repo.ok(&["add", "."]);
    repo.ok(&["commit", "-m", "replace main worktree donor content"]);
    let main_head = repo.ok(&["rev-parse", "HEAD"]).trim().to_owned();
    assert_ne!(main_head, head);
    let donor = workspace.root.join("donor");
    repo.ok(&["worktree", "add", "--detach", donor.to_str().unwrap(), &head]);
    assert_eq!(inventory(&donor), expected, "linked donor checkout differs");
    let main_index = fs::read(repo.file(".git/index")).unwrap();
    let main_objects = object_snapshot(&repo);

    let linked = workspace.root.join("linked-clone");
    let trace = workspace.root.join("linked.trace");
    repo.ok_traced(&["worktree", "add", "--cow", "--detach", linked.to_str().unwrap(), &head], &trace);
    let counts = trace_counts(&trace);
    assert!(
        counts.get("verified").copied().unwrap_or(0) >= regular_files as i64,
        "linked donor was not used: {counts:?}"
    );
    assert_eq!(inventory(&linked), expected, "linked-donor clone differs from ordinary checkout");
    assert_shared_extent(&probe, &donor.join(DATA_A), &linked.join(DATA_A), "linked donor", 1 << 20);
    assert_shared_extent(&probe, &donor.join(DATA_B), &linked.join(DATA_B), "linked donor", 1 << 20);
    let linked_extent = extent(&probe, &linked.join(DATA_A), 1 << 20);
    let linked_bytes = fs::read(linked.join(DATA_A)).unwrap();
    repo.ok(&["worktree", "remove", "--force", donor.to_str().unwrap()]);
    assert!(!donor.exists(), "donor worktree was not removed");
    assert_eq!(inventory(&linked), expected, "removing donor worktree changed clone");
    assert_eq!(fs::read(linked.join(DATA_A)).unwrap(), linked_bytes, "removing donor worktree changed clone bytes");
    assert_eq!(
        extent(&probe, &linked.join(DATA_A), 1 << 20).0,
        linked_extent.0,
        "removing donor worktree moved clone extent"
    );
    assert_eq!(repo.ok(&["rev-parse", "HEAD"]).trim(), main_head, "clone changed main HEAD");
    assert_eq!(fs::read(repo.file(".git/index")).unwrap(), main_index, "clone changed main index");
    assert_objects_preserved(&main_objects, &object_snapshot(&repo), "clone after donor removal");
    assert_fsck_clean(&repo, &linked, "clone after donor worktree removal");
    assert_eq!(repo.ok_in(&linked, &["status", "--porcelain"]), "", "clone after donor removal not clean");
    fs::write(linked.join(SMALL), b"clone after donor removal\n").unwrap();
    repo.ok_in(&linked, &["add", SMALL]);
    repo.ok_in(&linked, &["commit", "-m", "commit after donor removal"]);
    assert_eq!(repo.ok_in(&linked, &["status", "--porcelain"]), "", "clone not clean after commit");
    fs::write(linked.join(SMALL), b"dirty after donor removal\n").unwrap();
    repo.ok_in(&linked, &["checkout", "--", SMALL]);
    assert_eq!(fs::read(linked.join(SMALL)).unwrap(), b"clone after donor removal\n", "checkout failed");
    assert_fsck_clean(&repo, &linked, "clone after commit and checkout without donor");
}

#[test]
fn cow_non_cow_filesystem_falls_back_to_ordinary_copies() {
    let workspace = Workspace::new("fallback");
    if supported_filesystem(&workspace.root) {
        return;
    }
    let repo = workspace.init("repo");
    seed_extent_fixture(&repo);
    let head = repo.ok(&["rev-parse", "HEAD"]).trim().to_owned();

    let stock = workspace.root.join("stock");
    repo.ok(&["worktree", "add", "--detach", stock.to_str().unwrap(), &head]);
    let expected = inventory(&stock);
    repo.ok(&["worktree", "remove", "--force", stock.to_str().unwrap()]);

    let original = inventory(&repo.path);
    let original_objects = object_snapshot(&repo);
    let original_index = fs::read(repo.file(".git/index")).unwrap();

    let clone = workspace.root.join("clone");
    let trace = workspace.root.join("clone.trace");
    repo.ok_traced(&["worktree", "add", "--cow", "--detach", clone.to_str().unwrap(), &head], &trace);
    let counts = trace_counts(&trace);
    assert_eq!(counts.get("unsupported_filesystem").copied(), Some(1), "{counts:?}");
    assert_eq!(counts.get("verified").copied().unwrap_or(0), 0, "fallback claimed verified clones: {counts:?}");
    assert_eq!(counts.get("clone_rejected").copied().unwrap_or(0), 0, "{counts:?}");

    assert_eq!(inventory(&clone), expected, "fallback clone differs from ordinary checkout");
    assert_inventory_equal(&original, &inventory(&repo.path), "fallback clone changed donor worktree");
    assert_object_snapshots_equal(&original_objects, &object_snapshot(&repo), "fallback clone changed donor objects");
    assert_eq!(fs::read(repo.file(".git/index")).unwrap(), original_index, "fallback clone changed donor index");

    let executable = fs::symlink_metadata(clone.join(EXECUTABLE)).unwrap();
    assert_ne!(executable.mode() & 0o111, 0, "fallback lost executable bit");
    let link = fs::symlink_metadata(clone.join("link")).unwrap();
    assert!(link.file_type().is_symlink(), "fallback lost symlink");

    let probe = compile_extent_probe(&workspace.root);
    for offset in [1u64 << 20, 3 << 20] {
        assert_unshared_extent(&probe, &repo.file(DATA_A), &clone.join(DATA_A), DATA_A, offset);
    }
    for offset in [1u64 << 20, 2 << 20] {
        assert_unshared_extent(&probe, &repo.file(DATA_B), &clone.join(DATA_B), DATA_B, offset);
    }
    assert_unshared_extent(&probe, &repo.file(PLAIN), &clone.join(PLAIN), PLAIN, 1 << 20);
    for name in [EXECUTABLE, DATA_A, DATA_B, PLAIN, SMALL] {
        let donor_meta = fs::symlink_metadata(repo.file(name)).unwrap();
        let clone_meta = fs::symlink_metadata(clone.join(name)).unwrap();
        assert_ne!(donor_meta.ino(), clone_meta.ino(), "{name} shares an inode in fallback");
        assert_eq!(clone_meta.nlink(), 1, "{name} is hardlinked in fallback");
    }

    assert_fsck_clean(&repo, &clone, "fallback clone before commit");
    assert_eq!(repo.ok_in(&clone, &["status", "--porcelain"]), "");
    let data_a = fs::read(clone.join(DATA_A)).unwrap();
    let offset = 2usize << 20;
    let clone_byte = data_a[offset] ^ 0x5a;
    write_at(&clone.join(DATA_A), offset as u64, clone_byte);
    assert_eq!(fs::read(repo.file(DATA_A)).unwrap(), data_a, "fallback clone write changed donor");
    repo.ok_in(&clone, &["add", DATA_A]);
    repo.ok_in(&clone, &["commit", "-m", "fallback clone private commit"]);
    assert_ne!(repo.ok_in(&clone, &["rev-parse", "HEAD"]).trim(), head.as_str());
    assert_objects_preserved(&original_objects, &object_snapshot(&repo), "fallback clone commit");
    assert_eq!(fs::read(repo.file(".git/index")).unwrap(), original_index, "fallback clone changed donor index");
    fs::write(clone.join(SMALL), b"dirty fallback\n").unwrap();
    repo.ok_in(&clone, &["checkout", "--", SMALL]);
    assert_eq!(fs::read(clone.join(SMALL)).unwrap(), b"small tracked file\n", "fallback checkout failed");
    assert_eq!(repo.ok_in(&clone, &["status", "--porcelain"]), "");
    assert_fsck_clean(&repo, &clone, "fallback clone after commit");
    assert_inventory_equal(&original, &inventory(&repo.path), "fallback clone changed donor worktree");
}
