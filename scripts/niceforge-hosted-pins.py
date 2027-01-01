#!/usr/bin/env python3
"""Stage Niceforge git-host pin assets for xgit and write a matching pins file.

Usage:
  niceforge-hosted-pins.py RELEASE_DIR PINS_IN PINS_OUT ASSETS_OUT [DOWNLOADS_IN] [EXPECTED_REVISION]

The xgit release archives carry a relocatable prefix (`bin/`, `libexec/`,
`share/git-core/templates`). Niceforge's git tool installer expects the binary
at the tool root (`git`, `git-upload-pack`, ...) and enforces its pins schema:
entry count, path and symlink patterns, per-entry SHA-256 and executable format,
archive size and SHA-256, and smoke output. This helper stages a hosted tool
archive for each xgit release target from the actual candidate archives, pins
every staged entry and archive strictly, and copies or downloads the pinned ssh
and oxish host archive next to them. The ssh and oxish releases keep their
original pins; the input archives and manifests are verified against SHA256SUMS.
"""

from __future__ import annotations

import hashlib
import io
import json
import lzma
import os
import platform
import re
import sys
import tarfile
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any, NoReturn

TRIPLES = ("aarch64-apple-darwin", "aarch64-unknown-linux-musl", "x86_64-unknown-linux-musl")
BIN_SYMLINKS = ("git-receive-pack", "git-shell", "git-upload-archive", "git-upload-pack", "scalar")
TEMPLATE_PREFIX = "share/git-core/templates"
REPOSITORY_PATTERN = re.compile(r"^laputa-systems/[a-z-]+$")
TAG_PATTERN = re.compile(r"^release-[0-9a-f]{40}$")
ASSET_PATTERN = re.compile(r"^[a-z0-9][a-z0-9._-]*\.(?:zip|tar\.xz)$")
PATH_PATTERN = re.compile(r"^(?!\/)(?!.*(?:^|\/)\.{1,2}(?:\/|$))[A-Za-z0-9._-]+(?:\/[A-Za-z0-9._-]+)*$")
MAX_ENTRIES = 32
MAX_FILE_BYTES = 32 * 1024 * 1024
MAX_ARCHIVE_BYTES = 64 * 1024 * 1024
SYMLINK_TARGET_PATTERN = re.compile(r"^[A-Za-z0-9._-]+$")
JSON = dict[str, Any]


def usage() -> int:
    print(
        "usage: niceforge-hosted-pins.py RELEASE_DIR PINS_IN PINS_OUT ASSETS_OUT [DOWNLOADS_IN] [EXPECTED_REVISION]",
        file=sys.stderr,
    )
    return 2


def fail(message: str) -> NoReturn:
    print(f"niceforge-hosted-pins: {message}", file=sys.stderr)
    raise SystemExit(1)


def sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def host_triple() -> str:
    system = platform.system()
    machine = platform.machine()
    if system == "Darwin" and machine == "arm64":
        return "aarch64-apple-darwin"
    if system == "Linux" and machine in ("aarch64", "arm64"):
        return "aarch64-unknown-linux-musl"
    if system == "Linux" and machine in ("x86_64", "amd64"):
        return "x86_64-unknown-linux-musl"
    fail(f"unsupported host {system}/{machine}; Niceforge pins cover {', '.join(TRIPLES)}")


def read_sha256sums(directory: Path) -> dict[str, str]:
    path = directory / "SHA256SUMS"
    sums: dict[str, str] = {}
    if path.is_file():
        for line in path.read_text().splitlines():
            if not line.strip():
                continue
            digest, name = line.split(None, 1)
            sums[name.strip()] = digest
    return sums


