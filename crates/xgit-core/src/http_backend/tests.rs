//! Tests for the CGI server.

use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;

use crate::environment::Environment;
use crate::object::ObjectKind;
use crate::oid::{HashKind, Oid};

use super::{Headers, Route, daemon_avoid_alias, match_route, request_dir};

fn has(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|window| window == needle)
}

struct Fixture {
    root: PathBuf,
    repo: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("xgit-http-backend-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let repo = root.join("repo.git");
        fs::create_dir_all(repo.join("objects/pack")).unwrap();
        fs::create_dir_all(repo.join("objects/info")).unwrap();
        fs::create_dir_all(repo.join("refs/heads")).unwrap();
        fs::create_dir_all(repo.join("refs/tags")).unwrap();
        fs::create_dir_all(root.join("home")).unwrap();
        fs::write(repo.join("config"), b"[core]\n\trepositoryformatversion = 0\n\tbare = true\n").unwrap();
        fs::write(repo.join("HEAD"), b"ref: refs/heads/main\n").unwrap();
        Self { root, repo }
    }

    fn set_config(&self, text: &str) {
        let mut config = fs::read(self.repo.join("config")).unwrap();
        config.extend_from_slice(text.as_bytes());
        fs::write(self.repo.join("config"), config).unwrap();
    }

    fn env(&self, method: &str, path: &str) -> Environment {
        let mut vars = vec![
            ("HOME".into(), self.root.join("home").into_os_string()),
            ("XDG_CONFIG_HOME".into(), self.root.join("xdg").into_os_string()),
            ("GIT_CONFIG_NOSYSTEM".into(), OsString::from("1")),
            ("GIT_CONFIG_GLOBAL".into(), self.root.join("home/gitconfig").into_os_string()),
            ("GIT_HTTP_EXPORT_ALL".into(), OsString::from("1")),
            ("REQUEST_METHOD".into(), OsString::from(method)),
            ("PATH_TRANSLATED".into(), self.repo.join(path).into_os_string()),
        ];
        vars.push(("PATH".into(), OsString::from("/usr/bin:/bin")));
        Environment::new(vars)
    }

    fn write_loose(&self, kind: ObjectKind, data: &[u8]) -> Oid {
        let oid = crate::object::hash_object(HashKind::Sha1, kind, data).unwrap();
        let mut writer = crate::zlib::Writer::new(Vec::new(), -1);
        use std::io::Write as _;
        write!(writer, "{} {}\0", kind.name(), data.len()).unwrap();
        writer.write_all(data).unwrap();
        let compressed = writer.finish().unwrap();
        let hex = oid.to_string();
        let shard = self.repo.join("objects").join(&hex[..2]);
        fs::create_dir_all(&shard).unwrap();
        fs::write(shard.join(&hex[2..]), compressed).unwrap();
        oid
    }