def read_xgit_manifest(release_dir: Path, triple: str, sums: dict[str, str]) -> tuple[JSON, Path, bytes]:
    candidates = sorted(release_dir.glob(f"xgit-*-{triple}.manifest.json"))
    if len(candidates) != 1:
        fail(f"expected one xgit manifest for {triple} in {release_dir}, found {[path.name for path in candidates]}")
    manifest_path = candidates[0]
    manifest = json.loads(manifest_path.read_text())
    if not isinstance(manifest, dict):
        fail(f"{manifest_path} is not a JSON object")
    if manifest.get("schema_version") != 1 or manifest.get("product") != "xgit" or manifest.get("target") != triple:
        fail(f"{manifest_path} is not an xgit schema 1 manifest for {triple}")
    version = manifest.get("version")
    revision = manifest.get("source_revision")
    if not isinstance(version, str) or not version:
        fail(f"{manifest_path} has no version")
    if not isinstance(revision, str) or re.fullmatch(r"[0-9a-f]{40}", revision) is None:
        fail(f"{manifest_path} has an invalid source_revision {revision!r}")
    archive_path = release_dir / f"xgit-{version}-{triple}.tar.xz"
    if not archive_path.is_file():
        fail(f"{archive_path} is missing")
    archive = archive_path.read_bytes()
    digest = sha256_hex(archive)
    if archive_path.name in sums and sums[archive_path.name] != digest:
        fail(f"{archive_path} does not match SHA256SUMS ({digest} != {sums[archive_path.name]})")
    if manifest_path.name in sums and sums[manifest_path.name] != sha256_hex(manifest_path.read_bytes()):
        fail(f"{manifest_path} does not match SHA256SUMS")
    return manifest, archive_path, archive


def unpack_source(archive_path: Path, archive: bytes) -> tuple[dict[str, tarfile.TarInfo], dict[str, bytes]]:
    members: dict[str, tarfile.TarInfo] = {}
    contents: dict[str, bytes] = {}
    try:
        with tarfile.open(fileobj=io.BytesIO(archive), mode="r:xz") as source:
            for member in source.getmembers():
                if member.name.startswith("./"):
                    fail(f"{archive_path} has a ./ entry {member.name}")
                if member.isdir():
                    continue
                if not member.isfile() and not member.issym():
                    fail(f"{archive_path} has unsupported entry {member.name}")
                if member.name in members:
                    fail(f"{archive_path} has duplicate entry {member.name}")
                members[member.name] = member
                if member.isfile():
                    extracted = source.extractfile(member)
                    if extracted is None:
                        fail(f"{archive_path} could not read {member.name}")
                    contents[member.name] = extracted.read()
    except (tarfile.TarError, OSError, EOFError, lzma.LZMAError) as error:
        fail(f"cannot read {archive_path}: {error}")
    return members, contents


def stage_files(
    members: dict[str, tarfile.TarInfo],
    contents: dict[str, bytes],
    triple: str,
) -> tuple[dict[str, tuple[bool, bytes]], dict[str, str]]:
    files: dict[str, tuple[bool, bytes]] = {}
    links: dict[str, str] = {}
    if "bin/git" not in contents:
        fail(f"{triple} release archive has no bin/git binary")
    if (members["bin/git"].mode & 0o100) == 0:
        fail(f"{triple} release archive bin/git is not executable")
    files["git"] = (True, contents["bin/git"])
    for name in BIN_SYMLINKS:
        member = members.get(f"bin/{name}")
        if member is None or not member.issym() or member.linkname != "git":
            fail(f"{triple} release archive does not carry bin/{name} -> git")
        links[name] = "git"
    template_names = sorted(name for name in contents if name.startswith(f"{TEMPLATE_PREFIX}/"))
    if not template_names:
        fail(f"{triple} release archive has no {TEMPLATE_PREFIX} files")
    for name in template_names:
        if not PATH_PATTERN.match(name):
            fail(f"{triple} template path {name} is not allowed by the pins schema")
        executable = (members[name].mode & 0o100) != 0
        data = contents[name]
        if executable and not data.startswith(b"#!"):
            fail(f"{triple} template {name} is executable but not a #! script")
        files[name] = (executable, data)
    return files, links