    fn run(&self, vars: &mut Environment, input: &[u8], name: &str) -> (u8, Vec<u8>, Vec<u8>) {
        let file = self.root.join(format!("{name}.body"));
        fs::write(&file, input).unwrap();
        let input = fs::File::open(&file).unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let status = super::run(vars, input, &mut out, &mut err).unwrap();
        (status, out, err)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn alias_checks_follow_daemon_avoid_alias() {
    for path in ["/repo.git/../HEAD", "/../etc/passwd", "../etc/passwd", "/etc//passwd", "/etc/./passwd", "//domain/data.txt", "/.", "/..", ""] {
        assert!(daemon_avoid_alias(path.as_bytes()), "{path:?}");
    }
    for path in ["/repo.git/HEAD", "/etc/passwd", "~user/x"] {
        assert!(!daemon_avoid_alias(path.as_bytes()), "{path:?}");
    }
}

#[test]
fn request_dir_joins_root_and_path_info_or_uses_path_translated() {
    let root = Environment::new([
        (OsString::from("GIT_PROJECT_ROOT"), OsString::from("/srv/git")),
        (OsString::from("PATH_INFO"), OsString::from("/a/repo.git/HEAD")),
    ]);
    assert_eq!(request_dir(&root).unwrap(), b"/srv/git/a/repo.git/HEAD");
    let translated = Environment::new([(OsString::from("PATH_TRANSLATED"), OsString::from("/srv/git/repo.git/HEAD"))]);
    assert_eq!(request_dir(&translated).unwrap(), b"/srv/git/repo.git/HEAD");
    let aliased = Environment::new([
        (OsString::from("GIT_PROJECT_ROOT"), OsString::from("/srv/git")),
        (OsString::from("PATH_INFO"), OsString::from("/a/../HEAD")),
    ]);
    assert_eq!(request_dir(&aliased).unwrap_err(), crate::Error::fatal("'/a/../HEAD': aliased"));
    let missing = Environment::new([(OsString::from("GIT_PROJECT_ROOT"), OsString::from("/srv/git"))]);
    assert_eq!(
        request_dir(&missing).unwrap_err(),
        crate::Error::fatal("GIT_PROJECT_ROOT is set but PATH_INFO is not")
    );
}

#[test]
fn routes_match_the_upstream_patterns() {
    let route = |path: &str| match_route(path.as_bytes()).map(|(route, _)| route);
    assert_eq!(route("/x/repo.git/HEAD"), Some(Route::Head));
    assert_eq!(route("/x/repo.git/info/refs"), Some(Route::InfoRefs));
    assert_eq!(route("/x/repo.git/objects/info/alternates"), Some(Route::Alternates));
    assert_eq!(route("/x/repo.git/objects/info/http-alternates"), Some(Route::HttpAlternates));
    assert_eq!(route("/x/repo.git/objects/info/packs"), Some(Route::InfoPacks));
    assert_eq!(route("/x/repo.git/objects/ab/cdef"), None);
    let loose = format!("/x/repo.git/objects/ab/{}", "c".repeat(38));
    assert_eq!(route(&loose), Some(Route::Loose));
    let pack = format!("/x/repo.git/objects/pack/pack-{}.pack", "a".repeat(40));
    assert_eq!(route(&pack), Some(Route::Pack));
    let index = format!("/x/repo.git/objects/pack/pack-{}.idx", "a".repeat(64));
    assert_eq!(route(&index), Some(Route::Index));
    assert_eq!(route("/x/repo.git/git-upload-pack"), Some(Route::UploadPack));
    assert_eq!(route("/x/repo.git/git-receive-pack"), Some(Route::ReceivePack));
    assert_eq!(route("/x/repo.git/refs/heads/main"), None);
    assert_eq!(route("/x/repo.git/objects/pack/pack-A.pack"), None);
}

#[test]
fn headers_end_with_a_crlf_blank_line() {
    let mut headers = Headers::default();
    headers.status(403, "Forbidden");
    headers.nocache();
    let mut out = Vec::new();
    headers.end(&mut out).unwrap();
    assert_eq!(
        out,
        b"Status: 403 Forbidden\r\nExpires: Fri, 01 Jan 1980 00:00:00 GMT\r\nPragma: no-cache\r\nCache-Control: no-cache, max-age=0, must-revalidate\r\n\r\n"
    );
}

#[test]
fn missing_request_method_is_reported_as_a_fatal_cgi_error() {
    let fixture = Fixture::new("no-method");
    let mut vars = fixture.env("GET", "HEAD");
    vars.remove("REQUEST_METHOD");
    let (status, out, err) = fixture.run(&mut vars, b"", "no-method");
    assert_eq!(status, 0);
    assert_eq!(err, b"fatal: No REQUEST_METHOD from server\n");
    assert_eq!(
        out,
        b"Status: 500 Internal Server Error\r\nExpires: Fri, 01 Jan 1980 00:00:00 GMT\r\nPragma: no-cache\r\nCache-Control: no-cache, max-age=0, must-revalidate\r\n\r\n"
    );
}

#[test]
fn content_length_parses_signed_sizes_and_reports_overflow() {
    let environment = |value: &str| {
        Environment::new([
            (OsString::from("CONTENT_LENGTH"), OsString::from(value)),
            (OsString::from("GIT_CONFIG_NOSYSTEM"), OsString::from("1")),
        ])
    };
    assert_eq!(super::content_length(&environment("")).unwrap(), -1);
    assert_eq!(super::content_length(&environment("4")).unwrap(), 4);
    assert_eq!(super::content_length(&environment("1k")).unwrap(), 1024);
    assert_eq!(
        super::content_length(&environment("9223372036854775808")).unwrap_err(),
        crate::Error::fatal("failed to parse CONTENT_LENGTH: 9223372036854775808")
    );
}

#[test]
fn head_is_served_for_a_dangling_then_resolved_branch() {
    let fixture = Fixture::new("head");
    let mut vars = fixture.env("GET", "HEAD");
    let (status, out, err) = fixture.run(&mut vars, b"", "dangling");
    assert_eq!((status, err.as_slice()), (0, b"".as_slice()));
    assert_eq!(out, b"Content-Length: 0\r\nContent-Type: text/plain\r\n\r\n");

    let blob = fixture.write_loose(ObjectKind::Blob, b"content");
    fs::write(fixture.repo.join("refs/heads/main"), format!("{blob}\n")).unwrap();
    let (status, out, _) = fixture.run(&mut vars, b"", "symref");
    assert_eq!(status, 0);
    assert_eq!(
        out,
        b"Content-Length: 21\r\nContent-Type: text/plain\r\n\r\nref: refs/heads/main\n"
    );

    fs::write(fixture.repo.join("HEAD"), format!("{blob}\n")).unwrap();
    let (_, out, _) = fixture.run(&mut vars, b"", "detached");
    assert_eq!(
        out,
        format!("Content-Length: 41\r\nContent-Type: text/plain\r\n\r\n{blob}\n").into_bytes()
    );
}

#[test]
fn dumb_info_refs_peels_tags_and_lists_packs() {
    let fixture = Fixture::new("refs");
    let blob = fixture.write_loose(ObjectKind::Blob, b"content");
    fs::write(fixture.repo.join("refs/heads/main"), format!("{blob}\n")).unwrap();
    let tag_data = format!("object {blob}\ntype blob\ntag v1\ntagger A <a@b> 0 +0000\n\nmsg\n");
    let tag = fixture.write_loose(ObjectKind::Tag, tag_data.as_bytes());
    fs::write(fixture.repo.join("refs/tags/v1"), format!("{tag}\n")).unwrap();
    let mut vars = fixture.env("GET", "info/refs");
    let (status, out, err) = fixture.run(&mut vars, b"", "refs");
    assert_eq!((status, err.as_slice()), (0, b"".as_slice()));
    let text = String::from_utf8(out).unwrap();
    let body = text.split_once("\r\n\r\n").unwrap().1;
    assert_eq!(
        body,
        format!("{blob}\trefs/heads/main\n{tag}\trefs/tags/v1\n{blob}\trefs/tags/v1^{{}}\n")
    );
    assert!(text.starts_with("Expires: Fri, 01 Jan 1980 00:00:00 GMT\r\n"));

    let mut vars = fixture.env("GET", "objects/info/packs");
    fs::write(fixture.repo.join("objects/pack/pack-abc.pack"), b"pack").unwrap();
    let (_, out, _) = fixture.run(&mut vars, b"", "packs");
    assert!(out.ends_with(b"Content-Type: text/plain; charset=utf-8\r\n\r\n\n"));
}

#[test]
fn getanyfile_false_forbids_static_files() {
    let fixture = Fixture::new("getanyfile");
    fixture.set_config("\n[http]\n\tgetanyfile = false\n");
    let mut vars = fixture.env("GET", "HEAD");
    let (status, out, err) = fixture.run(&mut vars, b"", "forbidden");
    assert_eq!(status, 0);
    assert!(out.starts_with(b"Status: 403 Forbidden\r\nExpires: Fri, 01 Jan 1980"));
    assert_eq!(err, b"Unsupported service: getanyfile\n");
}

#[test]
fn unknown_and_disabled_services_are_forbidden() {
    let fixture = Fixture::new("services");
    let mut vars = fixture.env("GET", "info/refs");
    vars.set("QUERY_STRING", "service=bogus");
    let (_, out, err) = fixture.run(&mut vars, b"", "bogus");
    assert!(has(&out, b"Status: 403 Forbidden\r\n"));
    assert_eq!(err, b"Unsupported service: 'bogus'\n");

    let mut vars = fixture.env("GET", "info/refs");
    vars.set("QUERY_STRING", "service=git-receive-pack");
    let (_, _, err) = fixture.run(&mut vars, b"", "receive");
    assert_eq!(err, b"Service not enabled: 'receive-pack'\n");

    let mut vars = fixture.env("GET", "info/refs");
    vars.set("QUERY_STRING", "service=git-upload-pack");
    vars.set("REMOTE_USER", "alice");
    let (status, out, err) = fixture.run(&mut vars, b"", "upload");
    assert_eq!((status, err.as_slice()), (0, b"".as_slice()));
    assert!(has(&out, b"Content-Type: application/x-git-upload-pack-advert"));
    assert!(has(&out, b"\r\n\r\n001e# service=git-upload-pack\n0000"));
}

#[test]
fn bad_method_is_405_for_http_1_1_and_400_otherwise() {
    let fixture = Fixture::new("method");
    let mut vars = fixture.env("PUT", "HEAD");
    vars.set("SERVER_PROTOCOL", "HTTP/1.1");
    let (status, out, _) = fixture.run(&mut vars, b"", "405");
    assert_eq!(status, 0);
    let text = String::from_utf8(out).unwrap();
    assert!(text.starts_with("Status: 405 Method Not Allowed\r\nAllow: GET, HEAD\r\nExpires: "), "{text}");
    let mut vars = fixture.env("PUT", "HEAD");
    let (_, out, _) = fixture.run(&mut vars, b"", "400");
    assert!(out.starts_with(b"Status: 400 Bad Request\r\nExpires: "));
}

#[test]
fn upload_pack_rpc_runs_in_process_and_reports_bad_content_type() {
    let fixture = Fixture::new("rpc");
    let mut vars = fixture.env("POST", "git-upload-pack");
    vars.set("CONTENT_TYPE", "text/plain");
    vars.set("CONTENT_LENGTH", "4");
    let (status, out, _) = fixture.run(&mut vars, b"0000", "415");
    assert_eq!(status, 0);
    let text = String::from_utf8(out).unwrap();
    assert!(text.starts_with("Status: 415 Unsupported Media Type\r\nExpires: "));
    assert!(text.ends_with("Expected POST with Content-Type 'application/x-git-upload-pack-request', but received 'text/plain' instead.\n"));

    let mut vars = fixture.env("POST", "git-upload-pack");
    vars.set("CONTENT_TYPE", "application/x-git-upload-pack-request");
    vars.set("CONTENT_LENGTH", "4");
    let (status, out, err) = fixture.run(&mut vars, b"0000", "flush");
    assert_eq!(status, 0, "stderr: {}", String::from_utf8_lossy(&err));
    assert!(has(&out, b"Content-Type: application/x-git-upload-pack-result"));
    assert_eq!(err, b"");
}

#[test]
fn upload_pack_rpc_rejects_an_oversized_request() {
    let fixture = Fixture::new("oversized");
    let mut vars = fixture.env("POST", "git-upload-pack");
    vars.set("CONTENT_TYPE", "application/x-git-upload-pack-request");
    vars.set("CONTENT_LENGTH", "4");
    vars.set("GIT_HTTP_MAX_REQUEST_BUFFER", "2");
    let (status, out, err) = fixture.run(&mut vars, b"0000", "oversized");
    assert_eq!(status, 0);
    assert!(has(&out, b"Status: 500 Internal Server Error\r\n"));
    assert_eq!(
        err,
        b"fatal: request was larger than our maximum size (2): 4; try setting GIT_HTTP_MAX_REQUEST_BUFFER\n"
    );
}

#[test]
fn receive_pack_rpc_feeds_a_fixed_length_request() {
    let fixture = Fixture::new("receive");
    fixture.set_config("\n[http]\n\treceivepack = true\n");
    let mut vars = fixture.env("POST", "git-receive-pack");
    vars.set("CONTENT_TYPE", "application/x-git-receive-pack-request");
    vars.set("CONTENT_LENGTH", "4");
    let (status, out, err) = fixture.run(&mut vars, b"0000", "receive");
    assert_eq!(status, 0, "stderr: {}", String::from_utf8_lossy(&err));
    assert!(has(&out, b"Content-Type: application/x-git-receive-pack-result"));
    assert_eq!(err, b"");
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let config = zlib_rs::DeflateConfig { level: -1, window_bits: 15 + 16, ..zlib_rs::DeflateConfig::default() };
    let mut deflate = zlib_rs::Deflate::new_with_config(config);
    let mut out = Vec::new();
    let mut scratch = [0u8; 16384];
    loop {
        let before = deflate.total_out();
        let status = deflate.compress(data, &mut scratch, zlib_rs::DeflateFlush::Finish).unwrap();
        let written = (deflate.total_out() - before) as usize;
        out.extend_from_slice(&scratch[..written]);
        if status == zlib_rs::Status::StreamEnd {
            return out;
        }
    }
}

#[test]
fn gzip_bodies_inflate_and_truncation_is_fatal() {
    let compressed = gzip(b"0000");
    assert_eq!(super::gzip::inflate_all(&compressed).unwrap(), b"0000");
    assert_eq!(
        super::gzip::inflate_all(b"").unwrap_err(),
        crate::Error::fatal("request ended in the middle of the gzip stream")
    );
    let truncated = &compressed[..compressed.len() / 2];
    assert_eq!(
        super::gzip::inflate_all(truncated).unwrap_err(),
        crate::Error::fatal("request ended in the middle of the gzip stream")
    );

    let fixture = Fixture::new("gzip");
    let mut vars = fixture.env("POST", "git-upload-pack");
    vars.set("CONTENT_TYPE", "application/x-git-upload-pack-request");
    vars.set("CONTENT_LENGTH", &compressed.len().to_string());
    vars.set("HTTP_CONTENT_ENCODING", "gzip");
    let (status, _out, err) = fixture.run(&mut vars, &compressed, "gzip-ok");
    assert_eq!(status, 0, "stderr: {}", String::from_utf8_lossy(&err));
    assert_eq!(err, b"");
    let mut vars = fixture.env("POST", "git-upload-pack");
    vars.set("CONTENT_TYPE", "application/x-git-upload-pack-request");
    vars.set("CONTENT_LENGTH", &truncated.len().to_string());
    vars.set("HTTP_CONTENT_ENCODING", "gzip");
    let (status, out, err) = fixture.run(&mut vars, truncated, "gzip-bad");
    assert_eq!(status, 0);
    assert!(has(&out, b"Status: 500 Internal Server Error\r\n"));
    assert_eq!(err, b"fatal: request ended in the middle of the gzip stream\n");
}

#[test]
fn static_loose_object_and_missing_file_responses() {
    let fixture = Fixture::new("static");
    let blob = fixture.write_loose(ObjectKind::Blob, b"content");
    let hex = blob.to_string();
    let mut vars = fixture.env("GET", &format!("objects/{}/{}", &hex[..2], &hex[2..]));
    let (status, out, err) = fixture.run(&mut vars, b"", "loose");
    assert_eq!((status, err.as_slice()), (0, b"".as_slice()));
    let text = String::from_utf8_lossy(&out);
    assert!(text.contains("Content-Type: application/x-git-loose-object\r\n"));
    assert!(text.contains("Cache-Control: public, max-age=31536000\r\n"));
    assert!(text.contains("Last-Modified: "));

    let mut vars = fixture.env("GET", "objects/info/alternates");
    let (_, out, err) = fixture.run(&mut vars, b"", "missing");
    assert!(out.starts_with(b"Expires: Fri, 01 Jan 1980 00:00:00 GMT\r\n"));
    assert!(has(&out, b"Status: 404 Not Found\r\nExpires: "));
    assert_eq!(err, b"Cannot open 'objects/info/alternates': No such file or directory\n");
}

#[test]
fn missing_export_marker_is_not_found() {
    let fixture = Fixture::new("export");
    let mut vars = fixture.env("GET", "HEAD");
    vars.remove("GIT_HTTP_EXPORT_ALL");
    let (_, out, err) = fixture.run(&mut vars, b"", "unexported");
    assert!(out.starts_with(b"Status: 404 Not Found\r\n"));
    assert!(err.starts_with(b"Repository not exported: '"));
    fs::write(fixture.repo.join("git-daemon-export-ok"), b"").unwrap();
    let (_, out, _) = fixture.run(&mut vars, b"", "exported");
    assert!(out.starts_with(b"Content-Length: 0\r\n"));
}

#[test]
fn path_info_project_root_is_supported() {
    let fixture = Fixture::new("project-root");
    let mut vars = fixture.env("GET", "HEAD");
    vars.remove("PATH_TRANSLATED");
    vars.set("GIT_PROJECT_ROOT", fixture.root.clone());
    vars.set("PATH_INFO", "/repo.git/HEAD");
    let (status, out, err) = fixture.run(&mut vars, b"", "project");
    assert_eq!((status, err.as_slice()), (0, b"".as_slice()));
    assert!(out.starts_with(b"Content-Length: 0\r\n"));
}

#[test]
fn invalid_http_config_is_a_fatal_cgi_error() {
    let fixture = Fixture::new("bad-config");
    fixture.set_config("\n[http]\n\tgetanyfile = maybe\n");
    let mut vars = fixture.env("GET", "HEAD");
    let (status, out, err) = fixture.run(&mut vars, b"", "bad-config");
    assert_eq!(status, 0);
    assert!(has(&out, b"Status: 500 Internal Server Error\r\n"));
    assert_eq!(err, b"fatal: bad boolean config value 'maybe' for 'http.getanyfile'\n");
}

#[test]
fn a_tag_to_a_missing_object_reports_the_ref() {
    let fixture = Fixture::new("missing-tag");
    let missing = Oid::from_hex(HashKind::Sha1, b"0123456789abcdef0123456789abcdef01234567").unwrap();
    let tag_data = format!("object {missing}\ntype blob\ntag v1\ntagger A <a@b> 0 +0000\n\nmsg\n");
    let tag = fixture.write_loose(ObjectKind::Tag, tag_data.as_bytes());
    fs::write(fixture.repo.join("refs/tags/v1"), format!("{tag}\n")).unwrap();
    let mut vars = fixture.env("GET", "info/refs");
    let (status, out, err) = fixture.run(&mut vars, b"", "missing-tag");
    assert_eq!(status, 0);
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains(&format!("{tag}\trefs/tags/v1\n")));
    assert_eq!(err, b"error: missing object referenced by 'refs/tags/v1'\n");
}

#[test]
fn static_files_follow_git_object_directory() {
    let fixture = Fixture::new("object-dir");
    let objects = fixture.root.join("separate-objects");
    let tail = "c".repeat(38);
    let url = format!("objects/ab/{tail}");
    fs::create_dir_all(objects.join("ab")).unwrap();
    fs::write(objects.join("ab").join(&tail), b"loose").unwrap();
    let mut vars = fixture.env("GET", &url);
    let (_, out, err) = fixture.run(&mut vars, b"", "default-missing");
    assert!(out.starts_with(b"Date: "), "{:?}", String::from_utf8_lossy(&out));
    assert!(has(&out, b"Cache-Control: public, max-age=31536000\r\nStatus: 404 Not Found\r\n"));
    assert!(
        err.starts_with(format!("Cannot open 'objects/ab/{tail}': ").as_bytes()),
        "{}",
        String::from_utf8_lossy(&err)
    );
    vars.set("GIT_OBJECT_DIRECTORY", &objects);
    let (_, out, err) = fixture.run(&mut vars, b"", "override");
    assert_eq!(err, b"");
    assert!(has(&out, b"Content-Length: 5\r\n"));
    assert!(out.ends_with(b"\r\n\r\nloose"));
}