def build_archive(
    files: dict[str, tuple[bool, bytes]],
    links: dict[str, str],
    triple: str,
) -> tuple[bytes, list[JSON]]:
    entries: list[JSON] = []
    tar_bytes = io.BytesIO()
    with tarfile.open(fileobj=tar_bytes, mode="w", format=tarfile.USTAR_FORMAT) as target:
        for path in sorted(set(files) | set(links)):
            if not PATH_PATTERN.match(path) or len(path) > 128:
                fail(f"{triple} staged path {path} is not allowed by the pins schema")
            info = tarfile.TarInfo(name=path)
            info.mtime = 0
            info.uid = 0
            info.gid = 0
            info.uname = ""
            info.gname = ""
            if path in links:
                link_target = links[path]
                if SYMLINK_TARGET_PATTERN.match(link_target) is None:
                    fail(f"{triple} symlink target {link_target} is not allowed by the pins schema")
                info.type = tarfile.SYMTYPE
                info.linkname = link_target
                info.mode = 0o777
                info.size = 0
                target.addfile(info)
                entries.append({"path": path, "type": "symlink", "target": link_target})
                continue
            executable, data = files[path]
            if len(data) > MAX_FILE_BYTES:
                fail(f"{triple} staged file {path} exceeds the pins file limit ({len(data)} bytes)")
            info.type = tarfile.REGTYPE
            info.mode = 0o755 if executable else 0o644
            info.size = len(data)
            target.addfile(info, io.BytesIO(data))
            entry: JSON = {
                "path": path,
                "type": "file",
                "executable": executable,
                "bytes": len(data),
                "sha256": sha256_hex(data),
            }
            if executable and path.startswith(f"{TEMPLATE_PREFIX}/"):
                entry["format"] = "script"
            entries.append(entry)
    if len(entries) > MAX_ENTRIES:
        fail(f"{triple} staged tool has {len(entries)} entries, over the pins limit of {MAX_ENTRIES}")
    archive = lzma.compress(tar_bytes.getvalue(), format=lzma.FORMAT_XZ, check=lzma.CHECK_CRC64)
    if len(archive) > MAX_ARCHIVE_BYTES:
        fail(f"{triple} generated archive exceeds the pins archive limit ({len(archive)} bytes)")
    return archive, entries


def write_asset(directory: Path, name: str, data: bytes) -> Path:
    directory.mkdir(parents=True, exist_ok=True, mode=0o700)
    destination = directory / name
    temporary = directory / f".{name}.{os.getpid()}.tmp"
    try:
        with open(temporary, "wb") as handle:
            handle.write(data)
            handle.flush()
            os.fsync(handle.fileno())
        os.chmod(temporary, 0o600)
        os.replace(temporary, destination)
    except BaseException:
        try:
            temporary.unlink(missing_ok=True)
        except OSError:
            pass  # Best effort; the original failure is re-raised.
        raise
    return destination


def find_cached_asset(directory: Path | None, tag: str, asset: str) -> bytes | None:
    if directory is None or not directory.is_dir():
        return None
    for name in (f"{tag}-{asset}", asset):
        path = directory / name
        if path.is_file():
            return path.read_bytes()
    return None


def download_asset(release: JSON, asset: str, expected: JSON) -> bytes:
    url = f"https://github.com/{release['repository']}/releases/download/{release['tag']}/{asset}"
    print(f"niceforge-hosted-pins: downloading {url}")
    request = urllib.request.Request(url, headers={"User-Agent": "xgit-niceforge-hosted-qualification"})
    try:
        with urllib.request.urlopen(request, timeout=300) as response:
            if response.status != 200:
                fail(f"download of {url} answered {response.status}")
            chunks: list[bytes] = []
            total = 0
            while True:
                chunk = response.read(1024 * 1024)
                if not chunk:
                    break
                total += len(chunk)
                if total > expected["bytes"]:
                    fail(f"download of {url} exceeds its pinned {expected['bytes']} bytes")
                chunks.append(chunk)
        return b"".join(chunks)
    except SystemExit:
        raise
    except (urllib.error.URLError, OSError, TimeoutError, ValueError) as error:
        fail(f"download of {url} failed: {error}; supply the pinned archive in DOWNLOADS_IN or NICEFORGE_HOST_CACHE")


def main(arguments: list[str]) -> int:
    if len(arguments) < 4 or len(arguments) > 6:
        return usage()
    release_dir = Path(arguments[0])
    pins_in = Path(arguments[1])
    pins_out = Path(arguments[2])
    assets_out = Path(arguments[3])
    downloads_in = Path(arguments[4]) if len(arguments) > 4 and arguments[4] else None
    expected_revision = arguments[5] if len(arguments) > 5 else ""

    if not release_dir.is_dir():
        fail(f"xgit release directory {release_dir} is missing")
    sums = read_sha256sums(release_dir)
    manifests: dict[str, JSON] = {}
    archives: dict[str, bytes] = {}
    for triple in TRIPLES:
        manifest, archive_path, archive = read_xgit_manifest(release_dir, triple, sums)
        manifests[triple] = manifest
        archives[triple] = archive
        if archive_path.name not in sums:
            print(f"niceforge-hosted-pins: warning: {archive_path.name} has no SHA256SUMS entry")
    revisions = {str(manifest["source_revision"]) for manifest in manifests.values()}
    versions = {str(manifest["version"]) for manifest in manifests.values()}
    compatibles = {str(manifest["compatible_with"]) for manifest in manifests.values()}
    version_strings = {str(manifest["version_string"]) for manifest in manifests.values()}
    if len(revisions) != 1 or len(versions) != 1 or len(compatibles) != 1 or len(version_strings) != 1:
        fail("xgit release manifests disagree on revision, version, compatible_with or version_string")
    revision = revisions.pop()
    version = versions.pop()
    compatible_with = compatibles.pop()
    version_string = version_strings.pop()
    if expected_revision and revision != expected_revision:
        fail(f"xgit release revision {revision} is not the expected candidate {expected_revision}")
    tag = f"release-{revision}"
    if TAG_PATTERN.match(tag) is None:
        fail(f"generated tag {tag} does not match the pins schema")

    pins = json.loads(pins_in.read_text())
    if not isinstance(pins, dict) or pins.get("kind") != "niceforge-git-host-pins" or pins.get("schema") != 1:
        fail(f"{pins_in} is not a niceforge-git-host-pins schema 1 file")
    releases = pins.get("releases")
    if not isinstance(releases, list):
        fail(f"{pins_in} has no releases list")
    releases_by_kind: dict[str, JSON] = {}
    for release in releases:
        if isinstance(release, dict) and isinstance(release.get("kind"), str):
            releases_by_kind[release["kind"]] = release
    if set(releases_by_kind) != {"git", "oxish", "ssh"}:
        fail(f"{pins_in} must hold git, oxish and ssh releases")

    targets: dict[str, JSON] = {}
    for triple in TRIPLES:
        members, contents = unpack_source(release_dir / f"xgit-{version}-{triple}.tar.xz", archives[triple])
        files, links = stage_files(members, contents, triple)
        archive, entries = build_archive(files, links, triple)
        asset = f"xgit-{version}-{triple}.tar.xz"
        if ASSET_PATTERN.match(asset) is None:
            fail(f"asset name {asset} does not match the pins schema")
        targets[triple] = {
            "asset": asset,
            "bytes": len(archive),
            "sha256": sha256_hex(archive),
            "entries": entries,
        }
        cache_name = f"{tag}-{asset}"
        write_asset(assets_out, cache_name, archive)
        print(f"niceforge-hosted-pins: git {cache_name} {len(archive)} bytes sha256 {sha256_hex(archive)} entries {len(entries)}")

    if f"xgit {version}" not in version_string or compatible_with not in version_string:
        fail(f"xgit manifest version_string {version_string!r} does not name {compatible_with} and {version}")
    xgit_release: JSON = {
        "kind": "git",
        "repository": "laputa-systems/xgit",
        "tag": tag,
        "version": version,
        "smoke": [
            {
                "path": "git",
                "arguments": ["--version"],
                "outputContains": [version_string],
            }
        ],
        "targets": targets,
    }
    if REPOSITORY_PATTERN.match(xgit_release["repository"]) is None:
        fail("xgit repository does not match the pins schema")

    host = host_triple()
    for kind in ("oxish", "ssh"):
        release = releases_by_kind[kind]
        target = release["targets"][host]
        asset = target["asset"]
        tag_name = release["tag"]
        data = find_cached_asset(downloads_in, tag_name, asset)
        source = "cached"
        if data is None:
            source = "downloaded"
            data = download_asset(release, asset, target)
        if len(data) != target["bytes"] or sha256_hex(data) != target["sha256"]:
            fail(f"{kind} archive {tag_name}-{asset} does not match its pinned bytes and SHA-256")
        write_asset(assets_out, f"{tag_name}-{asset}", data)
        print(f"niceforge-hosted-pins: {kind} {tag_name}-{asset} {len(data)} bytes {source}")

    output = {
        "kind": pins["kind"],
        "schema": pins["schema"],
        "releases": [xgit_release, releases_by_kind["oxish"], releases_by_kind["ssh"]],
    }
    pins_out.write_text(json.dumps(output, indent=2) + "\n")
    print(
        f"niceforge-hosted-pins: pinned git release tag={tag} version={version} "
        f"smoke={version_string!r} assets={assets_out} pins={pins_out}"
    )
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main(sys.argv[1:]))
    except (OSError, ValueError, KeyError, TypeError) as error:
        fail(str(error))
